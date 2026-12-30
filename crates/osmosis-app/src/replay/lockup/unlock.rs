//! v33 MsgBeginUnlocking. A split moves the requested coins to a new
//! period lock. All tokens stay in escrow at the same duration, so the
//! duration sum tree is unchanged until the eventual payout.
use super::{Coin, PeriodLock, STORE, amount, decode, has_synthetic, tx};
use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_types::time::{
    GO_ZERO_UNIX_SECONDS, duration_from_proto, sortable, split_unix_nanos, unix_nanos,
    validate_timestamp,
};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use prost_types::Timestamp;
use serde_json::{Value, json};

pub(in crate::replay) const BEGIN: &str = "/osmosis.lockup.MsgBeginUnlocking";
const INVALID_REQUEST: u32 = 18;
const NOT_OWNER: u32 = 1;

#[derive(Clone, Message)]
struct BeginUnlocking {
    #[prost(string, tag = "1")]
    owner: String,
    #[prost(uint64, tag = "2")]
    id: u64,
    #[prost(message, repeated, tag = "3")]
    coins: Vec<Coin>,
}
#[derive(Clone, Message)]
struct Started {
    #[prost(bool, tag = "1")]
    success: bool,
    #[prost(uint64, tag = "2")]
    id: u64,
}
pub(in crate::replay) enum Outcome {
    Started(Vec<u8>),
    Rejected(u32),
}

pub(in crate::replay) fn legacy(raw: &[u8]) -> Result<Value> {
    let msg: BeginUnlocking = decode(raw)?;
    Ok(json!({
        "type":"osmosis/lockup/begin-unlock-period-lock",
        "value":{"owner":msg.owner,"ID":msg.id.to_string(),"coins":tx::amino::coins(&msg.coins)?}
    }))
}

pub(super) fn lock_key(id: u64) -> Vec<u8> {
    [b"\x02\xff".as_slice(), &id.to_be_bytes()].concat()
}

// The time index uses the SDK's fixed-width, length-prefixed UTC text.
pub(super) fn time_key(seconds: i64, nanos: i32) -> Vec<u8> {
    let stamp = sortable(seconds, nanos);
    [
        b"\x05".as_slice(),
        &(stamp.len() as u64).to_be_bytes(),
        stamp.as_bytes(),
    ]
    .concat()
}

pub(super) fn references(lock: &PeriodLock, owner: &[u8], prefix: u8, ns: u64) -> Vec<Vec<u8>> {
    reference_keys(lock, owner, prefix, ns, &lock.end, None)
}

// A synthetic lock contributes only the two denomination-specific
// indexes for each ordering. Its expiry and duration can both differ
// from those of the native lock.
pub(super) fn reference_keys(
    lock: &PeriodLock,
    owner: &[u8],
    prefix: u8,
    ns: u64,
    end: &Timestamp,
    synthetic: Option<&str>,
) -> Vec<Vec<u8>> {
    let id = lock.id.to_be_bytes();
    let time = time_key(end.seconds, end.nanos);
    let duration = [b"\x06\xff".as_slice(), &ns.to_be_bytes()].concat();
    let mut keys = Vec::new();
    for (base, index) in [(7, &duration), (11, &time)] {
        let mut add = |kind: u8, fields: &[&[u8]]| {
            let mut key = vec![prefix, 0xff, kind, 0xff];
            for field in fields {
                key.extend_from_slice(field);
                key.push(0xff);
            }
            key.extend_from_slice(index);
            key.push(0xff);
            key.extend_from_slice(&id);
            keys.push(key);
        };
        if let Some(denom) = synthetic {
            add(base + 2, &[denom.as_bytes()]);
            add(base + 3, &[owner, denom.as_bytes()]);
        } else {
            add(base, &[]);
            add(base + 1, &[owner]);
            for coin in &lock.coins {
                add(base + 2, &[coin.denom.as_bytes()]);
                add(base + 3, &[owner, coin.denom.as_bytes()]);
            }
        }
    }
    keys
}

