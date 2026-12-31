//! Read Osmosis v33 pool records from the committed state. Balancer weights
//! are the stored values, before the time-dependent adjustment in PokePool.

use anyhow::{Context as _, Result, bail, ensure};
use prost::Message;
use serde::Serialize;

use crate::Store;

#[cfg(feature = "wasm-runtime")]
mod contract;
#[cfg(feature = "wasm-runtime")]
pub(crate) mod output;
#[cfg(feature = "wasm-runtime")]
pub(crate) use contract::{CosmWasmPool, stargate_estimate, stargate_liquidity, stargate_pool};

mod ranking;
pub(crate) use ranking::{candidate, comparable, within_pair_cap};
mod settlement;
pub(crate) use settlement::{Gamm, LiquidityChange, settle_liquidity, update_gamm};
mod quotes;
mod routes;
pub use quotes::{Estimate, GammQuote, Kind, quote};
pub(crate) use quotes::{GammRejection, NoQuote, quote_with_fee, swap_input};
pub use routes::{Hop, MAX_HOPS, route};
pub(crate) use routes::{Route, route_with_fee, trading_order};

const BALANCER: &str = "/osmosis.gamm.v1beta1.Pool";
const STABLESWAP: &str = "/osmosis.gamm.poolmodels.stableswap.v1beta1.Pool";

