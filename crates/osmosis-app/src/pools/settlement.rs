//! Execution of fixed-weight Balancer pools.

use anyhow::{Context as _, Result, ensure};
use osmosis_state::{Changes, Store};
use prost::Message as _;

use super::{Any, BALANCER, Balancer, GammQuote, positive};
use crate::fees::{Int, LegacyDec};

// x/gamm/types.MaxNumOfAssetsInPool. EndBlock handles at most 28 pairs.
const MAX_ASSETS: usize = 8;

impl Balancer {
    pub(crate) fn spot(&self, quote: &str, base: &str) -> Result<LegacyDec> {
        let (q, qw) = self.asset(quote)?;
        let (b, bw) = self.asset(base)?;
        let price = q.checked_quo(&b)?.checked_mul(&bw.checked_quo(&qw)?)?;
        ensure!(price > LegacyDec::zero(), "empty spot price");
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
        Ok(rounded.to_legacy_dec().checked_quo_int(&factor)?)
    }
}

pub(crate) fn update_balancer(
    store: &impl Store,
    changes: &mut Changes,
    id: u64,
    input: &str,
    output: &str,
    trade: &GammQuote,
) -> Result<Balancer> {
    // Read the raw wire representation. The public projection formats
    // scaled decimals for display and must never be written back.
    let key = [&[2][..], &id.to_be_bytes()].concat();
    let raw = store
        .get("gamm", &key)?
        .context("missing Balancer record")?;
    let mut envelope = Any::decode(raw.as_slice())?;
    ensure!(
        envelope.type_url == BALANCER && envelope.encode_to_vec() == raw,
        "unsupported GAMM record"
    );
    let mut pool = Balancer::decode(envelope.value.as_slice())?;
    ensure!(
        pool.id == id && pool.encode_to_vec() == envelope.value,
        "unsupported Balancer fields"
    );
    ensure!(
        (2..=MAX_ASSETS).contains(&pool.pool_assets.len()),
        "invalid Balancer asset count"
    );
    ensure!(
        pool.pool_assets
            .windows(2)
            .all(|pair| pair[0].token.denom < pair[1].token.denom),
        "expected sorted distinct Balancer assets"
    );
    ensure!(input != output, "identical swap denominations");
    let mut updated = 0;
    for asset in &mut pool.pool_assets {
        let reserve = positive(&asset.token.amount)?;
        let new = if asset.token.denom == input {
            reserve.checked_add(&trade.input.net)?
        } else if asset.token.denom == output {
            reserve.checked_sub(&trade.output)?
        } else {
            continue;
        };
        ensure!(new.is_positive(), "swap depleted a reserve");
        asset.token.amount = new.to_string();
        updated += 1;
    }
    ensure!(updated == 2, "missing Balancer reserve");
    envelope.value = pool.encode_to_vec();
    changes.set("gamm", key, envelope.encode_to_vec());
    Ok(pool)
}
