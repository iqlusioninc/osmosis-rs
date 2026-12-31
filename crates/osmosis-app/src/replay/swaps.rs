//! Native swap settlement. The quote walks from the specified end of
//! each path. Transfers and price updates always run in trading order.

mod limits;
pub(super) use limits::{Execution, MaximumInput};

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result, bail, ensure};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::fee_shares::RouteFees;
use super::{Any, Coin, amount, balances, decode, protocol::Swap, read, twap::Prices};
use crate::fees::Int;
use crate::pools::{self, Estimate, Hop, Kind};

// A split repeats route work for every path, including shared pools.
// Bound both the branching and the total, without changing the quote
// or protocol arbitrage limits on any individual path.
const MAX_SPLIT_PATHS: usize = 8;
const MAX_SPLIT_HOPS: usize = 2 * pools::MAX_HOPS;

const CL: &str = "concentratedliquidity";
const GAMM: &str = "gamm";
pub(super) const GAMM_EXACT_IN: &str = "/osmosis.gamm.v1beta1.MsgSwapExactAmountIn";
pub(super) const EXACT_IN: &str = "/osmosis.poolmanager.v1beta1.MsgSwapExactAmountIn";
pub(super) const SPLIT_IN: &str = "/osmosis.poolmanager.v1beta1.MsgSplitRouteSwapExactAmountIn";

pub(super) const GAMM_EXACT_OUT: &str = "/osmosis.gamm.v1beta1.MsgSwapExactAmountOut";
pub(super) const EXACT_OUT: &str = "/osmosis.poolmanager.v1beta1.MsgSwapExactAmountOut";
pub(super) const SPLIT_OUT: &str = "/osmosis.poolmanager.v1beta1.MsgSplitRouteSwapExactAmountOut";

pub(super) use crate::pools::Route;

#[derive(Clone, Message)]
pub(super) struct ExactIn {
    #[prost(string, tag = "1")]
    pub sender: String,
    #[prost(message, repeated, tag = "2")]
    pub routes: Vec<Route>,
    #[prost(message, required, tag = "3")]
    pub token_in: Coin,
    #[prost(bytes, tag = "4")]
    pub minimum_output: Vec<u8>,
}

// The Amino name comes from the registered concrete type. Both keepers
// share wire fields but the signer commits to the specific keeper name.
pub(super) fn legacy_swap(entry: &Any) -> Result<serde_json::Value> {
    use serde_json::json;

    let (name, split) = match entry.type_url.as_str() {
        EXACT_IN => ("osmosis/poolmanager/swap-exact-amount-in", false),
        GAMM_EXACT_IN => ("osmosis/gamm/swap-exact-amount-in", false),
        EXACT_OUT => ("osmosis/poolmanager/swap-exact-amount-out", false),
        GAMM_EXACT_OUT => ("osmosis/gamm/swap-exact-amount-out", false),
        SPLIT_IN => ("osmosis/poolmanager/split-amount-in", true),
        SPLIT_OUT => ("osmosis/poolmanager/split-amount-out", true),
        _ => bail!("unsupported legacy swap type"),
    };
    let (msg, kind) = Split::from_message(&entry.type_url, &entry.value)?;
    let (hop_key, coin_key, denom_key, amount_key, limit_key) = match kind {
        Kind::ExactIn => (
            "token_out_denom",
            "token_in",
            "token_in_denom",
            "token_in_amount",
            "token_out_min_amount",
        ),
        Kind::ExactOut => (
            "token_in_denom",
            "token_out",
            "token_out_denom",
            "token_out_amount",
            "token_in_max_amount",
        ),
    };
    let routes = |path: &Path| -> Result<Vec<serde_json::Value>> {
        path.pools
            .iter()
            .map(|hop| {
                ensure!(!hop.denom.is_empty(), "incomplete swap route");
                Ok(json!({"pool_id":hop.pool_id.to_string(),(hop_key):hop.denom}))
            })
            .collect()
    };
    let limit = amount(&msg.limit)?.to_string();
    let value = if split {
        let mut paths = Vec::with_capacity(msg.paths.len());
        for path in &msg.paths {
            paths.push(
                json!({"pools":routes(path)?,(amount_key):amount(&path.specified)?.to_string()}),
            );
        }
        json!({"sender":msg.sender,"routes":paths,(denom_key):msg.denom,(limit_key):limit})
    } else {
        let [path] = msg.paths.as_slice() else {
            bail!("expected a single swap route")
        };
        let coin = json!({"denom":msg.denom,"amount":amount(&path.specified)?.to_string()});
        json!({"sender":msg.sender,"routes":routes(path)?,(coin_key):coin,(limit_key):limit})
    };
    Ok(json!({"type":name,"value":value}))
}

#[derive(Clone, Message)]
pub(super) struct ExactOut {
    #[prost(string, tag = "1")]
    pub sender: String,
    #[prost(message, repeated, tag = "2")]
    pub routes: Vec<Route>,
    #[prost(bytes, tag = "3")]
    pub maximum_input: Vec<u8>,
    #[prost(message, required, tag = "4")]
    pub token_out: Coin,
}

#[derive(Clone, Message)]
struct Path {
    #[prost(message, repeated, tag = "1")]
    pools: Vec<Route>,
    #[prost(bytes, tag = "2")]
    specified: Vec<u8>,
}

impl Path {
    fn common_end(&self, kind: Kind) -> Result<&str> {
        let hop = match kind {
            Kind::ExactIn => self.pools.last(),
            Kind::ExactOut => self.pools.first(),
        }
        .context("empty swap path")?;
        Ok(&hop.denom)
    }

    fn trading_order<'a>(&'a self, denom: &'a str, kind: Kind) -> Result<(&'a str, Vec<Hop>)> {
        pools::trading_order(&self.pools, denom, kind)
    }
}

// Both split messages carry the specified denomination and one aggregate
// limit in the same wire positions. Single routes normalize to one path.
#[derive(Clone, Message)]
struct Split {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, repeated, tag = "2")]
    paths: Vec<Path>,
    #[prost(string, tag = "3")]
    denom: String,
    #[prost(bytes, tag = "4")]
    limit: Vec<u8>,
}

impl Split {
    fn single(sender: String, pools: Vec<Route>, token: Coin, limit: Vec<u8>) -> Self {
        Self {
            sender,
            paths: vec![Path {
                pools,
                specified: token.amount,
            }],
            denom: token.denom,
            limit,
        }
    }

