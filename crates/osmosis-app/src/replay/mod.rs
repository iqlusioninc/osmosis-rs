//! Reconstruct the writes of a narrow subset of finalized osmosis-1 blocks.
//!
//! A computed write set is a candidate. Only the next signed app hash can
//! authenticate it as complete. This is not an ABCI proposal validator.

#[cfg(feature = "wasm-runtime")]
mod alloy;
mod authz;
#[cfg(test)]
mod bank_batch;
mod begin;
#[cfg(feature = "wasm-runtime")]
mod contracts;
#[cfg(test)]
mod deposit_tests;
mod epochs;
mod evidence;
mod fee_shares;
mod gamm;
#[cfg(test)]
mod gas_tests;
mod governance;
#[cfg(test)]
mod governance_tests;
mod ibc;
mod liquidity;
#[cfg(feature = "localnet")]
pub(crate) mod localnet;
mod lockup;
mod meter;
use meter::registration;
#[cfg(test)]
mod proposal_tests;
mod protocol;
#[cfg(test)]
pub(crate) mod recorded;
mod restrictions;
mod rewards;
#[cfg(test)]
mod rounded_gamm;
mod send;
pub(crate) mod staking;
mod swaps;
mod twap;
#[cfg(feature = "wasm-runtime")]
pub(crate) use rewards::withdraw::delegation_rewards;
#[cfg(feature = "wasm-runtime")]
pub(crate) use twap::arithmetic_to_now;
mod tx;
#[cfg(test)]
mod valset_tests;
mod votes;

pub use votes::record_votes;

use anyhow::{Context as _, Result, ensure};
use ctypes::{Block, proto::abci::ExecTxResult};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use crate::bank as balances;
use crate::codec::{Coin, amount, decode};

/// All writes computed for a height and the transaction outputs available
/// for comparison with the next header's results commitment.
pub struct Transition {
    /// Final values in SDK cache-store order.
    pub changes: Changes,
    receipts: Vec<Receipt>,
}

struct Receipt {
    code: u32,
    gas_wanted: i64,
    gas_used: Option<i64>,
    data: Vec<u8>,
}

impl Transition {
    /// Number of transactions whose gas used is independently computed.
    /// After `check_results` succeeds, this counts exact matches against
    /// the signed results, including failures and zero-gas transactions.
    #[must_use]
    pub fn metered_txs(&self) -> usize {
        self.receipts
            .iter()
            .filter(|r| r.gas_used.is_some())
            .count()
    }

    /// Compare the result code, response data and requested gas with
    /// independently authenticated ABCI results. Compare gas used when
    /// the replay implements every charge for this transaction.
    pub fn check_results(&self, results: &[ExecTxResult]) -> Result<()> {
        ensure!(
            self.receipts.len() == results.len(),
            "wrong transaction result count"
        );
        for (index, (receipt, result)) in self.receipts.iter().zip(results).enumerate() {
            ensure!(
                result.code == receipt.code,
                "result code mismatch for transaction {index}"
            );
            ensure!(
                result.gas_wanted == receipt.gas_wanted,
                "gas wanted mismatch for transaction {index}"
            );
            if let Some(used) = receipt.gas_used {
                ensure!(
                    result.gas_used == used,
                    "gas used mismatch for transaction {index}, computed {used}, signed {}",
                    result.gas_used
                );
            }
            ensure!(
                result.data == receipt.data,
                "response mismatch for transaction {index}"
            );
        }
        Ok(())
    }
}

/// Compute block writes using only the parent state and authenticated block
/// bytes. Reject unsupported block shapes. Compare the resulting IAVL root
/// with the next verified app hash before committing any changes.
pub fn execute(
    store: &impl OrderedStore,
    block: &Block,
    previous: &ctypes::ValidatorSet,
) -> Result<Transition> {
    execute_inner(store, block, previous, None, None, Scope::Mainnet)
}

/// Replay a block with code read from the verified state directory.
/// Unrecognized calls and unsupported submessages fail the whole candidate.
#[cfg(feature = "wasm-runtime")]
pub fn execute_with_contracts(
    store: &impl OrderedStore,
    block: &Block,
    previous: &ctypes::ValidatorSet,
    dir: &std::path::Path,
) -> Result<Transition> {
    execute_inner(store, block, previous, None, Some(dir), Scope::Mainnet)
}

/// Replay with the authenticated set for this height as well as the
/// previous commit. The current set also binds the original voting power
/// of validators penalized before the prior staking snapshot was recorded.
pub fn execute_with_validators(
    store: &impl OrderedStore,
    block: &Block,
    previous: &ctypes::ValidatorSet,
    current: &ctypes::ValidatorSet,
    dir: Option<&std::path::Path>,
) -> Result<Transition> {
    ensure!(
        current.hash() == block.header.validators_hash,
        "current validator set does not match block"
    );
    execute_inner(store, block, previous, Some(current), dir, Scope::Mainnet)
}

fn check_block_txs(txs: &[ctypes::Tx]) -> Result<()> {
    check_tx_sizes(txs.iter().map(|tx| tx.0.len()))
}

fn check_tx_sizes(sizes: impl ExactSizeIterator<Item = usize>) -> Result<()> {
    const MAX_TRANSACTIONS: usize = 128;
    // Keep the previous 64 x 128 KiB ceiling for transaction bytes.
    const MAX_BLOCK_TX_BYTES: usize = 8 * 1024 * 1024;
    ensure!(
        sizes.len() <= MAX_TRANSACTIONS,
        "block exceeds the replay transaction limit"
    );
    let mut remaining = MAX_BLOCK_TX_BYTES;
    for size in sizes {
        ensure!(size <= tx::MAX_TX_BYTES, "oversized replay transaction");
        remaining = remaining
            .checked_sub(size)
            .context("block exceeds the replay transaction byte limit")?;
    }
    Ok(())
}

enum Scope {
    Mainnet,
    #[cfg(feature = "localnet")]
    Localnet,
}

impl Scope {
    fn has_last_commit(&self, block: &Block) -> Result<bool> {
        let header = &block.header;
        ensure!(header.height > 1, "cannot replay genesis");
        match self {
            Self::Mainnet => {
                ensure!(header.chain_id == "osmosis-1", "expected osmosis-1");
                Ok(true)
            }
            #[cfg(feature = "localnet")]
            Self::Localnet => {
                ensure!(
                    header.chain_id == crate::execution::CHAIN_ID,
                    "wrong local chain ID"
                );
                Ok(header.height != crate::execution::INITIAL_HEIGHT)
            }
        }
    }
}

