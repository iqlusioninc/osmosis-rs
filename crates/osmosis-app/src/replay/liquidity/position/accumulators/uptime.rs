//! v33 settles each uptime independently. Rounding after combining buckets
//! can overpay the owner. Redistribution uses the original scaled integers.

use super::*;
use crate::replay::liquidity::advance_uptimes;

#[derive(Default)]
pub(in crate::replay::liquidity::position) struct Incentives {
    pub(in crate::replay::liquidity::position) collected: Vec<(String, Int)>,
    pub(in crate::replay::liquidity::position) forfeited: Vec<(String, Int)>,
}

// On withdrawal the pool has already lost the old shares by the time Go
// redeposits. Here the pool is still the pre-withdrawal snapshot. Subtract
// those shares exactly once, before adding any replacement position.
pub(super) fn redeposit(
    pool: &Concentrated,
    own: &LegacyDec,
    scaled: &[(String, Int)],
) -> Result<Vec<DecCoin>> {
    let active = decimal(pool.current_tick_liquidity.as_bytes())?;
    let recipients = active.checked_sub(own)?;
    ensure!(
        recipients >= LegacyDec::one(),
        "community pool forfeiture unsupported"
    );
    let mut increment = Vec::with_capacity(scaled.len());
    for (denom, units) in scaled {
        let growth = LegacyDec::from_int(units).checked_quo_truncate(&recipients)?;
        if !growth.is_zero() {
            increment.push(DecCoin::new(denom, growth));
        }
    }
    Ok(increment)
}

pub(super) fn active_shares(pool: &Concentrated, pos: &Position) -> Result<LegacyDec> {
    if (pos.lower..pos.upper).contains(&pool.current_tick) {
        decimal(&pos.liquidity)
    } else {
        Ok(LegacyDec::zero())
    }
}

pub(in crate::replay::liquidity::position) fn incentives_for_position(
    store: &impl OrderedStore,
    changes: &mut Changes,
    pos: &Position,
    pool: &mut Concentrated,
    now: Time,
) -> Result<Incentives> {
    ensure!(
        decimal(&pos.liquidity)?.is_positive(),
        "invalid incentive shares"
    );
    let current = advance_uptimes(store, changes, pool, now)?;
    let age = age(now, time(&pos.joined)?)?;
    let scale = Growth::Uptime.scale(store, pool.id)?;
    let ticks = Outside::read(store, pos, pool)?;
    let mut result = Incentives::default();
    let mut own = LegacyDec::zero();
    for (i, value) in current.iter().enumerate() {
        let kind = Kind::Uptime(i);
        let key = kind.key(pos);
        let Some(raw) = store.get(STORE, &key)? else {
            continue;
        };
        let mut record: Record = decode(&raw)?;
        ensure!(record.shares == pos.liquidity, "wrong position shares");
        ensure!(
            record.options == kind.options(),
            "unsupported uptime options"
        );
        if i == 0 {
            // Go takes self-liquidity from the first accumulator only.
            own = active_shares(pool, pos)?;
        }
        let outside = ticks.growth(kind, value)?;
        let (mut inside, earned) = record.rewards(value, &outside)?;
        let (scaled, _) = coins::truncate(&earned, |d, n| (d.to_owned(), n))?;
        let amounts = scale_down(&scaled, &scale)?;
        if age >= DURATIONS[i] {
            result.collected.extend(amounts);
        } else if !scaled.is_empty() {
            result.forfeited.extend(amounts);
            let increment = redeposit(pool, &own, &scaled)?;
            let global_key = format!("accum||acc||{}", kind.name(pool.id)).into_bytes();
            let mut global: Accumulator = decode(&read(store, STORE, &global_key)?)?;
            global.value = encode(&coins::add(value, &increment)?);
            changes.set(STORE, global_key, global.encode_to_vec());
            // The claimant cannot earn its own forfeiture on the next call.
            if own.is_positive() {
                inside = coins::add(&inside, &increment)?;
            }
        }
        record.initial = encode(&inside);
        record.earned.clear();
        changes.set(STORE, key, record.encode_to_vec());
    }
    Ok(result)
}
