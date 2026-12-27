//! Read-only v33 concentrated liquidity quotes, including pool manager fees.
//!
//! Only complete single-pool fills are returned. Crossing a tick changes
//! the active liquidity for the next step. It never mutates the store.

mod math;
mod tick;

use anyhow::{Result, bail, ensure};
use num_bigint::{BigInt, BigUint};
use num_integer::Integer as _;
use num_traits::{One as _, Zero as _};
use osmosis_state::OrderedStore;

use crate::fixed::DEC;
use crate::{
    fees::{self, Int, LegacyDec},
    pools::{self, Concentrated},
};
use math::{Bucket, MAX_TICK, MIN_TICK, tick_at, tick_sqrt};
use tick::Tick;

const STORE: &str = "concentratedliquidity";
// Limit local and remote work per quote. This is a client limit.
const MAX_STEPS: u32 = 256;
// swapNoProgressLimit in x/concentrated-liquidity/swaps.go.
const NO_PROGRESS_LIMIT: u32 = 100;

/// Which side of a swap the caller specifies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Spend this many gross input units.
    ExactIn,
    /// Receive this many output units.
    ExactOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Decreasing,
    Increasing,
}

/// Amounts and final pool state for a full single-pool swap.
#[derive(Debug)]
pub struct Quote {
    /// Gross, net and taker fee in input units. Net includes the pool spread.
    pub input: fees::Quote,
    /// Amount received in output units.
    pub output: Int,
    /// Spread charged across all steps, in input units before integer rounding.
    pub spread: LegacyDec,
    /// New current tick. At a boundary this depends on the direction.
    pub tick: i64,
    /// New square root price, expressed in 10^-36 units.
    pub sqrt_price: BigUint,
    /// Active liquidity after the last swap step.
    pub liquidity: LegacyDec,
    /// Number of initialized ticks crossed, including empty ranges.
    pub ticks_crossed: u32,
}

impl Quote {
    /// New square root price with the full 36 decimal places.
    pub fn sqrt_price_decimal(&self) -> String {
        let mut value = format!("{:0>37}", self.sqrt_price);
        value.insert(value.len() - 36, '.');
        value
    }
}

fn unsigned(value: &str, name: &str) -> Result<BigUint> {
    ensure!(
        (1..=96).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit()),
        "invalid {name}"
    );
    ensure!(
        value.len() == 1 || !value.starts_with('0'),
        "noncanonical {name}"
    );
    Ok(value.parse()?)
}

fn decimal(value: &BigUint) -> Result<LegacyDec> {
    Ok(LegacyDec::from_bigint_with_prec(
        &BigInt::from(value.clone()),
        18,
    )?)
}

fn units(value: &Int) -> Result<BigUint> {
    ensure!(value.is_positive(), "amount must be positive");
    Ok(value.as_bigint().magnitude() * &*DEC)
}

struct Swap {
    direction: Direction,
    liquidity: BigUint,
    price: BigUint,
    tick: i64,
    fee: BigUint,
    remaining: BigUint,
    calculated: BigUint,
    spread: BigUint,
    ticks_crossed: u32,
}

impl Swap {
    fn new(pool: &Concentrated, direction: Direction, remaining: BigUint) -> Result<Self> {
        let liquidity = unsigned(&pool.current_tick_liquidity, "liquidity")?;
        let price = unsigned(&pool.current_sqrt_price, "sqrt price")?;
        let fee = unsigned(&pool.spread_factor, "spread factor")?;
        ensure!(pool.tick_spacing != 0, "zero tick spacing");
        ensure!(fee < *DEC, "spread factor must be below one");
        ensure!(
            (MIN_TICK - 1..=MAX_TICK).contains(&pool.current_tick),
            "tick outside supported price limits"
        );
        ensure!(
            price >= tick_sqrt(MIN_TICK)? && price <= tick_sqrt(MAX_TICK)?,
            "invalid pool price"
        );
        decimal(&liquidity)?;
        Ok(Self {
            direction,
            liquidity,
            price,
            tick: pool.current_tick,
            fee,
            remaining,
            calculated: BigUint::zero(),
            spread: BigUint::zero(),
            ticks_crossed: 0,
        })
    }

