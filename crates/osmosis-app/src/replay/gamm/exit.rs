//! ExitSwapShareAmountIn withdraws proportionally first. Each non-target
//! coin then trades against the pool left by the previous operation.

use super::{Coin, PoolMessage, amount, swaps};
use crate::fees::{Int, QuoteFees, validate_denom};
use crate::pools::{Hop, Kind, quote_with_fee};
use anyhow::{Result, ensure};
use osmosis_state::{Changes, OrderedStore};
use prost::Message;
use serde_json::{Value, json};

#[derive(Clone, Message)]
pub(super) struct ExitSwap {
    #[prost(string, tag = "1")]
    pub(super) sender: String,
    #[prost(uint64, tag = "2")]
    pub(super) pool: u64,
    #[prost(string, tag = "3")]
    pub(super) token_out_denom: String,
    #[prost(bytes, tag = "4")]
    pub(super) share_in_amount: Vec<u8>,
    #[prost(bytes, tag = "5")]
    pub(super) token_out_min_amount: Vec<u8>,
}

impl ExitSwap {
    pub(super) fn legacy(&self) -> Result<Value> {
        let mut fields = json!({
            "sender": self.sender,
            "token_out_denom": self.token_out_denom,
            "share_in_amount": amount(&self.share_in_amount)?.to_string(),
            "token_out_min_amount": amount(&self.token_out_min_amount)?.to_string(),
        });
        if self.pool != 0 {
            fields["pool_id"] = json!(self.pool.to_string());
        }
        Ok(json!({"type":"osmosis/gamm/exit-swap-share-amount-in", "value":fields}))
    }

    pub(super) fn split(self) -> Result<(PoolMessage, Coin)> {
        validate_denom(&self.token_out_denom)?;
        let exit = PoolMessage {
            sender: self.sender,
            pool: self.pool,
            shares: self.share_in_amount,
            limits: Vec::new(),
        };
        let minimum = Coin {
            denom: self.token_out_denom,
            amount: self.token_out_min_amount,
        };
        Ok((exit, minimum))
    }
}

pub(super) fn convert(
    store: &impl OrderedStore,
    staged: &mut Changes,
    sender: &[u8],
    pool: u64,
    coins: &[Coin],
    minimum: Coin,
    activity: &mut swaps::Activity,
) -> Result<Vec<u8>> {
    let required = amount(&minimum.amount)?;
    ensure!(required.is_positive(), "nonpositive exit minimum");
    let hop = Hop {
        pool_id: pool,
        token_out: minimum.denom,
    };
    let mut total = Int::zero();
    // ExitPool returns sorted sdk.Coins. No direct swap is needed for
    // the target coin itself, but it counts toward the signed minimum.
    for coin in coins {
        let value = amount(&coin.amount)?;
        if coin.denom == hop.token_out {
            total = total.checked_add(&value)?;
            continue;
        }
        let parent = staged.overlay(store);
        let quote = quote_with_fee(
            &parent,
            pool,
            &coin.denom,
            &hop.token_out,
            &value,
            Kind::ExactIn,
            QuoteFees::Protocol,
        )?;
        let mut step = Changes::default();
        let prices = swaps::settle_gamm(&parent, &mut step, sender, &coin.denom, &hop, &quote)?;
        total = total.checked_add(quote.output())?;
        staged.extend(step);
        activity.record(&coin.denom, &hop, prices);
    }
    ensure!(total >= required, "exit swap below minimum");
    Ok(total.marshal().encode_to_vec())
}