fn execute_inner(
    store: &impl OrderedStore,
    block: &Block,
    previous: &ctypes::ValidatorSet,
    current: Option<&ctypes::ValidatorSet>,
    dir: Option<&std::path::Path>,
    scope: Scope,
) -> Result<Transition> {
    #[cfg(not(feature = "wasm-runtime"))]
    ensure!(dir.is_none(), "contract execution requires wasm support");
    let has_last_commit = scope.has_last_commit(block)?;
    check_block_txs(&block.data.txs)?;
    let mut changes = Changes::default();
    let mut context = BlockContext::new(&block.header);
    let mut epoch = swaps::Activity::default();
    epochs::run(
        store,
        block.header.time,
        block.header.height,
        &mut changes,
        &mut epoch,
    )?;
    let history = begin::apply(store, block, &mut changes, current)?;
    if has_last_commit {
        let mut allocation = Changes::default();
        rewards::allocate(
            &changes.overlay(store),
            &mut allocation,
            block.header.height,
            previous,
        )?;
        changes.extend(allocation);
        let votes = votes::apply(
            &changes.overlay(store),
            block,
            previous,
            history.active(),
            &mut context,
        )?;
        changes.extend(votes);
    }
    if !block.evidence.evidence.is_empty() {
        let items = block.evidence.evidence.iter().flat_map(|item| item.abci());
        let penalties = evidence::apply(&changes.overlay(store), &mut context, items)?;
        changes.extend(penalties);
    }
    history.persist(&mut changes)?;
    #[cfg(feature = "localnet")]
    if matches!(scope, Scope::Localnet) {
        let mut writes = Changes::default();
        ibc::begin_localhost(&changes.overlay(store), &block.header, &mut writes)?;
        changes.extend(writes);
    }
    #[cfg(feature = "wasm-runtime")]
    let mut vm = dir
        .map(|path| crate::wasm::Runtime::new(path, &block.header))
        .transpose()?;
    let mut receipts = Vec::new();
    let mut block_prices = epoch.prices;
    for index in 0..block.data.txs.len() {
        let mut ante = Changes::default();
        let admission = tx::authenticate_at(
            &changes.overlay(store),
            block,
            index,
            &mut ante,
            #[cfg(feature = "wasm-runtime")]
            vm.as_mut(),
        )?;
        changes.extend(ante);
        let delivered = run_admitted(
            &changes.overlay(store),
            &mut context,
            &admission,
            &epoch.swaps,
            #[cfg(feature = "wasm-runtime")]
            vm.as_mut(),
            #[cfg(feature = "wasm-runtime")]
            u32::try_from(index)?,
        )?;
        #[cfg(feature = "wasm-runtime")]
        let delivered = if let Some(hooks) = admission.hooks {
            delivered.confirm(|messages| {
                hooks.confirm(
                    vm.as_mut()
                        .context("smart account requires a Wasm runtime")?,
                    &messages.overlay(&changes.overlay(store)),
                    u32::try_from(index)?,
                )
            })?
        } else {
            delivered
        };
        // BaseApp commits the post-handler cache only after a successful
        // transaction. Until then the earlier epoch hooks remain pending.
        if delivered.receipt.code == 0 {
            epoch.swaps.clear();
        }
        changes.extend(delivered.changes);
        block_prices.extend(delivered.touched.prices);
        receipts.push(delivered.receipt);
    }

    governance::finish(store, block.header.time, &mut changes)?;
    changes.extend(lockup::maturity::finish(
        &changes.overlay(store),
        block.header.height,
        block.header.time,
    )?);
    staking::power::finish_block(store, &block.header, &mut changes)?;
    staking::complete(
        store,
        block.header.time,
        block.header.height,
        &mut changes,
        &mut context.removals,
    )?;
    // TWAP's EndBlock writes once per pool at its final price.
    for prices in block_prices.into_values() {
        twap::update(store, &mut changes, &block.header, prices)?;
    }
    changes.extend(twap::prune(&changes.overlay(store))?);
    // v33 x/poolmanager.AlloyedAssetCompositionUpdateRate.
    let update_alloys = block.header.height % 700 == 0;
    #[cfg(feature = "localnet")]
    let update_alloys = update_alloys
        && (matches!(scope, Scope::Mainnet)
            || changes
                .overlay(store)
                .first_in_range(fee_shares::STORE, &[0x0c], &[0x0d], false)?
                .is_some());
    if update_alloys {
        #[cfg(feature = "wasm-runtime")]
        {
            let vm = vm
                .as_mut()
                .context("alloy pool updates require local Wasm")?;
            let updates = alloy::update(&changes.overlay(store), vm)?;
            changes.extend(updates);
        }
        #[cfg(not(feature = "wasm-runtime"))]
        anyhow::bail!("alloy pool updates require local Wasm");
    }
    Ok(Transition { changes, receipts })
}

// Ante writes are already in the parent store when messages start.
// The SDK discards the whole message cache, including earlier successful
// messages and their swap hooks, when one message fails.
struct Delivery {
    // A failed handler may have partial writes visible to the post
    // handler. Only confirm when we know the exact message cache.
    #[cfg(feature = "wasm-runtime")]
    failed_cache: Option<Changes>,
    changes: Changes,
    touched: swaps::Activity,
    receipt: Receipt,
}

impl Delivery {
    #[cfg(feature = "wasm-runtime")]
    fn confirm(mut self, run: impl FnOnce(&Changes) -> Result<Changes>) -> Result<Self> {
        if self.receipt.code == 0 {
            self.changes.extend(run(&self.changes)?);
        } else {
            // BaseApp gives post handlers the failed message cache, then
            // discards both message and post-handler writes.
            let cache = self
                .failed_cache
                .take()
                .context("unsupported failed smart account transaction")?;
            run(&cache)?;
        }
        Ok(self)
    }

