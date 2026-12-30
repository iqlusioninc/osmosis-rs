//! The v33 pool router bills the caller for the uncapped gas used by
//! each isolated CosmWasm call. Only a fully priced prefix can establish
//! exhaustion. A missing charge ends the measured prefix.

mod concentrated;
#[cfg(test)]
mod route_tests;
#[cfg(test)]
mod tests;

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_gas::{ChargeError, GasConfig};
use cosmos_sdk_store::tokenfactory;
use cosmos_sdk_wasmd::submessage::{ChildExit, LimitedGas};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{DENOM, KV, Meter, RecoveredBlockingHookGas, balances, send};
use crate::fees::Quote;
use crate::pools::{self, Hop};
use crate::replay::{protocol::Swap, read, swaps};
use crate::wasm::SudoGas;

const CALL_LIMIT: u64 = 30_000_000;
const TRANSIENT: GasConfig = GasConfig::transient();

#[derive(Debug)]
pub(in crate::replay) struct PoolOutOfGas(pub u64);

impl std::fmt::Display for PoolOutOfGas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pool swap exceeded the SDK gas limit at {}", self.0)
    }
}

impl std::error::Error for PoolOutOfGas {}

// wasmd catches the isolated child gas panic. The outer SDK meter does
// not unwind and its transaction post handler can still run.
#[derive(Debug)]
pub(in crate::replay) struct CappedSubmessageOutOfGas;

impl std::fmt::Display for CappedSubmessageOutOfGas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubMsg hit gas limit")
    }
}

impl std::error::Error for CappedSubmessageOutOfGas {}

#[derive(Debug)]
pub(in crate::replay) struct CappedBlockingHookOutOfGas;

impl std::fmt::Display for CappedBlockingHookOutOfGas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("blocking bank hook hit gas limit")
    }
}

impl std::error::Error for CappedBlockingHookOutOfGas {}

