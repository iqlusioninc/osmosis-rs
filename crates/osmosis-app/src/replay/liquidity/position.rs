//! v33 position creation, exits and additions. MsgAddToPosition reopens a position
//! in the same range. The recorded deltas for withdrawal are negative,
//! even though the bank sends positive amounts back to the owner.

mod accumulators;
pub(in crate::replay) mod claim;
pub(in crate::replay) mod create;
mod locks;
pub(in crate::replay) mod withdraw;

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_store::tokenfactory;
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{STORE, decimal};
use crate::concentrated::Range;
use crate::fees::{self, Int, LegacyDec};
use crate::pools::Concentrated;
use crate::replay::{amount, balances, decode, read, swaps, tx};

const NEXT_ID: &[u8] = &[7];
pub(in crate::replay) const ADD: &str = "/osmosis.concentratedliquidity.v1beta1.MsgAddToPosition";

#[derive(Clone, Message)]
struct Add {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    sender: String,
    #[prost(bytes, tag = "3")]
    amount0: Vec<u8>,
    #[prost(bytes, tag = "4")]
    amount1: Vec<u8>,
    #[prost(bytes, tag = "5")]
    minimum0: Vec<u8>,
    #[prost(bytes, tag = "6")]
    minimum1: Vec<u8>,
}

#[derive(Clone, Message)]
struct Response {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(bytes, tag = "2")]
    amount0: Vec<u8>,
    #[prost(bytes, tag = "3")]
    amount1: Vec<u8>,
}

#[derive(Clone, Message)]
struct Position {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    owner: String,
    #[prost(uint64, tag = "3")]
    pool: u64,
    #[prost(int64, tag = "4")]
    lower: i64,
    #[prost(int64, tag = "5")]
    upper: i64,
    #[prost(bytes, tag = "6")]
    joined: Vec<u8>,
    #[prost(bytes, tag = "7")]
    liquidity: Vec<u8>,
}

pub(in crate::replay) fn legacy(bytes: &[u8]) -> Result<serde_json::Value> {
    let msg: Add = decode(bytes)?;
    Ok(serde_json::json!({
        "type": "osmosis/cl-add-to-position",
        "value": {
            "position_id": msg.id.to_string(),
            "sender": msg.sender,
            "amount0": amount(&msg.amount0)?.to_string(),
            "amount1": amount(&msg.amount1)?.to_string(),
            "token_min_amount0": amount(&msg.minimum0)?.to_string(),
            "token_min_amount1": amount(&msg.minimum1)?.to_string(),
        }
    }))
}

struct Keys {
    released: Option<locks::Links>,
    position: Vec<u8>,
    owner: Vec<u8>,
    pool: Vec<u8>,
}

impl Keys {
    fn new(owner: &[u8], pool: u64, id: u64, released: Option<locks::Links>) -> Self {
        Self {
            released,
            position: format!("\x08{id}").into_bytes(),
            owner: format!("\x02|{}|{pool}|{id}", hex::encode(owner)).into_bytes(),
            pool: [&[9][..], &pool.to_be_bytes(), b"|", &id.to_be_bytes()].concat(),
        }
    }

    fn remove(self, changes: &mut Changes) {
        if let Some(links) = self.released {
            links.remove(changes);
        }
        for key in [self.position, self.owner, self.pool] {
            changes.remove(STORE, key);
        }
    }

    fn insert(self, changes: &mut Changes, value: &Position) {
        if let Some(links) = self.released {
            links.remove(changes);
        }
        changes.set(STORE, self.position, value.encode_to_vec());
        changes.set(STORE, self.owner, vec![1]);
        changes.set(STORE, self.pool, vec![1]);
    }
}

fn check_payout(state: &impl Store, denom: &str) -> Result<()> {
    if denom.starts_with("factory/") {
        let key = tokenfactory::before_send_hook_key(denom);
        ensure!(
            state.get(tokenfactory::STORE, &key)?.is_none(),
            "position payout hook unsupported"
        );
    }
    Ok(())
}

