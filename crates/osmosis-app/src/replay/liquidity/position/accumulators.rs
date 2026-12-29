//! Initialize and settle v33 growth intervals for a position. The old
//! uptime records survive with zero shares. A spread claim at zero shares
//! deletes its record. Reinitializing an empty tick resets its outside growth.

mod uptime;
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::base::v1beta1::DecCoin as RawCoin;
use cosmos_sdk_coins::{self as coins, DecCoin};
use prost::Message;
pub(super) use uptime::incentives_for_position;

use super::super::{
    Accumulator, Changes, Concentrated, Growth, Int, OrderedStore, STORE, Store, Tick, Time, age,
    decimal, decode, encode,
    incentives::{self, DURATIONS, UPTIMES},
    parse, tick_key, time,
};
use super::{LegacyDec, Position, balances, read};

#[derive(Clone, Message)]
struct Record {
    #[prost(bytes, tag = "1")]
    shares: Vec<u8>,
    #[prost(message, repeated, tag = "2")]
    initial: Vec<RawCoin>,
    #[prost(message, repeated, tag = "3")]
    earned: Vec<RawCoin>,
    #[prost(bytes, optional, tag = "4")]
    options: Option<Vec<u8>>,
}

#[derive(Clone, Copy)]
enum Kind {
    Uptime(usize),
    Spread,
}

impl Kind {
    fn options(self) -> Option<Vec<u8>> {
        match self {
            Self::Uptime(_) => Some(Vec::new()),
            Self::Spread => None,
        }
    }

    fn name(self, pool: u64) -> String {
        match self {
            Self::Uptime(i) => format!("\x0c/{pool}/{i}"),
            Self::Spread => format!("\x0b/{pool}"),
        }
    }

    fn key(self, pos: &Position) -> Vec<u8> {
        let prefix = match self {
            Self::Uptime(_) => "\x08",
            Self::Spread => "\x0a|",
        };
        format!("accum||pos||{}||{prefix}{}", self.name(pos.pool), pos.id).into_bytes()
    }
}

impl Record {
    // The interval itself may be negative. Growth since the previous
    // claim must be nonnegative for every denomination.
    fn rewards(
        &self,
        global: &[DecCoin],
        outside: &[DecCoin],
    ) -> Result<(Vec<DecCoin>, Vec<DecCoin>)> {
        let (inside, _) = coins::safe_sub(global, outside)?;
        let (growth, negative) = coins::safe_sub(&inside, &parse(&self.initial)?)?;
        ensure!(!negative, "negative reward growth");
        let earned = coins::add(
            &parse(&self.earned)?,
            &coins::mul(&growth, &decimal(&self.shares)?)?,
        )?;
        Ok((inside, earned))
    }
}

// Reading outside growth from the far side of a tick complements the
// stored value. A withdrawal does not cross a tick or persist that flip.
fn growth(raw: &[RawCoin], global: &[DecCoin], flip: bool) -> Result<Vec<DecCoin>> {
    let value = parse(raw)?;
    if !flip {
        return Ok(value);
    }
    let (opposite, negative) = coins::safe_sub(global, &value)?;
    ensure!(!negative, "tick growth exceeds global rewards");
    Ok(opposite)
}

// A claim uses the same two ticks for all six uptime intervals.
struct Outside {
    lower: Tick,
    upper: Tick,
    below: bool,
    above: bool,
}

impl Outside {
    fn read(store: &impl Store, pos: &Position, pool: &Concentrated) -> Result<Self> {
        ensure!(pos.lower < pos.upper, "invalid reward claim range");
        let liquidity = decimal(&pos.liquidity)?;
        let boundary = |index| -> Result<Tick> {
            let tick: Tick = decode(&read(store, STORE, &tick_key(pool.id, index))?)?;
            ensure!(
                decimal(&tick.gross)? >= liquidity,
                "position exceeds tick liquidity"
            );
            Ok(tick)
        };
        Ok(Self {
            lower: boundary(pos.lower)?,
            upper: boundary(pos.upper)?,
            below: pool.current_tick < pos.lower,
            above: pool.current_tick >= pos.upper,
        })
    }