    fn failed_direct_swap(
        tx: &tx::Authenticated,
        writes: Changes,
        error: anyhow::Error,
    ) -> Result<Self> {
        #[cfg(feature = "wasm-runtime")]
        if matches!(tx.messages.as_slice(), [msg] if matches!(msg.type_url.as_str(), swaps::EXACT_IN | swaps::GAMM_EXACT_IN))
            && let Some(exhausted) = error.downcast_ref::<meter::pool::PoolOutOfGas>()
        {
            let mut failed = Self::failed(tx, 11);
            failed.receipt.gas_used = Some(i64::try_from(exhausted.0)?);
            return Ok(failed);
        }
        // The pool's fee and input transfers are message writes. The
        // failed hop's partial cache is unavailable to a post handler,
        // so leave smart-account confirmation unsupported here.
        if let [message] = tx.messages.as_slice()
            && matches!(
                message.type_url.as_str(),
                swaps::EXACT_IN
                    | swaps::GAMM_EXACT_IN
                    | swaps::SPLIT_IN
                    | swaps::EXACT_OUT
                    | swaps::GAMM_EXACT_OUT
                    | swaps::SPLIT_OUT
            )
            && error.is::<swaps::UnpaidConcentratedInput>()
        {
            return Ok(Self::failed(tx, 1));
        }
        #[cfg(feature = "wasm-runtime")]
        if let [message] = tx.messages.as_slice()
            && matches!(
                message.type_url.as_str(),
                swaps::EXACT_IN | swaps::GAMM_EXACT_IN | swaps::SPLIT_IN
            )
            && error.is::<contracts::UnpaidPoolInput>()
        {
            return Ok(Self::failed(tx, 5));
        }
        // Exact output settles the hop before charging its fee. Go
        // returns the bank error unchanged. The current hop is absent
        // from writes, so no failed cache is available for confirmation.
        if let [message] = tx.messages.as_slice()
            && matches!(
                message.type_url.as_str(),
                swaps::EXACT_OUT | swaps::GAMM_EXACT_OUT | swaps::SPLIT_OUT
            )
            && error.is::<swaps::UnpaidTakerFee>()
        {
            return Ok(Self::failed(tx, 5));
        }
        // Poolmanager checks a split limit only after all paths have
        // settled. The post handler sees those writes even on failure.
        // Earlier per-pool and per-path checks cannot use this cache.
        #[cfg(feature = "wasm-runtime")]
        if let [message] = tx.messages.as_slice() {
            let settled = match message.type_url.as_str() {
                swaps::SPLIT_IN => error.downcast_ref() == Some(&swaps::MinimumOutput::Split),
                swaps::SPLIT_OUT => error.downcast_ref() == Some(&swaps::MaximumInput::Split),
                _ => false,
            };
            if settled {
                return Ok(Self {
                    failed_cache: Some(writes),
                    ..Self::failed_swap(tx, error)?
                });
            }
        }
        if let [message] = tx.messages.as_slice()
            && matches!(
                message.type_url.as_str(),
                swaps::EXACT_IN | swaps::GAMM_EXACT_IN
            )
        {
            #[cfg(feature = "wasm-runtime")]
            if let Some(&swaps::MeteredMinimum(gas)) = error.downcast_ref() {
                let mut failed = Self::failed_swap(tx, error)?;
                failed.receipt.gas_used = Some(gas);
                return Ok(failed);
            }
            let code = if writes.iter().next().is_none() && error.is::<swaps::UnpaidTakerFee>() {
                // The first debit failed. Only ante writes are visible.
                5
            } else if error.is::<swaps::BeforeGammSettlement>()
                && let Some(rejected) = error.downcast_ref::<crate::pools::GammRejection>()
            {
                // GAMM checks scaled liquidity and output positivity
                // before the requested minimum, after the taker fee.
                rejected.code
            } else if error.is::<swaps::BeforeGammSettlement>()
                && error.downcast_ref() == Some(&swaps::MinimumOutput::Gamm)
            {
                // Earlier hops and the final fee remain visible to the
                // post handler, before the message cache is discarded.
                7
            } else {
                return Self::failed_swap(tx, error);
            };
            return Ok(Self {
                #[cfg(feature = "wasm-runtime")]
                failed_cache: Some(writes),
                ..Self::failed(tx, code)
            });
        }
        Self::failed_swap(tx, error)
    }

    #[cfg(feature = "wasm-runtime")]
    fn failed_execution(tx: &tx::Authenticated, error: anyhow::Error) -> Result<Self> {
        if let [message] = tx.messages.as_slice()
            && message.type_url == tx::amino::EXECUTE
            && error.is::<contracts::UnpaidAttachedFunds>()
        {
            return Ok(Self::failed(tx, 5));
        }
        if matches!(tx.messages.as_slice(), [message] if message.type_url == contracts::EXEC)
            && let Some(exhausted) = error.downcast_ref::<meter::pool::PoolOutOfGas>()
        {
            let mut failed = Self::failed(tx, 11);
            failed.receipt.gas_used = Some(i64::try_from(exhausted.0)?);
            return Ok(failed);
        }
        // MsgExec preserves the original bank code from the authorized
        // swap. Its partial message cache cannot be used for confirmation.
        if let [message] = tx.messages.as_slice()
            && message.type_url == contracts::EXEC
            && error.is::<contracts::UnpaidPoolInput>()
        {
            return Ok(Self::failed(tx, 5));
        }
        // An explicit contract error unwinds the entire message cache.
        // Reply handlers that might recover it stop dispatch earlier.
        if let Some(code) = contracts::rejection_code(&error) {
            let mut failed = Self::failed(tx, code);
            if let Some(exhausted) = error.downcast_ref::<crate::wasm::TransferOutOfGas>() {
                failed.receipt.gas_used = exhausted.0.map(i64::try_from).transpose()?;
            }
            return Ok(failed);
        }
        Self::failed_swap(tx, error)
    }

    fn failed_swap(tx: &tx::Authenticated, error: anyhow::Error) -> Result<Self> {
        #[cfg(feature = "wasm-runtime")]
        if error.is::<swaps::OrderbookLiquidity>() {
            return Ok(Self::failed(tx, cosmos_sdk_wasmd::errors::EXECUTE_FAILED));
        }
        if tx.messages.len() == 1 && error.is::<swaps::ExhaustedTicks>() {
            return Ok(Self::failed(tx, 1));
        }
        if let Some(reason) = error.downcast_ref::<swaps::MaximumInput>() {
            return Ok(Self::failed(tx, reason.code()));
        }
        if let Some(reason) = error.downcast_ref::<swaps::MinimumOutput>()
            && let Some(code) = reason.code()
        {
            return Ok(Self::failed(tx, code));
        }
        Err(error)
    }

    fn failed(tx: &tx::Authenticated, code: u32) -> Self {
        Self {
            #[cfg(feature = "wasm-runtime")]
            failed_cache: None,
            changes: Changes::default(),
            touched: swaps::Activity::default(),
            receipt: Receipt {
                code,
                gas_wanted: tx.gas_wanted,
                gas_used: None,
                data: Vec::new(),
            },
        }
    }
}

// The same historical-record budget covers withdrawals during delivery
// and validator queue processing in EndBlock, including rolled-back work.
struct BlockContext<'a> {
    header: &'a ctypes::Header,
    removals: rewards::removal::Removals,
}

impl<'a> BlockContext<'a> {
    fn new(header: &'a ctypes::Header) -> Self {
        Self {
            header,
            removals: rewards::removal::Removals::new(header.height, header.time.seconds),
        }
    }
}

fn run_admitted(
    store: &impl OrderedStore,
    context: &mut BlockContext<'_>,
    admitted: &tx::Admission,
    epoch: &[protocol::Swap],
    #[cfg(feature = "wasm-runtime")] vm: Option<&mut crate::wasm::Runtime<'_>>,
    #[cfg(feature = "wasm-runtime")] index: u32,
) -> Result<Delivery> {
    let mut gas = admitted.gas.clone();
    let delivery = run_messages_after_epoch(
        store,
        context,
        &admitted.tx,
        epoch,
        TxContext {
            gas: gas.as_mut(),
            locked: admitted.locked.as_deref(),
        },
        #[cfg(feature = "wasm-runtime")]
        vm,
        #[cfg(feature = "wasm-runtime")]
        index,
    )?;
    // These keepers carry the meter across contract calls. They record
    // the total only on fully metered paths, including a proven overrun.
    #[cfg(feature = "wasm-runtime")]
    if matches!(admitted.tx.messages.as_slice(), [msg] if matches!(msg.type_url.as_str(), ibc::TRANSFER | swaps::EXACT_IN | swaps::GAMM_EXACT_IN | contracts::EXEC))
    {
        return Ok(delivery);
    }
    match gas {
        Some(meter) => meter.settle(store, &admitted.tx, context.header, delivery),
        None => Ok(delivery),
    }
}

