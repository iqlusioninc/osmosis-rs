//! Reserve updates and keeper spot prices for GAMM swaps.

use anyhow::{Context as _, Result, bail, ensure};
use osmosis_state::{Changes, Store};
use prost::Message as _;

use super::{Any, BALANCER, Balancer, Coin, Estimate, GammQuote, STABLESWAP, Stableswap, positive};
use crate::fees::{Int, LegacyDec};

mod liquidity;
pub(crate) use liquidity::{LiquidityChange, settle_liquidity};

// x/gamm/types.MaxNumOfAssetsInPool. EndBlock handles at most 28 pairs.
const MAX_ASSETS: usize = 8;

pub(crate) enum Gamm {
    Balancer(Balancer),
    Stableswap(Stableswap),
}

/// The GAMM keeper can return a usable TWAP value alongside an error.
/// A caller requesting a regular spot quote still gets that error.
pub(crate) struct Observation {
    pub(crate) price: LegacyDec,
    pub(crate) error: Option<&'static str>,
}

impl Gamm {
    pub(crate) fn id(&self) -> u64 {
        match self {
            Self::Balancer(pool) => pool.id,
            Self::Stableswap(pool) => pool.id,
        }
    }

    pub(crate) fn address(&self) -> &str {
        match self {
            Self::Balancer(pool) => &pool.address,
            Self::Stableswap(pool) => &pool.address,
        }
    }

    pub(crate) fn denoms(&self) -> Vec<&str> {
        match self {
            Self::Balancer(pool) => pool
                .pool_assets
                .iter()
                .map(|a| a.token.denom.as_str())
                .collect(),
            Self::Stableswap(pool) => pool
                .pool_liquidity
                .iter()
                .map(|c| c.denom.as_str())
                .collect(),
        }
    }

    pub(crate) fn spot(&self, quote: &str, base: &str) -> Result<LegacyDec> {
        let observation = self.observe(quote, base)?;
        if let Some(error) = observation.error {
            bail!(error);
        }
        Ok(observation.price)
    }

    pub(crate) fn observe(&self, quote: &str, base: &str) -> Result<Observation> {
        let price = match self {
            Self::Balancer(pool) => {
                let (q, qw) = pool.asset(quote)?;
                let (b, bw) = pool.asset(base)?;
                q.checked_quo(&b)?.checked_mul(&bw.checked_quo(&qw)?)?
            }
            Self::Stableswap(pool) => pool.spot(quote, base)?,
        };
        let maximum = Int::from_bigint(u128::MAX.into())?.to_legacy_dec();
        if price > maximum {
            return Ok(Observation {
                price: maximum,
                error: Some("spot price overflow"),
            });
        }
        if price.is_zero() {
            return Ok(Observation {
                price,
                error: Some("empty spot price"),
            });
        }
        ensure!(price.is_positive(), "negative spot price");
        // osmomath.SigFigRound uses eight decimal places with extra leading
        // zeros below 0.1. Match its intermediate SDK banker's rounding.
        let mut scaled = price;
        let tenth: LegacyDec = "0.1".parse()?;
        let mut factor = Int::from_u64(100_000_000);
        for _ in 0..18 {
            if scaled >= tenth {
                break;
            }
            scaled = scaled.checked_mul_int64(10)?;
            factor = factor.checked_mul_raw(10)?;
        }
        let rounded = scaled.checked_mul_int64(100_000_000)?.round_int()?;
        Ok(Observation {
            price: rounded.to_legacy_dec().checked_quo_int(&factor)?,
            error: None,
        })
    }
}

fn settle<'a>(
    tokens: impl ExactSizeIterator<Item = &'a mut Coin>,
    input: &str,
    output: &str,
    trade: &GammQuote,
) -> Result<()> {
    ensure!(
        (2..=MAX_ASSETS).contains(&tokens.len()),
        "invalid GAMM asset count"
    );
    ensure!(input != output, "identical swap denominations");
    let mut previous = None;
    let mut updated = 0;
    for token in tokens {
        ensure!(
            previous.is_none_or(|d: &str| d < token.denom.as_str()),
            "expected sorted distinct GAMM assets"
        );
        previous = Some(token.denom.as_str());
        let reserve = positive(&token.amount)?;
        let new = if token.denom == input {
            reserve.checked_add(&trade.input.net)?
        } else if token.denom == output {
            reserve.checked_sub(&trade.output)?
        } else {
            continue;
        };
        ensure!(new.is_positive(), "swap depleted a reserve");
        token.amount = new.to_string();
        updated += 1;
    }
    ensure!(updated == 2, "missing GAMM reserve");
    Ok(())
}

impl Stableswap {
    // Go validates the sorted balances after adding the full input and
    // before paying out the output. It compares integer quotients.
    fn validate_input(&self, input: &str, trade: &GammQuote) -> Result<()> {
        ensure!(
            (2..=MAX_ASSETS).contains(&self.pool_liquidity.len()),
            "invalid Stableswap asset count"
        );
        ensure!(
            self.scaling_factors.len() == self.pool_liquidity.len(),
            "invalid scaling factor count"
        );
        let max = Int::from_bigint(10_u128.pow(34).into())?;
        for (coin, &factor) in self.pool_liquidity.iter().zip(&self.scaling_factors) {
            ensure!(i64::try_from(factor)? > 0, "invalid scaling factor");
            let mut amount = positive(&coin.amount)?;
            if coin.denom == input {
                amount = amount.checked_add(&trade.input.net)?;
            }
            let scaled = amount.checked_quo(&Int::from_u64(factor))?;
            ensure!(
                scaled.is_positive() && scaled <= max,
                super::NoQuote::ScaledLiquidity
            );
        }
        Ok(())
    }
}

pub(crate) fn update_gamm(
    store: &impl Store,
    changes: &mut Changes,
    id: u64,
    input: &str,
    output: &str,
    quote: &Estimate,
) -> Result<Gamm> {
    // Read the raw wire representation. The public projection formats
    // scaled decimals for display and must never be written back.
    let key = [&[2][..], &id.to_be_bytes()].concat();
    let raw = store.get("gamm", &key)?.context("missing GAMM record")?;
    let mut envelope = Any::decode(raw.as_slice())?;
    ensure!(envelope.encode_to_vec() == raw, "unsupported GAMM record");
    let pool = match (envelope.type_url.as_str(), quote) {
        (BALANCER, Estimate::Balancer(trade)) => {
            let mut pool = Balancer::decode(envelope.value.as_slice())?;
            ensure!(
                pool.encode_to_vec() == envelope.value
                    && pool.pool_params.smooth_weight_change.is_none(),
                "unsupported Balancer fields"
            );
            settle(
                pool.pool_assets.iter_mut().map(|a| &mut a.token),
                input,
                output,
                trade,
            )?;
            envelope.value = pool.encode_to_vec();
            Gamm::Balancer(pool)
        }
        (STABLESWAP, Estimate::Stableswap(trade)) => {
            let mut pool = Stableswap::decode(envelope.value.as_slice())?;
            ensure!(
                pool.encode_to_vec() == envelope.value
                    && pool.pool_params.smooth_weight_change.is_none(),
                "unsupported Stableswap fields"
            );
            pool.validate_input(input, trade)?;
            settle(pool.pool_liquidity.iter_mut(), input, output, trade)?;
            envelope.value = pool.encode_to_vec();
            Gamm::Stableswap(pool)
        }
        _ => bail!("quote does not match GAMM pool model"),
    };
    ensure!(pool.id() == id, "GAMM pool ID mismatch");
    changes.set("gamm", key, envelope.encode_to_vec());
    Ok(pool)
}
