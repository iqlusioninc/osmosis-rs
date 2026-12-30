//! The v33 Stargate pool response uses the Go JSON encoding of Any.
//! Contract queries need all CL fields in their original order.

use anyhow::{Context as _, Result, ensure};
use osmosis_state::{OrderedStore, Store};
use prost::Message;
use serde::Serialize;

use super::{Asset, BALANCER, Coin, Fields, Params, STABLESWAP, pool_fields};
use crate::codec::decode;

#[derive(Clone, Message)]
struct PoolRequest {
    #[prost(uint64, tag = "1")]
    id: u64,
}

#[derive(Serialize)]
struct LiquidityResponse {
    liquidity: Vec<Coin>,
}

/// Both v33 services return SDK coins. The legacy GAMM route can only
/// look up its own pool records.
pub(crate) fn stargate_liquidity(
    store: &impl Store,
    data: &[u8],
    gamm_only: bool,
) -> Result<Vec<u8>> {
    ensure!(data.len() <= 11, "oversized TotalPoolLiquidity request");
    let PoolRequest { id } = decode(data)?;
    let fields = if gamm_only {
        ensure!(id != 0, "pool IDs start at one");
        super::gamm_record(store, id)?.context("missing GAMM pool")?
    } else {
        pool_fields(store, id)?
    };
    let mut totals = cosmos_sdk_coins::CoinTotals::default();
    match fields {
        Fields::Balancer(pool) => {
            for asset in pool.pool_assets {
                let coin = asset.token;
                crate::fees::validate_denom(&coin.denom)?;
                totals.add(coin.denom, super::positive(&coin.amount)?)?;
            }
        }
        Fields::Stableswap(pool) => {
            // The keeper returns its stored coin list in the original order.
            let liquidity = pool.pool_liquidity;
            for coin in &liquidity {
                crate::fees::validate_denom(&coin.denom)?;
                super::positive(&coin.amount)?;
            }
            return Ok(serde_json::to_vec(&LiquidityResponse { liquidity })?);
        }
        Fields::Concentrated(pool) => {
            let [first, second] = pool.reserves(store)?;
            totals.add(pool.token0, first)?;
            totals.add(pool.token1, second)?;
        }
        Fields::Cosmwasm {} => anyhow::bail!("contract pool liquidity requires a smart query"),
    }
    // Balancer adds assets with Coins.Add. CL uses NewCoins, which
    // removes empty balances and orders the remaining denominations.
    let liquidity = totals
        .into_iter()
        .map(|(denom, amount)| Coin {
            denom,
            amount: amount.to_string(),
        })
        .collect();
    Ok(serde_json::to_vec(&LiquidityResponse { liquidity })?)
}

#[derive(Serialize)]
struct Response<T> {
    pool: T,
}

#[derive(Clone, Message)]
pub(crate) struct CosmWasmPool {
    #[prost(string, tag = "1")]
    pub(crate) address: String,
    #[prost(uint64, tag = "2")]
    pub(crate) pool_id: u64,
    #[prost(uint64, tag = "3")]
    pub(crate) code_id: u64,
    #[prost(bytes, tag = "4")]
    pub(crate) instantiate_msg: Vec<u8>,
}

impl CosmWasmPool {
    pub(crate) fn load(store: &impl Store, id: u64) -> Result<Self> {
        let key = [&[1][..], &id.to_be_bytes()].concat();
        let raw = store
            .get("cosmwasmpool", &key)?
            .context("missing CosmWasm pool")?;
        let pool: Self = decode(&raw)?;
        ensure!(
            pool.pool_id == id && pool.code_id > 0,
            "inconsistent CosmWasm pool"
        );
        Ok(pool)
    }
}

// ProtoCodec inserts the Any URL first, writes uint64 fields as strings
// and renders the original initialization bytes as padded base64.
#[derive(Serialize)]
struct Contract {
    #[serde(rename = "@type")]
    kind: &'static str,
    contract_address: String,
    pool_id: String,
    code_id: String,
    instantiate_msg: cosmwasm_std::Binary,
}

#[derive(Serialize)]
struct WeightedParams<'a> {
    #[serde(flatten)]
    fees: &'a Params,
    smooth_weight_change_params: Option<()>,
}