#[cfg(test)]
fn run_messages(
    store: &impl OrderedStore,
    header: &ctypes::Header,
    tx: &tx::Authenticated,
    #[cfg(feature = "wasm-runtime")] vm: Option<&mut crate::wasm::Runtime<'_>>,
    #[cfg(feature = "wasm-runtime")] index: u32,
) -> Result<Delivery> {
    run_messages_after_epoch(
        store,
        &mut BlockContext::new(header),
        tx,
        &[],
        TxContext::default(),
        #[cfg(feature = "wasm-runtime")]
        vm,
        #[cfg(feature = "wasm-runtime")]
        index,
    )
}

/// Admission computes these once for the whole transaction.
#[derive(Default)]
struct TxContext<'a> {
    gas: Option<&'a mut meter::Meter>,
    locked: Option<&'a [(String, cosmos_sdk_math::Int)]>,
}

fn run_messages_after_epoch(
    store: &impl OrderedStore,
    context: &mut BlockContext<'_>,
    tx: &tx::Authenticated,
    epoch: &[protocol::Swap],
    TxContext { mut gas, locked }: TxContext<'_>,
    #[cfg(feature = "wasm-runtime")] mut vm: Option<&mut crate::wasm::Runtime<'_>>,
    #[cfg(feature = "wasm-runtime")] index: u32,
) -> Result<Delivery> {
    let header = context.header;
    let mut locks = locked.map(std::borrow::Cow::Borrowed);
    let mut changes = Changes::default();
    let mut touched = swaps::Activity::default();
    let mut responses = Vec::with_capacity(tx.messages.len());
    #[cfg(feature = "wasm-runtime")]
    let mut gas_used = None;
    #[cfg(not(feature = "wasm-runtime"))]
    let gas_used = None;
    for message in &tx.messages {
        let mut writes = Changes::default();
        let value = {
            let parent = changes.overlay(store);
            match message.type_url.as_str() {
                tx::grant::CREATE | tx::grant::LOCK | tx::grant::PERIODIC => {
                    if let Some(code) =
                        tx::grant::apply(&parent, header.time.seconds, tx, message, &mut writes)?
                    {
                        return Ok(Delivery::failed(tx, code));
                    }
                    Vec::new()
                }
                governance::cancel::CANCEL => {
                    use governance::cancel::Outcome;
                    match governance::cancel::apply(
                        &parent,
                        header,
                        tx,
                        &message.value,
                        &mut writes,
                    )? {
                        Outcome::Cancelled(response) => response,
                        Outcome::Rejected(code) => return Ok(Delivery::failed(tx, code)),
                    }
                }
                governance::proposal::SUBMIT => {
                    use governance::proposal::Outcome;
                    match governance::proposal::apply(
                        &parent,
                        header.time,
                        tx,
                        message,
                        &mut writes,
                    )? {
                        Outcome::Submitted(proposal_id) => {
                            celestia_proto::cosmos::gov::v1::MsgSubmitProposalResponse {
                                proposal_id,
                            }
                            .encode_to_vec()
                        }
                        Outcome::Rejected(code) => return Ok(Delivery::failed(tx, code)),
                    }
                }
                governance::deposit::DEPOSIT | governance::deposit::LEGACY_DEPOSIT => {
                    if let Some(code) =
                        governance::deposit::apply(&parent, header.time, tx, message, &mut writes)?
                    {
                        return Ok(Delivery::failed(tx, code));
                    }
                    Vec::new()
                }
                governance::VOTE
                | governance::WEIGHTED
                | governance::LEGACY
                | governance::LEGACY_WEIGHTED => {
                    if let Some(code) = governance::apply(&parent, tx, message, &mut writes)? {
                        return Ok(Delivery::failed(tx, code));
                    }
                    Vec::new()
                }
                staking::delegate::create::CREATE => {
                    if let Some(code) = staking::delegate::create::apply(
                        &parent,
                        header,
                        tx,
                        &message.value,
                        &mut writes,
                    )? {
                        return Ok(Delivery::failed(tx, code));
                    }
                    Vec::new()
                }
                staking::edit::EDIT => {
                    match staking::edit::evaluate(
                        |key| parent.get("staking", key),
                        header.time,
                        tx,
                        &message.value,
                    )? {
                        staking::edit::Outcome::Updated(key, bytes) => {
                            writes.set("staking", key, bytes)
                        }
                        staking::edit::Outcome::Rejected(code) => {
                            return Ok(Delivery::failed(tx, code));
                        }
                    }
                    Vec::new()
                }
                staking::delegate::unjail::UNJAIL => {
                    if let Some(err) = staking::delegate::unjail::apply(
                        &parent,
                        header.time,
                        tx,
                        &message.value,
                        &mut writes,
                    )? {
                        return Ok(Delivery::failed(tx, err.code()));
                    }
                    Vec::new()
                }
                staking::delegate::CANCEL => {
                    staking::delegate::cancel(&parent, header, tx, &message.value, &mut writes)?
                }
                staking::delegate::UNDELEGATE => staking::delegate::undelegate(
                    &parent,
                    context,
                    tx,
                    &message.value,
                    &mut writes,
                )?,
                staking::delegate::REDELEGATE => {
                    match staking::delegate::redelegate(
                        &parent,
                        context,
                        tx,
                        &message.value,
                        &mut writes,
                    ) {
                        Err(error) if error.is::<staking::delegate::RemovedSource>() => {
                            return Ok(Delivery::failed(tx, 3));
                        }
                        result => result?,
                    }
                }
                staking::delegate::preferences::SET
                | staking::delegate::preferences::DELEGATE_SET => {
                    staking::delegate::preferences::apply(
                        &parent,
                        header.height,
                        tx,
                        message,
                        &mut writes,
                    )?
                }
                staking::delegate::DELEGATE => {
                    let payment = match staking::delegate::apply(
                        &parent,
                        header.height,
                        tx,
                        &message.value,
                        &mut writes,
                    ) {
                        Ok(value) => Some(value),
                        Err(err) if err.is::<staking::delegate::InsufficientStake>() => None,
                        Err(err) => return Err(err),
                    };
                    if let (Some(locked), Some(value)) = (&mut locks, &payment) {
                        *locked = std::borrow::Cow::Owned(tx::track_delegation(
                            &parent,
                            &mut writes,
                            tx,
                            header.time.seconds,
                            value,
                        )?);
                    }
                    // On rejection the reward period has still been advanced
                    // in the message cache. Charge it before discarding it.
                    if let Some(m) = &mut gas {
                        let charge = m.delegate(
                            &parent,
                            &writes,
                            &tx.address,
                            &message.value,
                            u64::try_from(header.height)?,
                            payment.is_none(),
                        );
                        if m.out_of_gas() {
                            return Ok(Delivery::failed(tx, 11));
                        }
                        charge?;
                    }
                    if payment.is_none() {
                        return Ok(Delivery::failed(tx, 5));
                    }
                    Vec::new()
                }
                lockup::LOCK => lockup::apply(&parent, tx, &message.value, &mut writes)?,
                lockup::unlock::BEGIN => match lockup::unlock::begin(
                    &parent,
                    header.time,
                    tx,
                    &message.value,
                    &mut writes,
                )? {
                    lockup::unlock::Outcome::Started(bytes) => bytes,
                    lockup::unlock::Outcome::Rejected(code) => {
                        return Ok(Delivery::failed(tx, code));
                    }
                },
                gamm::JOIN | gamm::EXIT | gamm::EXIT_SWAP | gamm::JOIN_EXACT_IN => {
                    gamm::apply(&parent, tx, message, &mut writes, &mut touched)?
                }
                liquidity::position::claim::SPREAD | liquidity::position::claim::INCENTIVES => {
                    liquidity::position::claim::apply(
                        &parent,
                        header.time,
                        tx,
                        message,
                        &mut writes,
                    )?
                }
                liquidity::position::withdraw::WITHDRAW => liquidity::position::withdraw::apply(
                    &parent,
                    header.time,
                    &tx.sender,
                    &decode(&message.value)?,
                    &mut writes,
                )?,
                liquidity::position::create::CREATE => liquidity::position::create::apply(
                    &parent,
                    header.time,
                    tx,
                    &message.value,
                    &mut writes,
                    &mut touched,
                )?,
                liquidity::position::ADD => liquidity::position::apply(
                    &parent,
                    header.time,
                    tx,
                    &message.value,
                    &mut writes,
                )?,
                rewards::community::FUND => {
                    let msg: rewards::community::Fund = decode(&message.value)?;
                    msg.apply(&parent, &tx.sender, &mut writes)?;
                    Vec::new()
                }
                rewards::withdraw::COMMISSION => {
                    rewards::withdraw::commission(&parent, tx, &message.value, &mut writes)?
                }
                rewards::withdraw::WITHDRAW => {
                    let outcome = rewards::withdraw::apply(
                        &parent,
                        header.height,
                        tx,
                        &message.value,
                        &mut writes,
                    )?;
                    // Charge before extending the transaction cache. The
                    // next withdrawal can change a shared balance or fee
                    // pool, including the encoded length of its value.
                    if let Some(meter) = gas.as_deref_mut() {
                        let charged = meter.direct_withdrawal(
                            &parent,
                            &writes,
                            &tx.address,
                            &message.value,
                            u64::try_from(header.height)?,
                        );
                        if meter.out_of_gas() {
                            return Ok(Delivery::failed(tx, 11));
                        }
                        charged?;
                    }
                    match outcome {
                        rewards::withdraw::Outcome::Paid(response) => response,
                        rewards::withdraw::Outcome::Rejected(err) => {
                            return Ok(Delivery::failed(tx, err.code()));
                        }
                    }
                }
                #[cfg(feature = "wasm-runtime")]
                tx::smart::register::ADD | tx::smart::register::REMOVE => {
                    writes = tx::smart::register::apply(
                        &parent,
                        &tx.sender,
                        message,
                        vm.as_deref_mut()
                            .context("authenticator change requires a Wasm runtime")?,
                        index,
                    )?;
                    // Both responses encode success as bool field 1.
                    true.encode_to_vec()
                }
                #[cfg(feature = "wasm-runtime")]
                tx::amino::EXECUTE
                | ibc::TRANSFER
                | ibc::relay::RECV
                | ibc::relay::ACK
                | contracts::EXEC => {
                    let mut dispatcher = contracts::Dispatch::new(
                        &parent,
                        &mut writes,
                        vm.as_deref_mut()
                            .context("contract execution needs a local code directory")?,
                        index,
                        header,
                        &mut touched,
                    );
                    if message.type_url == contracts::EXEC {
                        if epoch.is_empty() {
                            dispatcher.pool_meter = gas.as_deref().cloned();
                        }
                    } else {
                        dispatcher.transfer_meter = gas.as_deref().cloned();
                    }
                    let dispatched = dispatcher.apply_message(tx, message);
                    match dispatcher.finish_capped_factory(dispatched) {
                        Ok(contracts::Outcome::Data(data)) => {
                            gas_used = dispatcher.gas_used;
                            data
                        }
                        Ok(contracts::Outcome::CallbackOutOfGas) => {
                            return Ok(Delivery::failed(tx, 11));
                        }
                        Err(error)
                            if matches!(
                                message.type_url.as_str(),
                                contracts::EXEC | tx::amino::EXECUTE | ibc::TRANSFER
                            ) =>
                        {
                            return dispatcher.failed_execution(tx, error);
                        }
                        Err(error) => return Err(error),
                    }
                }
                ibc::UPDATE => {
                    ibc::apply(&parent, header, &tx.sender, &message.value, &mut writes)?
                }
                // The auction keeper has already charged the bidder in ante.
                tx::BID => Vec::new(),
                url if registration::supports(url) => {
                    let result = match registration::apply(
                        &parent,
                        header,
                        tx,
                        message,
                        locks.as_deref().unwrap_or_default(),
                        &mut writes,
                        gas.as_deref_mut(),
                    ) {
                        Err(error) if error.is::<registration::FeeBlockingHookOutOfGas>() => {
                            if tx.messages.len() != 1
                                || message.type_url != registration::CREATE
                                || locks.is_some()
                                || !epoch.is_empty()
                            {
                                return Err(error);
                            }
                            let Some(meter) = gas.as_deref_mut() else {
                                return Err(error);
                            };
                            meter.charge_recovered_blocking_post()?;
                            return Ok(Delivery::failed(tx, 11));
                        }
                        result => result,
                    };
                    if gas.as_deref().is_some_and(meter::Meter::out_of_gas) {
                        return Ok(Delivery::failed(tx, 11));
                    }
                    match result? {
                        registration::Outcome::Applied(response) => response,
                        registration::Outcome::Rejected(code) => {
                            return Ok(Delivery::failed(tx, code));
                        }
                    }
                }
                send::MSG_SEND | send::multi::MULTI_SEND => {
                    let locked = locks.as_deref().unwrap_or_default();
                    let outcome = if message.type_url == send::MSG_SEND {
                        send::apply(&parent, tx, locked, &message.value, &mut writes)
                    } else {
                        send::multi::apply(&parent, tx, locked, &message.value, &mut writes)
                    };
                    // Discard message writes on SDK rejection. Unsupported
                    // account and hook behavior must still stop replay.
                    let (value, code) = match outcome {
                        Ok(value) => (value, 0),
                        Err(error) => match send::rejection_code(&error) {
                            Some(code) => (Vec::new(), code),
                            None => return Err(error),
                        },
                    };
                    if let Some(m) = &mut gas {
                        let charge =
                            m.native_send(&parent, &writes, &tx.address, &message.value, code);
                        if m.out_of_gas() {
                            return Ok(Delivery::failed(tx, 11));
                        }
                        charge?;
                    }
                    if code != 0 {
                        return Ok(Delivery::failed(tx, code));
                    }
                    value
                }
                swaps::EXACT_IN
                | swaps::GAMM_EXACT_IN
                | swaps::SPLIT_IN
                | swaps::EXACT_OUT
                | swaps::GAMM_EXACT_OUT
                | swaps::SPLIT_OUT => {
                    let trade =
                        swaps::Trade::decode(&tx.sender, &message.type_url, &message.value)?;
                    #[cfg(feature = "wasm-runtime")]
                    let outcome = if matches!(
                        message.type_url.as_str(),
                        swaps::EXACT_OUT | swaps::GAMM_EXACT_OUT | swaps::SPLIT_OUT
                    ) && let Some(vm) = vm.as_deref_mut()
                        && let Some(path) = trade.contract_output(&parent)?
                    {
                        let mut dispatcher = contracts::Dispatch::new(
                            &parent,
                            &mut writes,
                            vm,
                            index,
                            header,
                            &mut touched,
                        );
                        match dispatcher.exact_out(&tx.sender, path) {
                            Ok(contracts::SwapResult::Data(data)) => Ok(data),
                            Ok(contracts::SwapResult::Rejected) => {
                                return Ok(Delivery::failed(tx, 5));
                            }
                            // Mixed routes settle native hops through the same keeper.
                            Err(error)
                                if error.is::<swaps::MaximumInput>()
                                    || error.is::<swaps::UnpaidTakerFee>() =>
                            {
                                Err(error)
                            }
                            Err(error) => return Err(error),
                        }
                    } else if matches!(
                        message.type_url.as_str(),
                        swaps::EXACT_IN | swaps::GAMM_EXACT_IN | swaps::SPLIT_IN
                    ) && let Some(vm) = vm.as_deref_mut()
                        && let Some(path) = trade.contract_input(&parent)?
                    {
                        let mut dispatcher = contracts::Dispatch::new(
                            &parent,
                            &mut writes,
                            vm,
                            index,
                            header,
                            &mut touched,
                        );
                        if epoch.is_empty() {
                            dispatcher.pool_meter = gas.as_deref().cloned();
                        }
                        dispatcher.exact_in(&tx.sender, path, 0)
                    } else if matches!(
                        message.type_url.as_str(),
                        swaps::EXACT_IN | swaps::GAMM_EXACT_IN
                    ) && epoch.is_empty()
                        && let Some(meter) = gas.as_deref_mut()
                    {
                        trade
                            .settle_metered_input(
                                &parent,
                                &mut writes,
                                header.time,
                                &mut touched,
                                meter,
                            )
                            .map(|(data, total)| {
                                gas_used = total;
                                data
                            })
                    } else {
                        trade.settle(&parent, &mut writes, header.time, &mut touched)
                    };
                    #[cfg(not(feature = "wasm-runtime"))]
                    let outcome = trade.settle(&parent, &mut writes, header.time, &mut touched);
                    match outcome {
                        Ok(data) => data,
                        Err(error) => return Delivery::failed_direct_swap(tx, writes, error),
                    }
                }
                other => anyhow::bail!("unsupported message {other}"),
            }
        };
        changes.extend(writes);
        responses.push(Any {
            type_url: format!("{}Response", message.type_url),
            value,
        });
    }
    if !epoch.is_empty() || !touched.swaps.is_empty() {
        let swaps = std::mem::take(&mut touched.swaps);
        let post = protocol::run(
            &changes.overlay(store),
            header,
            epoch,
            &swaps,
            &mut touched.prices,
        )?;
        changes.extend(post);
    }
    // Each response keeps the message's type URL prefix and wire order.
    Ok(Delivery {
        #[cfg(feature = "wasm-runtime")]
        failed_cache: None,
        changes,
        touched,
        receipt: Receipt {
            code: 0,
            gas_wanted: tx.gas_wanted,
            gas_used,
            data: Responses { responses }.encode_to_vec(),
        },
    })
}

