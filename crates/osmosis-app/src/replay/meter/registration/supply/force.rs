//! Osmosis v33 resolves registered module accounts in name order before
//! a force transfer reaches the bank keeper.

use anyhow::{Result, ensure};
use cosmos_sdk_store::auth;
use cosmos_sdk_types::tokenfactory::{force, supply};
use ctypes::Header;
use osmosis_state::TOKEN_FACTORY_VERSION;
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{
    Any, Checked, Coin, Error, Factory, Meter, Outcome, address, amount, balances, decode,
    module_record, send, tx,
};

pub(in crate::replay) const FORCE: &str = "/osmosis.tokenfactory.v1beta1.MsgForceTransfer";

#[derive(Clone, Message)]
pub(in crate::replay) struct ForceTransfer {
    #[prost(string, tag = "1")]
    pub(in crate::replay) sender: String,
    #[prost(message, required, tag = "2")]
    pub(in crate::replay) amount: Coin,
    #[prost(string, tag = "3")]
    pub(in crate::replay) from: String,
    #[prost(string, tag = "4")]
    pub(in crate::replay) to: String,
}

fn basic_address(text: &str) -> Result<Vec<u8>> {
    address(text).map_err(|_| anyhow::anyhow!("invalid force transfer address"))
}

impl ForceTransfer {
    pub(in crate::replay) fn addresses(&self) -> force::Message<'_> {
        force::Message {
            sender: &self.sender,
            from: &self.from,
            to: &self.to,
        }
    }

    pub(in crate::replay) fn check_signer(&self, signer: &[u8]) -> Result<()> {
        ensure!(
            basic_address(&self.sender)? == signer,
            "factory signer mismatch"
        );
        Ok(())
    }

    pub(in crate::replay) fn validate(&self) -> Result<()> {
        self.addresses()
            .validate_addresses(TOKEN_FACTORY_VERSION, |address| {
                basic_address(address).map(drop)
            })
            .map_err(|error| error.source)?;
        crate::fees::validate_denom(&self.amount.denom)?;
        amount(&self.amount.amount)?;
        Ok(())
    }

    pub(in crate::replay) fn run(
        &self,
        store: &impl Store,
        header: &Header,
        writes: &mut Changes,
        meter: Option<&mut Meter>,
    ) -> Result<Outcome> {
        let mut keeper = Factory::new(
            store,
            header,
            &self.amount.denom,
            amount(&self.amount.amount)?,
            meter,
        );
        let result = self
            .addresses()
            .execute(
                TOKEN_FACTORY_VERSION,
                true,
                send::force_modules(),
                &mut keeper,
            )
            .map_err(|failure| match failure {
                force::Error::Keeper(error) => error,
                // v33 returns unregistered gRPC errors for module endpoints.
                force::Error::ModuleSender
                | force::Error::ModuleRecipient
                | force::Error::MissingModule(_) => Error::Rejected(1),
                force::Error::Blocked | force::Error::Capability => {
                    Error::Replay(anyhow::anyhow!("unexpected v33 force transfer policy"))
                }
            });
        keeper.finish(result, writes)
    }
}

pub(in crate::replay) fn validate(message: &Any) -> Result<()> {
    decode::<ForceTransfer>(&message.value)?.validate()
}

pub(in crate::replay) fn apply(
    store: &impl Store,
    header: &Header,
    tx: &tx::Authenticated,
    message: &Any,
    writes: &mut Changes,
    meter: Option<&mut Meter>,
) -> Result<Outcome> {
    let msg: ForceTransfer = decode(&message.value)?;
    msg.check_signer(&tx.address)?;
    msg.run(store, header, writes, meter)
}

impl<S: Store> force::Keeper for Factory<'_, S> {
    type Address = Vec<u8>;
    type ModuleAddress = [u8; 20];
    type Error = Error;

    fn check_admin(&mut self, sender: &str) -> Checked<()> {
        supply::Keeper::check_admin(self, sender)
    }

    fn check_denom(&mut self) -> Checked<()> {
        supply::Keeper::check_denom(self)
    }

    fn account(&mut self, text: &str) -> Checked<Self::Address> {
        address(text)
    }

    fn blocked(&mut self, to: &Self::Address) -> bool {
        send::blocked(to)
    }

    fn send(&mut self, from: &Self::Address, to: &Self::Address) -> Checked<()> {
        self.pay(from, to)
    }

    fn module(
        &mut self,
        name: &'static str,
        permissions: &[&str],
    ) -> Checked<Option<Self::ModuleAddress>> {
        let owner = balances::module(name);
        if let Some(raw) = self.get("acc", &auth::account_key(&owner))? {
            module_record(&raw, name, &owner)?;
            return Ok(Some(owner));
        }

        // The SDK creates a configured module account on its first read.
        // These writes share the cache with the transfer and are discarded
        // if a later module or the bank keeper rejects it.
        let before = self.writes.overlay(self.store);
        let mut created = Changes::default();
        tx::create_module_account(&before, &mut created, &owner, name, permissions)?;
        if let Some(meter) = &mut self.meter {
            meter.allocate_account(&before, &created.overlay(&before), &owner)?;
        }
        self.writes.extend(created);
        Ok(Some(owner))
    }
}
