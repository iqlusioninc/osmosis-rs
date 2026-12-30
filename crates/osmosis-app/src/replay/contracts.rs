//! Replay successful contract calls, bank sends and native or contract pool
//! swaps. All writes remain in the candidate until its app hash is checked.

mod authz;
mod child;
mod community;
mod custom_factory;
mod events;
mod exact_in;
mod exact_out;
mod factory;
mod factory_authority;
mod factory_create;
mod hooks;
mod ibc;
mod packets;

use anyhow::{Context as _, Result, bail, ensure};
use celestia_proto::cosmos::auth::v1beta1::{BaseAccount, ModuleAccount};
use cosmwasm_std::{Addr, BankMsg, Coin as Funds, CosmosMsg, MessageInfo, ReplyOn};
use ctypes::Header;
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

use super::{Coin, amount, balances, decode, read, send, swaps, tx};
use crate::fees;
use crate::pools::CosmWasmPool as Pool;
use crate::wasm::{RawCustom, Runtime, WireResponse};

pub(super) use authz::EXEC;
pub(super) use exact_out::SwapResult;
pub(super) use packets::Outcome;

const MAX_DEPTH: usize = 8;
const MAX_MESSAGES: usize = 64;
const MAX_FUNDS: usize = 32;

// A top-level exact-input pool payment failed before sudo. A bank
// error returned by a submessage may instead have a reply handler.
#[derive(Debug)]
pub(super) struct UnpaidPoolInput;

impl std::fmt::Display for UnpaidPoolInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("insufficient funds for contract pool input")
    }
}

// This marker applies only to the bank debit before a top-level
// execution. A nested call may have a reply or hook of its own.
#[derive(Debug)]
pub(super) struct UnpaidAttachedFunds;

impl std::fmt::Display for UnpaidAttachedFunds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("insufficient funds attached to execution")
    }
}

/// Errors the application reported after dispatch. An incoming hook
/// converts a rejection to its own error acknowledgement. A direct
/// execution instead returns the originating module's code.
pub(super) fn rejection_code(error: &anyhow::Error) -> Option<u32> {
    if error.is::<crate::wasm::TransferOutOfGas>()
        || error.is::<super::meter::pool::CappedSubmessageOutOfGas>()
    {
        Some(11)
    } else if error.is::<super::meter::pool::CappedBlockingHookOutOfGas>() {
        Some(12)
    } else if error.is::<super::ibc::alias::OutboundDisabled>() {
        Some(1)
    } else if error.is::<ibc::RateLimitExceeded>() {
        Some(2)
    } else if error.is::<events::InvalidEvent>() {
        Some(cosmos_sdk_wasmd::errors::INVALID_EVENT)
    } else if error.is::<crate::wasm::ContractRejection>() {
        Some(cosmos_sdk_wasmd::errors::EXECUTE_FAILED)
    } else {
        error
            .downcast_ref::<factory::Rejected>()
            .map(|error| error.code)
    }
}

pub(super) struct Dispatch<'a, 'code, S> {
    store: &'a S,
    changes: &'a mut Changes,
    vm: &'a mut Runtime<'code>,
    index: u32,
    header: &'a Header,
    touched: &'a mut swaps::Activity,
    remaining: usize,
    pub(super) pool_meter: Option<super::meter::Meter>,
    pub(super) transfer_meter: Option<super::meter::Meter>,
    pub(super) gas_used: Option<i64>,
    capped_factory: bool,
    events: events::Events,
}

impl Pool {
    // poolmanager creates the account with the contract address as its
    // module name. Swaps also require the registered pool's code ID.
    fn account(&self, state: &impl osmosis_state::Store) -> Result<Vec<u8>> {
        let (address, code_id) = pool_identity(state, &self.address)?;
        ensure!(code_id == self.code_id, "pool contract code mismatch");
        Ok(address)
    }
}

