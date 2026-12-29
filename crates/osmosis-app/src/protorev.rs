//! Osmosis v33 ProtoRev pricing (x/protorev/keeper/rebalance.go).
//!
//! Search a single circular route on one state view. The module's route
//! estimates exclude taker fees, but the reverse liquidity bound includes them.
//! This does not grant a fee exemption or move any balances.

use anyhow::{Context as _, Result, ensure};
use osmosis_state::OrderedStore;

use crate::concentrated::max_input_for_ticks;
use crate::fees::{Int, QuoteFees};
use crate::pools::{self, Estimate, Hop, Kind, NoQuote};

const INITIAL: u64 = 16_384;
const EXTENDED: u64 = 131_072;
const ITERATIONS: usize = 17;

/// Price search result, with a distinction needed for v33 pool-point accounting.
#[derive(Debug)]
pub enum Search {
    /// The first step made no profit. The route costs no pool points.
    Unprofitable,
    /// The first step was profitable and spent points, but there is no
    /// profitable candidate in the subsequent bounded search.
    NoTrade,
    /// The last profitable selection in the v33 search, in base units.
    Trade {
        /// Amount in the route's starting denomination.
        input: Int,
        /// Output less input, in the same denomination.
        profit: Int,
        /// The consecutive pool estimates for this input.
        quotes: Vec<Estimate>,
    },
}

/// Price a protocol trade at a fixed state, usually after a user's swap.
/// The input denom is the last hop's output. Pool IDs must be distinct.
/// A missing proof or unsupported pool is an error, never a zero profit.
pub fn search(
    store: &impl OrderedStore,
    hops: &[Hop],
    step: &Int,
    max_ticks: u64,
) -> Result<Search> {
    ensure!(
        (2..=pools::MAX_HOPS).contains(&hops.len()),
        "invalid protocol route length"
    );
    ensure!((1..=10).contains(&max_ticks), "invalid protocol tick limit");
    ensure!(step.is_positive(), "invalid protocol step");
    let base = &hops.last().context("empty protocol route")?.token_out;
    let price = |n: u64| -> Result<Candidate> {
        let input = step.checked_mul(&Int::from_u64(n))?;
        let quotes = pools::route_with_fee(
            store,
            base,
            hops,
            &input,
            Kind::ExactIn,
            QuoteFees::Protocol,
        )?;
        let output = quotes.last().context("missing last quote")?.output();
        let profit = output.checked_sub(&input)?;
        Ok(Candidate {
            input,
            profit,
            quotes,
        })
    };
    // IterateRoutes skips unusable probes before charging points.
    // A failed state read or missing proof still stops replay.
    let first = match price(1) {
        Err(error) if error.is::<NoQuote>() => return Ok(Search::Unprofitable),
        result => result?,
    };
    if !first.profit.is_positive() {
        return Ok(Search::Unprofitable);
    }
    let mut seen = std::collections::BTreeSet::new();
    ensure!(
        hops.iter().all(|hop| seen.insert(hop.pool_id)),
        "profitable protocol trade reuses a pool"
    );
    let selected = upper_bound(store, base, hops, &first.quotes, step, max_ticks)
        .and_then(|bound| select(bound, price));
    let selection = match selected {
        Err(error) if error.is::<NoQuote>() => return Ok(Search::NoTrade),
        result => result?,
    };
    match selection {
        Some(Candidate {
            input,
            profit,
            quotes,
        }) if profit.is_positive() => Ok(Search::Trade {
            input,
            profit,
            quotes,
        }),
        _ => Ok(Search::NoTrade),
    }
}

struct Candidate {
    input: Int,
    profit: Int,
    quotes: Vec<Estimate>,
}

// Bound CL tick traversal. Propagate the tightest bound back to the
// route input, using at most a quarter of any intermediate pool reserve.
fn upper_bound(
    store: &impl OrderedStore,
    base: &str,
    hops: &[Hop],
    quotes: &[Estimate],
    step: &Int,
    max_ticks: u64,
) -> Result<u64> {
    let mut limit = None;
    for (i, (hop, quote)) in hops.iter().zip(quotes).enumerate().rev() {
        let from = if i == 0 { base } else { &hops[i - 1].token_out };
        if matches!(quote, Estimate::Concentrated(_)) {
            let (input, output) = max_input_for_ticks(store, hop.pool_id, from, max_ticks)?;
            if limit.as_ref().is_none_or(|remaining| &output < remaining) {
                limit = Some(input);
                continue;
            }
        }
        if let Some(amount) = limit {
            let reserve = pools::reserve(store, hop.pool_id, &hop.token_out)?;
            let capped = amount.min(reserve.checked_quo_raw(4)?);
            let quote = pools::quote(
                store,
                hop.pool_id,
                from,
                &hop.token_out,
                &capped,
                Kind::ExactOut,
            )?;
            limit = Some(quote.input().gross.clone());
        }
    }
    match limit {
        None => Ok(EXTENDED),
        Some(limit) => limit
            .checked_quo(step)?
            .min(Int::from_u64(EXTENDED))
            .to_u64()
            .context("invalid protocol bound"),
    }
}

