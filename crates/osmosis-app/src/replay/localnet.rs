//! Strictly metered native execution for the local testnet.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::ValidatorUpdates;
use cosmos_sdk_store::staking;
use ctypes::proto::abci::{ExecTxResult, ResponseCheckTx};
use ctypes::{Block, Data, EvidenceData, Header, Tx, ValidatorSet};
use osmosis_state::{Changes, OrderedStore};

use super::{
    BlockContext, Receipt, Scope, check_block_txs, check_tx_sizes, decode, execute_inner,
    run_admitted, tx,
};

const VALIDATORS: usize = 4;

pub(crate) fn execute(
    store: &impl OrderedStore,
    block: &Block,
    previous: &ValidatorSet,
    current: &ValidatorSet,
) -> Result<(Changes, Vec<ExecTxResult>)> {
    ensure!(
        block.evidence.evidence.is_empty(),
        "unsupported localnet evidence"
    );
    ensure!(
        current.validators.len() == VALIDATORS,
        "wrong localnet validator count"
    );
    let validators_hash = current.hash();
    ensure!(
        validators_hash == block.header.validators_hash,
        "wrong current validator set"
    );
    ensure!(
        validators_hash == block.header.next_validators_hash,
        "unexpected validator set change"
    );
    ensure!(
        current
            .validators
            .iter()
            .any(|v| v.address == block.header.proposer_address),
        "proposer is outside the localnet validator set"
    );
    if block.header.height == crate::execution::INITIAL_HEIGHT {
        ensure!(
            block
                .last_commit
                .as_ref()
                .is_none_or(|commit| commit.height == 0 && commit.signatures.is_empty()),
            "unexpected last commit at the initial localnet height"
        );
    } else {
        ensure!(
            previous.hash() == validators_hash,
            "previous validator set changed"
        );
    }

    ensure!(
        store.get("upgrade", &[0])?.is_none(),
        "unsupported localnet upgrade"
    );
    check_block_txs(&block.data.txs)?;
    for tx in &block.data.txs {
        tx::check_localnet(
            #[cfg(feature = "wasm-runtime")]
            store,
            &tx.0,
            block.header.height,
        )?;
    }
    let transition = execute_inner(store, block, previous, Some(current), None, Scope::Localnet)?;
    ensure!(
        fixed_power(store, &transition.changes)?,
        "unexpected localnet validator update"
    );
    let receipts = transition
        .receipts
        .into_iter()
        .map(result)
        .collect::<Result<_>>()?;
    Ok((transition.changes, receipts))
}

pub(crate) enum Checks {
    Accepted(Vec<ResponseCheckTx>),
    Rejected(anyhow::Error),
}

// The local state adapter returns typed backend errors, even through
// anyhow contexts. A failed read must never poison the rejected-tx cache.
fn transaction_failure(error: anyhow::Error) -> Result<Checks> {
    if error.is::<multistore::Error>()
        || error.is::<iavl::Error>()
        || error.is::<kvdb::Error>()
        || error.is::<std::io::Error>()
    {
        return Err(error);
    }
    Ok(Checks::Rejected(error))
}

pub(crate) fn validate_txs(
    store: &impl OrderedStore,
    header: Header,
    txs: &[impl AsRef<[u8]>],
) -> Result<Checks> {
    if let Err(error) = check_tx_sizes(txs.iter().map(|tx| tx.as_ref().len())) {
        return Ok(Checks::Rejected(error));
    }
    let data = Data::new(
        txs.iter().map(|tx| Tx(tx.as_ref().to_vec())).collect(),
        0,
        None,
    );
    let block = Block::new(header, data, EvidenceData::default(), None);
    let mut changes = Changes::default();
    let checks = match dry_run(store, &block, &mut changes) {
        Ok(checks) => checks,
        Err(error) => return transaction_failure(error),
    };
    // Several individually small delegations can change voting power together.
    super::staking::power::finish_block(store, &block.header, &mut changes)?;
    if !fixed_power(store, &changes)? {
        return Ok(Checks::Rejected(anyhow::anyhow!(
            "unexpected localnet validator update"
        )));
    }
    Ok(Checks::Accepted(checks))
}

fn dry_run(
    store: &impl OrderedStore,
    block: &Block,
    changes: &mut Changes,
) -> Result<Vec<ResponseCheckTx>> {
    let mut checks = Vec::with_capacity(block.data.txs.len());
    let mut context = BlockContext::new(&block.header);
    for (index, tx) in block.data.txs.iter().enumerate() {
        tx::check_localnet(
            #[cfg(feature = "wasm-runtime")]
            store,
            &tx.0,
            block.header.height,
        )?;
        let mut ante = Changes::default();
        let admitted = tx::authenticate_at(
            &changes.overlay(store),
            block,
            index,
            &mut ante,
            #[cfg(feature = "wasm-runtime")]
            None,
        )?;
        let gas = admitted
            .gas
            .as_ref()
            .context("unmetered localnet transaction")?;
        let gas_used = gas.consumed()?;
        changes.extend(ante);
        let delivery = run_admitted(
            &changes.overlay(store),
            &mut context,
            &admitted,
            &[],
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            u32::try_from(index)?,
        )?;
        let outcome = result(delivery.receipt)?;
        changes.extend(delivery.changes);
        checks.push(ResponseCheckTx {
            gas_wanted: outcome.gas_wanted,
            gas_used,
            ..ResponseCheckTx::default()
        });
    }
    Ok(checks)
}

fn fixed_power(store: &impl OrderedStore, changes: &Changes) -> Result<bool> {
    let raw = changes
        .get(store, "staking", staking::VALIDATOR_UPDATES)?
        .context("missing staking validator updates")?;
    let updates: ValidatorUpdates = decode(&raw)?;
    Ok(updates.updates.is_empty())
}

fn result(receipt: Receipt) -> Result<ExecTxResult> {
    ensure!(
        receipt.code == 0,
        "localnet transaction failed with code {}",
        receipt.code
    );
    let gas_used = receipt.gas_used.context("unmetered localnet transaction")?;
    Ok(ExecTxResult {
        code: receipt.code,
        data: receipt.data,
        gas_wanted: receipt.gas_wanted,
        gas_used,
        ..ExecTxResult::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_errors_keep_their_identity_through_transaction_context() {
        let error = anyhow::Error::new(iavl::Error::Corrupt("test fixture"))
            .context("reading sender account");
        assert!(transaction_failure(error).is_err());
        assert!(transaction_failure(kvdb::Error("unavailable".into()).into()).is_err());
        assert!(matches!(
            transaction_failure(anyhow::anyhow!("invalid signature")),
            Ok(Checks::Rejected(_))
        ));
    }
}