/// The pool type and its stored fields. A CosmWasm route identifies the
/// module only. Reading contract state would also require its own schema.
#[derive(Debug, Serialize)]
pub struct Pool {
    /// Global pool ID.
    pub id: u64,
    /// One of balancer, stableswap, concentrated or cosmwasm.
    pub kind: String,
    #[serde(flatten)]
    fields: Fields,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Fields {
    Balancer(Balancer),
    Stableswap(Stableswap),
    Concentrated(Concentrated),
    Cosmwasm {},
}

/// The poolmanager NumPools query counts allocated IDs, including any gaps.
pub fn count(store: &impl Store) -> Result<u64> {
    let bytes = store
        .get("poolmanager", &[1])?
        .context("missing next pool ID")?;
    // gogotypes.UInt64Value, not a big-endian key suffix.
    let next = u64::decode(bytes.as_slice()).context("next pool ID")?;
    next.checked_sub(1).context("next pool ID is zero")
}

/// Read the record at one pool ID. Every lookup uses the same state view.
pub fn pool(store: &impl Store, id: u64) -> Result<Pool> {
    let fields = pool_fields(store, id)?;
    let kind = match &fields {
        Fields::Balancer(_) => "balancer",
        Fields::Stableswap(_) => "stableswap",
        Fields::Concentrated(_) => "concentrated",
        Fields::Cosmwasm {} => "cosmwasm",
    };
    Ok(Pool {
        id,
        kind: kind.to_owned(),
        fields,
    })
}

fn pool_fields(store: &impl Store, id: u64) -> Result<Fields> {
    ensure!(id != 0, "pool IDs start at one");
    // Balancer is route zero, which the Go keeper serializes as an empty
    // protobuf. Read the typed GAMM record directly to avoid an empty proof.
    match gamm_record(store, id)? {
        Some(fields) => Ok(fields),
        None => routed(store, id),
    }
}

/// Denominations of the native pools that publish TWAP data. A contract
/// pool needs a separate liquidity query when its denoms are required.
pub(crate) fn native_denoms(store: &impl Store, id: u64) -> Result<Option<Vec<String>>> {
    let denoms = match pool_fields(store, id)? {
        Fields::Balancer(pool) => pool
            .pool_assets
            .into_iter()
            .map(|a| a.token.denom)
            .collect(),
        Fields::Stableswap(pool) => pool.pool_liquidity.into_iter().map(|c| c.denom).collect(),
        Fields::Concentrated(pool) => vec![pool.token0, pool.token1],
        Fields::Cosmwasm {} => return Ok(None),
    };
    ensure!(
        (2..=8).contains(&denoms.len()),
        "invalid native pool asset count"
    );
    Ok(Some(denoms))
}

pub(crate) fn gamm_key(id: u64) -> [u8; 9] {
    let mut key = [2; 9];
    key[1..].copy_from_slice(&id.to_be_bytes());
    key
}

fn gamm_record(store: &impl Store, id: u64) -> Result<Option<Fields>> {
    store
        .get("gamm", &gamm_key(id))?
        .map(|bytes| gamm(&bytes, id))
        .transpose()
}

fn gamm(bytes: &[u8], id: u64) -> Result<Fields> {
    let any = Any::decode(bytes).context("GAMM pool envelope")?;
    match any.type_url.as_str() {
        BALANCER => {
            let mut pool = Balancer::decode(any.value.as_slice())?;
            ensure!(pool.id == id, "Balancer pool ID mismatch");
            pool.pool_params.normalize()?;
            Ok(Fields::Balancer(pool))
        }
        STABLESWAP => {
            let mut pool = Stableswap::decode(any.value.as_slice())?;
            ensure!(pool.id == id, "Stableswap pool ID mismatch");
            pool.pool_params.normalize()?;
            Ok(Fields::Stableswap(pool))
        }
        _ => bail!("unsupported GAMM pool type {}", any.type_url),
    }
}

// A Balancer ModuleRoute serializes to empty bytes. The authenticated
// GAMM pool type identifies both CFMM variants without needing an
// empty-value membership proof. CL and contract pools have no GAMM record.
pub(crate) fn protocol_type(store: &impl Store, id: u64) -> Result<i32> {
    known_protocol(store, id)?.with_context(|| format!("pool {id} not found"))
}

// A preflight check may inspect a later hop before that hop executes.
// Distinguish a proven missing pool from a failed store or proof read.
pub(crate) fn known_protocol(store: &impl Store, id: u64) -> Result<Option<i32>> {
    match gamm_record(store, id)? {
        Some(Fields::Balancer(_)) => Ok(Some(0)),
        Some(Fields::Stableswap(_)) => Ok(Some(1)),
        Some(_) => bail!("unexpected GAMM record"),
        None => {
            let Some(bytes) = store.get("poolmanager", &route_key(id))? else {
                return Ok(None);
            };
            let kind = decode_route(id, &bytes)?;
            ensure!(matches!(kind, 2 | 3), "missing GAMM pool {id}");
            Ok(Some(kind))
        }
    }
}

pub(crate) fn route_key(id: u64) -> Vec<u8> {
    format!("\x02{id}").into_bytes()
}

pub(crate) fn route_type(store: &impl Store, id: u64) -> Result<i32> {
    // Both keys here use decimal ASCII IDs, unlike GAMM's binary key.
    let bytes = store
        .get("poolmanager", &route_key(id))?
        .with_context(|| format!("pool {id} not found"))?;
    decode_route(id, &bytes)
}

pub(crate) fn decode_route(id: u64, bytes: &[u8]) -> Result<i32> {
    let route = ModuleRoute::decode(bytes)?;
    // SetPoolRoute writes only the type. The ID lives in the key.
    ensure!(
        route.pool_id == 0 || route.pool_id == id,
        "route ID mismatch"
    );
    Ok(route.pool_type)
}

pub(crate) fn concentrated(store: &impl Store, id: u64) -> Result<Concentrated> {
    ensure!(
        route_type(store, id)? == 2,
        "pool {id} is not a concentrated liquidity pool"
    );
    concentrated_record(store, id)
}

pub(crate) fn concentrated_key(id: u64) -> Vec<u8> {
    format!("\x03{id}").into_bytes()
}

fn concentrated_record(store: &impl Store, id: u64) -> Result<Concentrated> {
    let bytes = store
        .get("concentratedliquidity", &concentrated_key(id))?
        .context("missing concentrated liquidity pool")?;
    let pool = Concentrated::decode(bytes.as_slice())?;
    ensure!(pool.id == id, "concentrated pool ID mismatch");
    Ok(pool)
}

fn routed(store: &impl Store, id: u64) -> Result<Fields> {
    match route_type(store, id)? {
        0 | 1 => bail!("pool {id} has a GAMM route but no GAMM record"),
        2 => {
            let mut pool = concentrated_record(store, id)?;
            pool.current_tick_liquidity = decimal(&pool.current_tick_liquidity, 18)?;
            pool.current_sqrt_price = decimal(&pool.current_sqrt_price, 36)?;
            pool.spread_factor = decimal(&pool.spread_factor, 18)?;
            Ok(Fields::Concentrated(pool))
        }
        3 => Ok(Fields::Cosmwasm {}),
        other => bail!("unsupported pool route {other}"),
    }
}

// LegacyDec and osmomath.BigDec store scaled integers as ASCII. None of
// the fields converted here can be negative. Keep all digits in the JSON.
fn decimal(digits: &str, places: usize) -> Result<String> {
    ensure!(!digits.is_empty(), "missing pool decimal");
    ensure!(
        digits.bytes().all(|d| d.is_ascii_digit()),
        "invalid pool decimal"
    );
    let mut value = format!("{digits:0>width$}", width = places + 1);
    value.insert(value.len() - places, '.');
    Ok(value)
}

// Read-only projections of osmosis/poolmanager/v1beta1/module_route.proto,
// gamm/v1beta1/balancerPool.proto, gamm/poolmodels/stableswap/v1beta1/
// stableswap_pool.proto, and concentratedliquidity/v1beta1/pool.proto.
#[derive(Clone, Message)]
struct Any {
    #[prost(string, tag = "1")]
    type_url: String,
    #[prost(bytes, tag = "2")]
    value: Vec<u8>,
}

#[derive(Clone, Message)]
struct ModuleRoute {
    #[prost(int32, tag = "1")]
    pool_type: i32,
    #[prost(uint64, tag = "2")]
    pool_id: u64,
}

#[derive(Clone, Message, Serialize)]
struct Coin {
    #[prost(string, tag = "1")]
    denom: String,
    #[prost(string, tag = "2")]
    amount: String,
}

#[derive(Clone, Message, Serialize)]
struct Params {
    #[prost(string, tag = "1")]
    swap_fee: String,
    #[prost(string, tag = "2")]
    exit_fee: String,
    #[prost(bytes, optional, tag = "3")]
    #[serde(skip)]
    smooth_weight_change: Option<Vec<u8>>,
}

impl Params {
    fn normalize(&mut self) -> Result<()> {
        self.swap_fee = decimal(&self.swap_fee, 18)?;
        self.exit_fee = decimal(&self.exit_fee, 18)?;
        Ok(())
    }
}

#[derive(Clone, Message, Serialize)]
struct Asset {
    #[prost(message, required, tag = "1")]
    token: Coin,
    #[prost(string, tag = "2")]
    weight: String,
}

#[derive(Clone, Message, Serialize)]
pub(crate) struct Balancer {
    #[prost(string, tag = "1")]
    pub(crate) address: String,
    #[prost(uint64, tag = "2")]
    #[serde(skip)]
    id: u64,
    #[prost(message, required, tag = "3")]
    pool_params: Params,
    #[prost(string, tag = "4")]
    #[serde(skip)]
    future_pool_governor: String,
    #[prost(message, required, tag = "5")]
    total_shares: Coin,
    #[prost(message, repeated, tag = "6")]
    pool_assets: Vec<Asset>,
    #[prost(string, tag = "7")]
    total_weight: String,
}

#[derive(Clone, Message, Serialize)]
pub(crate) struct Stableswap {
    #[prost(string, tag = "1")]
    address: String,
    #[prost(uint64, tag = "2")]
    #[serde(skip)]
    id: u64,
    #[prost(message, required, tag = "3")]
    pool_params: Params,
    #[prost(string, tag = "4")]
    #[serde(skip)]
    future_pool_governor: String,
    #[prost(message, required, tag = "5")]
    total_shares: Coin,
    #[prost(message, repeated, tag = "6")]
    pool_liquidity: Vec<Coin>,
    #[prost(uint64, repeated, tag = "7")]
    scaling_factors: Vec<u64>,
    #[prost(string, tag = "8")]
    scaling_factor_controller: String,
}

#[derive(Clone, Message, Serialize)]
pub(crate) struct Concentrated {
    #[prost(string, tag = "1")]
    pub(crate) address: String,
    #[prost(string, tag = "2")]
    #[serde(skip)]
    pub(crate) incentives_address: String,
    #[prost(string, tag = "3")]
    #[serde(skip)]
    pub(crate) spread_rewards_address: String,
    #[prost(uint64, tag = "4")]
    #[serde(skip)]
    pub(crate) id: u64,
    #[prost(string, tag = "5")]
    pub(crate) current_tick_liquidity: String,
    #[prost(string, tag = "6")]
    pub(crate) token0: String,
    #[prost(string, tag = "7")]
    pub(crate) token1: String,
    #[prost(string, tag = "8")]
    pub(crate) current_sqrt_price: String,
    #[prost(int64, tag = "9")]
    pub(crate) current_tick: i64,
    #[prost(uint64, tag = "10")]
    pub(crate) tick_spacing: u64,
    #[prost(int64, tag = "11")]
    #[serde(skip)]
    pub(crate) exponent_at_price_one: i64,
    #[prost(string, tag = "12")]
    pub(crate) spread_factor: String,
    #[prost(bytes, tag = "13")]
    #[serde(skip)]
    pub(crate) last_liquidity_update: Vec<u8>,
}

impl Concentrated {
    // TotalPoolLiquidity uses the pool account's two balances, independent
    // of which positions currently cover the tick.
    fn reserves(&self, store: &impl Store) -> Result<[crate::fees::Int; 2]> {
        ensure!(self.token0 != self.token1, "duplicate pool denomination");
        Ok([
            crate::bank::balance(store, &self.address, &self.token0)?,
            crate::bank::balance(store, &self.address, &self.token1)?,
        ])
    }
}

impl Balancer {
    fn asset(&self, denom: &str) -> Result<(crate::fees::LegacyDec, crate::fees::LegacyDec)> {
        ensure!(
            self.pool_params.smooth_weight_change.is_none(),
            "time-varying pool weights unsupported"
        );
        let item = self
            .pool_assets
            .iter()
            .find(|asset| asset.token.denom == denom)
            .context("missing Balancer asset")?;
        let amount = positive(&item.token.amount)?;
        let weight = positive(&item.weight)?;
        Ok((amount.to_legacy_dec(), weight.to_legacy_dec()))
    }
}

/// GetTotalPoolLiquidity uses the pool record for GAMM and the bank for CL.
pub(crate) fn reserve(store: &impl Store, id: u64, denom: &str) -> Result<crate::fees::Int> {
    match gamm_record(store, id)? {
        Some(Fields::Balancer(pool)) => Ok(pool.asset(denom)?.0.truncate_int()),
        Some(Fields::Stableswap(pool)) => {
            let asset = pool
                .pool_liquidity
                .iter()
                .find(|coin| coin.denom == denom)
                .context("missing Stableswap asset")?;
            positive(&asset.amount)
        }
        None => {
            let pool = concentrated(store, id)?;
            ensure!(
                denom == pool.token0 || denom == pool.token1,
                "denom absent from pool"
            );
            crate::bank::balance(store, &pool.address, denom)
        }
        _ => bail!("unsupported reserve source"),
    }
}

fn positive(s: &str) -> Result<crate::fees::Int> {
    ensure!(
        (1..=78).contains(&s.len()) && s.bytes().all(|d| d.is_ascii_digit()),
        "invalid GAMM amount"
    );
    let value = crate::fees::Int::unmarshal(s.as_bytes())?;
    ensure!(
        value.is_positive() && value.marshal() == s.as_bytes(),
        "invalid GAMM reserve or weight"
    );
    Ok(value)
}

/// GAMM keeper spot price of a reference pool for volume tracking.
pub(crate) fn gamm_spot(
    store: &impl Store,
    id: u64,
    quote: &str,
    base: &str,
) -> Result<Option<crate::fees::LegacyDec>> {
    let Some(record) = gamm_record(store, id)? else {
        return Ok(None);
    };
    let pool = match record {
        Fields::Balancer(pool) => Gamm::Balancer(pool),
        Fields::Stableswap(pool) => Gamm::Stableswap(pool),
        _ => bail!("unexpected GAMM record"),
    };
    pool.spot(quote, base).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(Vec<(&'static str, &'static [u8], Vec<u8>)>);

    impl osmosis_state::OrderedStore for Fixture {
        fn neighbors(&self, _: &str, _: &[u8]) -> Result<osmosis_state::Neighbors> {
            anyhow::bail!("unexpected tick read")
        }
    }

    impl Store for Fixture {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(self
                .0
                .iter()
                .find(|(s, k, _)| *s == store && *k == key)
                .map(|(_, _, bytes)| bytes.clone()))
        }
    }