// Pool contracts have self-named module accounts with no SDK permissions.
// Require an actual Wasm contract before accepting this account shape.
fn pool_identity(state: &impl osmosis_state::Store, owner: &str) -> Result<(Vec<u8>, u64)> {
    let address = balances::address(owner)?;
    let key = cosmos_sdk_store::auth::account_key(&address);
    let wrapper: super::Any = decode(&read(state, "acc", &key)?)?;
    check_pool_account(&wrapper, owner)?;
    let code_id = crate::wasm::contract_code_id(state, &address)?;
    Ok((address, code_id))
}
fn check_pool_account(wrapper: &super::Any, owner: &str) -> Result<BaseAccount> {
    ensure!(
        wrapper.type_url == "/cosmos.auth.v1beta1.ModuleAccount",
        "expected pool module account"
    );
    let module: ModuleAccount = decode(&wrapper.value)?;
    let base = module.base_account.context("missing pool base account")?;
    ensure!(
        module.name == owner
            && base.address == owner
            && module.permissions.is_empty()
            && base.pub_key.is_none()
            && base.sequence == 0,
        "invalid pool module account"
    );
    Ok(base)
}

// A vault uses a base account. A pool can also receive funds in a
// direct contract call, where there is no pool ID in the message.
// Restrict that exception to a self-named module with a Wasm record.
fn contract_account(
    state: &impl osmosis_state::Store,
    owner: &str,
    address: &[u8],
) -> Result<BaseAccount> {
    let key = cosmos_sdk_store::auth::account_key(address);
    let wrapper: super::Any = decode(&read(state, "acc", &key)?)?;
    let base = if wrapper.type_url == "/cosmos.auth.v1beta1.BaseAccount" {
        let base: BaseAccount = decode(&wrapper.value)?;
        ensure!(base.address == owner, "contract address mismatch");
        base
    } else {
        ensure!(address.len() == 32, "expected Wasm pool address");
        check_pool_account(&wrapper, owner)?
    };
    crate::wasm::contract_code_id(state, address)?;
    Ok(base)
}

fn bank_message(sender: &str, to: &str, amount: &[Funds]) -> send::Send {
    send::Send {
        from: sender.to_owned(),
        to: to.to_owned(),
        coins: amount
            .iter()
            .map(|coin| Coin {
                denom: coin.denom.clone(),
                amount: coin.amount.to_string().into_bytes(),
            })
            .collect(),
    }
}

fn funds(coin: &Coin) -> Result<Funds> {
    let amount = amount(&coin.amount)?.to_string().parse::<u128>()?;
    Ok(Funds::new(amount, &coin.denom))
}

impl<'a, 'code, S: OrderedStore> Dispatch<'a, 'code, S> {
    pub(super) fn new(
        store: &'a S,
        changes: &'a mut Changes,
        vm: &'a mut Runtime<'code>,
        index: u32,
        header: &'a Header,
        touched: &'a mut swaps::Activity,
    ) -> Self {
        Self {
            store,
            changes,
            vm,
            index,
            header,
            touched,
            remaining: MAX_MESSAGES,
            pool_meter: None,
            transfer_meter: None,
            gas_used: None,
            capped_factory: false,
            events: events::Events::default(),
        }
    }

    pub(super) fn failed_execution(
        &self,
        tx: &tx::Authenticated,
        error: anyhow::Error,
    ) -> Result<super::Delivery> {
        let mut failed = super::Delivery::failed_execution(tx, error)?;
        if self.capped_factory
            && let Some(used) = self.gas_used
        {
            failed.receipt.gas_used = Some(used);
        }
        Ok(failed)
    }

    pub(super) fn apply(&mut self, sender: &str, message: &[u8]) -> Result<Vec<u8>> {
        let exec: tx::amino::Execute = decode(message)?;
        ensure!(exec.sender == sender, "contract signer mismatch");
        self.execute_authorized(&exec)
    }

    fn execute_authorized(&mut self, exec: &tx::amino::Execute) -> Result<Vec<u8>> {
        ensure!(exec.funds.len() <= MAX_FUNDS, "too many attached coins");
        let funds = exec.funds.iter().map(funds).collect::<Result<Vec<_>>>()?;
        let data = self.execute(&exec.sender, &exec.contract, funds, &exec.msg, 0)?;
        // MsgExecuteContractResponse contains just the optional bytes in field 1.
        Ok(data.encode_to_vec())
    }