    fn from_message(url: &str, bytes: &[u8]) -> Result<(Self, Kind)> {
        let (trade, kind) = match url {
            SPLIT_IN => (decode(bytes)?, Kind::ExactIn),
            SPLIT_OUT => (decode(bytes)?, Kind::ExactOut),
            EXACT_IN | GAMM_EXACT_IN => {
                let msg: ExactIn = decode(bytes)?;
                (
                    Self::single(msg.sender, msg.routes, msg.token_in, msg.minimum_output),
                    Kind::ExactIn,
                )
            }
            EXACT_OUT | GAMM_EXACT_OUT => {
                let msg: ExactOut = decode(bytes)?;
                (
                    Self::single(msg.sender, msg.routes, msg.token_out, msg.maximum_input),
                    Kind::ExactOut,
                )
            }
            _ => bail!("unsupported swap message"),
        };
        trade.validate(kind)?;
        Ok((trade, kind))
    }

    fn validate(&self, kind: Kind) -> Result<()> {
        let common = self
            .paths
            .first()
            .context("missing swap path")?
            .common_end(kind)?;
        ensure!(self.paths.len() <= MAX_SPLIT_PATHS, "too many split paths");
        let mut paths = BTreeSet::new();
        let mut remaining = MAX_SPLIT_HOPS;
        for path in &self.paths {
            ensure!(
                path.pools.len() <= pools::MAX_HOPS,
                "swap path exceeds hop limit"
            );
            remaining = remaining
                .checked_sub(path.pools.len())
                .context("swap exceeds replay hop limit")?;
            let mut seen = BTreeSet::new();
            ensure!(
                path.common_end(kind)? == common,
                "inconsistent split denomination"
            );
            ensure!(
                amount(&path.specified)?.is_positive(),
                "nonpositive swap amount"
            );
            for route in &path.pools {
                ensure!(route.pool_id != 0, "pool IDs start at one");
                // Exact outputs still need a reverse planning pass that
                // cannot predict the changed reserves of a revisited pool.
                if kind == Kind::ExactOut {
                    ensure!(seen.insert(route.pool_id), "repeated exact-output pool");
                }
            }
            // v33 compares the whole path without its amount. Different
            // paths can revisit a pool after the previous path settles.
            let route: Vec<_> = path
                .pools
                .iter()
                .map(|hop| (hop.pool_id, hop.denom.as_str()))
                .collect();
            ensure!(paths.insert(route), "duplicate swap path");
        }
        Ok(())
    }

    fn check_limit(&self, kind: Kind, total: &Int, minimum: MinimumOutput) -> Result<()> {
        let limit = amount(&self.limit)?;
        match kind {
            Kind::ExactIn => ensure!(total >= &limit, minimum),
            // An unsplit route already enforced its maximum per path.
            Kind::ExactOut => MaximumInput::Split.check(total, &limit)?,
        }
        Ok(())
    }
}

/// Both the Sumtree v2 swap and its independent pre-swap quote
/// reported insufficient liquidity for the same net input.
#[cfg(feature = "wasm-runtime")]
#[derive(Debug)]
pub(super) struct OrderbookLiquidity;

#[cfg(feature = "wasm-runtime")]
impl std::fmt::Display for OrderbookLiquidity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("insufficient orderbook liquidity during exact input swap")
    }
}

// A missing tick at the end of a proven range is a plain v33 Go
// error during execution. The same signal from a read-only query or
// protocol arbitrage probe must never become a transaction receipt.
#[derive(Debug)]
pub(super) struct ExhaustedTicks;

impl std::fmt::Display for ExhaustedTicks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ticks exhausted during exact input swap")
    }
}

pub(super) fn settlement_error(kind: Kind, error: anyhow::Error) -> anyhow::Error {
    if kind == Kind::ExactIn
        && matches!(
            error.downcast_ref::<pools::NoQuote>(),
            Some(pools::NoQuote::NoTicks(_))
        )
    {
        return error.context(ExhaustedTicks);
    }
    error
}

// A quote by itself cannot decide which failure the transaction sees.
// Replay the router's earlier fee transfer into the message cache first.
pub(super) fn input_error(
    store: &impl Store,
    changes: &mut Changes,
    sender: &[u8],
    input: &str,
    error: anyhow::Error,
) -> anyhow::Error {
    if let Some(rejected) = error.downcast_ref::<pools::GammRejection>() {
        if let Err(debit) = charge_taker_fee(store, changes, sender, input, &rejected.fee) {
            return debit;
        }
        return error.context(BeforeGammSettlement);
    }
    settlement_error(Kind::ExactIn, error)
}

/// The last pool enforces a single route's minimum. A split route
/// checks its aggregate in x/poolmanager, even for just one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MinimumOutput {
    Concentrated,
    Gamm,
    Split,
    #[cfg(feature = "wasm-runtime")]
    Contract,
    #[cfg(feature = "wasm-runtime")]
    UncheckedReturn,
}

// Typed context for a native hop that charged its fee but stopped
// before GAMM wrote pool balances. The underlying error remains available
// to callers dispatching nested messages.
#[derive(Debug)]
pub(super) struct BeforeGammSettlement;

impl std::fmt::Display for BeforeGammSettlement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("swap rejected after taker fee and before GAMM settlement")
    }
}

impl MinimumOutput {
    pub(super) fn native(quote: &Estimate) -> Self {
        match quote {
            Estimate::Concentrated(_) => Self::Concentrated,
            Estimate::Balancer(_) | Estimate::Stableswap(_) => Self::Gamm,
        }
    }

    pub(super) fn code(self) -> Option<u32> {
        match self {
            // ErrLimitMinAmount is registered with the SDK. The CL and
            // poolmanager price protection errors are ordinary Go errors.
            Self::Gamm => Some(7),
            Self::Concentrated | Self::Split => Some(1),
            #[cfg(feature = "wasm-runtime")]
            Self::Contract => Some(cosmos_sdk_wasmd::errors::EXECUTE_FAILED),
            #[cfg(feature = "wasm-runtime")]
            Self::UncheckedReturn => None,
        }
    }
}

impl std::fmt::Display for MinimumOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("minimum output not met")
    }
}

impl std::error::Error for MinimumOutput {}

// Typed context distinguishes an exactly priced minimum failure from
// other routes that report the same keeper error without complete gas.
#[cfg(feature = "wasm-runtime")]
#[derive(Debug)]
pub(super) struct MeteredMinimum(pub i64);

#[cfg(feature = "wasm-runtime")]
impl std::fmt::Display for MeteredMinimum {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "minimum rejected after {} gas", self.0)
    }
}

// Transient swap hooks are ordered and consumed once per transaction.
// EndBlock, in contrast, needs only the final price in each pool.
#[derive(Default)]
pub(super) struct Activity {
    pub(super) prices: BTreeMap<u64, Prices>,
    pub(super) swaps: Vec<Swap>,
}

impl Activity {
    pub(super) fn record(&mut self, input: &str, hop: &Hop, prices: Prices) {
        self.prices.insert(hop.pool_id, prices);
        self.swaps.push(Swap {
            pool: hop.pool_id,
            input: input.to_owned(),
            output: hop.token_out.clone(),
        });
    }
}

#[cfg(feature = "wasm-runtime")]
pub(super) struct OutputPath<'a> {
    pub input: &'a str,
    pub hops: Vec<Hop>,
    pub specified: Int,
}

