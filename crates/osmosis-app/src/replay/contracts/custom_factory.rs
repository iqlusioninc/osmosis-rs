//! Osmosis v33's custom token factory messenger.

use anyhow::{Context as _, Result, bail, ensure};
use cosmos_sdk_math::Int;
use cosmos_sdk_types::address::bech32::{Codec, Error as AddressError};
use cosmos_sdk_wasmd::tokenfactory::{Message, decode as decode_token_factory};
use osmosis_state::OrderedStore;

use super::factory::Rejected;
use crate::replay::{
    Coin,
    meter::Meter,
    registration::{
        self, Create,
        authority::Update,
        supply::{Action, SupplyChange},
    },
};

fn binding(raw: &[u8]) -> Result<Message> {
    decode_token_factory(osmosis_state::TOKEN_FACTORY_VERSION, raw)
        .map_err(|error| anyhow::Error::msg(error.into_text()))
        .map_err(anyhow::Error::msg)
        .context(Rejected::custom(1))?
        .ok_or_else(|| anyhow::anyhow!("unsupported custom contract message"))
}

fn account(text: &str) -> Result<Vec<u8>> {
    let address = Codec::Sdk("osmo")
        .decode(text.as_bytes())
        .map_err(|error| {
            let code = match error {
                AddressError::Empty | AddressError::TooLong(_) => 9,
                AddressError::Undefined(_) | AddressError::Logic(_) => 1,
            };
            anyhow::Error::new(error).context(Rejected::custom(code))
        })?;
    if !matches!(address.len(), 20 | 32) {
        return Err(Rejected::custom(9)).context("invalid Osmosis address length");
    }
    Ok(address)
}

impl<S: OrderedStore> super::Dispatch<'_, '_, S> {
    // BaseApp calls the post-handler on an ordinary return, including
    // a keeper error. An escaping parent gas panic skips it entirely.
    pub(in crate::replay) fn finish_capped_factory<T>(&mut self, result: Result<T>) -> Result<T> {
        use crate::replay::meter::pool::{CappedBlockingHookOutOfGas, PoolOutOfGas};

        if !self.capped_factory {
            return result;
        }
        if let Err(error) = &result
            && (error.is::<PoolOutOfGas>() || super::rejection_code(error).is_none())
        {
            return result;
        }
        let meter = self
            .pool_meter
            .as_mut()
            .context("missing capped factory parent meter")?;
        if meter.out_of_gas() {
            ensure!(
                result
                    .as_ref()
                    .is_err_and(|err| err.is::<CappedBlockingHookOutOfGas>()),
                "unexplained exhausted factory parent"
            );
            let used = meter.charge_recovered_blocking_post()?;
            return Err(PoolOutOfGas(used).into());
        }
        self.gas_used = Some(meter.finish_direct_input(self.store)?);
        result
    }

    pub(super) fn factory_capped(
        &mut self,
        contract: &str,
        raw: &[u8],
        requested: u64,
    ) -> Result<()> {
        let mut parent = self
            .pool_meter
            .take()
            .context("capped child needs a proven parent meter")?;
        let Some(limit) = parent.submessage_limit(requested) else {
            self.pool_meter = Some(parent);
            let result = self.factory_custom(contract, raw, true);
            return self
                .pool_meter
                .as_mut()
                .context("missing parent submessage meter")?
                .recover_capped_blocking_hook(result);
        };

        // The factory publishes its candidate only after its keeper
        // meter accepts every write. No failure commits child events.
        self.pool_meter = Some(Meter::new(limit.units()));
        let result = self.factory_custom(contract, raw, true);
        let child = self
            .pool_meter
            .take()
            .context("missing isolated submessage meter")?;
        let result = parent.settle_capped_submessage(limit, child, result);
        self.pool_meter = Some(parent);
        result
    }

    pub(super) fn factory_custom(
        &mut self,
        contract: &str,
        raw: &[u8],
        capped: bool,
    ) -> Result<()> {
        // The custom messenger calls the keeper directly. The contract
        // supplies the sender and no SDK response is returned.
        match binding(raw)? {
            Message::CreateDenom(fields) => {
                let message = Create::new(contract, fields.subdenom);
                message.validate().context(Rejected::custom(4))?;
                if capped {
                    let state = self.changes.overlay(self.store);
                    ensure!(
                        registration::creation_fee(&state)?.is_none(),
                        "capped denom creation requires an empty fee"
                    );
                }
                self.create_denom(&message)?;
                Ok(())
            }
            Message::MintTokens(fields) => self.custom_supply(
                contract,
                fields.denom,
                fields.mint_to_address,
                fields.amount,
                Action::Mint,
            ),
            Message::ChangeAdmin(fields) => {
                self.custom_admin(contract, fields.denom, fields.new_admin_address)
            }
            Message::BurnTokens(fields) => self.custom_supply(
                contract,
                fields.denom,
                fields.burn_from_address,
                fields.amount,
                Action::Burn,
            ),
            Message::SetMetadata(_) | Message::ForceTransfer(_) => {
                bail!("unsupported custom contract message")
            }
        }
    }

