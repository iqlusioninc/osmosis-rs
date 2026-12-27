//! One exact-input CL swap with no tick crossing, hooks or backrun.

use anyhow::{Context as _, Result, ensure};
use ctypes::Header;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{Coin, amount, balances, decode, read, twap, tx::Authenticated};
use crate::concentrated::{self, Kind, Quote};
use crate::fees::{Int, LegacyDec};
use crate::pools::{self, Concentrated};

const CL: &str = "concentratedliquidity";
pub(super) const GAMM_EXACT_IN: &str = "/osmosis.gamm.v1beta1.MsgSwapExactAmountIn";
pub(super) const EXACT_IN: &str = "/osmosis.poolmanager.v1beta1.MsgSwapExactAmountIn";

#[derive(Clone, Message)]
struct Route {
    #[prost(uint64, tag = "1")]
    pool_id: u64,
    #[prost(string, tag = "2")]
    token_out: String,
}

#[derive(Clone, Message)]
struct ExactIn {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, repeated, tag = "2")]
    routes: Vec<Route>,
    #[prost(message, required, tag = "3")]
    token_in: Coin,
    #[prost(bytes, tag = "4")]
    minimum_output: Vec<u8>,
}

pub(super) fn apply(
    store: &impl OrderedStore,
    header: &Header,
    tx: &Authenticated,
    bytes: &[u8],
    changes: &mut Changes,
) -> Result<(Vec<u8>, Concentrated)> {
    let msg: ExactIn = decode(bytes)?;
    ensure!(msg.sender == tx.sender, "swap signer mismatch");
    ensure!(msg.routes.len() == 1, "multi-hop execution unsupported");
    let route = &msg.routes[0];
    let input = &msg.token_in.denom;
    let exemptions: Vec<String> = serde_json::from_slice(&read(
        store,
        "params",
        b"poolmanager/ReducedTakerFeeByWhitelist",
    )?)?;
    ensure!(
        !exemptions.contains(&tx.sender),
        "reduced-fee sender unsupported"
    );
    let gross = amount(&msg.token_in.amount)?;
    let result = concentrated::quote(
        store,
        route.pool_id,
        input,
        &route.token_out,
        &gross,
        Kind::ExactIn,
    )?;
    ensure!(
        result.ticks_crossed == 0,
        "tick-crossing writes unsupported"
    );
    ensure!(
        result.output >= amount(&msg.minimum_output)?,
        "minimum output not met"
    );
    let mut pool = pools::concentrated(store, route.pool_id)?;
    let pool_key = format!("\x03{}", pool.id).into_bytes();
    ensure!(
        pool.encode_to_vec() == read(store, CL, &pool_key)?,
        "unsupported pool fields"
    );
    let output = &route.token_out;
    move_tokens(store, changes, &pool, tx, input, output, &result)?;
    update_liquidity(store, changes, input, &result.input.net, true)?;
    update_liquidity(store, changes, output, &result.output, false)?;
    update_spread(store, changes, pool.id, input, &result)?;
    update_protorev(store, changes, header.height)?;
    pool.current_tick = result.tick;
    pool.current_sqrt_price = result.sqrt_price.to_string();
    pool.current_tick_liquidity = result.liquidity.as_scaled().to_string();
    update_volume(store, changes, &pool, input, &gross)?;
    changes.set(CL, pool_key, pool.encode_to_vec());

    Ok((result.output.marshal().encode_to_vec(), pool))
}

fn move_tokens(
    store: &impl Store,
    changes: &mut Changes,
    pool: &Concentrated,
    tx: &Authenticated,
    input: &str,
    output: &str,
    result: &Quote,
) -> Result<()> {
    let address = balances::address(&pool.address)?;
    let rewards = balances::address(&pool.spread_rewards_address)?;
    let spread = result.spread.ceil()?.truncate_int();
    let principal = result.input.net.checked_sub(&spread)?;
    let collector = balances::module("taker_fee_collector");
    balances::transfer(
        store,
        changes,
        &tx.address,
        &collector,
        input,
        &result.input.fee,
    )?;
    balances::transfer(store, changes, &tx.address, &address, input, &principal)?;
    balances::transfer(store, changes, &tx.address, &rewards, input, &spread)?;
    balances::transfer(
        store,
        changes,
        &address,
        &tx.address,
        output,
        &result.output,
    )
}

fn update_liquidity(
    store: &impl Store,
    changes: &mut Changes,
    denom: &str,
    value: &Int,
    add: bool,
) -> Result<()> {
    let key = format!("\x13{denom}").into_bytes();
    let before = amount(&read(store, CL, &key)?)?;
    let after = if add {
        before.checked_add(value)?
    } else {
        before.checked_sub(value)?
    };
    ensure!(!after.is_negative(), "negative total liquidity");
    changes.set(CL, key, after.marshal());
    Ok(())
}

