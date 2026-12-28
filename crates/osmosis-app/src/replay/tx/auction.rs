//! Osmosis block-sdk v2.1.9-mempool. The auction decorator charges the
//! winning bid in ante. MsgAuctionBid emits an event and an empty response.

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_store::tokenfactory;
use ctypes::Block;
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{Authenticated, Body, Coin, Raw, amount, balances, decode, existing_recipient, read};

pub(crate) const BID: &str = "/sdk.auction.v1.MsgAuctionBid";

#[derive(Clone, Message)]
struct Bid {
    #[prost(string, tag = "1")]
    bidder: String,
    #[prost(message, required, tag = "2")]
    coin: Coin,
    #[prost(bytes, repeated, tag = "3")]
    transactions: Vec<Vec<u8>>,
}

#[derive(Clone, Message)]
struct Params {
    #[prost(uint32, tag = "1")]
    max_bundle: u32,
    #[prost(bytes, tag = "2")]
    escrow: Vec<u8>,
    #[prost(message, required, tag = "3")]
    reserve: Coin,
    #[prost(message, required, tag = "4")]
    min_increment: Coin,
    #[prost(bool, tag = "5")]
    front_running_protection: bool,
    #[prost(bytes, tag = "6")]
    proposer_fee: Vec<u8>,
}

fn timed_body(bytes: &[u8], height: i64) -> Result<Body> {
    ensure!(
        bytes.len() <= super::MAX_TX_BYTES,
        "oversized auction transaction"
    );
    let raw: Raw = decode(bytes)?;
    let body: Body = decode(&raw.body)?;
    ensure!(
        body.timeout == u64::try_from(height)?,
        "unexpected auction timeout"
    );
    Ok(body)
}

fn validate_bundle(block: &Block, bid: &Bid) -> Result<()> {
    // For one bundled transaction there is no split sequence of signers.
    // Require the same expiry even for a different signer. The ordinary
    // transaction loop authenticates the bundle and executes it once.
    let [expected] = bid.transactions.as_slice() else {
        anyhow::bail!("expected one bundled transaction");
    };
    let txs = &block.data.txs;
    let next = txs.get(1).context("missing bundled transaction")?;
    ensure!(
        &next.0 == expected,
        "bundle does not match the next transaction"
    );
    timed_body(&txs[0].0, block.header.height)?;
    let body = timed_body(expected, block.header.height)?;
    ensure!(
        !body.messages.iter().any(|m| m.type_url == BID),
        "nested auction bid"
    );
    Ok(())
}

fn extract(
    store: &impl Store,
    signer: &Authenticated,
    coin: &Coin,
    params: &Params,
    changes: &mut Changes,
) -> Result<()> {
    ensure!(params.max_bundle >= 1, "auction bundles disabled");
    ensure!(
        params.proposer_fee == b"0",
        "auction proposer reward unsupported"
    );
    ensure!(
        coin.denom == params.reserve.denom,
        "wrong auction denomination"
    );
    let value = amount(&coin.amount)?;
    ensure!(
        value.is_positive() && value >= amount(&params.reserve.amount)?,
        "bid below reserve"
    );
    ensure!(
        store
            .get(
                tokenfactory::STORE,
                &tokenfactory::before_send_hook_key(&coin.denom)
            )?
            .is_none(),
        "auction transfer hook unsupported"
    );
    existing_recipient(store, &params.escrow)?;
    balances::transfer(
        store,
        changes,
        &signer.address,
        &params.escrow,
        &coin.denom,
        &value,
    )
}

pub(super) fn apply(
    store: &impl Store,
    block: &Block,
    index: usize,
    tx: &Authenticated,
    changes: &mut Changes,
) -> Result<()> {
    let Some(message) = tx.messages.iter().find(|m| m.type_url == BID) else {
        return Ok(());
    };
    ensure!(
        index == 0 && tx.messages.len() == 1,
        "bid must lead the block alone"
    );
    let bid: Bid = decode(&message.value)?;
    ensure!(bid.bidder == tx.sender, "auction signer mismatch");
    validate_bundle(block, &bid)?;
    // FinalizeBlock has no mempool highest bid to increment.
    let params: Params = decode(&read(store, "auction", &[1])?)?;
    extract(store, tx, &bid.coin, &params, changes)
}

#[cfg(test)]
mod tests;