fn check_hooks(store: &impl OrderedStore, pool: u64) -> Result<()> {
    let hooks = format!("\x14{pool}|");
    ensure!(
        !store
            .neighbors(STORE, hooks.as_bytes())?
            .right
            .is_some_and(|row| row.key.starts_with(hooks.as_bytes())),
        "contract hooks on positions unsupported"
    );
    Ok(())
}

fn require_other_position(store: &impl OrderedStore, position: &Position) -> Result<()> {
    let pool = position.pool;
    // Look past our own index if it is first. Removing the last position
    // would also require uninitializing the pool.
    let mut seek = [&[9][..], &pool.to_be_bytes()].concat();
    for _ in 0..2 {
        let row = store
            .neighbors(STORE, &seek)?
            .right
            .context("missing position index")?;
        let key = &row.key;
        ensure!(
            key.len() == 18 && key[..9] == seek[..9] && key[9] == b'|' && row.value == [1],
            "last position in pool unsupported"
        );
        if key[10..] != position.id.to_be_bytes() {
            return Ok(());
        }
        seek = row.key;
        seek.push(0);
    }
    anyhow::bail!("missing other pool position")
}

fn owned(store: &impl Store, owner: &str, id: u64) -> Result<Position> {
    let position: Position = decode(&read(store, STORE, format!("\x08{id}").as_bytes())?)?;
    ensure!(
        position.id == id && id != 0 && position.pool != 0,
        "invalid position ID"
    );
    ensure!(position.owner == owner, "sender does not own position");
    Ok(position)
}

fn load(
    store: &impl OrderedStore,
    owner: &str,
    address: &[u8],
    id: u64,
    now: Time,
) -> Result<(Position, Keys)> {
    let position = owned(store, owner, id)?;
    let released = locks::Links::released(store, id, now)?;
    let keys = Keys::new(address, position.pool, id, released);
    ensure!(
        read(store, STORE, &keys.owner)? == [1],
        "missing position owner"
    );
    ensure!(
        read(store, STORE, &keys.pool)? == [1],
        "missing pool position"
    );
    check_hooks(store, position.pool)?;
    Ok((position, keys))
}

fn pool_record(store: &impl Store, position: &Position) -> Result<(Vec<u8>, Concentrated)> {
    let pool_key = crate::pools::concentrated_key(position.pool);
    let pool: Concentrated = decode(&read(store, STORE, &pool_key)?)?;
    ensure!(
        pool.id == position.pool && pool.token0 != pool.token1,
        "invalid concentrated pool"
    );
    Ok((pool_key, pool))
}

fn created(store: &impl Store, addr: &[u8], pool: u64, prior: u64) -> Result<(u64, Keys)> {
    let id: u64 = decode(&read(store, STORE, NEXT_ID)?)?;
    ensure!(id > prior && id < u64::MAX, "invalid next position ID");
    locks::check_new(store, id)?;
    let new = Keys::new(addr, pool, id, None);
    for key in [&new.position, &new.pool, &new.owner] {
        ensure!(
            store.get(STORE, key)?.is_none(),
            "position index already exists"
        );
    }
    Ok((id, new))
}

// v33 SetPosition adds the post-update liquidity to the full-range
// total. A partial exit adds the retained shares, a close adds zero,
// and a reopen adds the entire new position. The stored total is an SDK DecProto (scaled decimal bytes).
fn add_full_range(
    store: &impl Store,
    changes: &mut Changes,
    pool: u64,
    fresh: &LegacyDec,
) -> Result<()> {
    let key = format!("\x0e{pool}").into_bytes();
    let total = match changes.get(store, STORE, &key)? {
        Some(raw) => decimal(&decode::<Vec<u8>>(&raw)?)?,
        None => LegacyDec::zero(),
    };
    let next = total.checked_add(fresh)?;
    changes.set(STORE, key, next.marshal().encode_to_vec());
    Ok(())
}

// Opening a position and reopening after a withdrawal use the same
// bank, pool, index and full-range accounting.
struct Deposit<'a> {
    position: &'a Position,
    paid: &'a [Int; 2],
    keys: Keys,
    full: bool,
}

