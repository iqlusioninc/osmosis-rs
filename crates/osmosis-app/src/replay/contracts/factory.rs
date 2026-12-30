//! Token factory SDK messages from Wasm contracts. The executing
//! contract signs the message. The current administrator can differ
//! from the creator named in the denomination.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::bank::v1beta1::Metadata;
use cosmos_sdk_store::{auth, bank, tokenfactory as keys};
use osmosis_state::{Changes, OrderedStore, Overlay, Store};
use prost::Message;

use super::super::{Any, amount, balances, decode, read, tx};
use crate::fees;
use crate::replay::{
    meter::{Meter, registration::Outcome},
    registration::supply::{SupplyChange, force::ForceTransfer, verify_module},
    restrictions, send,
};
pub(super) use cosmos_sdk_types::tokenfactory::supply::Action;
use cosmos_sdk_types::tokenfactory::supply::{self, BurnCheck};

pub(super) use crate::replay::registration::supply::{BURN, MINT, force::FORCE};

#[derive(Clone, Message)]
struct Authority {
    #[prost(string, tag = "1")]
    admin: String,
}

fn module(store: &impl Store, permission: &str) -> Result<[u8; 20]> {
    let address = balances::module(keys::STORE);
    let raw = read(store, "acc", &auth::account_key(&address))?;
    verify_module(&raw, &address, permission)?;
    Ok(address)
}

// v33 excludes the configured module accounts, derived from their
// module names as 20-byte addresses. Only support 32-byte Wasm contracts.
// A transmuter has a self-named module account. A vault has a BaseAccount.
fn burner(store: &impl Store, sender: &str, address: &[u8]) -> Result<()> {
    ensure!(address.len() == 32, "expected Wasm contract burner");
    let base = super::contract_account(store, sender, address)?;
    ensure!(
        base.pub_key.is_none() && base.sequence == 0,
        "invalid contract base account"
    );
    Ok(())
}

pub(super) struct Movement {
    pub(super) changes: Changes,
    pub(super) account: String,
    pub(super) coins: String,
}

pub(super) fn apply(
    store: &impl Store,
    sender: &str,
    bytes: &[u8],
    action: Action,
) -> Result<Movement> {
    movement(store, sender, &decode(bytes)?, action, None)
}

// Validate and stage a self-burn in a private overlay. Only regular
// submessage dispatch publishes the writes and events.
pub(super) fn price_burn(
    gas: &mut crate::wasm::SudoGas,
    store: &impl Store,
    sender: &str,
    bytes: &[u8],
    requested: Option<u64>,
) -> Result<Changes> {
    let msg: SupplyChange = decode(bytes)?;
    Meter::pool_submessage(gas, requested, |meter| {
        Ok(movement(store, sender, &msg, Action::Burn, Some(meter))?.changes)
    })
}

struct Factory<'a, S> {
    store: &'a S,
    sender: &'a str,
    denom: &'a str,
    value: fees::Int,
    changes: Changes,
    meter: Option<&'a mut Meter>,
}

fn movement(
    store: &impl Store,
    sender: &str,
    msg: &SupplyChange,
    action: Action,
    meter: Option<&mut Meter>,
) -> Result<Movement> {
    ensure!(msg.sender == sender, "factory signer mismatch");
    balances::address(sender)?;
    let denom = &msg.amount.denom;
    fees::validate_denom(denom)?;
    let value = amount(&msg.amount.amount)?;
    ensure!(value.is_positive(), "zero token factory amount");
    let mut keeper = Factory {
        store,
        sender,
        denom,
        value,
        changes: Changes::default(),
        meter,
    };
    let owner = supply::execute(
        osmosis_state::TOKEN_FACTORY_VERSION,
        action,
        sender,
        &msg.account,
        &mut keeper,
    )?;
    Ok(Movement {
        changes: keeper.changes,
        account: owner.to_owned(),
        coins: format!("{}{denom}", keeper.value),
    })
}