    #[test]
    fn count_uses_wrapped_next_id() -> Result<()> {
        let store = Fixture(vec![("poolmanager", &[1], vec![8, 172, 2])]);
        assert_eq!(count(&store)?, 299);
        assert!(count(&Fixture(vec![("poolmanager", &[1], vec![])])).is_err());
        assert!(count(&Fixture(vec![])).is_err());
        Ok(())
    }

    fn gamm_store(type_url: &str, body: impl Message) -> Fixture {
        let any = Any {
            type_url: type_url.to_owned(),
            value: body.encode_to_vec(),
        };
        Fixture(vec![(
            "gamm",
            &[2, 0, 0, 0, 0, 0, 0, 1, 2],
            any.encode_to_vec(),
        )])
    }

    fn params() -> Params {
        Params {
            swap_fee: "1000000000000000".to_owned(),
            exit_fee: "0".to_owned(),
            smooth_weight_change: None,
        }
    }

    #[test]
    fn balancer_uses_gamm_without_a_route_and_preserves_large_amounts() -> Result<()> {
        let amount = "100000000000000000000";
        let record = Balancer {
            id: 258,
            pool_params: params(),
            pool_assets: vec![Asset {
                token: Coin {
                    denom: "uosmo".to_owned(),
                    amount: amount.to_owned(),
                },
                weight: "100".to_owned(),
            }],
            ..Default::default()
        };
        let value = serde_json::to_value(pool(&gamm_store(BALANCER, record), 258)?)?;
        assert_eq!(value["kind"], "balancer");
        assert_eq!(value["id"], 258);
        assert_eq!(value["pool_assets"][0]["token"]["amount"], amount);
        assert_eq!(value["pool_assets"][0]["weight"], "100");
        assert_eq!(value["pool_params"]["swap_fee"], "0.001000000000000000");
        Ok(())
    }

