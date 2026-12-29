//! wasmd's native DistributionMsg encoder and SDK funding entry point.
use super::*;
use crate::fees::Int;
use crate::replay::rewards::community::{FUND, Fund};
use std::collections::BTreeMap;

// ConvertWasmCoinsToSdkCoins adds and sorts. The raw SDK envelope
// skips this conversion and validates the submitted order directly.
pub(super) fn encode(signer: &str, funds: Vec<Funds>) -> Result<CosmosMsg> {
    ensure!(funds.len() <= MAX_FUNDS, "invalid coin count");
    let mut totals = BTreeMap::new();
    for coin in funds {
        fees::validate_denom(&coin.denom)?;
        if coin.amount.is_zero() {
            continue;
        }
        let value = amount(coin.amount.to_string().as_bytes())?;
        let entry = totals.entry(coin.denom).or_insert_with(Int::zero);
        *entry = entry.checked_add(&value)?;
    }
    let msg = Fund {
        depositor: signer.to_owned(),
        amount: totals
            .into_iter()
            .map(|(denom, total)| Coin {
                denom,
                amount: total.marshal(),
            })
            .collect(),
    };
    Ok(CosmosMsg::Any(cosmwasm_std::AnyMsg {
        type_url: FUND.into(),
        value: msg.encode_to_vec().into(),
    }))
}

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn fund_community_pool(&mut self, sender: &str, msg: &Fund) -> Result<()> {
        let mut writes = Changes::default();
        msg.apply(&self.changes.overlay(self.store), sender, &mut writes)?;
        let coins = msg
            .amount
            .iter()
            .map(|coin| {
                Ok(format!(
                    "{}{}",
                    std::str::from_utf8(&coin.amount)?,
                    coin.denom
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        self.events
            .transfer(sender, &events::module("distribution")?, &coins.join(","))?;
        self.changes.extend(writes);
        Ok(())
    }
}