fn read(store: &impl Store, name: &str, key: &[u8]) -> Result<Vec<u8>> {
    store
        .get(name, key)?
        .with_context(|| format!("missing {name} key {}", hex::encode(key)))
}

#[derive(Clone, PartialEq, Message)]
struct Any {
    #[prost(string, tag = "1")]
    type_url: String,
    #[prost(bytes, tag = "2")]
    value: Vec<u8>,
}

#[derive(Clone, Message)]
struct Responses {
    #[prost(message, repeated, tag = "2")]
    responses: Vec<Any>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_transaction_count_is_independent_of_byte_budgets() -> Result<()> {
        const KIB: usize = 1024;
        let mut small = vec![ctypes::Tx(vec![1; 1400]); 128];
        check_block_txs(&[])?;
        check_block_txs(&small[..67])?;
        check_block_txs(&small)?;
        small.push(ctypes::Tx(vec![1]));
        assert!(check_block_txs(&small).is_err());

        let mut full = vec![ctypes::Tx(vec![1; 128 * KIB]); 64];
        check_block_txs(&full)?;
        full.push(ctypes::Tx(vec![1]));
        assert!(check_block_txs(&full).is_err());
        full[0].0.push(1);
        assert!(check_block_txs(&full[..1]).is_err());
        Ok(())
    }

