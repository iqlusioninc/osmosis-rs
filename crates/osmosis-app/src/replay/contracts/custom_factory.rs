//! Osmosis v33's custom token factory messenger.

use anyhow::{Context as _, Result, bail, ensure};
use cosmos_sdk_json::decode::{Kind, ascii_field_index, parse};
use cosmos_sdk_math::Int;
use cosmos_sdk_types::address::bech32::{Codec, Error as AddressError};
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

const BINDINGS: [(&str, &[&str]); 4] = [
    ("create_denom", &["subdenom"]),
    ("mint_tokens", &["denom", "mint_to_address", "amount"]),
    ("change_admin", &["denom", "new_admin_address"]),
    ("burn_tokens", &["denom", "burn_from_address", "amount"]),
];

#[derive(Default)]
struct Fields {
    denom: String,
    address: String,
    amount: Option<Int>,
}

fn binding(raw: &[u8]) -> Result<(usize, Fields)> {
    let value = parse(raw)
        .map_err(anyhow::Error::msg)
        .context(Rejected::custom(1))?;
    let members = match &value.kind {
        Kind::Object(members) => members,
        Kind::Null => bail!("unsupported custom contract message"),
        _ => return Err(Rejected::custom(1)).context("expected an Osmosis custom message object"),
    };
    let mut branches: [Option<Fields>; 4] = Default::default();
    for (name, value) in members {
        let Some(index) = ascii_field_index(name, BINDINGS.iter().map(|(tag, _)| *tag)) else {
            continue;
        };
        let fields = match &value.kind {
            Kind::Null => {
                branches[index] = None;
                continue;
            }
            Kind::Object(fields) => fields,
            _ => {
                return Err(Rejected::custom(1))
                    .context("expected a custom token factory message object");
            }
        };
        // Decoding a second non-null object merges into the Go pointer.
        let branch = branches[index].get_or_insert_with(Fields::default);
        for (key, value) in fields {
            match ascii_field_index(key, BINDINGS[index].1.iter().copied()) {
                Some(2) => {
                    branch.amount = Some(
                        Int::from_json(&raw[value.span.clone()]).context(Rejected::custom(1))?,
                    );
                }
                Some(field) => match &value.kind {
                    Kind::Null => {}
                    Kind::String(text) if field == 0 => branch.denom.clone_from(text),
                    Kind::String(text) => branch.address.clone_from(text),
                    _ => {
                        return Err(Rejected::custom(1))
                            .context("expected a string in a custom token factory message");
                    }
                },
                None => {}
            }
        }
    }
    // The decorator decodes every recognized member before selecting a
    // branch. Field order in the JSON does not determine dispatch order.
    branches
        .into_iter()
        .enumerate()
        .find_map(|(index, fields)| fields.map(|fields| (index, fields)))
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
        let (branch, fields) = binding(raw)?;
        // The custom messenger calls the keeper directly. The contract
        // supplies the sender and no SDK response is returned.
        match branch {
            0 => {
                let message = Create::new(contract, fields.denom);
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
            1 => self.custom_supply(contract, fields, Action::Mint),
            2 => self.custom_admin(contract, fields),
            3 => self.custom_supply(contract, fields, Action::Burn),
            _ => bail!("unsupported custom contract message"),
        }
    }

    fn custom_admin(&mut self, contract: &str, fields: Fields) -> Result<()> {
        // The binding re-encodes the supplied address before building MsgChangeAdmin.
        let new_admin = Codec::Sdk("osmo").encode(&account(&fields.address)?)?;
        crate::fees::validate_denom(&fields.denom).context(Rejected::custom(1))?;
        let message = Update::change(contract, fields.denom, new_admin);
        message.validate().context(Rejected::custom(4))?;
        self.apply_factory(
            "custom admin change",
            |state, changes, meter| message.run(state, changes, meter),
            |events, _, _| events.factory_authority(&message),
        )?;
        Ok(())
    }

    fn custom_supply(&mut self, contract: &str, fields: Fields, action: Action) -> Result<()> {
        // BurnFromAddress is ignored by PerformBurn. PerformMint decodes
        // the final recipient before validating its self-mint.
        let mint_recipient = if action == Action::Mint {
            Some(account(&fields.address)?)
        } else {
            None
        };
        let value = fields
            .amount
            .filter(Int::is_positive)
            .context(Rejected::custom(10))?;
        crate::fees::validate_denom(&fields.denom).context(Rejected::custom(10))?;
        let message = SupplyChange {
            sender: contract.to_owned(),
            amount: Coin {
                denom: fields.denom,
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
        let (branch, fields) = binding(mixed)?;
        assert_eq!(BINDINGS[branch].0, "mint_tokens");
        assert_eq!(fields.denom, "factory/a/b");
        assert_eq!(fields.address, "recipient");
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