impl<S: Store> supply::Keeper for Factory<'_, S> {
    type Address = Vec<u8>;
    type Error = anyhow::Error;

    fn check_metadata(&mut self) -> Result<()> {
        let key = bank::denom_key(bank::DENOM_METADATA, self.denom.as_bytes());
        let metadata: Metadata = decode(&read(self.store, "bank", &key)?)?;
        ensure!(metadata.base == self.denom, "factory metadata mismatch");
        Ok(())
    }

    fn check_admin(&mut self, sender: &str) -> Result<()> {
        let key = keys::authority_key(self.denom);
        let raw = match &mut self.meter {
            Some(meter) => meter.read(self.store, keys::STORE, &key)?,
            None => read(self.store, keys::STORE, &key)?,
        };
        let authority: Authority = decode(&raw)?;
        ensure!(
            authority.admin == sender,
            "unauthorized token factory operation"
        );
        Ok(())
    }

    fn check_burn_source(&mut self, check: BurnCheck<'_>) -> Result<()> {
        // v33 first casts the Bech32 text directly to an SDK address.
        // The bank payment later uses the decoded address.
        let BurnCheck::TextAccount(text) = check else {
            anyhow::bail!("unexpected token factory capability check");
        };
        let key = auth::account_key(text);
        let raw = match &mut self.meter {
            Some(meter) => meter.get(self.store, "acc", &key)?,
            None => self.store.get("acc", &key)?,
        };
        if let Some(raw) = raw {
            let wrapper: Any = decode(&raw)?;
            ensure!(
                wrapper.type_url != "/cosmos.auth.v1beta1.ModuleAccount",
                "cannot burn from a module account"
            );
        }
        Ok(())
    }

    fn check_denom(&mut self) -> Result<()> {
        let (creator, _) = cosmos_sdk_types::tokenfactory::parts(self.denom)
            .context("invalid token factory denomination")?;
        balances::address(creator)?;
        ensure!(
            self.store
                .get(keys::STORE, &keys::before_send_hook_key(self.denom))?
                .is_none(),
            "token factory bank hook unsupported"
        );
        Ok(())
    }

    fn account(&mut self, action: Action, owner: &str) -> Result<Self::Address> {
        let address = balances::address(owner)?;
        ensure!(
            !send::registered(&address),
            "token factory module account prohibited"
        );
        match action {
            Action::Mint => tx::existing_recipient(self.store, &address)?,
            Action::Burn => {
                ensure!(owner == self.sender, "third-party factory burn unsupported");
                burner(self.store, self.sender, &address)?;
            }
        }
        Ok(address)
    }

    fn mint(&mut self) -> Result<Self::Address> {
        let factory = module(self.store, "minter")?;
        balances::mint(
            self.store,
            &mut self.changes,
            &factory,
            self.denom,
            &self.value,
        )?;
        Ok(factory.to_vec())
    }

    fn credit(&mut self, factory: &Self::Address, recipient: &Self::Address) -> Result<()> {
        balances::transfer(
            self.store,
            &mut self.changes,
            factory,
            recipient,
            self.denom,
            &self.value,
        )
    }

    fn debit(&mut self, source: &Self::Address) -> Result<()> {
        let factory = module(self.store, "burner")?;
        if let Some(meter) = &mut self.meter {
            meter.account(self.store, &factory)?;
        }
        balances::transfer(
            self.store,
            &mut self.changes,
            source,
            &factory,
            self.denom,
            &self.value,
        )?;
        if let Some(meter) = &mut self.meter {
            meter.pool_payment(
                self.store,
                &self.changes.overlay(self.store),
                source,
                &factory,
                self.denom,
            )?;
        }
        Ok(())
    }

    fn burn(&mut self) -> Result<()> {
        let factory = balances::module(keys::STORE);
        let credited = self.changes.overlay(self.store);
        let mut burned = Changes::default();
        balances::burn(&credited, &mut burned, &factory, self.denom, &self.value)?;
        if let Some(meter) = &mut self.meter {
            meter.module_burn(&credited, &burned.overlay(&credited), &factory, self.denom)?;
        }
        self.changes.extend(burned);
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct Rejected {
    operation: &'static str,
    pub(super) code: u32,
}

impl Rejected {
    pub(super) const fn custom(code: u32) -> Self {
        Self {
            operation: "custom factory message",
            code,
        }
    }
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} rejected with code {}", self.operation, self.code)
    }
}

impl std::error::Error for Rejected {}

impl<S: OrderedStore> super::Dispatch<'_, '_, S> {
    // All native factory calls share one child cache. Meter the keeper
    // even on failure, but expose writes only after reply events succeed.
    pub(super) fn apply_factory(
        &mut self,
        operation: &'static str,
        run: impl FnOnce(&Overlay<'_, S>, &mut Changes, Option<&mut Meter>) -> Result<Outcome>,
        emit: impl FnOnce(&mut super::events::Events, &Overlay<'_, S>, &[u8]) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let before = self.changes.overlay(self.store);
        let mut changes = Changes::default();
        let outcome = match &mut self.pool_meter {
            Some(meter) => meter.pool_step(|child| run(&before, &mut changes, Some(child)))?,
            None => run(&before, &mut changes, None)?,
        };
        match outcome {
            Outcome::Applied(data) => {
                emit(&mut self.events, &before, &data)?;
                self.changes.extend(changes);
                Ok(data)
            }
            Outcome::Rejected(code) => Err(Rejected { operation, code }.into()),
        }
    }

    pub(super) fn force_transfer(&mut self, sender: &str, bytes: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            bytes.len() <= 512 * 1024,
            "force transfer exceeds the Wasm SDK message limit"
        );
        let message: ForceTransfer = decode(bytes)?;
        message.validate()?;
        let signer = balances::address(sender)?;
        message.check_signer(&signer)?;
        restrictions::check_signer(self.header, &signer)?;

        let header = self.header;
        self.apply_factory(
            "force transfer",
            |state, changes, meter| message.run(state, header, changes, meter),
            |events, _, _| events.factory_force(message.addresses(), &message.amount),
        )
    }
}

#[cfg(test)]
mod tests;
