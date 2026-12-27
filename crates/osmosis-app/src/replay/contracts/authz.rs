//! Delegated exact-in swaps under the SDK GenericAuthorization policy.
//! The signed grantee pays fees. The child message names the account trading.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::authz::v1beta1::{
    GenericAuthorization, Grant, MsgExec, MsgExecResponse,
};
use cosmos_sdk_store::{grants, length_prefixed};
use ctypes::Time;
use osmosis_state::{OrderedStore, Store};
use prost::{Message, Name as _};

use super::{Dispatch, balances, decode, read, swaps};

pub(in crate::replay) const EXEC: &str = "/cosmos.authz.v1beta1.MsgExec";
const MAX_SWAPS: usize = 8;

fn check_grant(
    store: &impl Store,
    now: Time,
    owner: &[u8],
    delegate: &[u8],
    url: &str,
) -> Result<()> {
    // DispatchActions skips the grant lookup for the account's own messages.
    if owner == delegate {
        return Ok(());
    }
    let key = grants::authorization(
        &length_prefixed(owner)?,
        &length_prefixed(delegate)?,
        url.as_bytes(),
    );
    let grant: Grant = decode(&read(store, "authz", &key)?)?;
    if let Some(expiration) = &grant.expiration {
        // SDK compares with Before, so an exact match is still valid.
        ensure!(
            Time::from_proto(Some(expiration))? >= now,
            "authorization expired"
        );
    }
    let permission = grant.authorization.context("empty authorization")?;
    ensure!(
        permission.type_url == GenericAuthorization::type_url(),
        "unsupported authorization type"
    );
    let generic: GenericAuthorization = decode(&permission.value)?;
    ensure!(generic.msg == url, "authorization message mismatch");
    Ok(())
}

fn authorize(
    store: &impl Store,
    now: Time,
    signer: &str,
    bytes: &[u8],
) -> Result<Vec<swaps::Trade>> {
    let request: MsgExec = decode(bytes)?;
    ensure!(request.grantee == signer, "authz grantee mismatch");
    let delegate = balances::address(signer)?;
    ensure!(
        (1..=MAX_SWAPS).contains(&request.msgs.len()),
        "invalid delegated swap count"
    );
    request
        .msgs
        .into_iter()
        .map(|child| {
            let url = child.type_url.as_str();
            ensure!(
                matches!(url, swaps::EXACT_IN | swaps::GAMM_EXACT_IN),
                "unsupported authz message {url}"
            );
            swaps::Trade::authorize(url, &child.value, |_, owner| {
                check_grant(store, now, owner, &delegate, url)
            })
        })
        .collect()
}

fn execute(
    trades: &[swaps::Trade],
    swap: impl FnMut(&swaps::Trade) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let results = trades.iter().map(swap).collect::<Result<_>>()?;
    Ok(MsgExecResponse { results }.encode_to_vec())
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn exec(&mut self, signer: &str, bytes: &[u8]) -> Result<Vec<u8>> {
        // Generic grants are read-only. None of the supported swaps can
        // change them, so check the whole batch before moving any balances.
        let trades = authorize(
            &self.changes.overlay(self.store),
            self.header.time,
            signer,
            bytes,
        )?;
        execute(&trades, |trade| self.swap(trade, 0))
    }
}

#[cfg(test)]
mod tests;