    fn growth(&self, kind: Kind, global: &[DecCoin]) -> Result<Vec<DecCoin>> {
        let boundary = |tick: &Tick, flip| {
            let raw = match kind {
                Kind::Spread => &tick.spread,
                Kind::Uptime(i) => {
                    &tick
                        .uptimes
                        .values
                        .get(i)
                        .context("missing tick uptime")?
                        .value
                }
            };
            growth(raw, global, flip)
        };
        Ok(coins::add(
            &boundary(&self.lower, self.below)?,
            &boundary(&self.upper, self.above)?,
        )?)
    }
}

// Unscaled pools redistribute fractional spread rewards over the
// shares left when the claim completes. A full exit already removed
// the position's shares at that point. Migrated pools discard dust.
fn redistribute(
    value: &mut Vec<DecCoin>,
    scale: &Int,
    shares: &LegacyDec,
    dust: &[DecCoin],
) -> Result<bool> {
    if *scale != Int::from_u64(1) || shares.is_zero() || dust.is_empty() {
        return Ok(false);
    }
    *value = coins::add(value, &coins::quo_truncate(dust, shares)?)?;
    Ok(true)
}

fn scale_down(scaled: &[(String, Int)], scale: &Int) -> Result<Vec<(String, Int)>> {
    let mut payout = Vec::with_capacity(scaled.len());
    for (denom, units) in scaled {
        ensure!(units.is_positive(), "negative accumulated rewards");
        let amount = units.checked_quo(scale)?;
        if !amount.is_zero() {
            payout.push((denom.clone(), amount));
        }
    }
    Ok(payout)
}

pub(super) fn collect(
    store: &impl Store,
    changes: &mut Changes,
    pos: &Position,
    pool: &Concentrated,
) -> Result<Vec<(String, Int)>> {
    let kind = Kind::Spread;
    let key = format!("accum||acc||{}", kind.name(pool.id)).into_bytes();
    let mut global: Accumulator = decode(&read(store, STORE, &key)?)?;
    let shares = decimal(&global.shares)?;
    let pos_key = kind.key(pos);
    let mut record: Record = decode(&read(store, STORE, &pos_key)?)?;
    ensure!(record.options.is_none(), "unsupported spread options");
    ensure!(record.shares == pos.liquidity, "wrong position shares");
    let own = decimal(&record.shares)?;
    ensure!(own.is_positive() && own <= shares, "invalid spread shares");
    let mut value = parse(&global.value)?;
    let outside = Outside::read(store, pos, pool)?.growth(kind, &value)?;
    let (inside, earned) = record.rewards(&value, &outside)?;
    record.initial = encode(&inside);
    record.earned.clear();
    let (scaled, dust) = coins::truncate(&earned, |d, n| (d.to_owned(), n))?;
    let scale = Growth::Spread.scale(store, pool.id)?;
    let payout = scale_down(&scaled, &scale)?;
    changes.set(STORE, pos_key, record.encode_to_vec());
    if redistribute(&mut value, &scale, &shares, &dust)? {
        global.value = encode(&value);
        changes.set(STORE, key, global.encode_to_vec());
    }
    Ok(payout)
}

struct Boundary {
    key: Vec<u8>,
    tick: Tick,
    reset: bool,
    lower: bool,
}

impl Boundary {
    fn update(
        store: &impl Store,
        old: Option<&Position>,
        new: Option<&Position>,
        lower: bool,
    ) -> Result<Self> {
        let position = old.or(new).context("missing position change")?;
        let index = if lower {
            position.lower
        } else {
            position.upper
        };
        let key = tick_key(position.pool, index).to_vec();
        let mut tick: Tick = match store.get(STORE, &key)? {
            Some(raw) => decode(&raw)?,
            None => {
                ensure!(old.is_none(), "missing tick for existing position");
                Tick {
                    gross: b"0".to_vec(),
                    net: b"0".to_vec(),
                    uptimes: super::super::Trackers {
                        values: vec![Default::default(); UPTIMES],
                    },
                    ..Default::default()
                }
            }
        };
        ensure!(tick.uptimes.values.len() == UPTIMES, "wrong uptime count");
        let before = old
            .map(|position| decimal(&position.liquidity))
            .transpose()?
            .unwrap_or_else(LegacyDec::zero);
        let after = new
            .map(|position| decimal(&position.liquidity))
            .transpose()?
            .unwrap_or_else(LegacyDec::zero);
        let remaining = decimal(&tick.gross)?.checked_sub(&before)?;
        ensure!(!remaining.is_negative(), "position exceeds tick liquidity");
        let net = decimal(&tick.net)?;
        let rest = if lower {
            net.checked_sub(&before)?
        } else {
            net.checked_add(&before)?
        };
        ensure!(rest.abs() <= remaining, "inconsistent net tick liquidity");
        tick.gross = remaining.checked_add(&after)?.marshal();
        tick.net = if lower {
            rest.checked_add(&after)?
        } else {
            rest.checked_sub(&after)?
        }
        .marshal();
        Ok(Self {
            key,
            tick,
            reset: remaining.is_zero(),
            lower,
        })
    }