#[derive(Serialize)]
struct Weighted<'a> {
    #[serde(rename = "@type")]
    kind: &'static str,
    address: &'a str,
    id: String,
    pool_params: WeightedParams<'a>,
    future_pool_governor: &'a str,
    total_shares: &'a Coin,
    pool_assets: &'a [Asset],
    total_weight: &'a str,
}

#[derive(Serialize)]
struct Stable<'a> {
    #[serde(rename = "@type")]
    kind: &'static str,
    address: &'a str,
    id: String,
    pool_params: &'a Params,
    future_pool_governor: &'a str,
    total_shares: &'a Coin,
    pool_liquidity: &'a [Coin],
    scaling_factors: Vec<String>,
    scaling_factor_controller: &'a str,
}

#[derive(Serialize)]
struct Pool<'a> {
    #[serde(rename = "@type")]
    kind: &'static str,
    address: &'a str,
    incentives_address: &'a str,
    spread_rewards_address: &'a str,
    id: String,
    current_tick_liquidity: String,
    token0: &'a str,
    token1: &'a str,
    current_sqrt_price: String,
    current_tick: String,
    tick_spacing: String,
    exponent_at_price_one: String,
    spread_factor: String,
    last_liquidity_update: String,
}

fn json_time(raw: &[u8]) -> Result<String> {
    let t: prost_types::Timestamp = decode(raw)?;
    cosmos_sdk_types::time::validate_timestamp(t.seconds, t.nanos).map_err(|err| {
        if err == cosmos_sdk_types::time::TimestampError::Nanos {
            anyhow::anyhow!("invalid pool nanoseconds")
        } else {
            anyhow::anyhow!("invalid pool time")
        }
    })?;
    cosmos_sdk_types::time::format_json_timestamp(t.seconds, t.nanos)
        .context("invalid pool nanoseconds")
}

pub(crate) fn stargate_pool(store: &impl Store, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= 11, "oversized Pool request");
    let req: PoolRequest = decode(data)?;
    let id = req.id;
    let p = match pool_fields(store, id)? {
        Fields::Balancer(p) => {
            ensure!(
                p.pool_params.smooth_weight_change.is_none(),
                "scheduled Balancer weights unsupported"
            );
            let pool = Weighted {
                kind: BALANCER,
                address: &p.address,
                id: id.to_string(),
                pool_params: WeightedParams {
                    fees: &p.pool_params,
                    smooth_weight_change_params: None,
                },
                future_pool_governor: &p.future_pool_governor,
                total_shares: &p.total_shares,
                pool_assets: &p.pool_assets,
                total_weight: &p.total_weight,
            };
            return Ok(serde_json::to_vec(&Response { pool })?);
        }
        Fields::Stableswap(p) => {
            ensure!(
                p.pool_params.smooth_weight_change.is_none(),
                "unexpected Stableswap params"
            );
            let pool = Stable {
                kind: STABLESWAP,
                address: &p.address,
                id: id.to_string(),
                pool_params: &p.pool_params,
                future_pool_governor: &p.future_pool_governor,
                total_shares: &p.total_shares,
                pool_liquidity: &p.pool_liquidity,
                scaling_factors: p.scaling_factors.iter().map(u64::to_string).collect(),
                scaling_factor_controller: &p.scaling_factor_controller,
            };
            return Ok(serde_json::to_vec(&Response { pool })?);
        }
        Fields::Concentrated(p) => p,
        Fields::Cosmwasm {} => {
            let p = CosmWasmPool::load(store, id)?;
            let pool = Contract {
                kind: "/osmosis.cosmwasmpool.v1beta1.CosmWasmPool",
                contract_address: p.address,
                pool_id: p.pool_id.to_string(),
                code_id: p.code_id.to_string(),
                instantiate_msg: p.instantiate_msg.into(),
            };
            return Ok(serde_json::to_vec(&Response { pool })?);
        }
    };
    let pool = Pool {
        kind: "/osmosis.concentratedliquidity.v1beta1.Pool",
        address: &p.address,
        incentives_address: &p.incentives_address,
        spread_rewards_address: &p.spread_rewards_address,
        id: p.id.to_string(),
        current_tick_liquidity: p.current_tick_liquidity,
        token0: &p.token0,
        token1: &p.token1,
        current_sqrt_price: p.current_sqrt_price,
        current_tick: p.current_tick.to_string(),
        tick_spacing: p.tick_spacing.to_string(),
        exponent_at_price_one: p.exponent_at_price_one.to_string(),
        spread_factor: p.spread_factor,
        last_liquidity_update: json_time(&p.last_liquidity_update)?,
    };
    Ok(serde_json::to_vec(&Response { pool })?)
}

