//! Decode each SDK request once for the message server or Amino signer.
use super::{Any, Result, coins, decode, pb};
use anyhow::{bail, ensure};
use serde_json::{Value, json};

pub(in crate::replay) const CREATE: &str = "/cosmos.vesting.v1beta1.MsgCreateVestingAccount";
pub(in crate::replay) const LOCK: &str = "/cosmos.vesting.v1beta1.MsgCreatePermanentLockedAccount";
pub(in crate::replay) const PERIODIC: &str =
    "/cosmos.vesting.v1beta1.MsgCreatePeriodicVestingAccount";

pub(super) enum Request {
    Timed(pb::MsgCreateVestingAccount),
    Locked(pb::MsgCreatePermanentLockedAccount),
    Periodic(pb::MsgCreatePeriodicVestingAccount),
}

impl Request {
    pub(super) fn decode(message: &Any) -> Result<Self> {
        Ok(match message.type_url.as_str() {
            CREATE => {
                let msg: pb::MsgCreateVestingAccount = decode(&message.value)?;
                // Tag six belongs to the Celestia fork. The Osmosis
                // keeper takes its continuous start from the block.
                ensure!(msg.start_time == 0, "unsupported Osmosis vesting field");
                Self::Timed(msg)
            }
            LOCK => Self::Locked(decode(&message.value)?),
            PERIODIC => Self::Periodic(decode(&message.value)?),
            _ => bail!("unknown vesting request"),
        })
    }

    pub(super) fn addresses(&self) -> (&str, &str) {
        match self {
            Self::Timed(m) => (&m.from_address, &m.to_address),
            Self::Locked(m) => (&m.from_address, &m.to_address),
            Self::Periodic(m) => (&m.from_address, &m.to_address),
        }
    }
}

fn periods(periods: &[pb::Period]) -> Result<Value> {
    // The legacy codec writes nil periods as null, and nil SDK Coins
    // as an empty JSON array even inside another period.
    if periods.is_empty() {
        return Ok(Value::Null);
    }
    let mut values = Vec::with_capacity(periods.len());
    for period in periods {
        let mut value = json!({"amount":coins::legacy_coins(&period.amount)?});
        if period.length != 0 {
            value["length"] = json!(period.length.to_string());
        }
        values.push(value);
    }
    Ok(Value::Array(values))
}

pub(in crate::replay) fn legacy(message: &Any) -> Result<Value> {
    let request = Request::decode(message)?;
    let (from, to) = request.addresses();
    let mut value = json!({});
    if !from.is_empty() {
        value["from_address"] = json!(from);
    }
    if !to.is_empty() {
        value["to_address"] = json!(to);
    }
    let name = match request {
        Request::Timed(m) => {
            value["amount"] = json!(coins::legacy_coins(&m.amount)?);
            if m.end_time != 0 {
                value["end_time"] = json!(m.end_time.to_string());
            }
            if m.delayed {
                value["delayed"] = json!(true);
            }
            "cosmos-sdk/MsgCreateVestingAccount"
        }
        Request::Locked(m) => {
            value["amount"] = json!(coins::legacy_coins(&m.amount)?);
            "cosmos-sdk/MsgCreatePermLockedAccount"
        }
        Request::Periodic(m) => {
            if m.start_time != 0 {
                value["start_time"] = json!(m.start_time.to_string());
            }
            value["vesting_periods"] = periods(&m.vesting_periods)?;
            "cosmos-sdk/MsgCreatePeriodVestAccount"
        }
    };
    Ok(json!({"type":name,"value":value}))
}
