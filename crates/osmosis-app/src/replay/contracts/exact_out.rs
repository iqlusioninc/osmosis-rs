//! v33 poolmanager exact-output routes with native and Wasm pools.
//! Settle each path before quoting the next. Within a path compute
//! required inputs backwards, then execute swaps in trading order.

use anyhow::{Context as _, Result, bail, ensure};
use cosmwasm_std::ContractResult;
use osmosis_state::{Changes, OrderedStore};
use prost::Message as _;
use serde_json::{Value, json};

use super::{Dispatch, Pool, amount, balances, swaps};
use crate::fees::{self, Int};
use crate::pools::{self, Estimate, Hop, Kind};

pub(in crate::replay) enum SwapResult {
    Data(Vec<u8>),
    Rejected,
}

enum Step {
    Native(Box<Estimate>),
    Contract(Box<ContractStep>),
}

struct ContractStep {
    pool: Pool,
    address: Vec<u8>,
    payment: fees::Quote,
    output: Int,
}

fn token(denom: &str, value: &Int) -> Value {
    json!({"denom":denom,"amount":value.to_string()})
}

fn required(result: &Value, denom: &str) -> Result<Int> {
    let input = &result["token_in"];
    ensure!(
        input["denom"] == denom,
        "contract quoted another denomination"
    );
    let value = amount(
        input["amount"]
            .as_str()
            .context("missing input amount")?
            .as_bytes(),
    )?;
    ensure!(value.is_positive(), "nonpositive swap input");
    Ok(value)
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    fn quote_output(&mut self, path: &swaps::OutputPath<'_>) -> Result<Vec<Step>> {
        let mut output = path.specified.clone();
        let mut steps = Vec::with_capacity(path.hops.len());
        for (index, hop) in path.hops.iter().enumerate().rev() {
            let input = if index == 0 {
                path.input
            } else {
                &path.hops[index - 1].token_out
            };
            fees::validate_denom(input)?;
            fees::validate_denom(&hop.token_out)?;
            ensure!(input != hop.token_out, "same denomination swap");
            let id = hop.pool_id;
            if pools::protocol_type(&self.changes.overlay(self.store), id)? == 3 {
                let (pool, address, spread) = self.check_pool(id)?;
                let state = self.changes.overlay(self.store);
                let query = serde_json::to_vec(&json!({
                    "calc_in_amt_given_out":{
                        "token_in_denom":input,"token_out":token(&hop.token_out, &output),
                        "swap_fee":spread.to_string()
                    }
                }))?;
                let result = self
                    .vm
                    .query(&state, Some(self.index), &pool.address, &query)?;
                let net = required(&serde_json::from_slice(&result)?, input)?;
                let rate = fees::trading_pair_fee(&state, input, &hop.token_out)?;
                let payment = fees::exact_out(&net, &rate)?;
                let gross = payment.gross.clone();
                steps.push(Step::Contract(Box::new(ContractStep {
                    pool,
                    address,
                    payment,
                    output,
                })));
                output = gross;
            } else {
                let quote = pools::quote(
                    &self.changes.overlay(self.store),
                    id,
                    input,
                    &hop.token_out,
                    &output,
                    Kind::ExactOut,
                )?;
                output = quote.input().gross.clone();
                steps.push(Step::Native(Box::new(quote)));
            }
        }
        steps.reverse();
        Ok(steps)
    }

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
        let steps = self.quote_output(path)?;
        let gross = match steps.first().context("empty exact-output route")? {
            Step::Contract(step) => &step.payment.gross,
            Step::Native(quote) => &quote.input().gross,
        };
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
        let spread = self.pool_spread(&step.pool.address)?;
        let from = balances::address(sender)?;
        balances::transfer(self.store, self.changes, &from, &step.address, input, max)?;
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
        balances::transfer(
            self.store,
            self.changes,
            &step.address,
            &from,
            input,
            &refund,
        )?;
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
