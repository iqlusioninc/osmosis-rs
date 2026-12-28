//! Estimate one continuous route at a single committed height.
//!
//! Exact output routes are evaluated backwards, including each pool's
//! directional taker fee. The returned estimates are always in trade order.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result, ensure};
use osmosis_state::OrderedStore;

use super::{Estimate, Kind, quotes::quote_with_fee};
use crate::fees::{Int, TakerFee};

/// Maximum number of pools in a client quote. Each pool may need multiple
/// authenticated reads to locate ticks.
pub const MAX_HOPS: usize = 8;

/// One hop. The input denom is the previous hop's output, or the initial
/// denom for the first hop.
#[derive(Clone, prost::Message)]
pub struct Hop {
    /// Global pool ID.
    #[prost(uint64, tag = "1")]
    pub pool_id: u64,
    /// Denomination of the token leaving this pool.
    #[prost(string, tag = "2")]
    pub token_out: String,
}

/// Estimate a sequence of trades in distinct pools. The specified amount
/// is either the first gross input or the final output. No state changes
/// occur. Reusing a pool would require carrying its updated reserves.
pub fn route(
    store: &impl OrderedStore,
    token_in: &str,
    hops: &[Hop],
    amount: &Int,
    kind: Kind,
) -> Result<Vec<Estimate>> {
    route_with_fee(store, token_in, hops, amount, kind, TakerFee::Charge)
}

pub(crate) fn route_with_fee(
    store: &impl OrderedStore,
    token_in: &str,
    hops: &[Hop],
    amount: &Int,
    kind: Kind,
    fee: TakerFee,
) -> Result<Vec<Estimate>> {
    ensure!(
        (1..=MAX_HOPS).contains(&hops.len()),
        "a route needs 1 to {MAX_HOPS} hops"
    );
    ensure!(amount.is_positive(), "amount must be positive");
    let mut seen = BTreeSet::new();
    for hop in hops {
        ensure!(hop.pool_id != 0, "pool IDs start at one");
        // Protocol estimates probe each leg against a single state,
        // including when a hot route returns through the same pool.
        ensure!(
            matches!(fee, TakerFee::Protocol) || seen.insert(hop.pool_id),
            "pool {} occurs twice",
            hop.pool_id
        );
    }
    let mut next = amount.clone();
    let mut results = Vec::with_capacity(hops.len());
    for step in 0..hops.len() {
        let index = match kind {
            Kind::ExactIn => step,
            Kind::ExactOut => hops.len() - step - 1,
        };
        let hop = &hops[index];
        let from = if index == 0 {
            token_in
        } else {
            &hops[index - 1].token_out
        };
        let result = quote_with_fee(store, hop.pool_id, from, &hop.token_out, &next, kind, fee)
            .with_context(|| {
                format!(
                    "hop {} in pool {} from {from} to {}",
                    index + 1,
                    hop.pool_id,
                    hop.token_out
                )
            })?;
        next = match kind {
            Kind::ExactIn => result.output().clone(),
            Kind::ExactOut => result.input().gross.clone(),
        };
        results.push(result);
    }
    if kind == Kind::ExactOut {
        results.reverse();
    }
    Ok(results)
}