    fn payment_event(&mut self, from: &str, to: &str, funds: &[Funds]) -> Result<()> {
        self.events.transfer(
            from,
            to,
            &funds
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(","),
        )
    }

    // Attached funds target a deployed contract, whose account already exists.
    fn attach_funds(&mut self, from: &str, to: &str, funds: &[Funds]) -> Result<()> {
        ensure!((1..=MAX_FUNDS).contains(&funds.len()), "invalid coin count");
        self.payment_event(from, to, funds)?;
        let from = balances::address(from)?;
        let recipient = balances::address(to)?;
        let before = self.changes.overlay(self.store);
        contract_account(&before, to, &recipient)?;
        let mut attached = Changes::default();
        let mut previous = "";
        for coin in funds {
            fees::validate_next(previous, &coin.denom)?;
            ensure!(!coin.amount.is_zero(), "zero transfer");
            let value = amount(coin.amount.to_string().as_bytes())?;
            balances::transfer(
                &before,
                &mut attached,
                &from,
                &recipient,
                &coin.denom,
                &value,
            )?;
            previous = &coin.denom;
        }
        if let Some(meter) = &mut self.pool_meter {
            if let [coin] = funds
                && from != recipient
            {
                meter.pool_step(|m| {
                    m.execution_funds(
                        &before,
                        &attached.overlay(&before),
                        &from,
                        &recipient,
                        &coin.denom,
                    )
                })?;
            } else {
                self.pool_meter = None;
            }
        }
        self.changes.extend(attached);
        Ok(())
    }

    fn bank_send(&mut self, sender: &str, to: &str, amount: &[Funds]) -> Result<()> {
        // EncodeBankMsg skips dispatch for an empty amount. Other sends
        // follow the same bank policy as an explicit SDK MsgSend.
        if amount.is_empty() {
            return Ok(());
        }
        ensure!(amount.len() <= MAX_FUNDS, "invalid coin count");
        let msg = bank_message(sender, to, amount);
        let mut writes = Changes::default();
        self.pay(&msg, &mut writes)?;
        self.payment_event(sender, to, amount)?;
        self.changes.extend(writes);
        Ok(())
    }

    fn execute(
        &mut self,
        sender: &str,
        contract: &str,
        funds: Vec<Funds>,
        msg: &[u8],
        depth: usize,
    ) -> Result<Vec<u8>> {
        let _: serde_json::Value = serde_json::from_slice(msg).context("invalid contract JSON")?;
        if let Some(meter) = &mut self.pool_meter {
            meter.pool_step(|m| m.execution_setup(&self.changes.overlay(self.store), contract))?;
        }
        if !funds.is_empty()
            && let Err(error) = self.attach_funds(sender, contract, &funds)
        {
            if depth == 0
                && let [coin] = funds.as_slice()
                && error.is::<balances::InsufficientBalance>()
            {
                // wasmd checks send policy before transferring funds. Require
                // that policy even when the balance alone shows a shortfall.
                send::check_transfer_denom(&self.changes.overlay(self.store), &coin.denom)?;
                return Err(error).context(UnpaidAttachedFunds);
            }
            return Err(error);
        }
        self.call(
            contract,
            Some(MessageInfo {
                sender: Addr::unchecked(sender),
                funds,
            }),
            msg,
            depth,
        )
    }

    fn call(
        &mut self,
        contract: &str,
        info: Option<MessageInfo>,
        msg: &[u8],
        depth: usize,
    ) -> Result<Vec<u8>> {
        ensure!(
            depth <= MAX_DEPTH,
            "contract call depth exceeds replay limit"
        );
        let kind = if info.is_some() { "execute" } else { "sudo" };
        let store = self.changes.overlay(self.store);
        let (writes, response) = match (self.pool_meter.take(), info) {
            (Some(mut meter), Some(info)) => {
                let (outcome, complete) = meter.pool_step(|m| {
                    m.execution(|gas| {
                        self.vm
                            .metered_execute(&store, self.index, contract, info, msg, gas)
                    })
                })?;
                if complete {
                    self.pool_meter = Some(meter);
                }
                outcome
            }
            (_, info) => self.vm.dispatch(&store, self.index, contract, info, msg)?,
        };
        self.events.call(kind, contract, &response)?;
        let result = self.respond_raw(contract, writes, response, depth)?;
        Ok(result.map_or_else(Vec::new, |data| data.to_vec()))
    }

