//! Exact-input swaps through a zero-spread Wasm pool. A contract error
//! counts as a minimum failure only when a fresh query on the same
//! pre-swap state independently quotes a smaller output.

use anyhow::{Context as _, Result, bail, ensure};
use cosmos_sdk_store::wasmd;
use cosmwasm_std::ContractResult;
use osmosis_state::{Changes, OrderedStore, Store};
use serde_json::json;

use super::{Coin, Dispatch, MAX_DEPTH, amount, balances, fees, funds, swaps};

const SUMTREE_V2_QUERY: &str = "calc_out_amount_given_in";
const LIQUIDITY_ERROR: &str = "Orderbook ran out of liquidity during market order";

// The Sumtree v2 contract spells out "amount" in its query enum.
// Choose the ABI from the same pre-swap store as the quote, before
// executing the query. A host or VM error always stops replay.
fn quote_method(store: &impl Store, address: &[u8]) -> Result<&'static str> {
    #[derive(serde::Deserialize)]
    struct Version<'a> {
        contract: &'a str,
        version: &'a str,
    }
    let mut key = wasmd::storage_prefix(address);
    key.extend_from_slice(b"contract_info");
    if let Some(info) = store.get(wasmd::STORE, &key)?
        && let Ok(Version {
            contract: "crates.io:sumtree-orderbook",
            version: "2.0.0",
        }) = serde_json::from_slice(&info)
    {
        return Ok(SUMTREE_V2_QUERY);
    }
    Ok("calc_out_amt_given_in")
}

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

/// Poolmanager takes its fee before the CosmWasm keeper sends the net
/// input. Neither transfer may survive a failed payment.
pub(super) fn pay_input(
    store: &impl Store,
    owner: &[u8],
    pool: &[u8],
    denom: &str,
    quote: &fees::Quote,
    depth: usize,
) -> Result<Changes> {
    let mut payment = Changes::default();
    let collector = balances::module("taker_fee_collector");
    for (recipient, value) in [(collector.as_slice(), &quote.fee), (pool, &quote.net)] {
        if let Err(error) = balances::transfer(store, &mut payment, owner, recipient, denom, value)
        {
            if depth == 0 && error.is::<balances::InsufficientBalance>() {
                return Err(error).context(super::UnpaidPoolInput);
            }
            return Err(error);
        }
    }
    Ok(payment)
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn swap_input(
        &mut self,
        sender: &str,
        hop: &crate::pools::Hop,
        input: Coin,
        minimum: &fees::Int,
        depth: usize,
    ) -> Result<(fees::Int, fees::Int)> {
        let id = hop.pool_id;
        let output = &hop.token_out;
        fees::validate_denom(output)?;
        ensure!(&input.denom != output, "same denomination swap");
        let (pool, address, spread) = self.check_pool(id)?;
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
        let (payment, start, writes, response) = {
            let state = self.changes.overlay(self.store);
            let owner = balances::address(sender)?;
            let payment = pay_input(&state, &owner, &address, &input.denom, &quote, depth)?;
            self.events.taker_fee(sender, &quote.fee, &input.denom)?;
            self.events
                .transfer(sender, &pool.address, &token.to_string())?;
            let start = balances::balance(&state, sender, output)?;
            let payload = serde_json::to_vec(&json!({
                "swap_exact_amount_in":{
                    "sender":sender,"token_in":token,"token_out_denom":output,
                    "token_out_min_amount":minimum.to_string(),"swap_fee":spread.to_string()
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
                    let method = quote_method(&state, &address)?;
                    let query = serde_json::to_vec(&json!({
                        (method):{
                            "token_in":token,"token_out_denom":output,
                            "swap_fee":spread.to_string()
                        }
                    }))?;
                    let reply =
                        match self
                            .vm
                            .query_result(&state, self.index, &pool.address, &query)?
                        {
                            ContractResult::Ok(data) => data,
                            // This failure has no amount to compare to the signed
                            // minimum. Confirm it on the state before payment.
                            ContractResult::Err(reason)
                                if method == SUMTREE_V2_QUERY
                                    && error == LIQUIDITY_ERROR
                                    && reason == error =>
                            {
                                bail!(swaps::OrderbookLiquidity);
                            }
                            ContractResult::Err(reason) => bail!("contract query failed: {reason}"),
                        };
                    let quote = quoted_output(&reply, output)?;
                    ensure!(&quote >= minimum, swaps::MinimumOutput::Contract);
                    bail!("contract swap failed: {error}");
                }
            };
            (payment, start, writes, response)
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
        Ok((received, quote.fee))
    }
}