#[cfg(feature = "wasm-runtime")]
pub(super) struct ContractOutput<'a> {
    pub paths: Vec<OutputPath<'a>>,
    pub maximum: Int,
    pub split: bool,
}

#[cfg(feature = "wasm-runtime")]
impl ContractOutput<'_> {
    /// A split passes nil for every path's maximum, even if only one
    /// path was specified. The aggregate includes every path's taker fee.
    pub(super) fn settle(
        self,
        mut execute: impl FnMut(&OutputPath<'_>, Option<&Int>) -> Result<Option<Int>>,
    ) -> Result<Option<Int>> {
        let mut total = Int::zero();
        let limit = (!self.split).then_some(&self.maximum);
        for path in &self.paths {
            let Some(gross) = execute(path, limit)? else {
                return Ok(None);
            };
            total = total.checked_add(&gross)?;
        }
        ensure!(total.is_positive(), "nonpositive total swap input");
        let check = if self.split {
            MaximumInput::Split
        } else {
            MaximumInput::Router
        };
        check.check(&total, &self.maximum)?;
        Ok(Some(total))
    }
}

/// Bind the sender to the transaction signer, calling contract or
/// delegated grant before reading the pool or any balances.
pub(super) struct Trade {
    trade: Split,
    split: bool,
    kind: Kind,
    address: Vec<u8>,
}

#[cfg(feature = "wasm-runtime")]
pub(super) struct InputLeg {
    pub hop: Hop,
    pub contract: bool,
}

#[cfg(feature = "wasm-runtime")]
struct InputPath {
    legs: Vec<InputLeg>,
    specified: Int,
}

#[cfg(feature = "wasm-runtime")]
pub(super) struct ContractInput {
    input: String,
    paths: Vec<InputPath>,
    minimum: Int,
    split: bool,
}

#[cfg(feature = "wasm-runtime")]
impl ContractInput {
    /// RouteExactAmountIn uses one for intermediate hops. A split sends
    /// zero to each final hop and checks the signed minimum on the sum,
    /// even if the message carries just one path.
    pub(super) fn settle(
        self,
        mut execute: impl FnMut(&str, &InputLeg, &Int, &Int, bool) -> Result<Int>,
    ) -> Result<Vec<u8>> {
        let mut total = Int::zero();
        let one = Int::from_u64(1);
        let final_limit = if self.split {
            Int::zero()
        } else {
            self.minimum.clone()
        };
        for path in self.paths {
            let mut denom = self.input.as_str();
            let mut value = path.specified;
            for (i, leg) in path.legs.iter().enumerate() {
                let limit = if i + 1 == path.legs.len() {
                    &final_limit
                } else {
                    &one
                };
                value = execute(denom, leg, &value, limit, i + 1 == path.legs.len())?;
                ensure!(&value >= limit, MinimumOutput::UncheckedReturn);
                denom = &leg.hop.token_out;
            }
            total = total.checked_add(&value)?;
        }
        ensure!(total >= self.minimum, MinimumOutput::Split);
        Ok(total.marshal().encode_to_vec())
    }
}

#[cfg_attr(
    not(feature = "wasm-runtime"),
    allow(
        dead_code,
        reason = "only contract events and transaction gas need the intermediate values"
    )
)]
pub(super) enum Observation<'a> {
    Hop {
        input: &'a str,
        hop: &'a Hop,
        quote: &'a Estimate,
        prices: &'a Prices,
        prior: &'a Changes,
        step: &'a Changes,
        rejected: bool,
    },
    Accrual {
        key: &'a [u8],
        prior: Option<&'a [u8]>,
        value: &'a [u8],
    },
}

impl Trade {
    pub(super) fn decode(signer: &str, url: &str, bytes: &[u8]) -> Result<Self> {
        Self::authorize(url, bytes, |sender, _| {
            ensure!(sender == signer, "swap signer mismatch");
            Ok(())
        })
    }

    pub(super) fn authorize(
        url: &str,
        bytes: &[u8],
        check: impl FnOnce(&str, &[u8]) -> Result<()>,
    ) -> Result<Self> {
        let (trade, kind) = Split::from_message(url, bytes)?;
        let address = balances::address(&trade.sender)?;
        check(&trade.sender, &address)?;
        Ok(Self {
            trade,
            split: matches!(url, SPLIT_IN | SPLIT_OUT),
            kind,
            address,
        })
    }

    #[cfg(feature = "wasm-runtime")]
    pub(super) fn sender(&self) -> &str {
        &self.trade.sender
    }

    fn check_sender_fee(&self, store: &impl Store) -> Result<()> {
        let exempt: Vec<String> = serde_json::from_slice(&read(
            store,
            "params",
            b"poolmanager/ReducedTakerFeeByWhitelist",
        )?)?;
        ensure!(
            !exempt.contains(&self.trade.sender),
            "reduced-fee sender unsupported"
        );
        Ok(())
    }

