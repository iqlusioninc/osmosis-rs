//! Epoch swaps spend a collector's full balance in bank key order.
//! A selected two-pool route commits both hops or neither.

use super::*;
use crate::fees::QuoteFees;
use crate::pools::{self, Hop, Kind, NoQuote};
use crate::replay::protocol::pair;

pub(super) struct Router {
    intermediates: Vec<String>,
    time: Time,
}

fn hop(pool_id: u64, output: &str) -> Hop {
    Hop {
        pool_id,
        token_out: output.to_owned(),
    }
}

impl Router {
    pub(super) fn load(store: &impl Store, time: Time) -> Result<Self> {
        let intermediates: Vec<String> = parameter(store, b"txfees/FeeSwapIntermediaryDenomList")?;
        ensure!(intermediates.len() <= 32, "too many fee intermediaries");
        for denom in &intermediates {
            validate_denom(denom)?;
        }
        Ok(Self {
            intermediates,
            time,
        })
    }

    fn route(&self, store: &impl Store, input: &str, output: &str) -> Result<Vec<Hop>> {
        // Go passes the target first for the direct lookup. An intermediary
        // instead searches both pairs in trading order.
        if let Some(id) = pair(store, output, input)? {
            return Ok(vec![hop(id, output)]);
        }
        for via in &self.intermediates {
            if via == input || via == output {
                continue;
            }
            if let Some(a) = pair(store, input, via)?
                && let Some(b) = pair(store, via, output)?
            {
                return Ok(vec![hop(a, via), hop(b, output)]);
            }
        }
        Ok(Vec::new())
    }

    pub(super) fn convert(
        &self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        activity: &mut swaps::Activity,
        owner: &[u8],
        target: &str,
    ) -> Result<Int> {
        let mut total = Int::zero();
        for (denom, value) in balances(&changes.overlay(store), owner)? {
            if denom == target || value.is_zero() {
                continue;
            }
            let route = self.route(store, &denom, target)?;
            if route.is_empty() {
                continue;
            }
            let mut pending = Changes::default();
            let mut hooks = swaps::Activity::default();
            let account = swaps::Trader {
                account: owner,
                time: self.time,
            };
            let result = execute(
                &changes.overlay(store),
                &mut pending,
                &mut hooks,
                account,
                (&denom, value),
                &route,
            );
            // A keeper-level no-quote is a failed conversion. Never suppress
            // missing proofs, unsupported pools, or malformed balances.
            match result {
                Err(error) if error.is::<NoQuote>() => continue,
                other => {
                    total = total.checked_add(
                        &other.with_context(|| format!("converting {denom} to {target}"))?,
                    )?
                }
            }
            ensure!(
                activity.swaps.len() + hooks.swaps.len()
                    <= crate::replay::protocol::MAX_EPOCH_SWAPS,
                "too many epoch swaps"
            );
            changes.extend(pending);
            activity.swaps.extend(hooks.swaps);
            activity.prices.extend(hooks.prices);
        }
        Ok(total)
    }
}

fn execute<'a>(
    store: &impl OrderedStore,
    changes: &mut Changes,
    hooks: &mut swaps::Activity,
    trader: swaps::Trader<'_>,
    (mut denom, mut value): (&'a str, Int),
    route: &'a [Hop],
) -> Result<Int> {
    for step in route {
        let state = changes.overlay(store);
        let quote = pools::quote_with_fee(
            &state,
            step.pool_id,
            denom,
            &step.token_out,
            &value,
            Kind::ExactIn,
            QuoteFees::Protocol,
        )?;
        let mut delta = Changes::default();
        let price = swaps::apply_hop(
            &state,
            &mut delta,
            swaps::Trader {
                account: trader.account,
                time: trader.time,
            },
            denom,
            step,
            &quote,
            swaps::Execution::ExactIn(None),
        )?;
        hooks.record(denom, step, price);
        changes.extend(delta);
        denom = &step.token_out;
        value = quote.output().clone();
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_wins_then_the_first_complete_two_hop_pair() -> Result<()> {
        struct Routes(bool);
        impl Store for Routes {
            fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                assert_eq!(name, "protorev");
                let id: u64 = match key {
                    b"\x02\x02uosmo|uion" if self.0 => 8,
                    b"\x02\x02uion|uosmo" if self.0 => 9,
                    b"\x02\x02uion|uone" => 1, // incomplete pair
                    b"\x02\x02utwo|uion" => 2, // reversed
                    b"\x02\x02utwo|uosmo" => 3,
                    b"\x02\x02uion|uthree" => 4,
                    b"\x02\x02uosmo|uthree" => 5,
                    _ => return Ok(None),
                };
                Ok(Some(id.to_be_bytes().to_vec()))
            }
        }
        let router = Router {
            time: Time::from_unix(1, 0),
            intermediates: ["uion", "uosmo", "uone", "utwo", "uthree"]
                .map(str::to_owned)
                .to_vec(),
        };
        let direct = router.route(&Routes(true), "uion", "uosmo")?;
        assert_eq!(direct.len(), 1);
        assert_eq!(direct[0].pool_id, 8);
        let path = router.route(&Routes(false), "uion", "uosmo")?;
        assert_eq!(path.len(), 2);
        assert_eq!(path[0].pool_id, 2);
        assert_eq!(path[0].token_out, "utwo");
        assert_eq!(path[1].pool_id, 3);
        assert_eq!(path[1].token_out, "uosmo");
        assert!(router.route(&Routes(false), "ufoo", "uosmo")?.is_empty());
        Ok(())
    }
}