impl Deposit<'_> {
    fn save(
        self,
        store: &impl Store,
        changes: &mut Changes,
        owner: &[u8],
        (pool_key, mut pool): (Vec<u8>, Concentrated),
        remaining: &LegacyDec,
    ) -> Result<Concentrated> {
        let address = balances::address(&pool.address)?;
        for (denom, paid) in [&pool.token0, &pool.token1].into_iter().zip(self.paid) {
            if paid.is_zero() {
                continue;
            }
            balances::transfer(store, changes, owner, &address, denom, paid)?;
            // WithdrawPosition only counts positive deltas as tokens
            // removed. A reopen records the entire deposit here.
            swaps::update_liquidity(store, changes, STORE, denom, paid, true)?;
        }
        let fresh = decimal(&self.position.liquidity)?;
        if (self.position.lower..self.position.upper).contains(&pool.current_tick) {
            pool.current_tick_liquidity = remaining.checked_add(&fresh)?.as_scaled().to_string();
        }
        pool.last_liquidity_update = self.position.joined.clone();
        changes.set(STORE, pool_key, pool.encode_to_vec());
        changes.set(
            STORE,
            NEXT_ID.to_vec(),
            (self.position.id + 1).encode_to_vec(),
        );
        self.keys.insert(changes, self.position);
        if self.full {
            add_full_range(store, changes, self.position.pool, &fresh)?;
        }
        Ok(pool)
    }
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    now: Time,
    tx: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let msg: Add = decode(bytes)?;
    ensure!(msg.sender == tx.sender, "liquidity signer mismatch");
    let (position, prior) = load(store, &tx.sender, &tx.address, msg.id, now)?;
    require_other_position(store, &position)?;
    let (next, new) = created(store, &tx.address, position.pool, position.id)?;
    let (pool_key, pool) = pool_record(store, &position)?;
    let range = Range::for_deposit(&pool, position.lower, position.upper)?;
    let old = decimal(&position.liquidity)?;
    let withdrawn = range.withdraw(&old)?;
    let deposits = [amount(&msg.amount0)?, amount(&msg.amount1)?];
    ensure!(deposits.iter().any(Int::is_positive), "no added tokens");
    let desired = [
        withdrawn[0].checked_add(&deposits[0])?,
        withdrawn[1].checked_add(&deposits[1])?,
    ];
    let (fresh, paid) = range.deposit(&desired)?;
    ensure!(
        paid[0] >= withdrawn[0].checked_add(&amount(&msg.minimum0)?)?,
        "token0 minimum"
    );
    ensure!(
        paid[1] >= withdrawn[1].checked_add(&amount(&msg.minimum1)?)?,
        "token1 minimum"
    );

    for (i, denom) in [&pool.token0, &pool.token1].into_iter().enumerate() {
        fees::validate_denom(denom)?;
        if !withdrawn[i].is_zero() || !paid[i].is_zero() {
            check_payout(store, denom)?;
        }
    }
    let new_position = Position {
        id: next,
        joined: now.to_proto().encode_to_vec(),
        liquidity: fresh.marshal(),
        ..position.clone()
    };
    let liquidity = decimal(pool.current_tick_liquidity.as_bytes())?;
    let remaining = if (position.lower..position.upper).contains(&pool.current_tick) {
        ensure!(liquidity >= old, "position exceeds active liquidity");
        liquidity.checked_sub(&old)?
    } else {
        liquidity
    };
    accumulators::withdraw(store, changes, &pool, now, &position, Some(&new_position))?;
    let owner = &tx.address;
    let address = balances::address(&pool.address)?;
    for (i, denom) in [&pool.token0, &pool.token1].into_iter().enumerate() {
        balances::transfer(store, changes, &address, owner, denom, &withdrawn[i])?;
    }
    prior.remove(changes);
    Deposit {
        position: &new_position,
        paid: &paid,
        keys: new,
        full: range.full,
    }
    .save(store, changes, owner, (pool_key, pool), &remaining)?;
    Ok(Response {
        id: next,
        amount0: paid[0].marshal(),
        amount1: paid[1].marshal(),
    }
    .encode_to_vec())
}

#[cfg(test)]
mod tests;