    fn outside(&mut self, kind: Kind) -> &mut Vec<RawCoin> {
        match kind {
            Kind::Uptime(i) => &mut self.tick.uptimes.values[i].value,
            Kind::Spread => &mut self.tick.spread,
        }
    }

    fn reopen(&mut self, kind: Kind, global: &[DecCoin], flip: bool) -> Result<Vec<DecCoin>> {
        if self.reset {
            // A new tick starts at global growth if the pool has reached
            // it. For the lower bound flip means below, for the upper
            // bound it means at or above.
            let fresh = if self.lower != flip {
                encode(global)
            } else {
                Vec::new()
            };
            *self.outside(kind) = fresh;
        }
        growth(self.outside(kind), global, flip)
    }
}

struct Bounds {
    lower: Boundary,
    upper: Boundary,
}

impl Bounds {
    fn update(
        store: &impl Store,
        before: Option<&Position>,
        after: Option<&Position>,
    ) -> Result<Self> {
        Ok(Self {
            lower: Boundary::update(store, before, after, true)?,
            upper: Boundary::update(store, before, after, false)?,
        })
    }

    // New ranges start with the inside value after all emissions
    // up to the join time. Only previously empty ticks reset their growth.
    fn initialize(
        &mut self,
        store: &impl Store,
        changes: &mut Changes,
        kind: Kind,
        after: &Position,
        current_tick: i64,
        value: &[DecCoin],
    ) -> Result<()> {
        let next_key = kind.key(after);
        ensure!(
            store.get(STORE, &next_key)?.is_none(),
            "position accumulator already exists"
        );
        let outside = coins::add(
            &self.lower.reopen(kind, value, current_tick < after.lower)?,
            &self
                .upper
                .reopen(kind, value, current_tick >= after.upper)?,
        )?;
        let (initial, _) = coins::safe_sub(value, &outside)?;
        let next = Record {
            shares: after.liquidity.clone(),
            initial: encode(&initial),
            earned: Vec::new(),
            options: kind.options(),
        };
        changes.set(STORE, next_key, next.encode_to_vec());
        Ok(())
    }

    fn save(self, changes: &mut Changes, closing: bool) {
        for boundary in [self.lower, self.upper] {
            if closing && boundary.reset {
                changes.remove(STORE, boundary.key);
            } else {
                changes.set(STORE, boundary.key, boundary.tick.encode_to_vec());
            }
        }
    }
}

pub(super) fn open(
    store: &impl OrderedStore,
    changes: &mut Changes,
    pool: &Concentrated,
    now: Time,
    after: &Position,
) -> Result<()> {
    let mut bounds = Bounds::update(store, None, Some(after))?;
    let scale = Growth::Uptime.scale(store, pool.id)?;
    let emitted = incentives::accrue(store, changes, pool, now, &scale)?;
    let fresh = decimal(&after.liquidity)?;
    let mut initialize = |kind: Kind, rewards: &[DecCoin]| -> Result<()> {
        let key = format!("accum||acc||{}", kind.name(pool.id)).into_bytes();
        let mut global: Accumulator = decode(&read(store, STORE, &key)?)?;
        let shares = decimal(&global.shares)?;
        ensure!(!shares.is_negative(), "negative accumulator shares");
        let value = coins::add(&parse(&global.value)?, rewards)?;
        bounds.initialize(store, changes, kind, after, pool.current_tick, &value)?;
        global.shares = shares.checked_add(&fresh)?.marshal();
        global.value = encode(&value);
        changes.set(STORE, key, global.encode_to_vec());
        Ok(())
    };
    for (index, rewards) in emitted.iter().enumerate() {
        initialize(Kind::Uptime(index), rewards)
            .with_context(|| format!("uptime accumulator {index}"))?;
    }
    initialize(Kind::Spread, &[])?;
    bounds.save(changes, false);
    Ok(())
}