#[derive(Clone, Message)]
struct Accumulator {
    #[prost(message, repeated, tag = "1")]
    coins: Vec<Coin>,
    #[prost(bytes, tag = "2")]
    shares: Vec<u8>,
}

fn read_u64(store: &impl Store, name: &str, key: &[u8]) -> Result<u64> {
    let value = read(store, name, key)?;
    Ok(u64::from_be_bytes(value.as_slice().try_into()?))
}

fn update_spread(
    store: &impl Store,
    changes: &mut Changes,
    id: u64,
    denom: &str,
    quote: &Quote,
) -> Result<()> {
    if quote.spread.is_zero() {
        return Ok(());
    }
    // v25 migrated these seven pools before changing the default.
    const MIGRATED: [u64; 7] = [1134, 1260, 1261, 1264, 1281, 1423, 1477];
    let threshold = read_u64(store, CL, &[0x16])?;
    let scaled = if id > threshold || MIGRATED.contains(&id) {
        quote
            .spread
            .checked_mul_int(&"1000000000000000000000000000".parse()?)?
    } else {
        quote.spread.clone()
    };
    let per_share = scaled.checked_quo_truncate(&quote.liquidity)?;
    let key = format!("accum||acc||\x0b/{id}").into_bytes();
    let mut record: Accumulator = decode(&read(store, CL, &key)?)?;
    ensure!(
        record.coins.windows(2).all(|c| c[0].denom < c[1].denom),
        "unsorted spread coins"
    );
    match record
        .coins
        .binary_search_by(|c| c.denom.as_str().cmp(denom))
    {
        Ok(index) => {
            let coin = &mut record.coins[index];
            let before = LegacyDec::unmarshal(&coin.amount)?;
            coin.amount = before.checked_add(&per_share)?.marshal();
        }
        Err(index) if !per_share.is_zero() => {
            record.coins.insert(
                index,
                Coin {
                    denom: denom.to_owned(),
                    amount: per_share.marshal(),
                },
            );
        }
        Err(_) => {}
    }
    changes.set(CL, key, record.encode_to_vec());
    Ok(())
}

#[derive(Clone, Message)]
struct Volume {
    #[prost(message, repeated, tag = "1")]
    coins: Vec<Coin>,
}

fn update_volume(
    store: &impl Store,
    changes: &mut Changes,
    pool: &Concentrated,
    denom: &str,
    gross: &Int,
) -> Result<()> {
    let id = pool.id;
    // Track gross volume using the most liquid OSMO pair from ProtoRev.
    let generated = if denom == "uosmo" {
        gross.clone()
    } else {
        let route = format!("\x02\x02uosmo|{denom}");
        let Some(pair) = store.get("protorev", route.as_bytes())? else {
            return Ok(());
        };
        let reference = u64::from_be_bytes(pair.as_slice().try_into()?);
        let price = if reference == id {
            osmo_spot(pool, denom)?
        } else if let Some(price) = pools::balancer_spot(store, reference, "uosmo", denom)? {
            price
        } else {
            osmo_spot(&pools::concentrated(store, reference)?, denom)?
        };
        price.checked_mul_int(gross)?.truncate_int()
    };
    let key = format!("\x03|{id}|").into_bytes();
    let mut volume: Volume = decode(&read(store, "poolmanager", &key)?)?;
    let current = volume
        .coins
        .iter_mut()
        .find(|c| c.denom == "uosmo")
        .context("missing OSMO volume")?;
    current.amount = amount(&current.amount)?.checked_add(&generated)?.marshal();
    changes.set("poolmanager", key, volume.encode_to_vec());
    Ok(())
}

fn osmo_spot(pool: &Concentrated, denom: &str) -> Result<LegacyDec> {
    let raw = &pool.current_sqrt_price;
    ensure!(
        (1..=96).contains(&raw.len()) && raw.bytes().all(|d| d.is_ascii_digit()),
        "invalid reference price"
    );
    let (p0, p1) = twap::spots(&raw.parse()?)?;
    if pool.token0 == "uosmo" && pool.token1 == denom {
        return Ok(p0);
    }
    ensure!(
        pool.token1 == "uosmo" && pool.token0 == denom,
        "volume reference pair mismatch"
    );
    Ok(p1)
}

fn update_protorev(store: &impl Store, changes: &mut Changes, height: i64) -> Result<()> {
    let enabled: bool =
        serde_json::from_slice(&read(store, "params", b"protorev/EnableProtoRevModule")?)?;
    if enabled {
        // Only the first swap in a block resets the points counter.
        let last = read_u64(store, "protorev", &[14, 14])?;
        let height = u64::try_from(height)?;
        if last == height {
            return Ok(());
        }
        ensure!(last < height, "invalid ProtoRev height");
        changes.set("protorev", vec![13, 13], 0u64.to_be_bytes().to_vec());
        changes.set("protorev", vec![14, 14], height.to_be_bytes().to_vec());
    }
    Ok(())
}