    #[test]
    fn absent_delegation_reverts_messages_and_keeps_the_signed_ante() -> Result<()> {
        use crate::replay::recorded::{Recording, check_balances};
        use osmosis_verify::chain::{Config, Follower, Time};
        use osmosis_verify::state::State;

        let mut rpc = Recording(serde_json::from_str(include_str!(
            "../../../osmosis-verify/tests/fixtures/absent-delegation-79262033.json"
        ))?);
        let anchor =
            hex::decode("B4BDC4160D5B460EDCB0C6A9CFB7012DE10CEA0A5CCAD531530656E136EAE7E3")?;
        let mut follower = Follower::new(&rpc, 79_262_033, &anchor, Config::default())?;
        let now = Time::from_unix(1_798_387_200, 0);
        let block = follower.advance(&rpc, now)?;
        let next = follower.advance(&rpc, now)?;
        let parent = State::new(&rpc, &block);
        let header = &block.block().header;
        let mut ante = Changes::default();
        let admitted = tx::authenticate_at(
            &parent,
            block.block(),
            0,
            &mut ante,
            #[cfg(feature = "wasm-runtime")]
            None,
        )?;
        let deliver = |proofs: &Recording, writes: &Changes| {
            run_admitted(
                &writes.overlay(&State::new(proofs, &block)),
                &mut BlockContext::new(header),
                &admitted,
                &[],
                #[cfg(feature = "wasm-runtime")]
                None,
                #[cfg(feature = "wasm-runtime")]
                0,
            )
        };
        let delivery = deliver(&rpc, &ante)?;
        assert_eq!(delivery.receipt.code, 19);
        assert_eq!(delivery.receipt.gas_used, Some(73_186));
        assert_eq!(delivery.changes.iter().count(), 0);
        Transition {
            changes: delivery.changes,
            receipts: vec![delivery.receipt],
        }
        .check_results(next.previous_results())?;
        let after = State::new(&rpc, &next);
        check_balances(&after, &ante, 2)?;
        let account = [&[1][..], &admitted.tx.address].concat();
        assert_eq!(
            ante.get(&parent, "acc", &account)?,
            after.get("acc", &account)?
        );

        // Missing evidence and invalid records must still stop replay.
        let delegation = hex::decode(
            "3114ce797e80e945c4692c589d81565ac9533152eb351450c4da006a76c30c902cb4bef807905c1f91f1ca",
        )?;
        let path = format!("data=0x{}&", hex::encode(&delegation));
        let before = rpc.0.len();
        rpc.0.retain(|p, _| !p.contains(&path));
        assert_eq!(rpc.0.len() + 1, before);
        assert!(deliver(&rpc, &ante).is_err());
        ante.set("staking", delegation, vec![0xff]);
        assert!(deliver(&rpc, &ante).is_err());
        let validator = hex::decode("211450c4da006a76c30c902cb4bef807905c1f91f1ca")?;
        ante.remove("staking", validator);
        assert_eq!(deliver(&rpc, &ante)?.receipt.code, 3);
        Ok(())
    }