    fn respond_raw(
        &mut self,
        contract: &str,
        writes: Changes,
        response: WireResponse,
        depth: usize,
    ) -> Result<Option<cosmwasm_std::Binary>> {
        self.reserve_messages(response.messages.len())?;
        self.changes.extend(writes);
        let mut data = response.data;
        let mut pending = response.messages;
        pending.reverse();
        // A reply belongs to this contract. Process its children before
        // the next sibling, without recursing for each successive reply.
        // Each push spends the same message budget as a nested contract.
        while let Some(sub) = pending.pop() {
            ensure!(
                sub.gas_limit.is_none() || pending.is_empty(),
                "capped contract submessage must be the sole child"
            );
            let reply = self.dispatch_child_raw(contract, sub, depth)?;
            // A capped child is the sole message and cannot trigger a
            // reply. Keep its parent meter through the post-handler.
            if !self.capped_factory {
                self.pool_meter = None;
            }
            let Some(reply) = reply else {
                continue;
            };
            let (writes, response) = self.vm.reply(
                &self.changes.overlay(self.store),
                self.index,
                contract,
                &reply,
            )?;
            self.events.call("reply", contract, &response)?;
            self.reserve_messages(response.messages.len())?;
            self.changes.extend(writes);
            if response.data.is_some() {
                data = response.data;
            }
            pending.extend(response.messages.into_iter().rev());
        }
        Ok(data)
    }

    #[cfg(test)]
    fn respond(
        &mut self,
        contract: &str,
        writes: Changes,
        response: cosmwasm_std::Response,
        depth: usize,
    ) -> Result<Option<cosmwasm_std::Binary>> {
        self.respond_raw(
            contract,
            writes,
            response
                .change_custom()
                .context("empty custom test response")?,
            depth,
        )
    }

    #[cfg(test)]
    fn dispatch_child(
        &mut self,
        contract: &str,
        sub: cosmwasm_std::SubMsg,
        depth: usize,
    ) -> Result<Option<cosmwasm_std::Reply>> {
        self.dispatch_child_raw(
            contract,
            sub.change_custom()
                .context("empty custom test submessage")?,
            depth,
        )
    }

    #[cfg(test)]
    fn message(&mut self, sender: &str, message: CosmosMsg, depth: usize) -> Result<()> {
        self.message_raw(
            sender,
            message
                .change_custom()
                .context("empty custom test message")?,
            depth,
        )
    }

