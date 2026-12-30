//! Delegated swaps, liquidity withdrawals, contract calls, staking and bank sends.
//! The signed grantee pays fees. The child message names the account acting.

use crate::replay::staking::delegate as staking;
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::authz::v1beta1::GrantQueueItem;
use celestia_proto::cosmos::authz::v1beta1::{
    GenericAuthorization, Grant, MsgExec, MsgExecResponse,
};
use celestia_proto::cosmos::staking::v1beta1::MsgDelegate;
use cosmos_sdk_store::{grants, length_prefixed};
use cosmos_sdk_types::time::sortable;
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::{Message, Name as _};

use super::{Dispatch, balances, decode, read, send, swaps, tx::amino};

use crate::replay::liquidity::position::withdraw;
use crate::replay::rewards::{community, withdraw as rewards};

mod payment;
mod stake;

pub(in crate::replay) const EXEC: &str = "/cosmos.authz.v1beta1.MsgExec";
const MAX_ACTIONS: usize = 8;
// A standalone delegation batch can use the full transaction budget
// of eight outer messages times eight actions. Do not multiply that
// allowance across several MsgExecs or raise the bound for mixed calls.
const MAX_DELEGATIONS: usize = MAX_ACTIONS * super::super::tx::MAX_MESSAGES;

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

/// Exhausting a grant can leave other message types at this expiry.
fn delete_grant(
    store: &impl Store,
    changes: &mut Changes,
    key: Vec<u8>,
    grant: &Grant,
    owner: &[u8],
    delegate: &[u8],
    url: &str,
) -> Result<()> {
    if let Some(expires) = &grant.expiration {
        let queue = grants::authorization_expiry(
            sortable(expires.seconds, expires.nanos).as_bytes(),
            &length_prefixed(owner)?,
            &length_prefixed(delegate)?,
        );
        let mut item: GrantQueueItem = decode(&read(store, "authz", &queue)?)?;
        if grants::remove_from_queue(&mut item.msg_type_urls, url, |_| Ok::<_, anyhow::Error>(()))?
        {
            changes.set("authz", queue, item.encode_to_vec());
        }
    }
    changes.remove("authz", key);
    Ok(())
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
    Delegate(MsgDelegate),
    Withdrawal(withdraw::Withdraw),
    Commission(Vec<u8>),
    Contribution(community::Fund),
}

struct Batch {
    actions: Vec<Authorized>,
    grants: Changes,
}

#[cfg(test)]
fn authorize(store: &impl OrderedStore, now: Time, signer: &str, bytes: &[u8]) -> Result<Batch> {
    authorize_batch(store, now, signer, bytes, 1)
}

fn authorize_batch(
    store: &impl OrderedStore,
    now: Time,
    signer: &str,
    bytes: &[u8],
    outer_messages: usize,
) -> Result<Batch> {
    let request: MsgExec = decode(bytes)?;
    ensure!(request.grantee == signer, "authz grantee mismatch");
    let delegate = balances::address(signer)?;
    let count = request.msgs.len();
    ensure!(
        (1..=MAX_DELEGATIONS).contains(&count)
            && (count <= MAX_ACTIONS
                || (outer_messages == 1
                    && request
                        .msgs
                        .iter()
                        .all(|msg| msg.type_url == staking::DELEGATE))),
        "invalid delegated message count"
    );
    // Earlier messages can spend or delete the grant used by later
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
                community::FUND => {
                    let msg: community::Fund = decode(&child.value)?;
                    let owner = balances::address(&msg.depositor)?;
                    check_grant(store, now, &owner, &delegate, url)?;
                    Ok(Authorized::Contribution(msg))
                }
                rewards::COMMISSION => {
                    let owner = rewards::commission_owner(&child.value)?;
                    check_grant(store, now, &owner, &delegate, url)?;
                    Ok(Authorized::Commission(owner))
                }
                withdraw::WITHDRAW => {
                    let msg: withdraw::Withdraw = decode(&child.value)?;
                    let owner = balances::address(&msg.sender)?;
                    check_grant(store, now, &owner, &delegate, url)?;
                    Ok(Authorized::Withdrawal(msg))
                }
                staking::DELEGATE => {
                    let msg: MsgDelegate = decode(&child.value)?;
                    let edits = stake::approve(&grants.overlay(store), now, &delegate, &msg)?;
                    grants.extend(edits);
                    Ok(Authorized::Delegate(msg))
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
    pub(super) fn exec(
        &mut self,
        signer: &str,
        bytes: &[u8],
        outer_messages: usize,
    ) -> Result<Vec<u8>> {
        let Batch { actions, grants } = authorize_batch(
            &self.changes.overlay(self.store),
            self.header.time,
            signer,
            bytes,
            outer_messages,
        )?;
        for action in &actions {
            let owner = match action {
                Authorized::Swap(trade) => trade.sender(),
                Authorized::Contract(exec) => &exec.sender,
                Authorized::Payment(msg) => &msg.from,
                Authorized::Delegate(msg) => &msg.delegator_address,
                Authorized::Withdrawal(msg) => &msg.sender,
                Authorized::Commission(operator) => {
                    crate::replay::restrictions::check_signer(self.header, operator)?;
                    continue;
                }
                Authorized::Contribution(msg) => &msg.depositor,
            };
            crate::replay::restrictions::check_signer(self.header, &balances::address(owner)?)?;
        }
        if let Some(meter) = self.pool_meter.as_mut() {
            let [Authorized::Contract(exec)] = actions.as_slice() else {
                anyhow::bail!("expected a single metered execution");
            };
            let owner = balances::address(&exec.sender)?;
            let delegate = balances::address(signer)?;
            if owner != delegate {
                let key = grants::authorization(
                    &length_prefixed(&owner)?,
                    &length_prefixed(&delegate)?,
                    amino::EXECUTE.as_bytes(),
                );
                meter.pool_step(|m| m.grant_read(&self.changes.overlay(self.store), &key))?;
            }
        }
        let response = execute(&actions, |action| match action {
            Authorized::Swap(trade) => self.swap(trade, 0),
            Authorized::Contract(exec) => self.execute_authorized(exec),
            Authorized::Contribution(msg) => {
                self.fund_community_pool(&msg.depositor, msg)?;
                Ok(Vec::new())
            }
            Authorized::Commission(operator) => {
                let mut writes = Changes::default();
                let result = rewards::authorized_commission(
                    &self.changes.overlay(self.store),
                    operator,
                    &mut writes,
                )?;
                self.changes.extend(writes);
                Ok(result)
            }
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
            Authorized::Delegate(msg) => {
                let mut writes = Changes::default();
                let result = staking::authorized(
                    &self.changes.overlay(self.store),
                    self.header.height,
                    msg,
                    &mut writes,
                )?;
                self.changes.extend(writes);
                Ok(result)
            }
            Authorized::Payment(msg) => {
                let mut writes = Changes::default();
                let result = self.pay(msg, &mut writes)?;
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
mod stake_tests;

#[cfg(test)]
mod send_tests;

#[cfg(test)]
mod withdraw_tests;

#[cfg(test)]
mod commission_tests;
