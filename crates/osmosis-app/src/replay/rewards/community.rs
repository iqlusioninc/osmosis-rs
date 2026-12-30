//! Native distribution funding, including Wasm SDK messages.
use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_math::{Int, LegacyDec};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{DecCoin, FeePool, MAX_FEE_DENOMS, STORE, accrue, balances, decode};
use crate::replay::{Coin, send};

pub(in crate::replay) const FUND: &str = "/cosmos.distribution.v1beta1.MsgFundCommunityPool";

#[derive(Clone, Message)]
pub(in crate::replay) struct Fund {
    #[prost(message, repeated, tag = "1")]
    pub(in crate::replay) amount: Vec<Coin>,
    #[prost(string, tag = "2")]
    pub(in crate::replay) depositor: String,
}

impl Fund {
    pub(in crate::replay) fn apply(
        &self,
        store: &impl Store,
        signer: &str,
        changes: &mut Changes,
    ) -> Result<()> {
        ensure!(
            self.depositor == signer,
            "community pool depositor mismatch"
        );
        ensure!(
            self.amount.len() <= MAX_FEE_DENOMS,
            "too many funding denominations"
        );
        let payment = send::payment(&self.amount)?;
        fund(store, changes, &balances::address(signer)?, &payment)
    }
}

/// The distribution keeper transfers the whole coins before crediting
/// the decimal fee pool. Stage both records over the current working state.
pub(in crate::replay) fn fund(
    store: &impl Store,
    changes: &mut Changes,
    sender: &[u8],
    payment: &[(&str, Int)],
) -> Result<()> {
    let state = changes.overlay(store);
    let recipient = balances::module(STORE);
    let mut writes = Changes::default();
    for (denom, _) in payment {
        send::check_hook_for(&state, denom)?;
    }
    for (denom, value) in payment {
        balances::transfer(&state, &mut writes, sender, &recipient, denom, value)?;
    }
    credit(&state, &mut writes, payment)?;
    changes.extend(writes);
    Ok(())
}

// Account-to-module transfers precede a separate distribution keeper write.
pub(in crate::replay) fn credit(
    state: &impl Store,
    writes: &mut Changes,
    payment: &[(&str, Int)],
) -> Result<()> {
    let mut pool: FeePool = decode(&state.get(STORE, &[0])?.context("missing fee pool")?)?;
    let credit: Vec<_> = payment
        .iter()
        .map(|(denom, value)| DecCoin::new(*denom, LegacyDec::from_int(value)))
        .collect();
    pool.community_pool = accrue(&pool.community_pool, &credit)?;
    writes.set(STORE, vec![0], pool.encode_to_vec());
    Ok(())
}