    #[test]
    fn tiny_gamm_probes_only_skip_rounded_output() -> Result<()> {
        use crate::fees::{Int, QuoteFees};
        let coins = ["uatom", "uosmo"].map(|denom| Coin {
            denom: denom.to_owned(),
            amount: "1000000".to_owned(),
        });
        let balancer = Balancer {
            id: 258,
            pool_params: params(),
            pool_assets: coins
                .iter()
                .cloned()
                .map(|token| Asset {
                    token,
                    weight: "100".to_owned(),
                })
                .collect(),
            ..Default::default()
        };
        let stable = Stableswap {
            id: 258,
            pool_params: params(),
            scaling_factors: vec![1, 1],
            pool_liquidity: coins.to_vec(),
            ..Default::default()
        };
        for store in [
            gamm_store(BALANCER, balancer),
            gamm_store(STABLESWAP, stable),
        ] {
            let probe = |denom, amount| {
                quotes::quote_with_fee(
                    &store,
                    258,
                    "uatom",
                    denom,
                    &Int::from_u64(amount),
                    Kind::ExactIn,
                    QuoteFees::Protocol,
                )
            };
            let error = probe("uosmo", 1).err().context("expected a zero output")?;
            assert!(matches!(
                error.downcast_ref::<NoQuote>(),
                Some(NoQuote::ZeroOutput)
            ));
            let rounded = error
                .downcast_ref::<quotes::GammRejection>()
                .context("missing fee context")?;
            assert!(rounded.fee.is_zero());
            assert_eq!(rounded.code, 8);
            assert_eq!(probe("uosmo", 2)?.output(), &Int::from_u64(1));
            assert!(matches!(probe("other", 1), Err(error) if !error.is::<NoQuote>()));
        }
        Ok(())
    }