fn split(
    store: &impl Store,
    lock: &mut PeriodLock,
    mut coins: Vec<Coin>,
    staged: &mut Changes,
) -> Result<bool> {
    let Some(requested) = coins.first_mut() else {
        return Ok(true);
    };
    let Some(i) = lock.coins.iter().position(|c| c.denom == requested.denom) else {
        return Ok(false);
    };
    let paid = amount(&requested.amount)?;
    ensure!(paid.is_positive(), "invalid unlock amount");
    let held = amount(&lock.coins[i].amount)?;
    if paid > held {
        return Ok(false);
    }
    if lock.coins.len() == 1 && paid == held {
        return Ok(true);
    }
    let last = super::read(store, STORE, &[1])?;
    let last = u64::from_be_bytes(last.as_slice().try_into()?);
    ensure!(last >= lock.id, "inconsistent last lock ID");
    let id = last.checked_add(1).context("lock ID overflow")?;
    if paid == held {
        lock.coins.remove(i);
    } else {
        lock.coins[i].amount = held.checked_sub(&paid)?.to_string().into_bytes();
    }
    staged.set(STORE, lock_key(lock.id), lock.encode_to_vec());
    staged.set(STORE, vec![1], id.to_be_bytes().to_vec());
    lock.id = id;
    if lock.reward_receiver_address == lock.owner {
        lock.reward_receiver_address.clear();
    }
    requested.amount = paid.to_string().into_bytes();
    lock.coins = coins;
    Ok(true)
}

pub(in crate::replay) fn begin(
    store: &impl OrderedStore,
    now: Time,
    sender: &tx::Authenticated,
    raw: &[u8],
    changes: &mut Changes,
) -> Result<Outcome> {
    let msg: BeginUnlocking = decode(raw)?;
    ensure!(msg.owner == sender.sender, "unlock signer mismatch");
    ensure!(
        msg.id != 0 && msg.coins.len() <= 1,
        "invalid unlock request"
    );
    let Some(raw) = store.get(STORE, &lock_key(msg.id))? else {
        return Ok(Outcome::Rejected(INVALID_REQUEST));
    };
    let mut lock: PeriodLock = decode(&raw)?;
    ensure!(lock.id == msg.id, "mismatched period lock");
    if msg.owner != lock.owner {
        return Ok(Outcome::Rejected(NOT_OWNER));
    }
    if has_synthetic(store, &lock.id.to_be_bytes())?
        || lock.end.seconds != GO_ZERO_UNIX_SECONDS
        || lock.end.nanos != 0
    {
        return Ok(Outcome::Rejected(INVALID_REQUEST));
    }
    let ns = duration_from_proto(lock.duration.seconds, lock.duration.nanos)?;
    let duration = u64::try_from(ns)?;
    let mut staged = Changes::default();
    if !split(store, &mut lock, msg.coins, &mut staged)? {
        return Ok(Outcome::Rejected(INVALID_REQUEST));
    }
    // The keeper removes time references too, including any historical
    // entries under Go's zero time. For a split these keys are all absent.
    for key in references(&lock, &sender.address, 3, duration) {
        staged.remove(STORE, key);
    }
    let (seconds, nanos) = split_unix_nanos(unix_nanos(now.seconds, now.nanos) + i128::from(ns));
    let seconds = i64::try_from(seconds)?;
    validate_timestamp(seconds, nanos)?;
    lock.end = Timestamp { seconds, nanos };
    staged.set(STORE, lock_key(lock.id), lock.encode_to_vec());
    for key in references(&lock, &sender.address, 4, duration) {
        if store.get(STORE, &key)?.is_some() {
            return Ok(Outcome::Rejected(INVALID_REQUEST));
        }
        staged.set(STORE, key, lock.id.to_be_bytes().to_vec());
    }
    changes.extend(staged);
    Ok(Outcome::Started(
        Started {
            success: true,
            id: lock.id,
        }
        .encode_to_vec(),
    ))
}
