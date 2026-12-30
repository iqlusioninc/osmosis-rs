//! v33 poolmanager exact-output routes with native and Wasm pools.
//! Settle each path before quoting the next. Within a path compute
//! required inputs backwards, then execute swaps in trading order.

use anyhow::{Context as _, Result, bail, ensure};
use cosmwasm_std::ContractResult;
use osmosis_state::{Changes, OrderedStore};
use prost::Message as _;
use serde_json::{Value, json};

use super::{Dispatch, amount, balances, swaps};
use crate::fees::Int;
use crate::pools::{
    Hop,
    output::{self, ContractStep, Step, token},
};

pub(in crate::replay) enum SwapResult {
    Data(Vec<u8>),
    Rejected,
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(in crate::replay) fn exact_out(
        &mut self,
        sender: &str,
        trade: swaps::ContractOutput<'_>,
    ) -> Result<SwapResult> {
        match trade.settle(|path, maximum| self.output_path(sender, path, maximum))? {
            Some(total) => Ok(SwapResult::Data(total.marshal().encode_to_vec())),
            None => Ok(SwapResult::Rejected),
        }
    }

    fn output_path(
        &mut self,
        sender: &str,
        path: &swaps::OutputPath<'_>,
        maximum: Option<&Int>,
    ) -> Result<Option<Int>> {
        let state = self.changes.overlay(self.store);
        let steps = output::plan(
            &state,
            path.input,
            &path.hops,
            &path.specified,
            |address, msg| self.vm.query(&state, Some(self.index), address, msg),
        )?;
        let gross = steps.first().context("empty exact-output route")?.gross();
        let account = balances::address(sender)?;
        let mut input = path.input;
        let mut route = crate::replay::fee_shares::RouteFees::default();
        for (i, (hop, step)) in path.hops.iter().zip(&steps).enumerate() {
            match step {
                Step::Native(quote) => {
                    let mut writes = Changes::default();
                    let prices = swaps::apply_hop(
                        &self.changes.overlay(self.store),
                        &mut writes,
                        swaps::Trader {
                            account: &account,
                            time: self.header.time,
                        },
                        input,
                        hop,
                        quote,
                        swaps::Execution::output(i, maximum),
                    )?;
                    self.touched.record(input, hop, prices);
                    self.changes.extend(writes);
                    route.charge(input, &quote.input().fee)?;
                }
                Step::Contract(step) => {
                    let max = if i == 0 {
                        maximum.unwrap_or(&step.payment.gross)
                    } else {
                        &step.payment.gross
                    };
                    if !self.swap_output(sender, input, hop, step, max)? {
                        return Ok(None);
                    }
                    route.charge(input, &step.payment.fee)?;
                }
            }
            input = &hop.token_out;
        }
        if let Some(limit) = maximum {
            swaps::MaximumInput::Router.check(gross, limit)?;
        }
        route.accrue(self.store, self.changes, input)?;
        Ok(Some(gross.clone()))
    }

    // A quote above the signed limit alone does not prove the error
    // code. The transfer must succeed and sudo must actually reject it.
    fn swap_output(
        &mut self,
        sender: &str,
        input: &str,
        hop: &Hop,
        step: &ContractStep,
        max: &Int,
    ) -> Result<bool> {
        // The keeper queries the fee again in trading order. A
        // contract can observe writes made by earlier hops.
        let address = step.pool.account(&self.changes.overlay(self.store))?;
        let spread = self.pool_spread(&step.pool.address)?;
        let from = balances::address(sender)?;
        balances::transfer(self.store, self.changes, &from, &address, input, max)?;
        let request = serde_json::to_vec(&json!({
            "swap_exact_amount_out":{
                "sender":sender,"token_in_denom":input,"token_in_max_amount":max.to_string(),
                "token_out":token(&hop.token_out, &step.output),"swap_fee":spread.to_string()
            }
        }))?;
        let (before, (writes, result)) = {
            let state = self.changes.overlay(self.store);
            let before = balances::balance(&state, sender, &hop.token_out)?;
            let outcome =
                self.vm
                    .dispatch_result(&state, self.index, &step.pool.address, None, &request)?;
            (before, outcome)
        };
        let response = match result {
            ContractResult::Err(_) if &step.payment.net > max => return Ok(false),
            ContractResult::Err(error) => bail!("contract swap failed: {error}"),
            ContractResult::Ok(response) => response,
        };
        let data = self
            .respond(&step.pool.address, writes, response, 0)?
            .context("missing swap response")?;
        let result: Value = serde_json::from_slice(&data)?;
        let spent = amount(
            result["token_in_amount"]
                .as_str()
                .context("missing input amount")?
                .as_bytes(),
        )?;
        ensure!(
            spent == step.payment.net && &spent <= max,
            "contract input disagrees with quote or maximum"
        );
        let after = balances::balance(&self.changes.overlay(self.store), sender, &hop.token_out)?;
        ensure!(
            before.checked_add(&step.output)? == after,
            "contract output credit mismatch"
        );
        let refund = max.checked_sub(&spent)?;
        balances::transfer(self.store, self.changes, &address, &from, input, &refund)?;
        balances::transfer(
            self.store,
            self.changes,
            &from,
            &balances::module("taker_fee_collector"),
            input,
            &step.payment.fee,
        )?;
        let mut writes = Changes::default();
        swaps::update_volume(
            &self.changes.overlay(self.store),
            &mut writes,
            hop.pool_id,
            None,
            input,
            &spent,
        )?;
        self.changes.extend(writes);
        Ok(true)
    }
}
