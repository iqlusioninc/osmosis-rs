//! Find the next initialized tick using a single, authenticated gap.

use anyhow::{Context as _, Result, ensure};
use num_bigint::{BigInt, BigUint};
use osmosis_state::OrderedStore;
use prost::Message as _;

use super::{Direction, STORE};
use crate::fees::LegacyDec;

#[derive(Clone, prost::Message)]
struct TickInfo {
    #[prost(bytes, tag = "2")]
    liquidity_net: Vec<u8>,
}

pub(super) struct Tick {
    pub index: i64,
    #[cfg(feature = "wasm-runtime")]
    pub value_bytes: usize,
    net: BigInt,
}

// All keys in the tick subspace have this fixed length. Appending a zero
// places the probe after the tick itself and before its immediate successor.
pub(crate) fn key(pool: u64, tick: i64) -> [u8; 18] {
    let mut bytes = [0; 18];
    bytes[0] = 1;
    bytes[1..9].copy_from_slice(&pool.to_be_bytes());
    bytes[9] = if tick < 0 { 5 } else { 6 };
    bytes[10..].copy_from_slice(&tick.to_be_bytes());
    bytes
}

impl Tick {
    pub fn next(
        store: &impl OrderedStore,
        pool_id: u64,
        current: i64,
        direction: Direction,
    ) -> Result<Option<Self>> {
        let probe = cosmos_sdk_store::inclusive_end(&key(pool_id, current));
        let gap = store.neighbors(STORE, &probe)?;
        let neighbor = match direction {
            Direction::Decreasing => gap.left,
            Direction::Increasing => gap.right,
        };
        let Some(neighbor) = neighbor.filter(|leaf| leaf.key.starts_with(&probe[..9])) else {
            return Ok(None);
        };
        ensure!(
            neighbor.key.len() == 18,
            "invalid initialized tick key length"
        );
        let index = i64::from_be_bytes(neighbor.key[10..].try_into()?);
        ensure!(neighbor.key == key(pool_id, index), "noncanonical tick key");
        ensure!(
            (index <= current) == (direction == Direction::Decreasing),
            "invalid neighboring tick"
        );
        let record = TickInfo::decode(neighbor.value.as_slice())?;
        ensure!(
            !record.liquidity_net.is_empty() && record.liquidity_net.len() <= 97,
            "invalid tick liquidity"
        );
        let net = LegacyDec::unmarshal(&record.liquidity_net)?;
        ensure!(
            net.marshal() == record.liquidity_net,
            "noncanonical tick liquidity"
        );
        Ok(Some(Self {
            index,
            #[cfg(feature = "wasm-runtime")]
            value_bytes: neighbor.value.len(),
            net: net.as_scaled().clone(),
        }))
    }

    pub fn cross(self, current: &BigUint, direction: Direction) -> Result<(i64, BigUint)> {
        let current = BigInt::from(current.clone());
        // At a boundary, liquidity is active on [lower, upper).
        let (tick, liquidity) = match direction {
            Direction::Decreasing => (
                self.index.checked_sub(1).context("tick underflow")?,
                current - self.net,
            ),
            Direction::Increasing => (self.index, current + self.net),
        };
        LegacyDec::from_bigint_with_prec(&liquidity, 18)?;
        Ok((
            tick,
            liquidity
                .to_biguint()
                .context("negative liquidity after crossing")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adjacent_tick_keys_sort_across_zero() {
        for tick in [-108_000_000, -100, -1, 0, 1, 341_999_999] {
            let mut probe = key(1092, tick).to_vec();
            probe.push(0);
            assert!(key(1092, tick).as_slice() < probe.as_slice());
            assert!(probe.as_slice() < key(1092, tick + 1).as_slice());
        }
    }

    #[test]
    fn crossing_a_boundary_and_back_restores_liquidity() -> Result<()> {
        let before = BigUint::from(800u64);
        let tick = || Tick {
            index: 100,
            #[cfg(feature = "wasm-runtime")]
            value_bytes: 0,
            net: BigInt::from(-200),
        };
        let (index, liquidity) = tick().cross(&before, Direction::Increasing)?;
        assert_eq!(index, 100);
        assert_eq!(liquidity, BigUint::from(600u64));
        let (index, liquidity) = tick().cross(&liquidity, Direction::Decreasing)?;
        assert_eq!(index, 99);
        assert_eq!(liquidity, before);
        assert!(
            tick()
                .cross(&BigUint::from(100u64), Direction::Increasing)
                .is_err()
        );
        Ok(())
    }

    /// A single full-range position, price 1, liquidity 100, no fees.
    struct FullRange;

    impl osmosis_state::Store for FullRange {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            use crate::concentrated::{Concentrated, tick_sqrt};
            Ok(Some(match (store, key) {
                ("poolmanager", b"\x021") => vec![8, 2],
                ("concentratedliquidity", b"\x031") => Concentrated {
                    id: 1,
                    token0: "uatom".into(),
                    token1: "uosmo".into(),
                    current_tick_liquidity: "100000000000000000000".into(),
                    current_sqrt_price: tick_sqrt(0)?.to_string(),
                    spread_factor: "0".into(),
                    tick_spacing: 100,
                    ..Default::default()
                }
                .encode_to_vec(),
                ("poolmanager", b"\x04|uatom|uosmo") => return Ok(None),
                ("params", b"poolmanager/DefaultTakerFee") => b"\"0.000000000000000000\"".to_vec(),
                _ => anyhow::bail!("unexpected lookup"),
            }))
        }
    }

    impl OrderedStore for FullRange {
        fn neighbors(&self, _: &str, _: &[u8]) -> Result<osmosis_state::Neighbors> {
            Ok(osmosis_state::Neighbors {
                left: Some(osmosis_state::Leaf {
                    key: key(1, crate::concentrated::MIN_TICK).to_vec(),
                    value: TickInfo {
                        liquidity_net: b"100000000000000000000".to_vec(),
                    }
                    .encode_to_vec(),
                }),
                right: None,
            })
        }
    }

    #[test]
    fn only_protocol_estimates_can_stop_at_the_price_limit() -> Result<()> {
        use crate::{
            concentrated::{Kind, quote_with_fee},
            fees::{Int, QuoteFees},
        };
        let price = |fee| {
            quote_with_fee(
                &FullRange,
                1,
                "uatom",
                "uosmo",
                &Int::from_u64(100_000_000),
                Kind::ExactIn,
                fee,
            )
        };
        let partial = price(QuoteFees::Protocol)?;
        assert_eq!(partial.input.gross, Int::from_u64(99_999_900));
        assert_eq!(partial.output, Int::from_u64(99));
        assert_eq!(partial.ticks_crossed, 1);
        assert!(
            price(QuoteFees::Charge)
                .err()
                .context("partial user fill")?
                .to_string()
                .contains("price limit")
        );
        Ok(())
    }
}