    fn custom_admin(&mut self, contract: &str, denom: String, address: String) -> Result<()> {
        // The binding re-encodes the supplied address before building MsgChangeAdmin.
        let new_admin = Codec::Sdk("osmo").encode(&account(&address)?)?;
        crate::fees::validate_denom(&denom).context(Rejected::custom(1))?;
        let message = Update::change(contract, denom, new_admin);
        message.validate().context(Rejected::custom(4))?;
        self.apply_factory(
            "custom admin change",
            |state, changes, meter| message.run(state, changes, meter),
            |events, _, _| events.factory_authority(&message),
        )?;
        Ok(())
    }

    fn custom_supply(
        &mut self,
        contract: &str,
        denom: String,
        address: String,
        amount: Option<Int>,
        action: Action,
    ) -> Result<()> {
        // BurnFromAddress is ignored by PerformBurn. PerformMint decodes
        // the final recipient before validating its self-mint.
        let mint_recipient = if action == Action::Mint {
            Some(account(&address)?)
        } else {
            None
        };
        let value = amount
            .filter(Int::is_positive)
            .context(Rejected::custom(10))?;
        crate::fees::validate_denom(&denom).context(Rejected::custom(10))?;
        let message = SupplyChange {
            sender: contract.to_owned(),
            amount: Coin {
                denom,
                amount: value.marshal(),
            },
            account: String::new(),
        };
        let header = self.header;
        self.apply_factory(
            "custom supply change",
            |state, changes, meter| {
                message.run(
                    state,
                    header,
                    action,
                    mint_recipient.as_deref(),
                    changes,
                    meter,
                )
            },
            |events, _, _| {
                let coin = format!("{value}{}", message.amount.denom);
                if let Some(recipient) = mint_recipient.as_deref() {
                    let recipient = Codec::Sdk("osmo").encode(recipient)?;
                    events.mint(contract, &coin)?;
                    events.transfer(contract, &recipient, &coin)
                } else {
                    events.factory_burn(contract, &coin)
                }
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_json_merges_pointer_fields_and_null_clears_the_pointer() -> Result<()> {
        let mixed = br#"{
            "mint_tokens":{"denom":"factory/a/b","amount":"12"},
            "create_denom":{"subdenom":"discarded"},
            "CREATE_DENOM":null,
            "MINT_TOKENS":{"mint_to_address":"recipient","denom":null}
        }"#;
        let Message::MintTokens(fields) = binding(mixed)? else {
            anyhow::bail!("mint branch was not selected");
        };
        assert_eq!(fields.denom, "factory/a/b");
        assert_eq!(fields.mint_to_address, "recipient");
        assert_eq!(fields.amount.context("missing amount")?.to_string(), "12");
        Ok(())
    }

    #[test]
    fn custom_json_validates_all_known_branches_before_dispatch() {
        let invalid = br#"{"create_denom":{"subdenom":"valid"},"mint_tokens":{"amount":12}}"#;
        assert!(binding(invalid).is_err());
        let unknown = br#"{"not_a_binding":{"amount":12}}"#;
        assert!(binding(unknown).is_err());
    }

    #[test]
    fn shared_decode_error_keeps_custom_rejection_code() -> Result<()> {
        let invalid = br#"{"mint_tokens":{"amount":12}}"#;
        let error = binding(invalid).err().context("accepted invalid amount")?;
        assert_eq!(super::super::rejection_code(&error), Some(1));
        Ok(())
    }

    #[test]
    fn version_unsupported_message_stays_unhandled() -> Result<()> {
        let unsupported = br#"{"set_metadata":{"denom":"ucoin"}}"#;
        let error = binding(unsupported)
            .err()
            .context("v33 accepted set_metadata")?;
        assert_eq!(super::super::rejection_code(&error), None);
        assert_eq!(error.to_string(), "unsupported custom contract message");
        Ok(())
    }

    #[test]
    fn custom_json_bounds_the_depth_even_in_an_unknown_field() {
        let nesting = cosmos_sdk_json::decode::MAX_NESTING_DEPTH;
        let raw = format!(
            r#"{{"create_denom":{{"subdenom":"valid"}},"unknown":{}0{}}}"#,
            "[".repeat(nesting),
            "]".repeat(nesting)
        );
        assert!(binding(raw.as_bytes()).is_err());
    }
}
