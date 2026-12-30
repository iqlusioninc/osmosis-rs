//! Exact-input swaps through a zero-spread Wasm pool. A contract error
//! counts as a minimum failure only when a fresh query on the same
//! pre-swap state independently quotes a smaller output.

use anyhow::{Context as _, Result, bail, ensure};
use cosmos_sdk_store::wasmd;
use cosmwasm_std::ContractResult;
use osmosis_state::{Changes, OrderedStore, Store};
use serde_json::json;

use super::{Coin, Dispatch, MAX_DEPTH, amount, balances, fees, funds, send, swaps};
use crate::replay::meter::{
    Meter,
    pool::{Call, Input},
};

// Field order is visible to the VM. The v33 Go encoder visits the
// fields of SwapExactAmountIn in declaration order. A JSON map sorts
// both the outer fields and the coin fields, changing parsing gas.
#[derive(serde::Serialize)]
struct SwapExactAmountIn<'a> {
    sender: &'a str,
    token_in: &'a cosmwasm_std::Coin,
    token_out_denom: &'a str,
    token_out_min_amount: String,
    swap_fee: String,
}

#[derive(serde::Serialize)]
struct Sudo<'a> {
    swap_exact_amount_in: SwapExactAmountIn<'a>,
}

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

// Price a plain payout, optionally preceded by a factory self-burn.
// Continue pricing only when this covers the entire response. Dispatch
// still owns the writes, events and reply.
pub(super) fn price_payout<T>(
    gas: &mut crate::wasm::SudoGas,
    store: &impl Store,
    contract: &str,
    response: &mut cosmwasm_std::Response<T>,
) -> Result<bool> {
    use cosmwasm_std::ReplyOn;
    if let [burn, payout] = response.messages.as_mut_slice()
        && let Some((super::factory::BURN, bytes)) = super::sdk_envelope(&burn.msg)
        && matches!(burn.reply_on, ReplyOn::Never | ReplyOn::Error)
    {
        let staged = super::factory::price_burn(gas, store, contract, bytes, burn.gas_limit)?;
        burn.gas_limit = None;
        return price_send(gas, &staged.overlay(store), contract, payout);
    }
    let single = response.messages.len() == 1;
    let Some(sub) = response.messages.first_mut() else {
        return Ok(true);
    };
    Ok(price_send(gas, store, contract, sub)? && single)
}

fn price_send<T>(
    gas: &mut crate::wasm::SudoGas,
    store: &impl Store,
    contract: &str,
    sub: &mut cosmwasm_std::SubMsg<T>,
) -> Result<bool> {
    use cosmwasm_std::{BankMsg, CosmosMsg};
    let msg = match &sub.msg {
        CosmosMsg::Bank(BankMsg::Send { to_address, amount }) => {
            let [coin] = amount.as_slice() else {
                return Ok(false);
            };
            if coin.amount.is_zero() {
                return Ok(false);
            }
            super::bank_message(contract, to_address, amount)
        }
        msg => {
            let Some((send::MSG_SEND, bytes)) = super::sdk_envelope(msg) else {
                return Ok(false);
            };
            let msg: send::Send = super::decode(bytes)?;
            ensure!(msg.from == contract, "contract bank signer mismatch");
            msg
        }
    };
    if msg.coins.len() != 1 || send::blocked(&balances::address(&msg.to)?) {
        return Ok(false);
    }
    msg.payment()?;
    if Meter::payout(gas, store, &msg, sub.gas_limit)? {
        // Only this fully charged message may proceed through normal
        // dispatch. A capped but unpriced message must still stop replay.
        sub.gas_limit = None;
        return Ok(matches!(
            sub.reply_on,
            cosmwasm_std::ReplyOn::Never | cosmwasm_std::ReplyOn::Error
        ));
    }
    Ok(false)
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
        // The meter stays outside nested dispatch while the child accounts
        // for its own work. Resume only after pricing the complete hop.
        let mut meter = self.pool_meter.take();
        let (pool, address) = self.check_pool(id)?;
        let state = self.changes.overlay(self.store);
        fees::validate_denom(&input.denom)?;
        let rate = fees::trading_pair_fee(&state, &input.denom, output)?;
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
            let owner = balances::address(sender)?;
            let payment = pay_input(&state, &owner, &address, &input.denom, &quote, depth)?;
            let request = br#"{"get_swap_fee":{}}"#;
            let fee = if let Some(parent) = &mut meter {
                let trade = Input {
                    sender: &owner,
                    denom: &input.denom,
                    hop,
                    quote: &quote,
                };
                let (fee, complete) = parent.pool_step(|m| {
                    let paid = m.pool_fee(&state, &trade)?;
                    let before = paid.overlay(&state);
                    let (fee, complete) =
                        m.pool_call(&before, &pool.address, Call::Query, |gas| {
                            self.vm
                                .metered_query(&before, self.index, &pool.address, request, gas)
                        })?;
                    if complete {
                        m.pool_payment(
                            &before,
                            &payment.overlay(&state),
                            &owner,
                            &address,
                            &input.denom,
                        )?;
                    }
                    Ok((fee, complete))
                })?;
                if !complete {
                    meter = None;
                }
                fee
            } else {
                self.vm
                    .query(&state, Some(self.index), &pool.address, request)?
            };
            let spread = crate::pools::output::spread(&fee)?;
            self.events.taker_fee(sender, &quote.fee, &input.denom)?;
            self.events
                .transfer(sender, &pool.address, &token.to_string())?;
            let start = balances::balance(&state, sender, output)?;
            let payload = serde_json::to_vec(&Sudo {
                swap_exact_amount_in: SwapExactAmountIn {
                    sender,
                    token_in: &token,
                    token_out_denom: output,
                    token_out_min_amount: minimum.to_string(),
                    swap_fee: spread.to_string(),
                },
            })?;
            ensure!(
                depth <= MAX_DEPTH,
                "contract call depth exceeds replay limit"
            );
            let funded = payment.overlay(&state);
            let (writes, result) = if let Some(parent) = &mut meter {
                let ((outcome, priced), complete) = parent.pool_step(|m| {
                    m.pool_call(&funded, &pool.address, Call::Sudo, |gas| {
                        let (writes, mut result) = self.vm.metered_sudo(
                            &funded,
                            self.index,
                            &pool.address,
                            &payload,
                            gas,
                        )?;
                        let priced = if gas.complete
                            && let ContractResult::Ok(response) = &mut result
                        {
                            price_payout(gas, &writes.overlay(&funded), &pool.address, response)?
                        } else {
                            false
                        };
                        Ok(((writes, result), priced))
                    })
                })?;
                if !complete || !priced {
                    meter = None;
                }
                outcome
            } else {
                self.vm
                    .dispatch_result(&funded, self.index, &pool.address, None, &payload)?
            };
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
            .respond_raw(&pool.address, writes, response, depth)?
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
        if let Some(mut parent) = meter {
            let state = self.changes.overlay(self.store);
            if parent.pool_step(|m| m.pool_volume(&state, &delta, id, &input.denom))? {
                self.pool_meter = Some(parent);
            }
        }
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