#[derive(Clone, Message)]
struct EstimateIn {
    // Legacy sender and pool_id are ignored by v33.
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(uint64, tag = "2")]
    pool_id: u64,
    #[prost(string, tag = "3")]
    token_in: String,
    #[prost(message, repeated, tag = "4")]
    routes: Vec<super::Hop>,
}

#[derive(Clone, Message)]
struct EstimateOut {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(uint64, tag = "2")]
    pool_id: u64,
    #[prost(message, repeated, tag = "3")]
    routes: Vec<super::Route>,
    #[prost(string, tag = "4")]
    token_out: String,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum EstimateAmount {
    TokenInAmount(String),
    TokenOutAmount(String),
}

fn quoted_coin(coin: &str) -> Result<(crate::fees::Int, &str)> {
    let split = coin
        .find(|c: char| !c.is_ascii_digit())
        .context("missing quote denom")?;
    let (amount, denom) = coin.split_at(split);
    let value = crate::codec::amount(amount.as_bytes())?;
    ensure!(value.is_positive(), "expected positive quote amount");
    Ok((value, denom))
}

/// The v33 querier ignores the legacy sender and pool_id. The route
/// determines the pools and each leg includes its directional taker fee.
pub(crate) fn stargate_estimate(
    store: &impl OrderedStore,
    data: &[u8],
    kind: super::Kind,
    smart: impl FnMut(&str, &[u8]) -> Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    ensure!(data.len() <= 2048, "oversized swap quote");
    let amount = match kind {
        super::Kind::ExactIn => {
            let req: EstimateIn = decode(data)?;
            let (value, denom) = quoted_coin(&req.token_in)?;
            let legs = super::route(store, denom, &req.routes, &value, kind)?;
            EstimateAmount::TokenOutAmount(
                legs.last()
                    .context("empty quote route")?
                    .output()
                    .to_string(),
            )
        }
        super::Kind::ExactOut => {
            let req: EstimateOut = decode(data)?;
            let (value, denom) = quoted_coin(&req.token_out)?;
            let (input, hops) = super::trading_order(&req.routes, denom, kind)?;
            let legs = super::output::plan(store, input, &hops, &value, smart)?;
            EstimateAmount::TokenInAmount(
                legs.first()
                    .context("empty quote route")?
                    .gross()
                    .to_string(),
            )
        }
    };
    Ok(serde_json::to_vec(&amount)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protobuf_json_fractional_groups() -> Result<()> {
        for (nanos, suffix) in [
            (0, ""),
            (10_000_000, ".010"),
            (10_000, ".000010"),
            (10, ".000000010"),
        ] {
            let t = prost_types::Timestamp { seconds: 1, nanos };
            assert_eq!(
                json_time(&t.encode_to_vec())?,
                format!("1970-01-01T00:00:01{suffix}Z")
            );
        }
        let invalid = prost_types::Timestamp {
            seconds: 1,
            nanos: -1,
        };
        assert!(json_time(&invalid.encode_to_vec()).is_err());
        for (seconds, nanos, message) in [
            (253_402_300_800, -1, "invalid pool time"),
            (-62_135_596_801, 0, "invalid pool time"),
            (1, 1_000_000_000, "invalid pool nanoseconds"),
        ] {
            let ts = prost_types::Timestamp { seconds, nanos };
            let error = json_time(&ts.encode_to_vec())
                .err()
                .context("accepted invalid pool timestamp")?;
            assert_eq!(error.to_string(), message);
        }
        Ok(())
    }
}
