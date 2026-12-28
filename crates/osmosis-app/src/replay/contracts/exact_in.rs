//! Exact-input swaps through a zero-spread Wasm pool. A contract error
//! counts as a minimum failure only when a fresh query on the same
//! pre-swap state independently quotes a smaller output.

use anyhow::{Context as _, Result, bail, ensure};
use cosmwasm_std::ContractResult;
use osmosis_state::{Changes, OrderedStore};
use serde_json::json;

use super::{Coin, Dispatch, MAX_DEPTH, amount, balances, fees, funds, swaps};

fn quoted_output(reply: &[u8], denom: &str) -> Result<fees::Int> {
    let result: serde_json::Value = serde_json::from_slice(reply)?;
    let output = &result["token_out"];
    ensure!(
        output["denom"] == denom,
        "contract quoted another denomination"
    );
    let value = amount(
        output["amount"]
            .as_str()
            .context("missing output amount")?
            .as_bytes(),
    )?;
    ensure!(value.is_positive(), "nonpositive swap output");
    Ok(value)
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn swap_input(
        &mut self,
        sender: &str,
        hop: &crate::pools::Hop,
        input: Coin,
        minimum: &fees::Int,
        depth: usize,
    ) -> Result<fees::Int> {
        let id = hop.pool_id;
        let output = &hop.token_out;
        fees::validate_denom(output)?;
        ensure!(&input.denom != output, "same denomination swap");
        let (pool, address) = self.check_pool(id)?;
        fees::validate_denom(&input.denom)?;
        let rate = fees::trading_pair_fee(&self.changes.overlay(self.store), &input.denom, output)?;
        let quote = fees::exact_in(&amount(&input.amount)?, &rate)?;
        ensure!(quote.net.is_positive(), "zero transfer after taker fee");
        // The contract and its fallback query both receive the same net
        // amount. The router tracks volume against the full user payment.
        let token = funds(&Coin {
            denom: input.denom.clone(),
            amount: quote.net.marshal(),
        })?;
        // The VM must see the transferred funds. Keep that debit
        // separate so a rejected call can be priced on its input state.
        let mut payment = Changes::default();
        let (start, writes, response) = {
            let state = self.changes.overlay(self.store);
            let owner = balances::address(sender)?;
            balances::transfer(
                &state,
                &mut payment,
                &owner,
                &balances::module("taker_fee_collector"),
                &input.denom,
                &quote.fee,
            )?;
            balances::transfer(
                &state,
                &mut payment,
                &owner,
                &address,
                &input.denom,
                &quote.net,
            )?;
            self.events.taker_fee(sender, &quote.fee, &input.denom)?;
            self.events
                .transfer(sender, &pool.address, &token.to_string())?;
            let start = balances::balance(&state, sender, output)?;
            let payload = serde_json::to_vec(&json!({
                "swap_exact_amount_in":{
                    "sender":sender,"token_in":token,"token_out_denom":output,
                    "token_out_min_amount":minimum.to_string(),"swap_fee":"0.000000000000000000"
                }
            }))?;
            ensure!(
                depth <= MAX_DEPTH,
                "contract call depth exceeds replay limit"
            );
            let (writes, result) = self.vm.dispatch_result(
                &payment.overlay(&state),
                self.index,
                &pool.address,
                None,
                &payload,
            )?;
            let response = match result {
                ContractResult::Ok(response) => response,
                ContractResult::Err(error) => {
                    let query = serde_json::to_vec(&json!({
                        "calc_out_amt_given_in":{
                            "token_in":token,"token_out_denom":output,
                            "swap_fee":"0.000000000000000000"
                        }
                    }))?;
                    let reply = self
                        .vm
                        .query(&state, Some(self.index), &pool.address, &query)?;
                    let quote = quoted_output(&reply, output)?;
                    ensure!(&quote >= minimum, swaps::MinimumOutput::Contract);
                    bail!("contract swap failed: {error}");
                }
            };
            (start, writes, response)
        };
        self.changes.extend(payment);
        self.events.call("sudo", &pool.address, &response)?;
        let data = self
            .respond(&pool.address, writes, response, depth)?
            .context("missing swap response")?;
        let result: serde_json::Value = serde_json::from_slice(&data)?;
        let received = amount(
            result["token_out_amount"]
                .as_str()
                .context("missing output amount")?
                .as_bytes(),
        )?;
        ensure!(
            &received >= minimum && !received.is_zero(),
            "insufficient CosmWasm swap output"
        );
        let end = balances::balance(&self.changes.overlay(self.store), sender, output)?;
        ensure!(
            start.checked_add(&received)? == end,
            "CosmWasm output credit mismatch"
        );
        let mut delta = Changes::default();
        swaps::update_volume(
            &self.changes.overlay(self.store),
            &mut delta,
            id,
            None,
            &input.denom,
            &quote.gross,
        )?;
        self.changes.extend(delta);
        self.events.swap(
            id,
            sender,
            &token.to_string(),
            &format!("{received}{output}"),
        )?;
        Ok(received)
    }
}