    #[test]
    fn counts_only_receipts_with_a_gas_used_check() -> Result<()> {
        let mut transition = Transition {
            changes: Changes::default(),
            receipts: Vec::new(),
        };
        assert_eq!(transition.metered_txs(), 0);
        let mut results = Vec::new();
        for (code, used, expected) in [
            (0, None, 0),
            (0, Some(0), 1),
            (11, Some(52), 2),
            (1, None, 2),
        ] {
            transition.receipts.push(Receipt {
                code,
                gas_wanted: 50,
                gas_used: used,
                data: Vec::new(),
            });
            results.push(ExecTxResult {
                code,
                gas_wanted: 50,
                gas_used: used.unwrap_or(20),
                ..Default::default()
            });
            transition.check_results(&results)?;
            assert_eq!(transition.metered_txs(), expected);
        }
        results[2].gas_used -= 1;
        assert!(transition.check_results(&results).is_err());
        Ok(())
    }

    #[test]
    fn failed_receipts_bind_code_gas_and_empty_response() -> Result<()> {
        let tx = Transition {
            changes: Changes::default(),
            receipts: vec![Receipt {
                code: 1,
                gas_wanted: 330_000,
                gas_used: None,
                data: Vec::new(),
            }],
        };
        let mut result = ExecTxResult {
            code: 1,
            gas_wanted: 330_000,
            ..Default::default()
        };
        tx.check_results(std::slice::from_ref(&result))?;
        result.code = 0;
        assert!(tx.check_results(std::slice::from_ref(&result)).is_err());
        result.code = 1;
        result.gas_wanted += 1;
        assert!(tx.check_results(std::slice::from_ref(&result)).is_err());
        result.gas_wanted -= 1;
        result.data.push(0);
        assert!(tx.check_results(&[result]).is_err());
        Ok(())
    }
    #[test]
    fn tick_exhaustion_requires_a_single_executed_exact_input_swap() -> Result<()> {
        use crate::pools::{Kind, NoQuote};
        let mut tx = tx::Authenticated {
            sender: String::new(),
            address: Vec::new(),
            messages: vec![Any {
                type_url: swaps::EXACT_IN.to_owned(),
                value: Vec::new(),
            }],
            gas_wanted: 500_000,
        };
        let ticks = || anyhow::Error::new(NoQuote::NoTicks(2906)).context("hop 3");
        // Queries, unproven state, and unrelated quote failures stay errors.
        assert!(Delivery::failed_swap(&tx, ticks()).is_err());
        for error in [
            swaps::settlement_error(Kind::ExactOut, ticks()),
            swaps::settlement_error(Kind::ExactIn, NoQuote::ZeroOutput.into()),
            swaps::settlement_error(Kind::ExactIn, anyhow::anyhow!("missing proof")),
            swaps::settlement_error(
                Kind::ExactIn,
                anyhow::anyhow!("no further initialized tick in pool 2906"),
            ),
        ] {
            assert!(Delivery::failed_swap(&tx, error).is_err());
        }
        let exhausted = || swaps::settlement_error(Kind::ExactIn, ticks());
        let reverted = Delivery::failed_swap(&tx, exhausted())?;
        assert_eq!(reverted.receipt.code, 1);
        assert_eq!(reverted.receipt.gas_wanted, tx.gas_wanted);
        assert!(reverted.receipt.data.is_empty());
        assert_eq!(reverted.changes.iter().count(), 0);
        tx.messages.push(tx.messages[0].clone());
        assert!(Delivery::failed_swap(&tx, exhausted()).is_err());
        Ok(())
    }