struct Replacement<'a> {
    pool: &'a Concentrated,
    before: &'a Position,
    after: Option<&'a Position>,
    bounds: Bounds,
    age: i64,
    uptime_scale: Int,
    spread_scale: Int,
}

impl Replacement<'_> {
    fn settle(
        &mut self,
        store: &impl Store,
        changes: &mut Changes,
        kind: Kind,
        emitted: &[DecCoin],
    ) -> Result<()> {
        let key = format!("accum||acc||{}", kind.name(self.pool.id)).into_bytes();
        let mut global: Accumulator = decode(&read(store, STORE, &key)?)?;
        let old_key = kind.key(self.before);
        let mut prior: Record = decode(&read(store, STORE, &old_key)?)?;
        ensure!(
            prior.shares == self.before.liquidity,
            "wrong position shares"
        );
        ensure!(
            prior.options == kind.options(),
            "unsupported position options"
        );

        let old = decimal(&prior.shares)?;
        let remaining = decimal(&global.shares)?.checked_sub(&old)?;
        ensure!(!remaining.is_negative(), "insufficient accumulator shares");
        let mut value = coins::add(&parse(&global.value)?, emitted)?;
        let outside = coins::add(
            &growth(
                self.bounds.lower.outside(kind),
                &value,
                self.pool.current_tick < self.before.lower,
            )?,
            &growth(
                self.bounds.upper.outside(kind),
                &value,
                self.pool.current_tick >= self.before.upper,
            )?,
        )?;
        let (mut inside, earned) = prior.rewards(&value, &outside)?;
        let retained = self.after.filter(|next| next.id == self.before.id);
        if retained.is_some() && matches!(kind, Kind::Spread) {
            // UpdatePosition debits shares, carrying the full decimal
            // earnings forward. Only a full withdrawal claims spread.
            prior.earned = encode(&earned);
        } else {
            let (scaled, dust) = coins::truncate(&earned, |d, n| (d.to_owned(), n))?;
            if matches!(kind, Kind::Uptime(i) if self.age < DURATIONS[i]) && !scaled.is_empty() {
                let own = uptime::active_shares(self.pool, self.before)?;
                let increment = uptime::redeposit(self.pool, &own, &scaled)?;
                value = coins::add(&value, &increment)?;
                if retained.is_some() && own.is_positive() {
                    // The remaining shares cannot earn this forfeiture.
                    inside = coins::add(&inside, &increment)?;
                }
            } else {
                self.pay(store, changes, kind, &scaled)?;
            }
            if matches!(kind, Kind::Spread) {
                redistribute(&mut value, &self.spread_scale, &remaining, &dust)?;
            }
            prior.earned.clear();
        }

        if matches!(kind, Kind::Spread) && retained.is_none() {
            changes.remove(STORE, old_key);
        } else {
            prior.shares = retained.map_or_else(|| b"0".to_vec(), |p| p.liquidity.clone());
            prior.initial = encode(&inside);
            changes.set(STORE, old_key, prior.encode_to_vec());
        }

        global.shares = if let Some(after) = self.after {
            if retained.is_none() {
                self.bounds.initialize(
                    store,
                    changes,
                    kind,
                    after,
                    self.pool.current_tick,
                    &value,
                )?;
            }
            remaining
                .checked_add(&decimal(&after.liquidity)?)?
                .marshal()
        } else {
            remaining.marshal()
        };
        global.value = encode(&value);
        changes.set(STORE, key, global.encode_to_vec());
        Ok(())
    }

    fn pay(
        &self,
        store: &impl Store,
        changes: &mut Changes,
        kind: Kind,
        scaled: &[(String, Int)],
    ) -> Result<()> {
        let (address, scale) = match kind {
            Kind::Uptime(_) => (&self.pool.incentives_address, &self.uptime_scale),
            Kind::Spread => (&self.pool.spread_rewards_address, &self.spread_scale),
        };
        let from = balances::address(address)?;
        let to = balances::address(&self.before.owner)?;
        for (denom, amount) in scale_down(scaled, scale)? {
            super::check_payout(store, &denom)?;
            balances::transfer(store, changes, &from, &to, &denom, &amount)?;
        }
        Ok(())
    }
}