    fn reserve_messages(&mut self, count: usize) -> Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(count)
            .context("too many contract messages")?;
        Ok(())
    }

    fn dispatch_child_raw(
        &mut self,
        contract: &str,
        mut sub: cosmwasm_std::SubMsg<RawCustom>,
        depth: usize,
    ) -> Result<Option<cosmwasm_std::Reply>> {
        if let Some(requested) = sub.gas_limit {
            ensure!(depth == 0, "nested capped contract submessages unsupported");
            ensure!(
                sub.reply_on == ReplyOn::Never,
                "capped contract replies unsupported"
            );
            let CosmosMsg::Custom(raw) = sub.msg else {
                bail!("capped non-custom contract submessages unsupported");
            };
            self.capped_factory = true;
            self.factory_capped(contract, raw.get().as_bytes(), requested)?;
            return Ok(None);
        }
        if let CosmosMsg::Distribution(cosmwasm_std::DistributionMsg::FundCommunityPool {
            amount,
        }) = sub.msg
        {
            sub.msg = community::encode(contract, amount)?;
        }
        use cosmos_sdk_wasmd::submessage::ReplyOn as Policy;
        let policy = match sub.reply_on {
            ReplyOn::Always => Policy::Always,
            ReplyOn::Success => Policy::Success,
            ReplyOn::Error => Policy::Error,
            ReplyOn::Never => Policy::Never,
        };
        if policy != Policy::Never
            && matches!(
                &sub.msg,
                CosmosMsg::Wasm(cosmwasm_std::WasmMsg::Execute { .. })
            )
        {
            return self.execute_with_reply(contract, sub, depth + 1, policy);
        }
        let wants_reply = policy.on_success();
        // A failed child may be handled by the parent. Never turn
        // it into a transaction receipt until the reply is modeled.
        let child_error = |error: anyhow::Error| {
            if policy.on_error() {
                anyhow::anyhow!("contract error replies unsupported ({error:#})")
            } else {
                error
            }
        };
        if let CosmosMsg::Custom(raw) = &sub.msg {
            if wants_reply {
                ensure!(depth < MAX_DEPTH, "reply exceeds contract call depth");
            }
            self.factory_custom(contract, raw.get().as_bytes(), false)
                .map_err(child_error)?;
            return Ok(wants_reply
                .then(|| success_reply(sub.id, sub.payload, None, Vec::new(), Vec::new())));
        }
        let reply = if let Some(msg) = ibc::parse(contract, &sub.msg)? {
            ensure!(depth < MAX_DEPTH, "transfer exceeds contract call depth");
            let sent = self.transfer(contract, &msg).map_err(child_error)?;
            wants_reply.then(|| ibc::success(sub.id, sub.payload, sent))
        } else if wants_reply {
            ensure!(depth < MAX_DEPTH, "reply exceeds contract call depth");
            if let Some((url, bytes)) = sdk_envelope(&sub.msg) {
                let result = self
                    .sdk_with_response(contract, url, bytes, depth + 1)
                    .map_err(child_error)?;
                Some(success_reply(
                    sub.id,
                    sub.payload,
                    Some(format!("{url}Response")),
                    result,
                    Vec::new(),
                ))
            } else if let CosmosMsg::Bank(BankMsg::Send { to_address, amount }) = &sub.msg {
                self.bank_send(contract, to_address, amount)
                    .map_err(child_error)?;
                let response = (!amount.is_empty()).then(|| format!("{}Response", send::MSG_SEND));
                Some(success_reply(
                    sub.id,
                    sub.payload,
                    response,
                    Vec::new(),
                    Vec::new(),
                ))
            } else {
                bail!("unsupported non-Wasm reply");
            }
        } else {
            self.message_raw(contract, sub.msg, depth + 1)
                .map_err(child_error)?;
            None
        };
        Ok(reply)
    }

    fn message_raw(
        &mut self,
        sender: &str,
        message: CosmosMsg<RawCustom>,
        depth: usize,
    ) -> Result<()> {
        if let Some((url, bytes)) = sdk_envelope(&message) {
            return self.sdk_message(sender, url, bytes, depth);
        }
        match message {
            CosmosMsg::Bank(BankMsg::Send { to_address, amount }) => {
                self.bank_send(sender, &to_address, &amount)
            }
            CosmosMsg::Wasm(cosmwasm_std::WasmMsg::Execute {
                contract_addr,
                msg,
                funds,
            }) => {
                self.execute(sender, &contract_addr, funds, &msg, depth)?;
                Ok(())
            }
            _ => bail!("unsupported contract submessage"),
        }
    }

    fn sdk_message(&mut self, sender: &str, url: &str, bytes: &[u8], depth: usize) -> Result<()> {
        if matches!(url, factory::MINT | factory::BURN) {
            let action = if url == factory::MINT {
                factory::Action::Mint
            } else {
                factory::Action::Burn
            };
            let movement =
                factory::apply(&self.changes.overlay(self.store), sender, bytes, action)?;
            if url == factory::MINT {
                self.events.mint(&movement.account, &movement.coins)?;
            } else {
                self.events
                    .factory_burn(&movement.account, &movement.coins)?;
            }
            self.changes.extend(movement.changes);
            return Ok(());
        }
        self.sdk_with_response(sender, url, bytes, depth).map(drop)
    }

    fn sdk_with_response(
        &mut self,
        sender: &str,
        url: &str,
        bytes: &[u8],
        depth: usize,
    ) -> Result<Vec<u8>> {
        if url == factory_create::CREATE {
            return self.factory_create(sender, bytes);
        }
        if matches!(url, factory_authority::CHANGE | factory_authority::SET) {
            return self.factory_authority(sender, url, bytes);
        }
        if url == factory::FORCE {
            return self.force_transfer(sender, bytes);
        }
        if url == super::rewards::community::FUND {
            let msg = decode(bytes)?;
            self.fund_community_pool(sender, &msg)?;
            return Ok(Vec::new());
        }
        if url == send::MSG_SEND {
            // wasmd's SDK handler requires the emitting contract to be the
            // only signer. Do not trust the from_address inside the envelope.
            let msg: send::Send = decode(bytes)?;
            ensure!(msg.from == sender, "contract bank signer mismatch");
            ensure!(
                (1..=MAX_FUNDS).contains(&msg.coins.len()),
                "invalid coin count"
            );
            let amount = msg.coins.iter().map(funds).collect::<Result<Vec<_>>>()?;
            self.bank_send(sender, &msg.to, &amount)?;
            return Ok(Vec::new());
        }
        ensure!(
            matches!(url, swaps::EXACT_IN | swaps::GAMM_EXACT_IN),
            "unsupported contract message {url}"
        );
        let trade = swaps::Trade::decode(sender, url, bytes)?;
        self.swap(&trade, depth)
    }

    fn check_pool(&self, id: u64) -> Result<(Pool, Vec<u8>)> {
        let state = self.changes.overlay(self.store);
        let pool = Pool::load(&state, id)?;
        let address = pool.account(&state)?;
        Ok((pool, address))
    }

    // CosmWasm pools are active in v33. GetSpreadFactor reads a
    // LegacyDec, which the router encodes with 18 fractional digits.
    fn pool_spread(&mut self, contract: &str) -> Result<fees::LegacyDec> {
        let fee = self.vm.query(
            &self.changes.overlay(self.store),
            Some(self.index),
            contract,
            br#"{"get_swap_fee":{}}"#,
        )?;
        crate::pools::output::spread(&fee)
    }

    fn native(&mut self, sender: &str, trade: &swaps::Trade) -> Result<Vec<u8>> {
        let mut delta = Changes::default();
        let response = {
            let state = self.changes.overlay(self.store);
            trade.settle_observed(
                &state,
                &mut delta,
                self.header.time,
                self.touched,
                |event| {
                    if let swaps::Observation::Hop {
                        input,
                        hop,
                        quote,
                        prices,
                        step,
                        ..
                    } = event
                    {
                        self.events.native(
                            &step.overlay(&state),
                            sender,
                            input,
                            hop,
                            quote,
                            prices,
                        )?;
                    }
                    Ok(())
                },
            )?
        };
        self.changes.extend(delta);
        Ok(response)
    }

    fn swap(&mut self, trade: &swaps::Trade, depth: usize) -> Result<Vec<u8>> {
        let sender = trade.sender();
        let path = trade.contract_input(&self.changes.overlay(self.store))?;
        match path {
            Some(path) => self.exact_in(sender, path, depth),
            None => self.native(sender, trade),
        }
    }

    pub(super) fn exact_in(
        &mut self,
        sender: &str,
        path: swaps::ContractInput,
        depth: usize,
    ) -> Result<Vec<u8>> {
        use crate::pools;
        let account = balances::address(sender)?;
        let mut route = super::fee_shares::RouteFees::default();
        let mut first = true;
        let mut transient = super::meter::pool::TransientRoute::default();
        path.settle(|input, leg, value, limit, last| {
            let first_hop = std::mem::take(&mut first);
            let hop = &leg.hop;
            let (output, fee) = if leg.contract {
                self.swap_input(
                    sender,
                    hop,
                    Coin {
                        denom: input.to_owned(),
                        amount: value.marshal(),
                    },
                    limit,
                    depth,
                )?
            } else {
                let mut delta = Changes::default();
                let (prices, output, fee) = {
                    let state = self.changes.overlay(self.store);
                    let quote = match pools::swap_input(
                        &state,
                        hop.pool_id,
                        input,
                        &hop.token_out,
                        value,
                    ) {
                        Ok(quote) => quote,
                        Err(error) => {
                            return Err(swaps::input_error(
                                self.store,
                                self.changes,
                                &account,
                                input,
                                error,
                            ));
                        }
                    };
                    let prices = swaps::apply_hop(
                        &state,
                        &mut delta,
                        swaps::Trader {
                            account: &account,
                            time: self.header.time,
                        },
                        input,
                        hop,
                        &quote,
                        swaps::Execution::ExactIn(Some(limit)),
                    )?;
                    let payment = super::meter::pool::Input {
                        sender: &account,
                        denom: input,
                        hop,
                        quote: quote.input(),
                    };
                    if let Some(meter) = &mut self.pool_meter {
                        let complete = meter.pool_step(|m| match (&quote, &prices) {
                            (pools::Estimate::Balancer(_), super::twap::Prices::Gamm(pool))
                                if first_hop && input == "uosmo" =>
                            {
                                let address = balances::address(pool.address())?;
                                m.balancer_input(
                                    &state,
                                    &delta.overlay(&state),
                                    &payment,
                                    &address,
                                    &mut transient,
                                )?;
                                Ok(true)
                            }
                            (pools::Estimate::Concentrated(result), _) => m.concentrated_step(
                                &state,
                                &delta,
                                &payment,
                                result,
                                &mut transient,
                                &result.output < limit,
                            ),
                            _ => Ok(false),
                        })?;
                        if !complete || quote.output() < limit {
                            self.pool_meter = None;
                        }
                    }
                    ensure!(
                        quote.output() >= limit,
                        swaps::MinimumOutput::native(&quote)
                    );
                    self.events.native(
                        &delta.overlay(&state),
                        sender,
                        input,
                        hop,
                        &quote,
                        &prices,
                    )?;
                    (prices, quote.output().clone(), quote.input().fee.clone())
                };
                self.touched.record(input, hop, prices);
                self.changes.extend(delta);
                (output, fee)
            };
            route.charge(input, &fee)?;
            if last {
                std::mem::take(&mut route).accrue(self.store, self.changes, &hop.token_out)?;
            }
            Ok(output)
        })
    }
}