    #[test]
    fn scaled_reserve_bounds_match_the_v33_stableswap_keeper() -> Result<()> {
        use crate::fees::Int;
        let swap = |a: u128, b: u128, net: u64| {
            let stable = Stableswap {
                id: 258,
                pool_params: Params {
                    swap_fee: "0".into(),
                    ..params()
                },
                scaling_factors: vec![10, 10],
                pool_liquidity: [("uaaa", a), ("ubbb", b)]
                    .into_iter()
                    .map(|(d, v)| Coin {
                        denom: d.to_owned(),
                        amount: v.to_string(),
                    })
                    .collect(),
                ..Default::default()
            };
            let mut store = gamm_store(STABLESWAP, stable);
            store
                .0
                .push(("params", b"poolmanager/DefaultTakerFee", b"\"0\"".to_vec()));
            swap_input(&store, 258, "uaaa", "ubbb", &Int::from_u64(net))
        };
        let large = 10_u128.pow(35);
        // The first invalid asset in pool order wins. The input is
        // already added and no output has been removed at this point.
        for (a, b, net, code) in [
            (8, 100, 1, 66),
            (100, 9, 10, 66),
            (large, 100, 10, 65),
            (large, 9, 10, 65),
        ] {
            let error = swap(a, b, net)
                .err()
                .context("expected invalid scaled amount")?;
            let failure = error
                .downcast_ref::<GammRejection>()
                .context("expected GAMM error")?;
            assert_eq!(failure.code, code);
            assert!(failure.fee.is_zero());
        }
        assert!(swap(8, 100, 2)?.output().is_positive());
        Ok(())
    }

