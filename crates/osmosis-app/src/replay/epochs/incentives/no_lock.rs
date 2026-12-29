//! Fund concentrated pool incentives. Advance existing uptime accumulators
//! before installing a record starting exactly at this block's timestamp.

use super::*;
use crate::fees::LegacyDec;
use crate::replay::liquidity;

fn uptime(store: &impl Store, gauge: &Gauge, pool: u64) -> Result<i64> {
    let wanted = if gauge.to.denom == format!("no-lock/i/{pool}") {
        super::super::parameter::<String>(store, b"incentives/InternalUptime")?.parse()?
    } else {
        duration(&gauge.to.duration)?
    };
    let authorized: Vec<String> =
        super::super::parameter(store, b"concentratedliquidity/AuthorizedUptimes")?;
    let ns = if authorized.contains(&wanted.to_string()) {
        wanted
    } else {
        1
    };
    ensure!(
        authorized.contains(&ns.to_string()),
        "unsupported incentive uptime"
    );
    Ok(ns)
}

pub(super) fn distribute(
    store: &impl OrderedStore,
    changes: &mut Changes,
    gauge: Gauge,
    time: Time,
    day: i64,
) -> Result<()> {
    let pool = gauge.pool_id(store, duration(&gauge.to.duration)?)?;
    let uptime = uptime(store, &gauge, pool)?;
    let epochs = gauge.periods()?;
    let seconds = LegacyDec::from_int_with_prec(&Int::from_i64(day / 1_000_000), 3)?;
    let mut paid = CoinTotals::default();
    for (denom, remaining) in gauge.remaining()? {
        let value = remaining.checked_quo(&epochs)?;
        if !value.is_positive() {
            continue;
        }
        let rate = LegacyDec::from_int(&value).checked_quo_truncate(&seconds)?;
        ensure!(rate.is_positive(), "nonpositive daily emission rate");
        let mut delta = Changes::default();
        let terms = liquidity::Emission {
            pool,
            time,
            uptime,
            rate,
            denom: &denom,
            value: &value,
        };
        terms.create(&changes.overlay(store), &mut delta)?;
        changes.extend(delta);
        paid.add(denom, value)?;
    }
    gauge.finish(paid, changes)
}
