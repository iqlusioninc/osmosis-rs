//! Add tokens to an existing period lock or begin its unlock.

mod accumulation;
pub(super) mod maturity;
mod rewards;
pub(super) mod unlock;
pub(super) use rewards::{Stake, eligible};
#[cfg(test)]
mod tests;

use super::{Coin, amount, balances, decode, read, send, tx};
use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_store::prefix_end;
use cosmos_sdk_types::time::{GO_ZERO_UNIX_SECONDS, duration_from_proto};
use osmosis_state::{Changes, OrderedStore};
use prost::Message;
use prost_types::{Duration, Timestamp};
use serde_json::{Value, json};

pub(super) const LOCK: &str = "/osmosis.lockup.MsgLockTokens";
const STORE: &str = "lockup";
// Local limit for a complete lock scan. Never commit a partial result.
const MAX_LOCKS: usize = 65_536;

#[derive(Clone, Message)]
struct LockTokens {
    #[prost(string, tag = "1")]
    owner: String,
    #[prost(message, required, tag = "2")]
    duration: Duration,
    #[prost(message, repeated, tag = "3")]
    coins: Vec<Coin>,
}

#[derive(Clone, Message)]
struct PeriodLock {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    owner: String,
    #[prost(message, required, tag = "3")]
    duration: Duration,
    #[prost(message, required, tag = "4")]
    end: Timestamp,
    #[prost(message, repeated, tag = "5")]
    coins: Vec<Coin>,
    #[prost(string, tag = "6")]
    reward_receiver_address: String,
}

#[derive(Clone, Message)]
struct Locked {
    #[prost(uint64, tag = "1")]
    id: u64,
}

impl LockTokens {
    fn nanos(&self) -> Result<u64> {
        let ns = duration_from_proto(self.duration.seconds, self.duration.nanos)?;
        ensure!(ns > 0, "nonpositive lock duration");
        Ok(u64::try_from(ns)?)
    }
}

pub(super) fn legacy(bytes: &[u8]) -> Result<Value> {
    let msg: LockTokens = decode(bytes)?;
    Ok(json!({
        "type": "osmosis/lockup/lock-tokens",
        "value": {"owner": msg.owner, "duration": msg.nanos()?.to_string(), "coins": tx::amino::coins(&msg.coins)?}
    }))
}

// GetAccountLockedDurationNotUnlockingOnly returns records in ID order.
// AddToExistingLock takes the first one if multiple records match.
fn existing_id(store: &impl OrderedStore, owner: &[u8], denom: &str, ns: u64) -> Result<[u8; 8]> {
    let prefix = [
        b"\x03\xff\x0a\xff".as_slice(),
        owner,
        b"\xff",
        denom.as_bytes(),
        b"\xff\x06\xff",
        &ns.to_be_bytes(),
        b"\xff",
    ]
    .concat();
    let end = prefix_end(&prefix).context("invalid duration index")?;
    let first = store
        .first_in_range(STORE, &prefix, &end, false)?
        .context("creating a period lock unsupported")?;
    let suffix = first
        .key
        .strip_prefix(prefix.as_slice())
        .context("wrong lock index")?;
    ensure!(suffix == first.value, "period lock index mismatch");
    Ok(suffix.try_into()?)
}

fn has_synthetic(store: &impl OrderedStore, id: &[u8; 8]) -> Result<bool> {
    let synthetic = [b"\x0f\xff".as_slice(), id].concat();
    let end = prefix_end(&synthetic).context("invalid synthetic lock prefix")?;
    Ok(store
        .first_in_range(STORE, &synthetic, &end, false)?
        .is_some())
}

fn check_hooks(store: &impl OrderedStore, id: &[u8; 8]) -> Result<()> {
    ensure!(!has_synthetic(store, id)?, "synthetic lock unsupported");
    let link = [b"\x05".as_slice(), id].concat();
    ensure!(
        store.get("superfluid", &link)?.is_none(),
        "superfluid delegation unsupported"
    );
    Ok(())
}

pub(super) fn apply(
    store: &impl OrderedStore,
    sender: &tx::Authenticated,
    raw: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: LockTokens = decode(raw)?;
    ensure!(msg.owner == sender.sender, "lock owner mismatch");
    let [coin] = msg.coins.as_slice() else {
        anyhow::bail!("lock requires a single coin");
    };
    crate::fees::validate_denom(&coin.denom)?;
    let add = amount(&coin.amount)?;
    ensure!(add.is_positive(), "empty lock deposit");
    let ns = msg.nanos()?;
    let id = existing_id(store, &sender.address, &coin.denom, ns)?;
    let key = [b"\x02\xff".as_slice(), &id].concat();
    let mut lock: PeriodLock = decode(&read(store, STORE, &key)?)?;
    ensure!(
        lock.id != 0 && lock.id.to_be_bytes() == id,
        "invalid period lock ID"
    );
    ensure!(
        lock.owner == msg.owner && lock.duration == msg.duration,
        "lock index disagrees with record"
    );
    ensure!(
        lock.end.seconds == GO_ZERO_UNIX_SECONDS && lock.end.nanos == 0,
        "period lock is unlocking"
    );
    let [held] = lock.coins.as_mut_slice() else {
        anyhow::bail!("expected a single locked denomination");
    };
    ensure!(held.denom == coin.denom, "wrong locked denomination");
    let prior = amount(&held.amount)?;
    ensure!(prior.is_positive(), "invalid locked amount");
    held.amount = prior.checked_add(&add)?.to_string().into_bytes();

    check_hooks(store, &id)?;
    send::check_hook_for(store, &coin.denom)?;
    let mut staged = Changes::default();
    balances::transfer(
        store,
        &mut staged,
        &sender.address,
        &balances::module(STORE),
        &coin.denom,
        &add,
    )?;
    staged.set(STORE, key, lock.encode_to_vec());
    accumulation::increase(store, &mut staged, &coin.denom, ns, &add)?;
    // v33 AddTokensToLockByID uses the zero-valued SyntheticLock
    // even when the synthetic lock lookup returns found=false.
    accumulation::increase(store, &mut staged, "", 0, &add)?;
    changes.extend(staged);
    Ok(Locked { id: lock.id }.encode_to_vec())
}
