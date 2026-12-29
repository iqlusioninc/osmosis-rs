//! Two-asset liquidity for the x/protorev daily pair index.
use anyhow::{Result, ensure};
use cosmos_sdk_math::MathError;
use osmosis_state::Store;

use super::{Fields, pool_fields, positive};
use crate::fees::{Int, LegacyDec, validate_denom};

pub(crate) struct Candidate {
    pub denoms: [String; 2],
    pub product: Int,
}

pub(crate) fn candidate(store: &impl Store, id: u64) -> Result<Option<Candidate>> {
    rank(store, id, Selection::Daily)
}

/// The spread cap applies to new candidates, never to the current
/// holder of a pair. Its balance product still decides a replacement.
pub(crate) fn comparable(store: &impl Store, id: u64) -> Result<Option<Int>> {
    Ok(rank(store, id, Selection::Compare)?.map(|pool| pool.product))
}

#[derive(Clone, Copy, PartialEq)]
enum Selection {
    Daily,
    Compare,
}

fn rank(store: &impl Store, id: u64, selection: Selection) -> Result<Option<Candidate>> {
    let (a, b, first, second, spread) = match pool_fields(store, id)? {
        Fields::Balancer(pool) => {
            let [a, b] = pool.pool_assets.as_slice() else {
                ensure!(
                    selection == Selection::Daily,
                    "expected two assets in indexed pool"
                );
                return Ok(None);
            };
            let a = &a.token;
            let b = &b.token;
            (
                a.denom.clone(),
                b.denom.clone(),
                positive(&a.amount)?,
                positive(&b.amount)?,
                pool.pool_params.swap_fee,
            )
        }
        Fields::Stableswap(pool) => {
            let [a, b] = pool.pool_liquidity.as_slice() else {
                ensure!(
                    selection == Selection::Daily,
                    "expected two assets in indexed pool"
                );
                return Ok(None);
            };
            (
                a.denom.clone(),
                b.denom.clone(),
                positive(&a.amount)?,
                positive(&b.amount)?,
                pool.pool_params.swap_fee,
            )
        }
        Fields::Concentrated(pool) => {
            // GetTotalPoolLiquidity uses the bank, not active tick liquidity.
            let first = crate::bank::balance(store, &pool.address, &pool.token0)?;
            let second = crate::bank::balance(store, &pool.address, &pool.token1)?;
            (pool.token0, pool.token1, first, second, pool.spread_factor)
        }
        // The caller has ruled out weighted CosmWasm pools.
        Fields::Cosmwasm {} => {
            ensure!(
                selection == Selection::Daily,
                "contract pair liquidity unsupported"
            );
            return Ok(None);
        }
    };
    validate_denom(&a)?;
    validate_denom(&b)?;
    ensure!(a != b, "duplicate pool denomination");
    let filter = (selection == Selection::Daily).then_some(spread.as_str());
    let Some(product) = liquidity(&first, &second, filter)? else {
        return Ok(None);
    };
    Ok(Some(Candidate {
        denoms: [a, b],
        product,
    }))
}

pub(crate) fn within_pair_cap(spread: &LegacyDec) -> Result<bool> {
    ensure!(!spread.is_negative(), "negative pool spread");
    Ok(spread <= &"0.05".parse()?)
}

fn liquidity(a: &Int, b: &Int, spread: Option<&str>) -> Result<Option<Int>> {
    if let Some(value) = spread
        && !within_pair_cap(&value.parse()?)?
    {
        return Ok(None);
    }
    // Zero balances are dropped by sdk.NewCoins. A product outside the
    // SDK Int range causes the Go keeper to skip just this pool.
    if a.is_zero() || b.is_zero() {
        return Ok(None);
    }
    match a.checked_mul(b) {
        Ok(product) => Ok(Some(product)),
        Err(MathError::IntOverflow) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_requires_two_balances_and_includes_exactly_five_percent() -> Result<()> {
        let four = Int::from_u64(4);
        let huge = Int::from_bigint(num_bigint::BigInt::from(1) << 128usize)?;
        assert_eq!(
            liquidity(&four, &four, Some("0.05"))?,
            Some(Int::from_u64(16))
        );
        assert_eq!(liquidity(&four, &four, Some("0.050000000000000001"))?, None);
        assert_eq!(liquidity(&Int::zero(), &four, Some("0"))?, None);
        assert_eq!(liquidity(&huge, &huge, Some("0.001"))?, None);
        assert!(liquidity(&four, &four, Some("invalid")).is_err());
        Ok(())
    }
}
