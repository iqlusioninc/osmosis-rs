//! Delegated swaps and contract calls under the SDK GenericAuthorization policy.
//! The signed grantee pays fees. The child message names the account acting.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::authz::v1beta1::{
    GenericAuthorization, Grant, MsgExec, MsgExecResponse,
};
use cosmos_sdk_store::{grants, length_prefixed};
use ctypes::Time;
use osmosis_state::{OrderedStore, Store};
use prost::{Message, Name as _};

use super::{Dispatch, balances, decode, read, swaps, tx::amino};

pub(in crate::replay) const EXEC: &str = "/cosmos.authz.v1beta1.MsgExec";
const MAX_ACTIONS: usize = 8;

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

enum Authorized {
    Swap(swaps::Trade),
    Contract(amino::Execute),
}

fn authorize(store: &impl Store, now: Time, signer: &str, bytes: &[u8]) -> Result<Vec<Authorized>> {
    let request: MsgExec = decode(bytes)?;
    ensure!(request.grantee == signer, "authz grantee mismatch");
    let delegate = balances::address(signer)?;
    ensure!(
        (1..=MAX_ACTIONS).contains(&request.msgs.len()),
        "invalid delegated message count"
    );
    request
        .msgs
        .into_iter()
        .map(|child| {
            let url = child.type_url.as_str();
            match url {
                swaps::EXACT_IN | swaps::GAMM_EXACT_IN => {
                    swaps::Trade::authorize(url, &child.value, |_, owner| {
                        check_grant(store, now, owner, &delegate, url)
                    })
                    .map(Authorized::Swap)
                }
                amino::EXECUTE => {
                    let exec: amino::Execute = decode(&child.value)?;
                    let owner = balances::address(&exec.sender)?;
                    check_grant(store, now, &owner, &delegate, url)?;
                    Ok(Authorized::Contract(exec))
                }
                _ => anyhow::bail!("unsupported authz message {url}"),
            }
        })
        .collect()
}

fn execute(
    actions: &[Authorized],
    dispatch: impl FnMut(&Authorized) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    let results = actions.iter().map(dispatch).collect::<Result<_>>()?;
    Ok(MsgExecResponse { results }.encode_to_vec())
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn exec(&mut self, signer: &str, bytes: &[u8]) -> Result<Vec<u8>> {
        // Generic grants are read-only. None of the supported actions can
        // change them, so check the whole batch before moving any balances.
        let actions = authorize(
            &self.changes.overlay(self.store),
            self.header.time,
            signer,
            bytes,
        )?;
        for action in &actions {
            let owner = match action {
                Authorized::Swap(trade) => trade.sender(),
                Authorized::Contract(exec) => &exec.sender,
            };
            crate::replay::restrictions::check_signer(self.header, &balances::address(owner)?)?;
        }
        execute(&actions, |action| match action {
            Authorized::Swap(trade) => self.swap(trade, 0),
            Authorized::Contract(exec) => self.execute_authorized(exec),
        })
    }
}

#[cfg(test)]
mod tests;
