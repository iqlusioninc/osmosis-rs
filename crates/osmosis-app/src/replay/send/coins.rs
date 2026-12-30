//! SDK protobuf payments used by the vesting and governance messages.
use anyhow::{Result, ensure};
use celestia_proto::cosmos::base::v1beta1::Coin;
use cosmos_sdk_math::Int;
use serde_json::{Value, json};

pub(in crate::replay) fn legacy_coins(input: &[Coin]) -> Result<Vec<Value>> {
    input
        .iter()
        .map(|c| {
            Ok(json!({
                "denom":c.denom,
                "amount":crate::codec::amount(c.amount.as_bytes())?.to_string(),
            }))
        })
        .collect()
}

pub(in crate::replay) type Payment<'a> = Vec<(&'a str, Int)>;

// The wire decoder runs before the keeper. Stop on an unsupported wire
// spelling, leaving the keeper's error code for decoded invalid coins.
pub(in crate::replay) fn decode_payment(coins: &[Coin]) -> Result<Payment<'_>> {
    let mut result = Vec::with_capacity(coins.len());
    for coin in coins {
        let raw = coin.amount.as_bytes();
        let n = Int::unmarshal(raw)?;
        ensure!(n.marshal() == raw, "noncanonical coin amount");
        result.push((coin.denom.as_str(), n));
    }
    Ok(result)
}

pub(in crate::replay) fn valid(coins: &Payment<'_>) -> bool {
    let mut previous = "";
    for (denom, n) in coins {
        if !n.is_positive() || crate::fees::validate_next(previous, denom).is_err() {
            return false;
        }
        previous = denom;
    }
    true
}
