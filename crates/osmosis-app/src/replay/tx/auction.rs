//! Osmosis block-sdk v2.1.9-mempool. The auction decorator charges the
//! winning bid in ante. MsgAuctionBid emits an event and an empty response.

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_store::tokenfactory;
use ctypes::Block;
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{Authenticated, Coin, amount, balances, decode, envelope, existing_recipient, read};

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

fn validate_bundle(block: &Block, bid: &Bid, params: &Params) -> Result<()> {
    let count = bid.transactions.len();
    ensure!(
        count > 0 && u32::try_from(count)? <= params.max_bundle,
        "invalid auction bundle size"
    );
    let txs = block
        .data
        .txs
        .get(..=count)
        .context("missing bundled transaction")?;
    let height = block.header.height;
    let timeout = envelope(&txs[0].0, height)?.body.timeout();
    ensure!(
        timeout == u64::try_from(height)?,
        "unexpected auction timeout"
    );
    let bidder = balances::address(&bid.bidder)?;
    let mut previous = None;
    for (entry, expected) in txs[1..].iter().zip(&bid.transactions) {
        ensure!(&entry.0 == expected, "bundle does not match block order");
        let tx = envelope(expected, height)?;
        ensure!(
            !tx.body.messages.iter().any(|m| m.type_url == BID),
            "nested auction bid"
        );
        if tx.address == bidder {
            ensure!(
                tx.body.timeout() == timeout,
                "bidder transaction timeout mismatch"
            );
        } else if params.front_running_protection
            && let Some(signer) = &previous
        {
            // With one signer per tx, the intersection in ValidateAuctionBundle
            // can change only once, from the original signer to the bidder.
            ensure!(signer == &tx.address, "outside signer after signer change");
        }
        previous = Some(tx.address);
    }
    Ok(())
}

fn extract(
    store: &impl Store,
    signer: &Authenticated,
    coin: &Coin,
    params: &Params,
    changes: &mut Changes,
) -> Result<()> {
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
    // FinalizeBlock has no mempool highest bid to increment.
    let params: Params = decode(&read(store, "auction", &[1])?)?;
    validate_bundle(block, &bid, &params)?;
    extract(store, tx, &bid.coin, &params, changes)
}

#[cfg(test)]
mod tests;
