//! Delegated swaps, liquidity withdrawals, contract calls and SDK bank sends.
//! The signed grantee pays fees. The child message names the account acting.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::authz::v1beta1::{
    GenericAuthorization, Grant, MsgExec, MsgExecResponse,
};
use cosmos_sdk_store::{grants, length_prefixed};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::{Message, Name as _};

use super::{Dispatch, balances, decode, read, send, swaps, tx::amino};

use crate::replay::liquidity::position::withdraw;

mod payment;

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
    let (_, grant) = load_grant(store, now, owner, delegate, url)?;
    check_generic(&grant, url)
}

fn load_grant(
    store: &impl Store,
    now: Time,
    owner: &[u8],
    delegate: &[u8],
    url: &str,
) -> Result<(Vec<u8>, Grant)> {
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
    Ok((key, grant))
}

fn check_generic(grant: &Grant, url: &str) -> Result<()> {
    let permission = grant
        .authorization
        .as_ref()
        .context("empty authorization")?;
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
    Payment(send::Send),
    Withdrawal(withdraw::Withdraw),
}

struct Batch {
    actions: Vec<Authorized>,
    grants: Changes,
}

fn authorize(store: &impl OrderedStore, now: Time, signer: &str, bytes: &[u8]) -> Result<Batch> {
    let request: MsgExec = decode(bytes)?;
    ensure!(request.grantee == signer, "authz grantee mismatch");
    let delegate = balances::address(signer)?;
    ensure!(
        (1..=MAX_ACTIONS).contains(&request.msgs.len()),
        "invalid delegated message count"
    );
    // Earlier delegated sends can spend or delete the grant used by later
    // messages. This overlay stays private until the entire batch succeeds.
    let mut grants = Changes::default();
    let actions = request
        .msgs
        .into_iter()
        .map(|child| {
            let url = child.type_url.as_str();
            match url {
                swaps::EXACT_IN | swaps::GAMM_EXACT_IN | swaps::SPLIT_IN => {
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
                withdraw::WITHDRAW => {
                    let msg: withdraw::Withdraw = decode(&child.value)?;
                    let owner = balances::address(&msg.sender)?;
                    check_grant(store, now, &owner, &delegate, url)?;
                    Ok(Authorized::Withdrawal(msg))
                }
                send::MSG_SEND => {
                    let msg: send::Send = decode(&child.value)?;
                    let edits = payment::approve(&grants.overlay(store), now, &delegate, &msg)?;
                    grants.extend(edits);
                    Ok(Authorized::Payment(msg))
                }
                _ => anyhow::bail!("unsupported authz message {url}"),
            }
        })
        .collect::<Result<_>>()?;
    Ok(Batch { actions, grants })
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
        let Batch { actions, grants } = authorize(
            &self.changes.overlay(self.store),
            self.header.time,
            signer,
            bytes,
        )?;
        for action in &actions {
            let owner = match action {
                Authorized::Swap(trade) => trade.sender(),
                Authorized::Contract(exec) => &exec.sender,
                Authorized::Payment(msg) => &msg.from,
                Authorized::Withdrawal(msg) => &msg.sender,
            };
            crate::replay::restrictions::check_signer(self.header, &balances::address(owner)?)?;
        }
        let response = execute(&actions, |action| match action {
            Authorized::Swap(trade) => self.swap(trade, 0),
            Authorized::Contract(exec) => self.execute_authorized(exec),
            Authorized::Withdrawal(msg) => {
                let mut writes = Changes::default();
                let result = withdraw::apply(
                    &self.changes.overlay(self.store),
                    self.header.time,
                    &msg.sender,
                    msg,
                    &mut writes,
                )?;
                self.changes.extend(writes);
                Ok(result)
            }
            Authorized::Payment(msg) => {
                let owner = balances::address(&msg.from)?;
                let mut writes = Changes::default();
                let result =
                    send::pay(&self.changes.overlay(self.store), &owner, msg, &mut writes)?;
                self.changes.extend(writes);
                Ok(result)
            }
        })?;
        self.changes.extend(grants);
        Ok(response)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod send_tests;

#[cfg(test)]
mod withdraw_tests;
