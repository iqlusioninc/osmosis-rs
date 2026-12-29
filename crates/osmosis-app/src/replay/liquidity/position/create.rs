//! Open a concentrated position and run the first deposit listeners.

use super::*;
use crate::replay::Coin;

pub(in crate::replay) const CREATE: &str =
    "/osmosis.concentratedliquidity.v1beta1.MsgCreatePosition";

#[derive(Clone, Message)]
pub(super) struct Create {
    #[prost(uint64, tag = "1")]
    pub(super) pool: u64,
    #[prost(string, tag = "2")]
    pub(super) sender: String,
    #[prost(int64, tag = "3")]
    pub(super) lower: i64,
    #[prost(int64, tag = "4")]
    pub(super) upper: i64,
    #[prost(message, repeated, tag = "5")]
    pub(super) provided: Vec<Coin>,
    #[prost(bytes, tag = "6")]
    pub(super) minimum0: Vec<u8>,
    #[prost(bytes, tag = "7")]
    pub(super) minimum1: Vec<u8>,
}

pub(in crate::replay) fn legacy(bytes: &[u8]) -> Result<serde_json::Value> {
    use serde_json::json;
    let msg: Create = decode(bytes)?;
    ensure!(
        (1..=2).contains(&msg.provided.len()),
        "expected one or two position coins"
    );
    let mut fields = json!({
        "pool_id": msg.pool.to_string(),
        "sender": msg.sender,
        "tokens_provided":tx::amino::coins(&msg.provided)?,
        "token_min_amount0":amount(&msg.minimum0)?.to_string(),
        "token_min_amount1":amount(&msg.minimum1)?.to_string(),
    });
    // The v33 sign mode omits zero protobuf ticks. Custom integer
    // minimums are strings and remain present when equal to zero.
    for (key, tick) in [("lower_tick", msg.lower), ("upper_tick", msg.upper)] {
        if tick != 0 {
            fields[key] = json!(tick.to_string());
        }
    }
    Ok(json!({"type":"osmosis/cl-create-position","value":fields}))
}

#[derive(Clone, Message)]
struct Created {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(bytes, tag = "2")]
    amount0: Vec<u8>,
    #[prost(bytes, tag = "3")]
    amount1: Vec<u8>,
    #[prost(bytes, tag = "5")]
    liquidity: Vec<u8>,
    #[prost(int64, tag = "6")]
    lower: i64,
    #[prost(int64, tag = "7")]
    upper: i64,
}

// SDK Coins are sorted by denomination. Pool token order can be the reverse.
fn desired(pool: &Concentrated, provided: &[Coin]) -> Result<[Int; 2]> {
    ensure!(
        (1..=2).contains(&provided.len()),
        "expected one or two position coins"
    );
    let mut previous = "";
    let mut result = [Int::zero(), Int::zero()];
    for coin in provided {
        fees::validate_next(previous, &coin.denom)?;
        previous = &coin.denom;
        let slot = if coin.denom == pool.token0 {
            0
        } else {
            ensure!(coin.denom == pool.token1, "unknown position denomination");
            1
        };
        result[slot] = amount(&coin.amount)?;
    }
    Ok(result)
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    now: Time,
    tx: &tx::Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
    touched: &mut swaps::Activity,
) -> Result<Vec<u8>> {
    let msg: Create = decode(bytes)?;
    ensure!(msg.sender == tx.sender, "liquidity signer mismatch");
    ensure!(msg.pool != 0, "invalid position pool");
    let (id, keys) = created(store, &tx.address, msg.pool, 0)?;
    let mut position = Position {
        id,
        owner: msg.sender,
        pool: msg.pool,
        lower: msg.lower,
        upper: msg.upper,
        joined: now.to_proto().encode_to_vec(),
        liquidity: Vec::new(),
    };
    check_hooks(store, msg.pool)?;
    let (pool_key, mut pool) = pool_record(store, &position)?;
    let remaining = decimal(pool.current_tick_liquidity.as_bytes())?;
    ensure!(!remaining.is_negative(), "negative active liquidity");
    let provided = desired(&pool, &msg.provided)?;
    // PoolHasPosition checks the two price fields. Active liquidity can
    // be zero even in an initialized pool with out-of-range positions.
    let initial = pool.current_tick == 0 && pool.current_sqrt_price == "0";
    if initial {
        ensure!(remaining.is_zero(), "unpriced pool with active liquidity");
        crate::concentrated::initialize(&mut pool, &provided)?;
    }
    let range = Range::for_deposit(&pool, msg.lower, msg.upper)?;
    let (fresh, paid) = range.deposit(&provided)?;
    ensure!(paid[0] >= amount(&msg.minimum0)?, "token0 minimum");
    ensure!(paid[1] >= amount(&msg.minimum1)?, "token1 minimum");
    for (denom, value) in [&pool.token0, &pool.token1].into_iter().zip(&paid) {
        if value.is_positive() {
            check_payout(store, denom)?;
        }
    }
    position.liquidity = fresh.marshal();
    let mut pending = Changes::default();
    accumulators::open(store, &mut pending, &pool, now, &position)?;
    let updated = Deposit {
        position: &position,
        paid: &paid,
        keys,
        full: range.full,
    }
    .save(
        store,
        &mut pending,
        &tx.address,
        (pool_key, pool),
        &remaining,
    )?;
    if initial {
        let prices = crate::replay::twap::Prices::concentrated(&updated)?;
        let pairs = crate::replay::protocol::initial_pool(&pending.overlay(store), &updated)?;
        pending.extend(pairs);
        touched.prices.insert(msg.pool, prices);
    }
    changes.extend(pending);
    Ok(Created {
        id,
        amount0: paid[0].marshal(),
        amount1: paid[1].marshal(),
        liquidity: position.liquidity,
        lower: msg.lower,
        upper: msg.upper,
    }
    .encode_to_vec())
}