    // Split routes have an aggregate limit. Only a single route can
    // supply the signed maximum directly to the first pool.
    #[cfg(feature = "wasm-runtime")]
    pub(super) fn contract_output(&self, store: &impl Store) -> Result<Option<ContractOutput<'_>>> {
        if self.kind != Kind::ExactOut {
            return Ok(None);
        }
        let mut paths = Vec::with_capacity(self.trade.paths.len());
        let mut mixed = false;
        for path in &self.trade.paths {
            let (input, hops) = path.trading_order(&self.trade.denom, self.kind)?;
            for hop in &hops {
                if !mixed && pools::protocol_type(store, hop.pool_id)? == 3 {
                    mixed = true;
                }
            }
            paths.push(OutputPath {
                input,
                hops,
                specified: amount(&path.specified)?,
            });
        }
        if !mixed {
            return Ok(None);
        }
        self.check_sender_fee(store)?;
        let maximum = amount(&self.trade.limit)?;
        ensure!(maximum.is_positive(), "expected positive maximum input");
        Ok(Some(ContractOutput {
            paths,
            maximum,
            split: self.split,
        }))
    }

    // A mixed route must execute each hop before quoting the next one.
    // Identify the pool types up front without reading mutable reserves.
    #[cfg(feature = "wasm-runtime")]
    pub(super) fn contract_input(&self, store: &impl Store) -> Result<Option<ContractInput>> {
        if self.kind != Kind::ExactIn {
            return Ok(None);
        }
        let mut paths = Vec::with_capacity(self.trade.paths.len());
        let mut mixed = false;
        for path in &self.trade.paths {
            let (_, hops) = path.trading_order(&self.trade.denom, self.kind)?;
            let mut legs = Vec::with_capacity(hops.len());
            for hop in hops {
                let contract = pools::protocol_type(store, hop.pool_id)? == 3;
                mixed |= contract;
                legs.push(InputLeg { hop, contract });
            }
            paths.push(InputPath {
                specified: amount(&path.specified)?,
                legs,
            });
        }
        if !mixed {
            return Ok(None);
        }
        self.check_sender_fee(store)?;
        let minimum = amount(&self.trade.limit)?;
        ensure!(minimum.is_positive(), "expected positive minimum output");
        Ok(Some(ContractInput {
            input: self.trade.denom.clone(),
            paths,
            minimum,
            split: self.split,
        }))
    }

    // Native exact input has no contract callback. Observe the same
    // settlement used by unmetered callers, including intermediate writes.
    #[cfg(feature = "wasm-runtime")]
    pub(super) fn settle_metered_input(
        &self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        time: ctypes::Time,
        touched: &mut Activity,
        meter: &mut super::meter::Meter,
    ) -> Result<(Vec<u8>, Option<i64>)> {
        use super::meter::pool::{Input, TransientRoute};

        if self.split
            || self.kind != Kind::ExactIn
            || !matches!(self.trade.paths.as_slice(), [path] if !path.pools.is_empty())
        {
            return Ok((self.settle(store, changes, time, touched)?, None));
        }
        let mut route = TransientRoute::default();
        let mut complete = true;
        let mut priced_rejection = false;
        let response = self.settle_observed(store, changes, time, touched, |event| {
            if !complete {
                return Ok(());
            }
            match event {
                Observation::Hop {
                    input,
                    hop,
                    quote: Estimate::Concentrated(result),
                    prior,
                    step,
                    rejected,
                    ..
                } => {
                    let payment = Input {
                        sender: &self.address,
                        denom: input,
                        hop,
                        quote: &result.input,
                    };
                    complete = meter.pool_step(|m| {
                        // The previous pool paid this hop's input. Charge
                        // against that balance, including intermediate deletes.
                        m.concentrated_step(
                            &prior.overlay(store),
                            step,
                            &payment,
                            result,
                            &mut route,
                            rejected,
                        )
                    })?;
                    priced_rejection = rejected && complete;
                }
                Observation::Accrual { key, prior, value } => {
                    meter.pool_step(|m| m.fee_accrual(key, prior, value))?;
                }
                Observation::Hop { .. } => complete = false,
            }
            Ok(())
        });
        // Finalize invokes the classic post handler on the failed cache.
        // If its read exhausts the meter, that error takes precedence.
        let response = match response {
            Err(error)
                if priced_rejection
                    && error.downcast_ref() == Some(&MinimumOutput::Concentrated) =>
            {
                let gas = meter.finish_direct_input(&changes.overlay(store))?;
                return Err(error.context(MeteredMinimum(gas)));
            }
            other => other?,
        };
        let gas = complete
            .then(|| meter.finish_direct_input(store))
            .transpose()?;
        Ok((response, gas))
    }

    pub(super) fn settle(
        &self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        time: ctypes::Time,
        touched: &mut Activity,
    ) -> Result<Vec<u8>> {
        self.settle_observed(store, changes, time, touched, |_| Ok(()))
    }

    // Report the actual step and each accumulator change before merging
    // the writes. Later changes to the same key must not hide these costs.
    pub(super) fn settle_observed(
        &self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        time: ctypes::Time,
        touched: &mut Activity,
        mut observe: impl FnMut(Observation<'_>) -> Result<()>,
    ) -> Result<Vec<u8>> {
        let trade = &self.trade;
        let kind = self.kind;
        self.check_sender_fee(store)?;
        let mut total = Int::zero();
        let mut activity = Activity::default();
        let mut minimum = MinimumOutput::Split;
        let maximum = if kind == Kind::ExactOut && !self.split {
            Some(amount(&trade.limit)?)
        } else {
            None
        };
        for path in &trade.paths {
            let (mut input, hops) = path.trading_order(&trade.denom, kind)?;
            let mut fees = RouteFees::default();
            let mut specified = amount(&path.specified)?;
            // RouteExactAmountIn quotes each hop on the state left by
            // its predecessor. Only exact outputs are planned backwards.
            let mut plan = match kind {
                Kind::ExactIn => Vec::new(),
                Kind::ExactOut => {
                    pools::route(&changes.overlay(store), input, &hops, &specified, kind)?
                }
            }
            .into_iter();
            for (index, hop) in hops.iter().enumerate() {
                let mut input_limit = None;
                let quote = match kind {
                    Kind::ExactIn => {
                        let quote = pools::swap_input(
                            &changes.overlay(store),
                            hop.pool_id,
                            input,
                            &hop.token_out,
                            &specified,
                        )
                        .map_err(|err| input_error(store, changes, &self.address, input, err))
                        .with_context(|| {
                            format!("quoting input hop {} in pool {}", index + 1, hop.pool_id)
                        })?;
                        specified.clone_from(quote.output());
                        if index + 1 == hops.len() && !self.split {
                            minimum = MinimumOutput::native(&quote);
                            // The last native GAMM hop gets the message limit
                            // directly. No skim, pool update or volume write
                            // runs when SwapExactAmountIn rejects the quote.
                            let limit = amount(&trade.limit)?;
                            if minimum == MinimumOutput::Gamm && specified < limit {
                                ensure!(specified.is_positive(), "nonpositive GAMM quote");
                                charge_taker_fee(
                                    store,
                                    changes,
                                    &self.address,
                                    input,
                                    &quote.input().fee,
                                )?;
                                return Err(
                                    anyhow::Error::new(minimum).context(BeforeGammSettlement)
                                );
                            }
                            input_limit = Some(limit);
                        }
                        quote
                    }
                    Kind::ExactOut => {
                        let quote = plan.next().context("missing exact-output quote")?;
                        if index == 0 {
                            specified.clone_from(&quote.input().gross);
                        }
                        quote
                    }
                };
                let execution = match kind {
                    Kind::ExactIn => Execution::ExactIn(input_limit.as_ref()),
                    Kind::ExactOut => Execution::output(index, maximum.as_ref()),
                };
                let mut step = Changes::default();
                let prices = apply_hop(
                    &changes.overlay(store),
                    &mut step,
                    Trader {
                        account: &self.address,
                        time,
                    },
                    input,
                    hop,
                    &quote,
                    execution,
                )
                .with_context(|| format!("executing swap in pool {}", hop.pool_id))?;
                let rejected = execution.below_minimum(quote.output());
                if !rejected {
                    fees.charge(input, &quote.input().fee)?;
                }
                observe(Observation::Hop {
                    input,
                    hop,
                    quote: &quote,
                    prices: &prices,
                    prior: changes,
                    step: &step,
                    rejected,
                })?;
                changes.extend(step);
                ensure!(!rejected, MinimumOutput::Concentrated);
                activity.record(input, hop, prices);
                input = &hop.token_out;
            }
            if let Some(limit) = &maximum {
                MaximumInput::Router.check(&specified, limit)?;
            }
            fees.accrue_observed(store, changes, input, |key, prior, value| {
                observe(Observation::Accrual { key, prior, value })
            })?;
            total = total.checked_add(&specified)?;
        }
        trade.check_limit(kind, &total, minimum)?;
        touched.prices.extend(activity.prices);
        touched.swaps.extend(activity.swaps);
        Ok(total.marshal().encode_to_vec())
    }
}