#[allow(deprecated, reason = "Osmosis v33 adapters use the Stargate encoding")]
fn sdk_envelope<T>(message: &CosmosMsg<T>) -> Option<(&str, &[u8])> {
    match message {
        CosmosMsg::Any(any) => Some((&any.type_url, &any.value)),
        CosmosMsg::Stargate { type_url, value } => Some((type_url, value)),
        _ => None,
    }
}

fn execute_reply(
    id: u64,
    payload: cosmwasm_std::Binary,
    data: Vec<u8>,
    events: Vec<cosmwasm_std::Event>,
) -> cosmwasm_std::Reply {
    success_reply(
        id,
        payload,
        Some("/cosmwasm.wasm.v1.MsgExecuteContractResponse".to_owned()),
        data.encode_to_vec(),
        events,
    )
}

/// wasmd v0.54 returns both legacy data and typed responses. Only a
/// Wasm submessage exposes its events to the parent. Gas used stays zero.
#[allow(
    deprecated,
    reason = "wasmd v0.54 returns both legacy data and typed replies"
)]
fn success_reply(
    id: u64,
    payload: cosmwasm_std::Binary,
    type_url: Option<String>,
    value: Vec<u8>,
    events: Vec<cosmwasm_std::Event>,
) -> cosmwasm_std::Reply {
    use cosmwasm_std::{Binary, MsgResponse, Reply, SubMsgResponse, SubMsgResult};

    let value = Binary::from(value);
    Reply {
        id,
        payload,
        gas_used: 0,
        result: SubMsgResult::Ok(SubMsgResponse {
            events,
            data: (!value.is_empty()).then(|| value.clone()),
            msg_responses: type_url
                .map(|type_url| MsgResponse { type_url, value })
                .into_iter()
                .collect(),
        }),
    }
}

#[cfg(test)]
mod tests;
