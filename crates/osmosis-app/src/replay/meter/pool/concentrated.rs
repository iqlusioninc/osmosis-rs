//! Charge a single concentrated swap step in v33 keeper order.
//! A tick crossing also updates uptime records. Stop before those steps
//! until all of their reads and writes can be priced.

use super::{Input, KV, Meter, TransientRoute, balances, pools, read};
use crate::concentrated::Quote;
use anyhow::Result;
use osmosis_state::{Changes, Store};

const CL: &str = "concentratedliquidity";

impl Meter {
    pub(super) fn tick_seek(&mut self, value_bytes: usize) -> Result<()> {
        // The iterator sees the entire key including the pool prefix.
        KV.seek(Some((18, value_bytes)), |cost| self.charge(cost))
    }

    pub(in crate::replay) fn concentrated_step(
        &mut self,
        store: &impl Store,
        delta: &Changes,
        input: &Input<'_>,
        quote: &Quote,
        route: &mut TransientRoute,
        minimum: &crate::fees::Int,
    ) -> Result<bool> {
        if !self.concentrated_input(store, delta, input, quote, route)? || &quote.output < minimum {
            return Ok(false);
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
        let [step] = quote.charges.as_slice() else {
            return Ok(false);
        };
        if step.crossed.is_some() || quote.spread.is_zero() {
            return Ok(false);
        }
        let id = input.hop.pool_id;
        let paid = self.pool_fee(store, input)?;
        let hook = format!("\x14{id}|beforeSwapExactAmountIn");
        if self.get(store, CL, hook.as_bytes())?.is_some() {
            return Ok(false);
        }
        let key = pools::concentrated_key(id);
        self.read(store, CL, &key)?;
        let rewards = format!("accum||acc||\x0b/{id}");
        self.read(store, CL, rewards.as_bytes())?;
        self.read(store, CL, &[0x16])?;
        self.tick_seek(step.tick_bytes)?;
        let after = delta.overlay(store);
        self.set(rewards.as_bytes(), &read(&after, CL, rewards.as_bytes())?)?;
        self.0
            .consume(10_000, "cl pool swap computation")
            .map_err(|e| anyhow::anyhow!("concentrated swap gas: {e:?}"))?;
        self.read(store, CL, &key)?;
        let pool = pools::concentrated(store, id)?;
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
