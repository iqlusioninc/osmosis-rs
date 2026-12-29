//! Single-pool pricing for the native Osmosis pool models.

mod balancer;
mod stableswap;

use super::{Balancer, Fields, Stableswap, gamm_record};
use crate::concentrated;
pub use crate::concentrated::Kind;
use crate::fees::{self, Int, LegacyDec};
use anyhow::{Context as _, Result, bail, ensure};
use osmosis_state::OrderedStore;

/// Ordinary pool states that make a v33 protocol probe unusable. Keep
/// these separate from errors reading a proof or decoding a pool.
#[derive(Debug)]
pub(crate) enum NoQuote {
    NoPosition(u64),
    NoTicks(u64),
    ZeroOutput,
    StableswapReserve,
    ScaledLiquidity,
}
impl std::fmt::Display for NoQuote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPosition(id) => write!(f, "pool {id} has no position"),
            Self::NoTicks(id) => write!(f, "no further initialized tick in pool {id}"),
            Self::ScaledLiquidity => f.write_str("out of range scaled amount"),
            Self::StableswapReserve => f.write_str("trade exceeds Stableswap reserve"),
            Self::ZeroOutput => f.write_str("swap rounds to zero"),
        }
    }
}

impl std::error::Error for NoQuote {}

/// The router charges this fee before GAMM rejects a rounded output.
/// Preserve the underlying `NoQuote` for read-only price probes.
#[derive(Debug)]
pub(crate) struct GammZeroOutput(pub Int);

impl std::fmt::Display for GammZeroOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GAMM exact-input output rounds to zero")
    }
}

/// The pool-manager fee split, final token amount and GAMM spread factor.
#[derive(Debug)]
pub struct GammQuote {
    /// Total, fee and net in input units.
    pub input: fees::Quote,
    /// Output units after the pool spread.
    pub output: Int,
    /// Fraction the pool retains, separate from the taker fee.
    pub spread_factor: LegacyDec,
}

/// A read-only quote for one of the three native pool implementations.
#[derive(Debug)]
pub enum Estimate {
    /// Concentrated liquidity and its projected tick state.
    Concentrated(concentrated::Quote),
    /// Balancer pool with fixed weights.
    Balancer(GammQuote),
    /// Scaled Stableswap pool.
    Stableswap(GammQuote),
}

impl Estimate {
    /// Native pool implementation.
    pub fn model(&self) -> &'static str {
        match self {
            Self::Concentrated(_) => "concentrated",
            Self::Balancer(_) => "balancer",
            Self::Stableswap(_) => "stableswap",
        }
    }

    /// Gross payment, taker fee and net input.
    pub fn input(&self) -> &fees::Quote {
        match self {
            Self::Concentrated(q) => &q.input,
            Self::Balancer(q) | Self::Stableswap(q) => &q.input,
        }
    }

    /// Final amount in the requested denomination.
    pub fn output(&self) -> &Int {
        match self {
            Self::Concentrated(q) => &q.output,
            Self::Balancer(q) | Self::Stableswap(q) => &q.output,
        }
    }
}

/// Quote a complete single-pool trade for a non-exempt sender. Amount
/// denotes gross input for ExactIn and final output for ExactOut.
pub fn quote(
    store: &impl OrderedStore,
    id: u64,
    token_in: &str,
    token_out: &str,
    amount: &Int,
    kind: Kind,
) -> Result<Estimate> {
    quote_with_fee(
        store,
        id,
        token_in,
        token_out,
        amount,
        kind,
        fees::QuoteFees::Charge,
    )
}

pub(crate) fn quote_with_fee(
    store: &impl OrderedStore,
    id: u64,
    token_in: &str,
    token_out: &str,
    amount: &Int,
    kind: Kind,
    fee: fees::QuoteFees,
) -> Result<Estimate> {
    ensure!(id != 0, "pool IDs start at one");
    ensure!(amount.is_positive(), "amount must be positive");
    let Some(pool) = gamm_record(store, id)? else {
        return concentrated::quote_with_fee(store, id, token_in, token_out, amount, kind, fee)
            .map(Estimate::Concentrated);
    };
    let rate = fee.rate(store, token_in, token_out)?;
    match &pool {
        Fields::Balancer(p) => quote_gamm(
            fee.spread(&p.pool_params.swap_fee),
            &rate,
            kind,
            amount,
            |specified, retain| {
                balancer::calculate(p, token_in, token_out, specified, kind, retain)
            },
        )
        .map(Estimate::Balancer),
        Fields::Stableswap(p) => quote_gamm(
            fee.spread(&p.pool_params.swap_fee),
            &rate,
            kind,
            amount,
            |specified, retain| {
                stableswap::calculate(p, token_in, token_out, specified, kind, retain)
            },
        )
        .map(Estimate::Stableswap),
        _ => bail!("unsupported GAMM model"),
    }
    .with_context(|| format!("quoting pool {id}"))
}

fn quote_gamm(
    spread: &str,
    rate: &LegacyDec,
    kind: Kind,
    amount: &Int,
    calculate: impl FnOnce(&Int, &LegacyDec) -> Result<Int>,
) -> Result<GammQuote> {
    let spread_factor: LegacyDec = spread.parse()?;
    ensure!(
        !spread_factor.is_negative() && spread_factor < LegacyDec::one(),
        "invalid pool spread"
    );
    let retain = LegacyDec::one().checked_sub(&spread_factor)?;
    let (input, output) = match kind {
        Kind::ExactIn => {
            let input = fees::exact_in(amount, rate)?;
            ensure!(input.net.is_positive(), "zero input after taker fee");
            let output = match calculate(&input.net, &retain) {
                Err(error) if matches!(error.downcast_ref(), Some(NoQuote::ZeroOutput)) => {
                    return Err(error.context(GammZeroOutput(input.fee)));
                }
                result => result?,
            };
            (input, output)
        }
        Kind::ExactOut => {
            let required = calculate(amount, &retain)?;
            (fees::exact_out(&required, rate)?, amount.clone())
        }
    };
    Ok(GammQuote {
        input,
        output,
        spread_factor,
    })
}