// Preserve Go's last selection. In particular, a one-step range does not
// rerun the initial quote and ties inside the search favor the larger input.
fn select(bound: u64, price: impl Fn(u64) -> Result<Candidate>) -> Result<Option<Candidate>> {
    let (mut low, mut high) = (1, INITIAL.min(bound));
    if bound >= INITIAL {
        let edge = price(INITIAL)?.profit;
        if !edge.is_negative() && price(INITIAL + 1)?.profit > edge {
            low = INITIAL;
            high = bound;
        }
    }
    let mut chosen = None;
    for _ in 0..ITERATIONS {
        if low >= high {
            break;
        }
        let mid = low + (high - low) / 2;
        let a = price(mid)?;
        let b = price(mid + 1)?;
        if a.profit <= b.profit {
            low = mid + 1;
            chosen = Some(b);
        } else {
            high = mid;
            chosen = Some(a);
        }
    }
    Ok(chosen)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Like pool 2932 in the route considered at 79,255,169.
    struct EmptyPool(Option<i64>);

    impl osmosis_state::Store for EmptyPool {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            use prost::Message as _;
            match (store, key) {
                ("gamm", _) => Ok(None),
                ("poolmanager", b"\x022932") => Ok(Some(vec![8, 2])),
                ("concentratedliquidity", b"\x032932") => {
                    let tick = self.0.context("missing pool proof")?;
                    let pool = pools::Concentrated {
                        id: 2932,
                        token0: "uatom".into(),
                        token1: "ueth".into(),
                        current_tick: tick,
                        current_sqrt_price: "0".into(),
                        current_tick_liquidity: "0".into(),
                        spread_factor: "500000000000000".into(),
                        tick_spacing: 100,
                        ..pools::Concentrated::default()
                    };
                    Ok(Some(pool.encode_to_vec()))
                }
                _ => anyhow::bail!("unexpected pool lookup"),
            }
        }
    }

    impl OrderedStore for EmptyPool {
        fn neighbors(&self, _: &str, _: &[u8]) -> Result<osmosis_state::Neighbors> {
            anyhow::bail!("unexpected tick read")
        }
    }

    #[test]
    fn uninitialized_pool_skips_only_the_free_probe() -> Result<()> {
        let route = [
            Hop {
                pool_id: 2932,
                token_out: "ueth".into(),
            },
            Hop {
                pool_id: 2,
                token_out: "uatom".into(),
            },
        ];
        let price = |tick| search(&EmptyPool(tick), &route, &Int::from_u64(10), 1);
        assert!(matches!(price(Some(0))?, Search::Unprofitable));
        assert!(price(Some(1)).is_err());
        let error = price(None)
            .err()
            .context("missing state must stop the search")?;
        assert_eq!(error.root_cause().to_string(), "missing pool proof");
        Ok(())
    }

    fn sample(n: u64, profit: i64) -> Candidate {
        Candidate {
            input: Int::from_u64(n),
            profit: Int::from_i64(profit),
            quotes: vec![],
        }
    }

    #[test]
    fn initial_probe_is_excluded_and_equal_neighbors_favor_more_input() -> Result<()> {
        for limit in [0, 1] {
            assert!(select(limit, |_| anyhow::bail!("unexpected quote"))?.is_none());
        }
        let result = select(20, |n| Ok(sample(n, 7)))?.context("no trade")?;
        assert_eq!(result.input, Int::from_u64(20));
        Ok(())
    }

    #[test]
    fn extension_requires_strict_improvement_at_a_nonnegative_edge() -> Result<()> {
        let rising = select(EXTENDED, |n| Ok(sample(n, i64::try_from(n)? - 16_384)))?
            .context("missing extension")?;
        assert_eq!(rising.input, Int::from_u64(EXTENDED));
        let flat = select(EXTENDED, |n| Ok(sample(n, 1)))?.context("no trade")?;
        assert_eq!(flat.input, Int::from_u64(INITIAL));
        let falling = select(EXTENDED, |n| {
            ensure!(n <= INITIAL, "tried to extend at a loss");
            Ok(sample(n, 9 - i64::try_from(n)?))
        })?
        .context("no trade")?;
        assert_eq!(falling.input, Int::from_u64(1));
        Ok(())
    }
}