// After is absent for an exit, has the same ID for a reduction, and
// has a new ID for MsgAddToPosition's full withdrawal and reopen.
pub(super) fn withdraw(
    store: &impl OrderedStore,
    changes: &mut Changes,
    pool: &Concentrated,
    now: Time,
    before: &Position,
    after: Option<&Position>,
) -> Result<()> {
    let mut position = Replacement {
        pool,
        before,
        after,
        uptime_scale: Growth::Uptime.scale(store, pool.id)?,
        spread_scale: Growth::Spread.scale(store, pool.id)?,
        age: age(now, time(&before.joined)?)?,
        bounds: Bounds::update(store, Some(before), after)?,
    };
    let emitted = incentives::accrue(store, changes, pool, now, &position.uptime_scale)?;
    for (index, rewards) in emitted.iter().enumerate() {
        position
            .settle(store, changes, Kind::Uptime(index), rewards)
            .with_context(|| format!("uptime accumulator {index}"))?;
    }
    position.settle(store, changes, Kind::Spread, &[])?;
    position.bounds.save(changes, after.is_none());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fees::LegacyDec;

    struct Empty;

    impl Store for Empty {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[test]
    fn a_new_tick_records_growth_only_when_the_pool_has_reached_it() -> Result<()> {
        let global = [DecCoin::new("uosmo", LegacyDec::new(9))];
        for lower in [false, true] {
            for reached in [false, true] {
                let mut bound = Boundary {
                    key: Vec::new(),
                    tick: Tick::default(),
                    reset: true,
                    lower,
                };
                let outside = bound.reopen(Kind::Spread, &global, lower != reached)?;
                assert_eq!(outside.is_empty(), !lower);
                assert_eq!(bound.tick.spread.is_empty(), !reached);

                // An existing boundary keeps its stored value and only
                // flips the growth used for this position.
                bound.reset = false;
                let outside = bound.reopen(Kind::Spread, &global, lower == reached)?;
                assert_eq!(outside.is_empty(), lower);
                assert_eq!(bound.tick.spread.is_empty(), !reached);
            }
        }
        Ok(())
    }

    #[test]
    fn partial_exit_settles_incentives_on_old_shares_and_excludes_its_remainder() -> Result<()> {
        let pool = Concentrated {
            id: 1,
            incentives_address: "osmo1y2x6q7x762e2mpqhe26cr889mkl633mh3p9dg0".into(),
            current_tick_liquidity: "5000000000000000000".into(),
            ..Default::default()
        };
        let before = Position {
            id: 5,
            owner: "osmo13zmr33tfjq2z2hjxj23pruj2es85tcy5tqm4uy".into(),
            pool: pool.id,
            lower: -1,
            upper: 1,
            liquidity: LegacyDec::new(3).marshal(),
            ..Default::default()
        };
        let after = Position {
            liquidity: LegacyDec::one().marshal(),
            ..before.clone()
        };
        let boundary = |lower| {
            let mut tick = Tick::default();
            tick.uptimes.values = vec![Default::default(); UPTIMES];
            Boundary {
                key: Vec::new(),
                tick,
                reset: false,
                lower,
            }
        };
        let kind = Kind::Uptime(2);
        let key = format!("accum||acc||{}", kind.name(pool.id)).into_bytes();
        let mut input = Changes::default();
        let mut bank_key = balances::prefix(&balances::address(&pool.incentives_address)?)?;
        bank_key.extend_from_slice(b"uosmo");
        input.set("bank", bank_key, b"6".to_vec());
        let global = Accumulator {
            value: encode(&[DecCoin::new("uosmo", LegacyDec::new(2))]),
            shares: LegacyDec::new(5).marshal(),
        };
        input.set(STORE, key.clone(), global.encode_to_vec());
        let prior = Record {
            shares: before.liquidity.clone(),
            options: kind.options(),
            ..Default::default()
        };
        input.set(STORE, kind.key(&before), prior.encode_to_vec());
        let base = input.overlay(&Empty);

        // The three original shares earned six coins. An early exit
        // redistributes all six over the two shares held by other owners.
        for (age, paid, growth) in [(DURATIONS[2] - 1, 0, 5), (DURATIONS[2], 6, 2)] {
            let mut reduction = Replacement {
                pool: &pool,
                before: &before,
                after: Some(&after),
                bounds: Bounds {
                    lower: boundary(true),
                    upper: boundary(false),
                },
                age,
                uptime_scale: Int::from_u64(1),
                spread_scale: Int::from_u64(1),
            };
            let mut changes = Changes::default();
            reduction.settle(&base, &mut changes, kind, &[])?;
            let state = changes.overlay(&base);
            let global: Accumulator = decode(&read(&state, STORE, &key)?)?;
            let kept: Record = decode(&read(&state, STORE, &kind.key(&before))?)?;
            assert_eq!(
                balances::balance(&state, &before.owner, "uosmo")?,
                Int::from_u64(paid)
            );
            assert_eq!(decimal(&global.shares)?, LegacyDec::new(3));
            assert_eq!(kept.shares, after.liquidity);
            assert_eq!(kept.initial, global.value);
            assert_eq!(parse(&global.value)?[0].amount, LegacyDec::new(growth));
            assert!(kept.rewards(&parse(&global.value)?, &[])?.1.is_empty());
        }
        Ok(())
    }

    #[test]
    fn closing_redistributes_unscaled_dust_only_to_remaining_shares() -> Result<()> {
        let owner = "osmo1y2x6q7x762e2mpqhe26cr889mkl633mh3p9dg0";
        let pool = Concentrated {
            id: 1,
            spread_rewards_address: owner.into(),
            ..Default::default()
        };
        let old = Position {
            id: 5,
            owner: owner.into(),
            pool: pool.id,
            lower: -1,
            upper: 1,
            liquidity: LegacyDec::one().marshal(),
            ..Default::default()
        };
        let boundary = |lower| Boundary {
            key: Vec::new(),
            tick: Tick::default(),
            reset: false,
            lower,
        };
        let key = format!("accum||acc||{}", Kind::Spread.name(pool.id)).into_bytes();
        for (total, scale, expected) in [(3, 1, "0.3"), (3, 10, "0"), (1, 1, "0")] {
            let mut input = Changes::default();
            let global = Accumulator {
                value: Vec::new(),
                shares: LegacyDec::new(total).marshal(),
            };
            input.set(STORE, key.clone(), global.encode_to_vec());
            let prior = Record {
                shares: old.liquidity.clone(),
                earned: encode(&[DecCoin::new("uosmo", LegacyDec::from_str_go("0.6")?)]),
                ..Default::default()
            };
            input.set(STORE, Kind::Spread.key(&old), prior.encode_to_vec());
            let mut close = Replacement {
                pool: &pool,
                before: &old,
                after: None,
                bounds: Bounds {
                    lower: boundary(true),
                    upper: boundary(false),
                },
                age: 0,
                uptime_scale: Int::from_u64(1),
                spread_scale: Int::from_u64(scale),
            };
            let base = input.overlay(&Empty);
            let mut updates = Changes::default();
            close.settle(&base, &mut updates, Kind::Spread, &[])?;
            let state = updates.overlay(&base);
            let revised: Accumulator = decode(&read(&state, STORE, &key)?)?;
            let growth = parse(&revised.value)?;
            assert_eq!(
                growth
                    .first()
                    .map_or_else(LegacyDec::zero, |coin| coin.amount.clone()),
                LegacyDec::from_str_go(expected)?
            );
            assert_eq!(decimal(&revised.shares)?, LegacyDec::new(total - 1));
            assert!(state.get(STORE, &Kind::Spread.key(&old))?.is_none());
        }
        Ok(())
    }
}