pub(super) struct Trader<'a> {
    pub account: &'a [u8],
    pub time: ctypes::Time,
}

/// Poolmanager propagates the original bank error from chargeTakerFee.
/// A later pool settlement or Wasm call can wrap a deficit differently.
#[derive(Debug)]
pub(super) struct UnpaidTakerFee;

impl std::fmt::Display for UnpaidTakerFee {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("insufficient funds for taker fee")
    }
}

pub(super) fn charge_taker_fee(
    store: &impl Store,
    changes: &mut Changes,
    sender: &[u8],
    input: &str,
    fee: &Int,
) -> Result<()> {
    let collector = balances::module("taker_fee_collector");
    match balances::transfer(store, changes, sender, &collector, input, fee) {
        Err(error) if error.is::<balances::InsufficientBalance>() => {
            Err(error.context(UnpaidTakerFee))
        }
        other => other,
    }
}

// updatePoolForSwap returns InsufficientUserBalanceError by value for
// either sender debit. Only its pointer implements Unwrap, so the SDK
// reports the unregistered error (code 1) instead of the bank code.
#[derive(Debug)]
pub(super) struct UnpaidConcentratedInput;

impl std::fmt::Display for UnpaidConcentratedInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("insufficient user balance for concentrated swap")
    }
}

fn concentrated_input_error(error: anyhow::Error) -> anyhow::Error {
    if error.is::<balances::InsufficientBalance>() {
        error.context(UnpaidConcentratedInput)
    } else {
        error
    }
}

/// The GAMM keeper settles a swap against the current reserves. Direct
/// exit swaps also use this path, outside poolmanager fees and volume.
pub(super) fn settle_gamm(
    store: &impl Store,
    changes: &mut Changes,
    sender: &[u8],
    input: &str,
    hop: &Hop,
    quote: &Estimate,
) -> Result<Prices> {
    let output = &hop.token_out;
    let net = &quote.input().net;
    let pool = pools::update_gamm(store, changes, hop.pool_id, input, output, quote)?;
    let address = balances::address(pool.address())?;
    balances::transfer(store, changes, sender, &address, input, net)?;
    balances::transfer(store, changes, &address, sender, output, quote.output())?;
    update_liquidity(store, changes, GAMM, input, net, true)?;
    update_liquidity(store, changes, GAMM, output, quote.output(), false)?;
    Ok(Prices::Gamm(pool))
}

pub(super) fn apply_hop(
    store: &impl OrderedStore,
    changes: &mut Changes,
    trader: Trader<'_>,
    input: &str,
    hop: &Hop,
    quote: &Estimate,
    execution: Execution<'_>,
) -> Result<Prices> {
    let sender = trader.account;
    let id = hop.pool_id;
    let output = hop.token_out.as_str();
    let net = &quote.input().net;
    if matches!(execution, Execution::ExactIn(_)) {
        charge_taker_fee(store, changes, sender, input, &quote.input().fee)?;
    }
    let prices = match quote {
        Estimate::Balancer(_) | Estimate::Stableswap(_) => {
            execution.check_pool(MaximumInput::Gamm, net)?;
            settle_gamm(store, changes, sender, input, hop, quote)?
        }
        Estimate::Concentrated(result) => {
            let mut pool = pools::concentrated(store, id)?;
            let key = crate::pools::concentrated_key(id);
            ensure!(
                pool.encode_to_vec() == read(store, CL, &key)?,
                "unsupported pool fields"
            );
            let address = balances::address(&pool.address)?;
            let rewards = balances::address(&pool.spread_rewards_address)?;
            let spread = result.spread.ceil()?.truncate_int();
            let principal = net.checked_sub(&spread)?;
            balances::transfer(store, changes, sender, &address, input, &principal)
                .map_err(concentrated_input_error)?;
            balances::transfer(store, changes, sender, &rewards, input, &spread)
                .map_err(concentrated_input_error)?;
            super::liquidity::apply(store, changes, &mut pool, trader.time, input, result)?;
            changes.set(CL, key, pool.encode_to_vec());
            let prices = Prices::concentrated(&pool)?;
            balances::transfer(store, changes, &address, sender, output, quote.output())?;
            // The concentrated keeper applies swap state and bank transfers
            // before its limit check. Do not mask an earlier transfer failure.
            execution.check_pool(MaximumInput::Concentrated, net)?;
            // Observe the partial cache before surfacing the minimum error.
            // The keeper skips aggregate liquidity and volume on rejection.
            if execution.below_minimum(quote.output()) {
                return Ok(prices);
            }
            update_liquidity(store, changes, CL, input, net, true)?;
            update_liquidity(store, changes, CL, output, quote.output(), false)?;
            prices
        }
    };
    // RouteExactAmountOut tracks volume on the pool input before the
    // router adds the taker fee. Exact input tracks the user payment.
    let volume = match execution {
        Execution::ExactIn(_) => &quote.input().gross,
        Execution::ExactOut(_) => {
            charge_taker_fee(store, changes, sender, input, &quote.input().fee)?;
            net
        }
    };
    update_volume(store, changes, id, Some(&prices), input, volume)?;
    Ok(prices)
}

pub(super) fn update_liquidity(
    store: &impl Store,
    changes: &mut Changes,
    module: &str,
    denom: &str,
    value: &Int,
    add: bool,
) -> Result<()> {
    let prefix = if module == CL { 0x13 } else { 0x03 };
    let key = [&[prefix][..], denom.as_bytes()].concat();
    let before = amount(&read(store, module, &key)?)?;
    let after = if add {
        before.checked_add(value)?
    } else {
        before.checked_sub(value)?
    };
    ensure!(!after.is_negative(), "negative total liquidity");
    changes.set(module, key, after.marshal());
    Ok(())
}

pub(super) fn read_u64(store: &impl Store, name: &str, key: &[u8]) -> Result<u64> {
    let value = read(store, name, key)?;
    Ok(u64::from_be_bytes(value.as_slice().try_into()?))
}

#[derive(Clone, Message)]
struct Volume {
    #[prost(message, repeated, tag = "1")]
    coins: Vec<Coin>,
}

pub(super) fn osmo_volume(store: &impl Store, id: u64) -> Result<Int> {
    let Some(raw) = store.get("poolmanager", format!("\x03|{id}|").as_bytes())? else {
        return Ok(Int::zero());
    };
    let volume: Volume = decode(&raw)?;
    cosmos_sdk_types::coins::find(&volume.coins, "uosmo", |coin| &coin.denom)
        .map(|coin| amount(&coin.amount))
        .transpose()
        .map(|n| n.unwrap_or_else(Int::zero))
}

