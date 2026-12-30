//! Osmosis v33 resolves registered module accounts in name order before
//! a force transfer reaches the bank keeper.

use anyhow::{Result, ensure};
use cosmos_sdk_store::auth;
use cosmos_sdk_types::tokenfactory::supply::Keeper as _;
use ctypes::Header;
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
    pub(super) fn check_signer(&self, signer: &[u8]) -> Result<()> {
        ensure!(
            basic_address(&self.sender)? == signer,
            "factory signer mismatch"
        );
        Ok(())
    }
}

pub(in crate::replay) fn validate(message: &Any) -> Result<()> {
    let msg: ForceTransfer = decode(&message.value)?;
    basic_address(&msg.sender)?;
    basic_address(&msg.from)?;
    basic_address(&msg.to)?;
    crate::fees::validate_denom(&msg.amount.denom)?;
    amount(&msg.amount.amount)?;
    Ok(())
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
    let mut keeper = Factory::new(
        store,
        header,
        &msg.amount.denom,
        amount(&msg.amount.amount)?,
        meter,
    );
    let result = keeper.force_transfer(&msg);
    keeper.finish(result, writes)
}

impl<S: Store> Factory<'_, S> {
    fn force_transfer(&mut self, msg: &ForceTransfer) -> Checked<()> {
        self.check_admin(&msg.sender)?;
        self.check_denom()?;
        let from = address(&msg.from)?;
        let to = address(&msg.to)?;
        for &(name, permissions) in send::modules_by_name() {
            let owner = self.force_module(name, permissions)?;
            if owner.as_slice() == from || owner.as_slice() == to {
                // v33 returns an unregistered gRPC Internal error.
                return Err(Error::Rejected(1));
            }
        }
        self.pay(&from, &to)
    }

    fn force_module(&mut self, name: &str, permissions: &[&str]) -> Result<[u8; 20]> {
        let owner = balances::module(name);
        if let Some(raw) = self.get("acc", &auth::account_key(&owner))? {
            module_record(&raw, name, &owner)?;
            return Ok(owner);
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
        Ok(owner)
    }
}