    #[test]
    fn only_twap_uses_the_keepers_capped_price() -> Result<()> {
        let asset = |denom: &str, amount: &str| Asset {
            token: Coin {
                denom: denom.to_owned(),
                amount: amount.to_owned(),
            },
            weight: "1".to_owned(),
        };
        let pool = Gamm::Balancer(Balancer {
            id: 258,
            pool_params: params(),
            pool_assets: vec![
                asset("uatom", "1000000000000000000000000000000000000000"),
                asset("uosmo", "1"),
            ],
            ..Default::default()
        });
        assert!(pool.spot("uatom", "uosmo").is_err());
        let high = pool.observe("uatom", "uosmo")?;
        assert!(high.error.is_some());
        assert_eq!(high.price.truncate_int().to_string(), u128::MAX.to_string());
        let low = pool.observe("uosmo", "uatom")?;
        assert!(low.error.is_some());
        assert!(low.price.is_zero());
        assert!(pool.observe("other", "uosmo").is_err());
        Ok(())
    }

    #[test]
    fn stable_keeps_scaling_factors_and_checks_id() -> Result<()> {
        let mut record = Stableswap {
            id: 99,
            pool_params: params(),
            scaling_factors: vec![1, 100],
            ..Default::default()
        };
        assert!(pool(&gamm_store(STABLESWAP, record.clone()), 258).is_err());
        record.id = 258;
        let value = serde_json::to_value(pool(&gamm_store(STABLESWAP, record), 258)?)?;
        assert_eq!(value["kind"], "stableswap");
        assert_eq!(value["scaling_factors"], serde_json::json!([1, 100]));
        Ok(())
    }

    #[test]
    fn concentrated_uses_decimal_id_keys_and_both_decimal_precisions() -> Result<()> {
        let record = Concentrated {
            id: 1135,
            current_tick_liquidity: "12345678900000000000".to_owned(),
            current_sqrt_price: "1000000000000000000000000000000000001".to_owned(),
            current_tick: -8,
            spread_factor: "0".to_owned(),
            ..Default::default()
        };
        let store = Fixture(vec![
            ("poolmanager", b"\x021135", vec![8, 2]),
            ("concentratedliquidity", b"\x031135", record.encode_to_vec()),
        ]);
        let value = serde_json::to_value(pool(&store, 1135)?)?;
        assert_eq!(value["kind"], "concentrated");
        assert_eq!(value["current_tick"], -8);
        assert_eq!(value["current_tick_liquidity"], "12.345678900000000000");
        assert_eq!(
            value["current_sqrt_price"],
            "1.000000000000000000000000000000000001"
        );
        Ok(())
    }

    #[test]
    fn only_cosmwasm_can_be_returned_from_a_route_alone() -> Result<()> {
        let route = |kind| Fixture(vec![("poolmanager", b"\x021", vec![8, kind])]);
        let value = serde_json::to_value(pool(&route(3), 1)?)?;
        assert_eq!(value, serde_json::json!({"kind": "cosmwasm", "id": 1}));
        for kind in [0, 1, 2, 4] {
            assert!(pool(&route(kind), 1).is_err());
        }
        Ok(())
    }
}
