//! The transfer trace and bank metadata belong to the receipt cache.
//! Only minting on receipt can create them. Existing traces must still
//! match the packet's local path exactly before replay continues.

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_ibc::transfer::{
    self,
    voucher::{Entry, Keeper, Voucher},
};
use cosmos_sdk_store::bank;
use osmosis_state::{Changes, Store};

fn voucher(parsed: transfer::Trace<'_>) -> Result<Voucher<'_>> {
    ensure!(
        !parsed.path.is_empty() && parsed.hops().all(|(port, _)| port == transfer::PORT_ID),
        "unsupported transfer path"
    );
    crate::fees::validate_denom(parsed.base)?;
    ensure!(!parsed.base.ends_with('/'), "blank transfer base");
    Voucher::new(crate::IBC_HOST, parsed.path, parsed.base.as_bytes())
        .context("incomplete voucher path")
}

fn check(bytes: &[u8], voucher: &Voucher<'_>) -> Result<()> {
    ensure!(
        bytes == voucher.trace_bytes(),
        "inbound denomination trace mismatch"
    );
    Ok(())
}

pub(super) fn proven_voucher(store: &impl Store, parsed: transfer::Trace<'_>) -> Result<String> {
    let voucher = voucher(parsed)?;
    let key = crate::IBC_HOST.denom_key(voucher.hash());
    check(&super::read(store, transfer::PORT_ID, &key)?, &voucher)?;
    Ok(voucher.denom().to_owned())
}

pub(super) fn register(
    store: &impl Store,
    changes: &mut Changes,
    parsed: transfer::Trace<'_>,
) -> Result<String> {
    let voucher = voucher(parsed)?;
    voucher.register(&mut Receipt {
        store,
        changes,
        voucher: &voucher,
    })?;
    Ok(voucher.denom().to_owned())
}

struct Receipt<'a, S> {
    store: &'a S,
    changes: &'a mut Changes,
    voucher: &'a Voucher<'a>,
}

fn metadata(denom: &str) -> Vec<u8> {
    bank::denom_key(bank::DENOM_METADATA, denom.as_bytes())
}

impl<S: Store> Keeper for Receipt<'_, S> {
    type Error = anyhow::Error;

    fn has(&mut self, entry: Entry<'_>) -> Result<bool> {
        match entry {
            Entry::Trace(key) => {
                let Some(raw) = self.changes.get(self.store, transfer::PORT_ID, key)? else {
                    return Ok(false);
                };
                check(&raw, self.voucher)?;
                Ok(true)
            }
            Entry::Metadata(denom) => Ok(self
                .changes
                .get(self.store, "bank", &metadata(denom))?
                .is_some()),
        }
    }

    fn set(&mut self, entry: Entry<'_>, value: Vec<u8>) -> Result<()> {
        match entry {
            Entry::Trace(key) => self.changes.set(transfer::PORT_ID, key.to_vec(), value),
            Entry::Metadata(denom) => self.changes.set("bank", metadata(denom), value),
        }
        Ok(())
    }
}