pub(super) fn supported(store: &impl Store, msg: &swaps::ExactIn) -> Result<bool> {
    // Meter selection runs before the trade's route validation.
    if msg.routes.len() > pools::MAX_HOPS {
        return Ok(false);
    }
    let Some(first) = msg.routes.first() else {
        return Ok(false);
    };
    match pools::protocol_type(store, first.pool_id)? {
        3 => Ok(true),
        2 => {
            // All hops must have a metered keeper before we start charging
            // a native route. Mixed contract routes have their own dispatcher.
            for hop in &msg.routes[1..] {
                if pools::known_protocol(store, hop.pool_id)? != Some(2) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        0 if msg.token_in.denom == DENOM && msg.routes.len() >= 2 => {
            Ok(pools::protocol_type(store, msg.routes[1].pool_id)? == 3)
        }
        _ => Ok(false),
    }
}

pub(in crate::replay) struct Input<'a> {
    pub sender: &'a [u8],
    pub denom: &'a str,
    pub hop: &'a Hop,
    pub quote: &'a Quote,
}

#[derive(Clone, Copy)]
pub(in crate::replay) enum Call {
    Query,
    Sudo,
}

#[derive(Message)]
pub(in crate::replay) struct TransientRoute {
    #[prost(message, repeated, tag = "1")]
    trades: Vec<Swap>,
    #[prost(bytes, tag = "2")]
    step_size: Vec<u8>,
}

impl Meter {
    pub(in crate::replay) fn submessage_limit(&self, requested: u64) -> Option<LimitedGas> {
        LimitedGas::select(self.0.limit(), self.0.consumed(), Some(requested))
    }

    pub(in crate::replay) fn recover_capped_blocking_hook(
        &mut self,
        result: Result<()>,
    ) -> Result<()> {
        if result
            .as_ref()
            .is_err_and(|error| error.is::<RecoveredBlockingHookGas>())
        {
            // wasmd observes the returned keeper error before the
            // post-handler can add the next flat read.
            self.0.rewind_to_first_out_of_gas();
            return Err(CappedBlockingHookOutOfGas.into());
        }
        result
    }

    pub(in crate::replay) fn settle_capped_submessage(
        &mut self,
        limit: LimitedGas,
        mut child: Self,
        result: Result<()>,
    ) -> Result<()> {
        let result = child.recover_capped_blocking_hook(result);
        let exhausted = child.out_of_gas()
            && !result
                .as_ref()
                .is_err_and(|error| error.is::<CappedBlockingHookOutOfGas>());
        if exhausted {
            ensure!(
                result
                    .as_ref()
                    .is_err_and(|error| error.is::<PoolOutOfGas>()),
                "isolated meter exhausted without a proven gas failure"
            );
        }
        let exit = if exhausted {
            ChildExit::OutOfGas
        } else {
            ChildExit::Returned
        };
        if let Err(error) = limit.settle(child.0.consumed(), exit, |units, label| {
            self.0.consume_deferred(units, label)
        }) {
            return match error {
                ChargeError::OutOfGas { consumed, .. } => Err(PoolOutOfGas(consumed).into()),
                ChargeError::Overflow => anyhow::bail!("parent gas overflow"),
            };
        }
        if exhausted {
            return Err(CappedSubmessageOutOfGas.into());
        }
        result
    }

    pub(in crate::replay) fn pool_step<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let result = f(self);
        if result
            .as_ref()
            .is_err_and(|error| error.is::<super::registration::FeeBlockingHookOutOfGas>())
        {
            return result;
        }
        if self.0.is_past_limit() {
            let error = anyhow::Error::new(PoolOutOfGas(self.0.consumed()));
            if result
                .as_ref()
                .is_err_and(|error| error.is::<RecoveredBlockingHookGas>())
            {
                return Err(error.context(RecoveredBlockingHookGas));
            }
            return Err(error);
        }
        result
    }

    pub(in crate::replay) fn fee_accrual(
        &mut self,
        key: &[u8],
        prior: Option<&[u8]>,
        next: &[u8],
    ) -> Result<()> {
        KV.read(key.len(), || Ok(prior), |op| self.charge(op))?;
        self.set(key, next)
    }

    // ProtoRev runs on a separate meter. A classic signer still reads
    // the circuit breaker from the caller's meter on the way out.
    pub(in crate::replay) fn finish_direct_input(&mut self, store: &impl Store) -> Result<i64> {
        self.pool_step(|m| {
            m.read(store, "params", super::SMART_ACTIVE)?;
            Ok(i64::try_from(m.0.consumed())?)
        })
    }

    pub(in crate::replay) fn grant_read(&mut self, store: &impl Store, key: &[u8]) -> Result<()> {
        self.read(store, "authz", key).map(drop)
    }

    pub(in crate::replay) fn execution_setup(
        &mut self,
        store: &impl Store,
        contract: &str,
    ) -> Result<()> {
        self.wasm_setup(store, contract, "Loading CosmWasm module: execute")
    }

    pub(in crate::replay) fn execution_funds(
        &mut self,
        before: &impl Store,
        after: &impl Store,
        from: &[u8],
        to: &[u8],
        denom: &str,
    ) -> Result<()> {
        self.send_enabled(before, denom)?;
        self.pool_payment(before, after, from, to, denom)
    }

    // Wasm executions use the transaction meter directly. An unpriced
    // host query still returns its application result, but breaks the
    // chain of measured charges leading to the next pool hop.
    pub(in crate::replay) fn execution<T>(
        &mut self,
        run: impl FnOnce(&mut SudoGas) -> Result<T>,
    ) -> Result<(T, bool)> {
        let mut gas = SudoGas::new(self.0.clone());
        let result = run(&mut gas);
        if gas.complete {
            self.0 = gas.meter;
        }
        result.map(|value| (value, gas.complete))
    }

    // Preserve the intermediate sender balance. Charging the combined
    // net and fee debit would miss both writes and the zero-balance delete.
    pub(in crate::replay) fn pool_fee(
        &mut self,
        store: &impl Store,
        input: &Input<'_>,
    ) -> Result<Changes> {
        let id = input.hop.pool_id;
        let route = self.read(store, "poolmanager", &pools::route_key(id))?;
        match pools::decode_route(id, &route)? {
            0 => {
                self.charge(KV.has())?;
                self.read(store, "gamm", &pools::gamm_key(id))?;
            }
            2 => {
                self.read(store, "concentratedliquidity", &pools::concentrated_key(id))?;
            }
            3 => {
                self.read(
                    store,
                    "cosmwasmpool",
                    &[&[1][..], &id.to_be_bytes()].concat(),
                )?;
            }
            _ => anyhow::bail!("unsupported metered swap route"),
        }
        self.read(store, "params", b"poolmanager/ReducedTakerFeeByWhitelist")?;
        let key = format!("\x04|{}|{}", input.denom, input.hop.token_out);
        if self.get(store, "poolmanager", key.as_bytes())?.is_none() {
            self.read(store, "params", b"poolmanager/DefaultTakerFee")?;
        }
        let mut paid = Changes::default();
        let collector = balances::module("taker_fee_collector");
        self.account(store, &collector)?;
        if input.quote.fee.is_positive() {
            balances::transfer(
                store,
                &mut paid,
                input.sender,
                &collector,
                input.denom,
                &input.quote.fee,
            )?;
            self.pool_payment(
                store,
                &paid.overlay(store),
                input.sender,
                &collector,
                input.denom,
            )?;
        } else {
            // SDK NewCoins removes the zero fee, but the bank still
            // reads locked funds and checks the module recipient.
            self.account(store, input.sender)?;
            self.charge(KV.has())?;
        }
        Ok(paid)
    }

    fn pool_hooks(&mut self, store: &impl Store, from: &[u8], denom: &str) -> Result<()> {
        let key = tokenfactory::before_send_hook_key(denom);
        ensure!(
            self.get(store, "tokenfactory", &key)?.is_none(),
            "metered pool hook unsupported"
        );
        // The tracking hook recovers its own panic and its caller ignores
        // the error. The bank's next account read still charges ReadFlat.
        if let Err(error) = self.cached(&key, &[])
            && !self.out_of_gas()
        {
            return Err(error);
        }
        self.account(store, from)
    }

    pub(in crate::replay) fn pool_payment(
        &mut self,
        before: &impl Store,
        after: &impl Store,
        from: &[u8],
        to: &[u8],
        denom: &str,
    ) -> Result<()> {
        ensure!(from != to, "unexpected self-payment in pool");
        self.pool_hooks(before, from, denom)?;
        self.denom_balance(before, after, from, denom)?;
        self.denom_balance(before, after, to, denom)?;
        self.charge(KV.has())
    }

    // Each native trade rewrites the whole ProtoRev route, bounded by
    // MAX_HOPS. Contract pools do not append to the transient list.
    fn transient_swap(&mut self, route: &mut TransientRoute, hop: &Hop, input: &str) -> Result<()> {
        TRANSIENT.write(8, 1, |cost| self.charge(cost))?;
        // Reads have a flat cost independent of the previous value.
        TRANSIENT.read(2, || Ok(None::<&[u8]>), |cost| self.charge(cost))?;
        if route.trades.is_empty() {
            route.step_size = b"0".to_vec();
        }
        route.trades.push(Swap {
            pool: hop.pool_id,
            input: input.to_owned(),
            output: hop.token_out.clone(),
        });
        TRANSIENT.write(2, route.encoded_len(), |cost| self.charge(cost))
    }

    pub(in crate::replay) fn balancer_input(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        input: &Input<'_>,
        pool: &[u8],
        route: &mut TransientRoute,
    ) -> Result<()> {
        ensure!(input.denom == DENOM, "unmetered volume conversion");
        let paid = self.pool_fee(store, input)?;
        self.0
            .consume(10_000, "balancer swap computation")
            .map_err(|e| anyhow::anyhow!("Balancer gas: {e:?}"))?;
        let id = input.hop.pool_id;
        let key = pools::gamm_key(id);
        self.set(&key, &read(after, "gamm", &key)?)?;
        self.pool_payment(&paid.overlay(store), after, input.sender, pool, input.denom)?;
        let output = &input.hop.token_out;
        self.pool_payment(store, after, pool, input.sender, output)?;
        self.transient_swap(route, input.hop, input.denom)?;
        for denom in [input.denom, output] {
            let key = [&[3][..], denom.as_bytes()].concat();
            self.read(store, "gamm", &key)?;
            self.set(&key, &read(after, "gamm", &key)?)?;
        }
        self.read(store, "staking", &[0x51])?;
        let volume = format!("\x03|{id}|");
        self.get(store, "poolmanager", volume.as_bytes())?;
        self.set(
            volume.as_bytes(),
            &read(after, "poolmanager", volume.as_bytes())?,
        )
    }

    // The pool manager tracks input value in the bond denomination.
    // The volume write is produced by the actual keeper. Price the lookup
    // and the encoded result, including a possible missing reference pool.
    pub(in crate::replay) fn pool_volume(
        &mut self,
        store: &impl Store,
        writes: &Changes,
        id: u64,
        denom: &str,
    ) -> Result<bool> {
        self.read(store, "staking", &[0x51])?;
        if denom != DENOM {
            let route = format!("\x02\x02uosmo|{denom}");
            let Some(pair) = self.get(store, "protorev", route.as_bytes())? else {
                return Ok(true);
            };
            let reference = u64::from_be_bytes(pair.as_slice().try_into()?);
            let route = self.read(store, "poolmanager", &pools::route_key(reference))?;
            // trackVolume prices the trade after the swap has updated
            // reserves. Its reference can be the very pool just written.
            // The previous volume below still comes from the prior state.
            let after = writes.overlay(store);
            match pools::decode_route(reference, &route)? {
                0 => {
                    self.charge(KV.has())?;
                    self.read(&after, "gamm", &pools::gamm_key(reference))?;
                }
                2 => {
                    self.read(
                        &after,
                        "concentratedliquidity",
                        &pools::concentrated_key(reference),
                    )?;
                }
                _ => return Ok(false),
            }
        }
        let key = format!("\x03|{id}|");
        let value = writes.iter().find_map(|(name, k, v)| {
            (name == "poolmanager" && k == key.as_bytes())
                .then_some(v)
                .flatten()
        });
        if let Some(value) = value {
            self.get(store, "poolmanager", key.as_bytes())?;
            self.set(key.as_bytes(), value)?;
        }
        Ok(true)
    }

    // Return the call result and whether the parent still has an exact
    // gas total. A supported but unpriced host query ends metering only.
    pub(in crate::replay) fn pool_call<T>(
        &mut self,
        store: &impl Store,
        contract: &str,
        kind: Call,
        run: impl FnOnce(&mut SudoGas) -> Result<T>,
    ) -> Result<(T, bool)> {
        let (setup, charge) = match kind {
            Call::Query => ("Loading CosmWasm module: query", "query smart"),
            Call::Sudo => ("Loading CosmWasm module: sudo", "Track contract call gas"),
        };
        let limit = self
            .0
            .remaining()
            .context("expected finite pool meter")?
            .min(CALL_LIMIT);
        let mut child = Meter::new(limit);
        let ready = child.wasm_setup(store, contract, setup);
        let mut gas = SudoGas::new(child.0);
        let result = ready.and_then(|()| run(&mut gas));
        if !gas.complete {
            return result.map(|value| (value, false));
        }
        // osmoutils recovers the child panic, then bills its parent
        // even on failure. A child hitting only the module cap must not
        // become a transaction out-of-gas receipt.
        self.0
            .consume(gas.meter.consumed(), charge)
            .map_err(|e| anyhow::anyhow!("pool gas: {e:?}"))?;
        if result
            .as_ref()
            .is_err_and(|e| e.is::<crate::wasm::TransferOutOfGas>())
        {
            // The VM can use its exact allowance. Osmoutils recovered the
            // child panic, so the outer message returns an error and still
            // enters the classic transaction's post handler. At zero gas
            // the next parameter read fails before consulting the store.
            if self.0.remaining() == Some(0) {
                self.read(store, "params", super::SMART_ACTIVE)?;
            }
            // A smaller module cap alone proves no transaction result.
            anyhow::bail!("pool call reached its isolated allowance");
        }
        result.map(|value| (value, true))
    }

    // A strict submessage limit isolates the bank keeper. If it panics
    // out of gas, wasmd bills exactly the cap and discards the cache.
    pub(in crate::replay) fn payout(
        gas: &mut SudoGas,
        store: &impl Store,
        msg: &send::Send,
        requested: Option<u64>,
    ) -> Result<bool> {
        Self::pool_submessage(gas, requested, |child| child.price_bank_send(store, msg))
    }

    pub(in crate::replay) fn pool_submessage<T>(
        gas: &mut SudoGas,
        requested: Option<u64>,
        price: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let limit = LimitedGas::select(gas.meter.limit(), gas.meter.consumed(), requested);
        let mut child = match limit {
            Some(cap) => Self::new(cap.units()),
            None => Self(gas.meter.clone()),
        };
        let result = price(&mut child);
        if let Some(cap) = limit {
            let exhausted = child.out_of_gas();
            let (units, label) = cap.charge(child.0.consumed(), exhausted);
            gas.meter
                .consume(units, label)
                .map_err(|e| anyhow::anyhow!("pool payout gas: {e:?}"))?;
            ensure!(!exhausted, "pool submessage exceeded its gas limit");
        } else {
            gas.meter = child.0;
        }
        result
    }

    fn price_bank_send(&mut self, store: &impl Store, msg: &send::Send) -> Result<bool> {
        let [coin] = msg.coins.as_slice() else {
            return Ok(false);
        };
        let from = balances::address(&msg.from)?;
        self.send_enabled(store, &coin.denom)?;
        if !send::enabled_for(store, [coin.denom.as_str()])? {
            return Ok(false);
        }
        self.pool_hooks(store, &from, &coin.denom)?;
        // Derive encoded lengths from a private overlay. Only normal
        // dispatch may publish a payment or create a recipient.
        let mut writes = Changes::default();
        send::pay(store, &from, &[], msg, &mut writes)?;
        let to = balances::address(&msg.to)?;
        self.send_balances(store, &writes.overlay(store), &from, &to, coin)?;
        Ok(true)
    }
}