pub(super) fn update_volume(
    store: &impl Store,
    changes: &mut Changes,
    id: u64,
    prices: Option<&Prices>,
    denom: &str,
    volume_in: &Int,
) -> Result<()> {
    // The keeper values input at the post-trade spot price.
    let generated = if denom == "uosmo" {
        volume_in.clone()
    } else {
        let route = format!("\x02\x02uosmo|{denom}");
        let Some(pair) = store.get("protorev", route.as_bytes())? else {
            return Ok(());
        };
        let reference = u64::from_be_bytes(pair.as_slice().try_into()?);
        let price = if reference == id {
            prices
                .context("contract pool cannot provide its own reference price")?
                .osmo_spot(denom)?
        } else if let Some(price) = pools::gamm_spot(store, reference, "uosmo", denom)? {
            price
        } else {
            Prices::concentrated(&pools::concentrated(store, reference)?)?.osmo_spot(denom)?
        };
        // A missing directional spot skips tracking altogether. A valid
        // quote that rounds down to zero volume still creates a counter.
        if price.is_zero() {
            return Ok(());
        }
        price.checked_mul_int(volume_in)?.truncate_int()
    };
    let key = format!("\x03|{id}|").into_bytes();
    // The first trade may create a counter. In particular, Go stores an
    // empty TrackedVolume if the first input is worth less than one uosmo.
    let mut volume: Volume = store
        .get("poolmanager", &key)?
        .as_deref()
        .map(decode)
        .transpose()?
        .unwrap_or_default();
    ensure!(
        volume.coins.windows(2).all(|p| p[0].denom < p[1].denom),
        "expected sorted, unique volume denominations"
    );
    match volume
        .coins
        .binary_search_by(|c| c.denom.as_str().cmp("uosmo"))
    {
        Ok(index) => {
            let current = &mut volume.coins[index].amount;
            *current = amount(current)?.checked_add(&generated)?.marshal();
        }
        Err(index) if generated.is_positive() => volume.coins.insert(
            index,
            Coin {
                denom: "uosmo".into(),
                amount: generated.marshal(),
            },
        ),
        Err(_) => {}
    }
    changes.set("poolmanager", key, volume.encode_to_vec());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concentrated_input_deficit_is_a_failed_message_after_the_taker_fee() -> Result<()> {
        use super::super::{Delivery, tx::Authenticated};

        struct Input;
        impl Store for Input {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                Ok(None)
            }
        }

        let mut tx = Authenticated {
            sender: String::new(),
            address: vec![7; 20],
            messages: vec![Any {
                type_url: EXACT_IN.into(),
                value: Vec::new(),
            }],
            gas_wanted: 500_000,
        };
        // At 79,288,470 the user had 24,830 left after the taker fee
        // and the first pool transfer required 69,175.
        let mut writes = Changes::default();
        balances::adjust(
            &Input,
            &mut writes,
            &tx.address,
            "uosmo",
            &Int::from_u64(24_865),
        )?;
        charge_taker_fee(
            &Input,
            &mut writes,
            &tx.address,
            "uosmo",
            &Int::from_u64(35),
        )?;
        let rejected = |writes: &mut Changes| {
            balances::transfer(
                &Input,
                writes,
                &[7; 20],
                &[8; 20],
                "uosmo",
                &Int::from_u64(69_175),
            )
            .err()
            .context("expected a debit error")
        };
        let raw = rejected(&mut writes)?;
        assert!(raw.is::<balances::InsufficientBalance>());
        assert!(Delivery::failed_direct_swap(&tx, Changes::default(), raw).is_err());
        let err =
            concentrated_input_error(rejected(&mut writes)?).context("executing swap in pool");
        assert!(writes.iter().next().is_some());
        let failure = Delivery::failed_direct_swap(&tx, writes, err)?;
        assert_eq!(failure.receipt.code, 1);
        assert_eq!(failure.receipt.gas_wanted, tx.gas_wanted);
        assert!(failure.receipt.data.is_empty());
        assert!(failure.changes.iter().next().is_none());
        assert!(failure.touched.swaps.is_empty());
        #[cfg(feature = "wasm-runtime")]
        assert!(failure.confirm(|_| Ok(Changes::default())).is_err());

        let bad_read = concentrated_input_error(anyhow::anyhow!("insufficient balance"));
        assert!(Delivery::failed_direct_swap(&tx, Changes::default(), bad_read).is_err());
        tx.messages.push(tx.messages[0].clone());
        let err = concentrated_input_error(rejected(&mut Changes::default())?);
        assert!(Delivery::failed_direct_swap(&tx, Changes::default(), err).is_err());
        Ok(())
    }

    #[test]
    fn unavailable_concentrated_quote_skips_the_volume_write() -> Result<()> {
        struct Reference;
        impl Store for Reference {
            fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                Ok((store == "protorev" && key == b"\x02\x02uosmo|token")
                    .then(|| 1u64.to_be_bytes().to_vec()))
            }
        }
        let mut pool = pools::Concentrated {
            id: 1,
            token0: "uosmo".into(),
            token1: "token".into(),
            current_sqrt_price: format!("2{}", "0".repeat(42)),
            ..Default::default()
        };
        let mut changes = Changes::default();
        let mut trade = |pool: &pools::Concentrated| -> Result<_> {
            let prices = Prices::concentrated(pool)?;
            update_volume(
                &Reference,
                &mut changes,
                1,
                Some(&prices),
                "token",
                &Int::from_u64(1),
            )?;
            changes.get(&Reference, "poolmanager", b"\x03|1|")
        };
        assert!(trade(&pool)?.is_none());
        // The reverse direction is still valid.
        std::mem::swap(&mut pool.token0, &mut pool.token1);
        let volume: Volume = decode(&trade(&pool)?.context("expected volume")?)?;
        assert_eq!(volume.coins[0].amount, b"4000000000000");
        Ok(())
    }

    #[test]
    fn first_volume_can_be_empty_before_a_later_trade() -> Result<()> {
        struct Fresh;
        impl Store for Fresh {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                Ok(None)
            }
        }
        let key = b"\x03|780|";
        let mut changes = Changes::default();
        for (added, total) in [(0, 0), (4, 4), (7, 11)] {
            let mut delta = Changes::default();
            update_volume(
                &changes.overlay(&Fresh),
                &mut delta,
                780,
                None,
                "uosmo",
                &Int::from_u64(added),
            )?;
            changes.extend(delta);
            let raw = read(&changes.overlay(&Fresh), "poolmanager", key)?;
            if total == 0 {
                assert!(raw.is_empty());
            } else {
                let volume: Volume = decode(&raw)?;
                assert_eq!(volume.coins.len(), 1);
                assert_eq!(volume.coins[0].denom, "uosmo");
                assert_eq!(volume.coins[0].amount, total.to_string().as_bytes());
            }
        }
        let mut direct = Changes::default();
        update_volume(&Fresh, &mut direct, 780, None, "uosmo", &Int::from_u64(11))?;
        assert_eq!(
            direct.get(&Fresh, "poolmanager", key)?,
            changes.get(&Fresh, "poolmanager", key)?
        );
        direct.set("poolmanager", key.to_vec(), vec![255]);
        let mut staged = Changes::default();
        assert!(
            update_volume(
                &direct.overlay(&Fresh),
                &mut staged,
                780,
                None,
                "uosmo",
                &Int::from_u64(1)
            )
            .is_err()
        );
        assert_eq!(staged.iter().count(), 0);
        Ok(())
    }

    fn hop(id: u64, output: &str) -> Route {
        Route {
            pool_id: id,
            denom: output.to_owned(),
        }
    }

    #[test]
    fn split_paths_must_be_nonempty_and_agree_on_output() -> Result<()> {
        let mut trade = Split {
            sender: String::new(),
            paths: vec![],
            denom: "uion".into(),
            limit: b"1".to_vec(),
        };
        assert!(trade.validate(Kind::ExactIn).is_err());
        trade.paths.push(Path {
            pools: vec![hop(2, "uosmo"), hop(1, "uatom")],
            specified: b"15".to_vec(),
        });
        trade.validate(Kind::ExactIn)?;
        trade.paths.push(Path {
            pools: vec![hop(6, "uosmo")],
            specified: b"1".to_vec(),
        });
        assert!(trade.validate(Kind::ExactIn).is_err());
        trade.paths[1].pools = vec![hop(6, "uatom")];
        trade.validate(Kind::ExactIn)?;
        trade.paths[1].pools = vec![hop(1, "uatom")];
        trade.validate(Kind::ExactIn)?;
        trade.paths[1].pools = trade.paths[0].pools.clone();
        assert!(trade.validate(Kind::ExactIn).is_err());
        trade.paths[1].pools = vec![hop(1, "uosmo"), hop(1, "uatom")];
        trade.validate(Kind::ExactIn)?;
        let repeated = Split {
            paths: vec![trade.paths[1].clone()],
            ..trade.clone()
        };
        assert!(repeated.validate(Kind::ExactOut).is_err());
        trade.paths[1].pools[0].pool_id = 0;
        assert!(trade.validate(Kind::ExactIn).is_err());
        trade.paths[1].pools.clear();
        assert!(trade.validate(Kind::ExactIn).is_err());
        trade.paths[1].pools = vec![hop(6, "uatom")];
        trade.paths[1].specified = b"0".to_vec();
        assert!(trade.validate(Kind::ExactIn).is_err());
        Ok(())
    }

    fn path(ids: &[u64]) -> Path {
        Path {
            pools: ids.iter().map(|&id| hop(id, "uosmo")).collect(),
            specified: b"10".to_vec(),
        }
    }

    #[test]
    fn split_limits_count_shared_hops_and_bound_each_path() -> Result<()> {
        // The three routes in the split order at 79,255,657 start in the
        // same alloy pool. All nine hops count against the aggregate.
        let mut trade = Split {
            sender: String::new(),
            denom: "uion".into(),
            limit: b"1".to_vec(),
            paths: vec![
                path(&[3497, 3502, 1868, 1090]),
                path(&[3497, 3499]),
                path(&[3497, 3509, 1093]),
            ],
        };
        trade.validate(Kind::ExactIn)?;
        let ids = (1..=u64::try_from(pools::MAX_HOPS)?).collect::<Vec<_>>();
        trade.paths = vec![path(&ids)];
        trade.validate(Kind::ExactIn)?;
        trade.paths[0].pools.push(hop(3497, "uosmo"));
        assert!(trade.validate(Kind::ExactIn).is_err());

        trade.paths = (0..MAX_SPLIT_HOPS / 2)
            .map(|i| path(&[3497, 10 + i as u64]))
            .collect();
        trade.validate(Kind::ExactIn)?;
        trade.paths[0].pools.push(hop(678, "uosmo"));
        assert!(trade.validate(Kind::ExactIn).is_err());
        trade.paths = (0..=MAX_SPLIT_PATHS)
            .map(|i| path(&[10 + i as u64]))
            .collect();
        assert!(trade.validate(Kind::ExactIn).is_err());
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    fn confirm_failed_split(
        url: &str,
        writes: Changes,
        error: anyhow::Error,
        expected: usize,
    ) -> Result<()> {
        use super::super::{Delivery, tx::Authenticated};
        let tx = Authenticated {
            sender: String::new(),
            address: Vec::new(),
            messages: vec![Any {
                type_url: url.into(),
                value: Vec::new(),
            }],
            gas_wanted: 300_000,
        };
        let rejected = Delivery::failed_direct_swap(&tx, writes, error)?;
        let mut calls = 0;
        let confirmed = rejected.confirm(|messages| {
            calls += 1;
            assert_eq!(messages.iter().count(), expected);
            let mut post = Changes::default();
            post.set("wasm", vec![3], vec![4]);
            Ok(post)
        })?;
        assert_eq!(calls, 1);
        assert_eq!(confirmed.receipt.code, 1);
        assert_eq!(confirmed.receipt.gas_wanted, tx.gas_wanted);
        assert!(confirmed.receipt.data.is_empty());
        assert!(confirmed.changes.iter().next().is_none());
        assert!(confirmed.touched.swaps.is_empty());
        assert!(confirmed.touched.prices.is_empty());
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn a_pool_failure_is_not_confirmation_of_a_settled_split() -> Result<()> {
        use super::super::{Delivery, tx::Authenticated};
        for (url, error) in [
            (SPLIT_IN, anyhow::Error::new(MinimumOutput::Gamm)),
            (SPLIT_OUT, anyhow::Error::new(MaximumInput::Concentrated)),
            (SPLIT_OUT, anyhow::Error::new(MaximumInput::Router)),
        ] {
            let tx = Authenticated {
                sender: String::new(),
                address: Vec::new(),
                messages: vec![Any {
                    type_url: url.into(),
                    value: Vec::new(),
                }],
                gas_wanted: 300_000,
            };
            let failed = Delivery::failed_direct_swap(&tx, Changes::default(), error)?;
            let mut called = false;
            let result = failed.confirm(|_| {
                called = true;
                Ok(Changes::default())
            });
            assert!(result.is_err());
            assert!(!called);
        }
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn mixed_split_checks_the_total_after_settling_each_path() -> Result<()> {
        let branch = |pool_id, specified| InputPath {
            specified: Int::from_u64(specified),
            legs: vec![
                InputLeg {
                    contract: true,
                    hop: Hop {
                        pool_id: 3497,
                        token_out: "uosmo".into(),
                    },
                },
                InputLeg {
                    contract: false,
                    hop: Hop {
                        pool_id,
                        token_out: "uatom".into(),
                    },
                },
            ],
        };
        let trade = |minimum| ContractInput {
            input: "uion".into(),
            paths: vec![branch(1319, 4), branch(3536, 8)],
            minimum: Int::from_u64(minimum),
            split: true,
        };
        let mut visited = vec![];
        let data = trade(12).settle(|from, leg, value, limit, _| {
            visited.push(leg.hop.pool_id);
            if leg.contract {
                assert_eq!(from, "uion");
                assert_eq!(limit, &Int::from_u64(1));
                assert_eq!(
                    value,
                    &Int::from_u64(if visited.len() == 1 { 4 } else { 8 })
                );
            } else {
                assert_eq!(from, "uosmo");
                assert!(limit.is_zero());
            }
            Ok(value.clone())
        })?;
        assert_eq!(visited, [3497, 1319, 3497, 3536]);
        assert_eq!(data, b"12".to_vec().encode_to_vec());
        let mut writes = Changes::default();
        let failed = trade(13)
            .settle(|_, leg, value, _, last| {
                if last {
                    writes.set(
                        "poolmanager",
                        leg.hop.pool_id.to_be_bytes().to_vec(),
                        value.marshal(),
                    );
                }
                Ok(value.clone())
            })
            .err()
            .context("expected the aggregate output check to fail")?;
        assert_eq!(failed.downcast_ref(), Some(&MinimumOutput::Split));
        confirm_failed_split(SPLIT_IN, writes, failed, 2)?;
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn split_output_finds_a_contract_at_the_end_of_the_last_path() -> Result<()> {
        struct Routes;
        impl Store for Routes {
            fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                match (name, key) {
                    ("gamm", _) => Ok(None),
                    ("params", b"poolmanager/ReducedTakerFeeByWhitelist") => {
                        Ok(Some(b"[]".to_vec()))
                    }
                    ("poolmanager", b"\x023497") => Ok(Some(vec![8, 3])),
                    ("poolmanager", _) => Ok(Some(vec![8, 2])),
                    _ => bail!("unexpected swap planning read"),
                }
            }
        }
        let message = Split {
            sender: "osmo1terperqs85x46axyye3k533894m8ute577tnju".into(),
            paths: vec![
                Path {
                    pools: vec![hop(1093, "uosmo"), hop(3509, "ucoin")],
                    specified: b"2".to_vec(),
                },
                Path {
                    pools: vec![hop(1, "uosmo"), hop(3505, "uatom")],
                    specified: b"3".to_vec(),
                },
                Path {
                    pools: vec![hop(1133, "uosmo"), hop(3497, "uusdc")],
                    specified: b"4".to_vec(),
                },
            ],
            denom: "ualloy".into(),
            limit: b"30".to_vec(),
        };
        let trade = Trade::decode(&message.sender, SPLIT_OUT, &message.encode_to_vec())?;
        let plan = || {
            trade
                .contract_output(&Routes)?
                .context("missing mixed output plan")
        };
        let mut visited = Vec::new();
        let paid = plan()?.settle(|path, limit| {
            assert!(limit.is_none());
            assert_eq!(path.input, "uosmo");
            visited.push((
                path.hops[0].pool_id,
                path.hops[1].pool_id,
                path.specified.to_string(),
            ));
            Ok(Some(Int::from_u64(10)))
        })?;
        assert_eq!(
            visited,
            vec![
                (1093, 3509, "2".into()),
                (1, 3505, "3".into()),
                (1133, 3497, "4".into())
            ]
        );
        assert_eq!(paid, Some(Int::from_u64(30)));
        let mut visits = 0;
        let excess = plan()?.settle(|_, _| {
            visits += 1;
            Ok(Some(Int::from_u64(16)))
        });
        assert_eq!(visits, 3);
        let error = excess
            .err()
            .context("expected the aggregate input check to fail")?;
        assert!(error.to_string().contains("maximum input"));
        let mut writes = Changes::default();
        writes.set("bank", vec![1], vec![2]);
        confirm_failed_split(SPLIT_OUT, writes, error, 1)?;
        let one = Split {
            paths: vec![message.paths[2].clone()],
            ..message
        };
        let trade = Trade::decode(&one.sender, SPLIT_OUT, &one.encode_to_vec())?;
        let plan = trade
            .contract_output(&Routes)?
            .context("missing single split path")?;
        assert_eq!(
            plan.settle(|_, limit| {
                assert!(limit.is_none());
                Ok(None)
            })?,
            None
        );
        Ok(())
    }

    #[test]
    fn exact_output_excess_reverts_writes_only_for_a_proven_limit() -> Result<()> {
        use super::super::{Delivery, tx::Authenticated};
        let tx = Authenticated {
            sender: String::new(),
            address: Vec::new(),
            messages: vec![Any {
                type_url: SPLIT_OUT.into(),
                value: Vec::new(),
            }],
            gas_wanted: 300_000,
        };
        let trade = Split {
            limit: b"25".to_vec(),
            ..Default::default()
        };
        let over = trade
            .check_limit(Kind::ExactOut, &Int::from_u64(26), MinimumOutput::Split)
            .err()
            .context("expected an aggregate limit error")?;
        let mut staged = Changes::default();
        staged.set("bank", vec![1], vec![2]);
        let rejected = Delivery::failed_direct_swap(&tx, staged, over)?;
        assert_eq!(rejected.receipt.code, 1);
        assert_eq!(rejected.receipt.gas_wanted, tx.gas_wanted);
        assert!(rejected.receipt.data.is_empty());
        assert_eq!(rejected.changes.iter().count(), 0);
        assert!(Delivery::failed_swap(&tx, anyhow::anyhow!("maximum input exceeded")).is_err());
        Ok(())
    }

    #[test]
    fn exact_output_routes_share_an_input_and_include_the_fee_in_the_limit() -> Result<()> {
        let mut trade = Split {
            sender: String::new(),
            paths: vec![
                Path {
                    pools: vec![hop(2, "uion"), hop(1, "uosmo")],
                    specified: b"5".to_vec(),
                },
                Path {
                    pools: vec![hop(6, "uion")],
                    specified: b"9".to_vec(),
                },
            ],
            denom: "uatom".into(),
            limit: b"25".to_vec(),
        };
        trade.validate(Kind::ExactOut)?;
        let (input, hops) = trade.paths[0].trading_order(&trade.denom, Kind::ExactOut)?;
        assert_eq!(input, "uion");
        assert_eq!(hops[0].token_out, "uosmo");
        assert_eq!(hops[1].token_out, "uatom");
        trade.check_limit(Kind::ExactOut, &Int::from_u64(25), MinimumOutput::Split)?;
        assert!(
            trade
                .check_limit(Kind::ExactOut, &Int::from_u64(26), MinimumOutput::Split)
                .is_err()
        );
        trade.paths[1].pools[0].denom = "uatom".into();
        assert!(trade.validate(Kind::ExactOut).is_err());
        Ok(())
    }
}