    fn run(&mut self, store: &impl OrderedStore, pool_id: u64, kind: Kind) -> Result<()> {
        let mut stalled = 0;
        let limit = tick_sqrt(match self.direction {
            Direction::Decreasing => MIN_TICK,
            Direction::Increasing => MAX_TICK,
        })?;
        for _ in 0..MAX_STEPS {
            if self.remaining <= BigUint::one() {
                return Ok(());
            }
            ensure!(
                self.price != limit,
                "reached the price limit before filling the order"
            );
            let next = Tick::next(store, pool_id, self.tick, self.direction)?;
            let boundary = tick_sqrt(next.index)?;
            let target = match self.direction {
                Direction::Decreasing => (&boundary).max(&limit),
                Direction::Increasing => (&boundary).min(&limit),
            };
            let step = Bucket {
                direction: self.direction,
                liquidity: &self.liquidity,
                price: &self.price,
                target,
                spread: &self.fee,
            }
            .swap(kind, &self.remaining)?;
            let no_progress = match kind {
                Kind::ExactIn => step.input.is_zero(),
                Kind::ExactOut => step.output.is_zero(),
            };
            if no_progress {
                stalled += 1;
                ensure!(
                    stalled <= NO_PROGRESS_LIMIT,
                    "too many steps without progress"
                );
            }
            let (spent, gained) = match kind {
                Kind::ExactIn => (step.input + &step.spread, step.output),
                Kind::ExactOut => (step.output, step.input + &step.spread),
            };
            ensure!(spent <= self.remaining, "step exceeded remaining amount");
            self.spread += step.spread;
            self.remaining -= spent;
            self.calculated += gained;
            if step.price == boundary {
                (self.tick, self.liquidity) = next.cross(&self.liquidity, self.direction)?;
                self.ticks_crossed += 1;
            } else if step.price != self.price {
                self.tick = tick_at(&step.price)?;
            } else {
                ensure!(self.remaining <= BigUint::one(), "swap made no progress");
            }
            self.price = step.price;
        }
        ensure!(
            self.remaining <= BigUint::one(),
            "quote exceeded {MAX_STEPS} swap steps"
        );
        Ok(())
    }
}

/// Estimate a full swap by a non-exempt sender using the directional taker
/// fee and the pool's spread factor. Amounts are in base units. Does not
/// include transaction fees or run hooks. Reads the same state for every step.
pub fn quote(
    store: &impl OrderedStore,
    pool_id: u64,
    token_in: &str,
    token_out: &str,
    amount: &Int,
    kind: Kind,
) -> Result<Quote> {
    ensure!(pool_id > 0, "pool ID must be positive");
    ensure!(amount.is_positive(), "amount must be positive");
    let pool = pools::concentrated(store, pool_id)?;
    let direction = if token_in == pool.token0 && token_out == pool.token1 {
        Direction::Decreasing
    } else if token_in == pool.token1 && token_out == pool.token0 {
        Direction::Increasing
    } else {
        bail!("pool {pool_id} does not trade {token_in} for {token_out}");
    };
    let rate = fees::trading_pair_fee(store, token_in, token_out)?;
    let input = match kind {
        Kind::ExactIn => Some(fees::exact_in(amount, &rate)?),
        Kind::ExactOut => None,
    };
    let specified = units(input.as_ref().map_or(amount, |fees| &fees.net))?;
    let mut swap = Swap::new(&pool, direction, specified)?;
    swap.run(store, pool_id, kind)?;
    let (input, output) = match input {
        Some(input) => {
            let output = Int::from_bigint((swap.calculated / &*DEC).into())?;
            (input, output)
        }
        None => {
            ensure!(swap.remaining.is_zero(), "partial exact-output fill");
            let net = Int::from_bigint(swap.calculated.div_ceil(&DEC).into())?;
            (fees::exact_out(&net, &rate)?, amount.clone())
        }
    };
    ensure!(
        input.net.is_positive() && output.is_positive(),
        "swap rounds to zero"
    );
    Ok(Quote {
        input,
        output,
        spread: decimal(&swap.spread)?,
        tick: swap.tick,
        sqrt_price: swap.price,
        liquidity: decimal(&swap.liquidity)?,
        ticks_crossed: swap.ticks_crossed,
    })
}
