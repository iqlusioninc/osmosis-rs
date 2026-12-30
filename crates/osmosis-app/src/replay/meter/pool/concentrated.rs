//! Charge exact-input concentrated swaps in v33 keeper order.

mod ticks;

use super::{Input, KV, Meter, TransientRoute, balances, pools, read};
use crate::concentrated::Quote;
use anyhow::Result;
use osmosis_state::{Changes, Store};

const CL: &str = "concentratedliquidity";

impl Meter {
    pub(in crate::replay) fn concentrated_step(
        &mut self,
        store: &impl Store,
        delta: &Changes,
        input: &Input<'_>,
        quote: &Quote,
        route: &mut TransientRoute,
        rejected: bool,
    ) -> Result<bool> {
        if !self.concentrated_input(store, delta, input, quote, route)? {
            return Ok(false);
        }
        // The minimum is checked after recording the transient swap.
        if rejected {
            return Ok(true);
        }
        self.concentrated_finish(store, delta, input)
    }

    fn concentrated_input(
        &mut self,
        store: &impl Store,
        delta: &Changes,
        input: &Input<'_>,
        quote: &Quote,
        route: &mut TransientRoute,
    ) -> Result<bool> {
        if quote.spread.is_zero() {
            return Ok(false);
        }
        let id = input.hop.pool_id;
        let paid = self.pool_fee(store, input)?;
        let hook = format!("\x14{id}|beforeSwapExactAmountIn");
        if self.get(store, CL, hook.as_bytes())?.is_some() {
            return Ok(false);
        }
        let key = pools::concentrated_key(id);
        let original = self.read(store, CL, &key)?;
        let rewards = format!("accum||acc||\x0b/{id}");
        self.read(store, CL, rewards.as_bytes())?;
        self.read(store, CL, &[0x16])?;
        let pool = pools::concentrated(store, id)?;
        let interim = self.concentrated_ticks(store, delta, &pool, &quote.charges)?;
        let after = delta.overlay(store);
        self.set(rewards.as_bytes(), &read(&after, CL, rewards.as_bytes())?)?;
        self.0
            .consume(10_000, "cl pool swap computation")
            .map_err(|e| anyhow::anyhow!("concentrated swap gas: {e:?}"))?;
        // updatePoolForSwap reloads the last pool written by the keeper.
        // A changed timestamp can alter the serialized length.
        self.cached(&key, interim.as_deref().unwrap_or(&original))?;
        let address = balances::address(&pool.address)?;
        let rewards = balances::address(&pool.spread_rewards_address)?;
        // The two input sends see different balances. Reconstruct the
        // intermediate value before the spread is debited.
        let funded = paid.overlay(store);
        let spread = quote.spread.ceil()?.truncate_int();
        let principal = input.quote.net.checked_sub(&spread)?;
        if !principal.is_positive() || address == rewards {
            return Ok(false);
        }
        let mut principal_writes = Changes::default();
        balances::transfer(
            &funded,
            &mut principal_writes,
            input.sender,
            &address,
            input.denom,
            &principal,
        )?;
        let intermediate = principal_writes.overlay(&funded);
        self.pool_payment(&funded, &intermediate, input.sender, &address, input.denom)?;
        self.pool_payment(&intermediate, &after, input.sender, &rewards, input.denom)?;
        self.pool_payment(store, &after, &address, input.sender, &input.hop.token_out)?;
        self.set(&key, &read(&after, CL, &key)?)?;
        self.transient_swap(route, input.hop, input.denom)?;
        Ok(true)
    }

    // Price impact protection precedes the total-liquidity writes.
    fn concentrated_finish(
        &mut self,
        store: &impl Store,
        delta: &Changes,
        input: &Input<'_>,
    ) -> Result<bool> {
        let after = delta.overlay(store);
        for denom in [input.denom, &input.hop.token_out] {
            let key = [&[0x13][..], denom.as_bytes()].concat();
            self.read(store, CL, &key)?;
            self.set(&key, &read(&after, CL, &key)?)?;
        }
        let id = input.hop.pool_id;
        let hook = format!("\x14{id}|afterSwapExactAmountIn");
        if self.get(store, CL, hook.as_bytes())?.is_some() {
            return Ok(false);
        }
        self.pool_volume(store, delta, id, input.denom)
    }
}
