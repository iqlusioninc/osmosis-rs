//! The v33 Stargate pool response uses the Go JSON encoding of Any.
//! Contract queries need all CL fields in their original order.

use anyhow::{Context as _, Result, bail, ensure};
use osmosis_state::{OrderedStore, Store};
use prost::Message;
use serde::Serialize;

use super::{
    Asset, BALANCER, Coin, Fields, Params, STABLESWAP, concentrated_record, decimal, gamm_record,
    route_type,
};
use crate::codec::decode;

#[derive(Clone, Message)]
struct PoolRequest {
    #[prost(uint64, tag = "1")]
    id: u64,
}

#[derive(Serialize)]
struct Response<T> {
    pool: T,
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

fn gamm_response(store: &impl Store, id: u64, kind: i32) -> Result<Vec<u8>> {
    match (kind, gamm_record(store, id)?) {
        (0, Some(Fields::Balancer(p))) => {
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
            Ok(serde_json::to_vec(&Response { pool })?)
        }
        (1, Some(Fields::Stableswap(p))) => {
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
            Ok(serde_json::to_vec(&Response { pool })?)
        }
        _ => bail!("GAMM record does not match pool route"),
    }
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
    ensure!(
        (-62_135_596_800..=253_402_300_799).contains(&t.seconds),
        "invalid pool time"
    );
    ensure!(
        (0..1_000_000_000).contains(&t.nanos),
        "invalid pool nanoseconds"
    );
    // gogoproto/jsonpb uses timestamp fractions in groups of three.
    let mut out = cosmos_sdk_types::time::sortable(t.seconds, t.nanos);
    for suffix in ["000", "000", ".000"] {
        if out.ends_with(suffix) {
            out.truncate(out.len() - suffix.len());
        }
    }
    out.push('Z');
    Ok(out)
}

pub(crate) fn stargate_pool(store: &impl Store, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= 11, "oversized Pool request");
    let req: PoolRequest = decode(data)?;
    let p = match route_type(store, req.id)? {
        kind @ (0 | 1) => return gamm_response(store, req.id, kind),
        2 => concentrated_record(store, req.id)?,
        _ => bail!("unsupported contract pool query"),
    };
    let pool = Pool {
        kind: "/osmosis.concentratedliquidity.v1beta1.Pool",
        address: &p.address,
        incentives_address: &p.incentives_address,
        spread_rewards_address: &p.spread_rewards_address,
        id: p.id.to_string(),
        current_tick_liquidity: decimal(&p.current_tick_liquidity, 18)?,
        token0: &p.token0,
        token1: &p.token1,
        current_sqrt_price: decimal(&p.current_sqrt_price, 36)?,
        current_tick: p.current_tick.to_string(),
        tick_spacing: p.tick_spacing.to_string(),
        exponent_at_price_one: p.exponent_at_price_one.to_string(),
        spread_factor: decimal(&p.spread_factor, 18)?,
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

#[derive(Serialize)]
struct AmountOut {
    token_out_amount: String,
}

/// MultihopEstimateOutGivenExactAmountIn charges the directional taker
/// fee on every leg. Support integer coins in base denominations.
pub(crate) fn stargate_estimate(store: &impl OrderedStore, data: &[u8]) -> Result<Vec<u8>> {
    ensure!(data.len() <= 2048, "oversized exact input quote");
    let req: EstimateIn = decode(data)?;
    let split = req
        .token_in
        .find(|c: char| !c.is_ascii_digit())
        .context("missing quote denom")?;
    let (amount, denom) = req.token_in.split_at(split);
    let amount = crate::codec::amount(amount.as_bytes())?;
    let legs = super::route(store, denom, &req.routes, &amount, super::Kind::ExactIn)?;
    let output = legs.last().context("empty quote route")?.output();
    Ok(serde_json::to_vec(&AmountOut {
        token_out_amount: output.to_string(),
    })?)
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
        Ok(())
    }
}