    #[test]
    fn exact_output_taker_fee_failure_reverts_the_settled_paths() -> Result<()> {
        // At 79,295,029 the pool was paid before poolmanager tried
        // to collect the additional fee from the remaining balance.
        struct AfterPayment;
        impl osmosis_state::Store for AfterPayment {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                Ok(Some(b"283212".to_vec()))
            }
        }
        for route in [swaps::SPLIT_OUT, swaps::EXACT_OUT, swaps::GAMM_EXACT_OUT] {
            let tx = tx::Authenticated {
                sender: String::new(),
                address: vec![9; 20],
                messages: vec![Any {
                    type_url: route.to_owned(),
                    value: Vec::new(),
                }],
                gas_wanted: 1_000_000,
            };
            let fee = amount(b"294276")?;
            let debit = || {
                swaps::charge_taker_fee(
                    &AfterPayment,
                    &mut Changes::default(),
                    &tx.address,
                    "uosmo",
                    &fee,
                )
                .err()
                .context("expected an unpaid fee")
            };
            let mut settled = Changes::default();
            settled.set("bank", vec![7], vec![2]);
            let reverted = Delivery::failed_direct_swap(&tx, settled, debit()?)?;
            assert_eq!(reverted.receipt.code, 5);
            assert_eq!(reverted.receipt.gas_wanted, tx.gas_wanted);
            assert_eq!(reverted.receipt.gas_used, None);
            assert!(reverted.receipt.data.is_empty());
            assert!(reverted.changes.iter().next().is_none());
            assert!(reverted.touched.swaps.is_empty());
            #[cfg(feature = "wasm-runtime")]
            assert!(reverted.confirm(|_| Ok(Changes::default())).is_err());
            let failure = debit()?;
            let mut multiple = tx;
            multiple.messages.push(multiple.messages[0].clone());
            assert!(Delivery::failed_direct_swap(&multiple, Changes::default(), failure).is_err());
        }
        Ok(())
    }

    #[test]
    fn taker_fee_debit_requires_proven_funds_and_a_direct_swap() -> Result<()> {
        struct Balances(Option<&'static [u8]>);
        impl osmosis_state::Store for Balances {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                match self.0 {
                    Some(b"missing") => anyhow::bail!("insufficient balance"),
                    raw => Ok(raw.map(<[u8]>::to_vec)),
                }
            }
        }
        let mut tx = tx::Authenticated {
            sender: String::new(),
            address: vec![7; 20],
            messages: vec![Any {
                type_url: swaps::EXACT_IN.to_owned(),
                value: Vec::new(),
            }],
            gas_wanted: 500_000,
        };
        let fee = amount(b"42182")?;
        let attempt = |balance| {
            swaps::charge_taker_fee(
                &Balances(balance),
                &mut Changes::default(),
                &tx.address,
                "uosmo",
                &fee,
            )
        };
        attempt(Some(b"42182"))?;
        for balance in [None, Some(b"42181".as_slice())] {
            let error = attempt(balance)
                .err()
                .context("expected a failed transfer")?
                .context("executing swap");
            let failed = Delivery::failed_direct_swap(&tx, Changes::default(), error)?;
            assert_eq!(failed.receipt.code, 5);
            assert_eq!(failed.receipt.gas_wanted, tx.gas_wanted);
            assert!(failed.receipt.data.is_empty());
            assert_eq!(failed.changes.iter().count(), 0);
            assert!(failed.touched.swaps.is_empty());
            #[cfg(feature = "wasm-runtime")]
            {
                let mut called = false;
                let final_tx = failed.confirm(|messages| {
                    called = true;
                    assert_eq!(messages.iter().count(), 0);
                    let mut writes = Changes::default();
                    writes.set("wasm", vec![9], vec![1]);
                    Ok(writes)
                })?;
                assert!(called);
                assert_eq!(final_tx.changes.iter().count(), 0);
            }
        }
        for value in [b"bad".as_slice(), b"missing"] {
            assert!(
                Delivery::failed_direct_swap(
                    &tx,
                    Changes::default(),
                    attempt(Some(value))
                        .err()
                        .context("expected a failed transfer")?
                )
                .is_err()
            );
        }
        let other = balances::transfer(
            &Balances(None),
            &mut Changes::default(),
            &tx.address,
            &[1; 20],
            "uosmo",
            &fee,
        )
        .err()
        .context("expected a failed transfer")?;
        assert!(Delivery::failed_direct_swap(&tx, Changes::default(), other).is_err());
        let mut earlier = Changes::default();
        earlier.set("bank", vec![7], vec![1]);
        let failure = attempt(None).err().context("expected a failed debit")?;
        assert!(Delivery::failed_direct_swap(&tx, earlier, failure).is_err());
        #[cfg(feature = "wasm-runtime")]
        assert!(
            Delivery::failed(&tx, 5)
                .confirm(|_| Ok(Changes::default()))
                .is_err()
        );
        tx.messages[0].type_url = send::MSG_SEND.to_owned();
        assert!(
            Delivery::failed_direct_swap(
                &tx,
                Changes::default(),
                attempt(None).err().context("expected a failed transfer")?
            )
            .is_err()
        );
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn reverted_voucher_keeps_the_settled_gas_charge() -> Result<()> {
        use crate::wasm::TransferOutOfGas;

        let tx = tx::Authenticated {
            sender: String::new(),
            address: Vec::new(),
            messages: vec![Any {
                type_url: ibc::TRANSFER.to_owned(),
                value: Vec::new(),
            }],
            gas_wanted: 176_171,
        };
        for total in [Some(181_331), None] {
            let error = anyhow::Error::new(TransferOutOfGas(total)).context("authorizing transfer");
            let reverted = Delivery::failed_execution(&tx, error)?;
            assert_eq!(reverted.receipt.code, 11);
            assert_eq!(
                reverted.receipt.gas_used,
                total.map(i64::try_from).transpose()?
            );
            assert!(reverted.receipt.data.is_empty());
            assert!(reverted.changes.iter().next().is_none());
        }
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn rejected_execution_is_distinct_from_a_local_wasm_failure() -> Result<()> {
        use crate::wasm::ContractRejection;
        use cosmwasm_std::ContractResult;

        let tx = tx::Authenticated {
            sender: String::new(),
            address: Vec::new(),
            messages: vec![Any {
                type_url: contracts::EXEC.to_owned(),
                value: Vec::new(),
            }],
            gas_wanted: 500_000,
        };
        for entry in ["execution", "reply"] {
            let error = ContractRejection::response(entry, ContractResult::Err("rejected".into()))
                .err()
                .context("missing rejection")?;
            let reverted = Delivery::failed_execution(&tx, error.context("authorized message"))?;
            assert_eq!(reverted.receipt.code, 5);
            assert_eq!(reverted.receipt.gas_wanted, tx.gas_wanted);
            assert!(reverted.receipt.gas_used.is_none());
            assert!(reverted.receipt.data.is_empty());
            assert!(reverted.changes.iter().next().is_none());
            assert!(reverted.confirm(|_| Ok(Changes::default())).is_err());
        }
        let empty = ContractRejection::response("execution", ContractResult::Err(String::new()))
            .err()
            .context("empty response")?;
        assert!(Delivery::failed_execution(&tx, empty).is_err());
        let other = anyhow::anyhow!("contract execution failed: rejected");
        assert!(Delivery::failed_execution(&tx, other).is_err());
        Ok(())
    }

    #[test]
    fn only_proven_minimums_become_receipts() -> Result<()> {
        use swaps::MinimumOutput;
        let mut tx = tx::Authenticated {
            sender: String::new(),
            address: Vec::new(),
            messages: vec![Any {
                type_url: swaps::EXACT_IN.to_owned(),
                value: Vec::new(),
            }],
            gas_wanted: 500_000,
        };
        for (error, code) in [
            (MinimumOutput::Concentrated, 1),
            (MinimumOutput::Gamm, 7),
            (MinimumOutput::Split, 1),
            #[cfg(feature = "wasm-runtime")]
            (MinimumOutput::Contract, 5),
        ] {
            let reverted = Delivery::failed_swap(&tx, error.into())?;
            assert_eq!(reverted.receipt.code, code);
            assert_eq!(reverted.receipt.gas_wanted, tx.gas_wanted);
            assert!(reverted.receipt.data.is_empty());
            assert_eq!(reverted.changes.iter().count(), 0);
        }
        assert!(Delivery::failed_swap(&tx, anyhow::anyhow!("minimum output not met")).is_err());
        #[cfg(feature = "wasm-runtime")]
        assert!(Delivery::failed_swap(&tx, MinimumOutput::UncheckedReturn.into()).is_err());
        tx.messages.push(tx.messages[0].clone());
        let reverted = Delivery::failed_swap(&tx, MinimumOutput::Concentrated.into())?;
        assert_eq!(reverted.receipt.code, 1);
        assert!(Delivery::failed_swap(&tx, anyhow::anyhow!("unsupported message")).is_err());
        Ok(())
    }
}
