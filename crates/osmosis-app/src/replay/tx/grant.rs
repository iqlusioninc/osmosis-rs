//! The v33 auth vesting message server. Vesting recipients get a new
//! account and all original coins in the same message cache.

use super::{Any, Authenticated, allocate, balances, decode, store_account};
use crate::replay::send::{self, coins};
use anyhow::{Result, ensure};
use celestia_proto::cosmos::{auth::v1beta1::BaseAccount, vesting::v1beta1 as pb};
use cosmos_sdk_coins::vesting::{Grant, GrantCheck, GrantKind};
use cosmos_sdk_store::auth;
use osmosis_state::{Changes, Store};
use prost::{Message, Name as _};
use serde_json::{Value, json};

pub(in crate::replay) const CREATE: &str = "/cosmos.vesting.v1beta1.MsgCreateVestingAccount";

fn request(raw: &[u8]) -> Result<pb::MsgCreateVestingAccount> {
    let msg: pb::MsgCreateVestingAccount = decode(raw)?;
    // Tag six belongs to the Celestia fork. Osmosis uses the block
    // timestamp, including when the specified end has already passed.
    ensure!(msg.start_time == 0, "unsupported Osmosis vesting field");
    Ok(msg)
}

pub(in crate::replay) fn legacy(raw: &[u8]) -> Result<Value> {
    let msg = request(raw)?;
    let mut value = json!({"amount":coins::legacy_coins(&msg.amount)?});
    if !msg.from_address.is_empty() {
        value["from_address"] = json!(msg.from_address);
    }
    if !msg.to_address.is_empty() {
        value["to_address"] = json!(msg.to_address);
    }
    if msg.end_time != 0 {
        value["end_time"] = json!(msg.end_time.to_string());
    }
    if msg.delayed {
        value["delayed"] = json!(true);
    }
    Ok(json!({"type":"cosmos-sdk/MsgCreateVestingAccount","value":value}))
}

fn wrap(base: pb::BaseVestingAccount, start: Option<i64>) -> Any {
    match start {
        Some(start_time) => Any {
            type_url: pb::ContinuousVestingAccount::type_url(),
            value: pb::ContinuousVestingAccount {
                base_vesting_account: Some(base),
                start_time,
            }
            .encode_to_vec(),
        },
        None => Any {
            type_url: pb::DelayedVestingAccount::type_url(),
            value: pb::DelayedVestingAccount {
                base_vesting_account: Some(base),
            }
            .encode_to_vec(),
        },
    }
}

fn check_recipient(
    store: &impl Store,
    checks: &[GrantCheck],
    to: &[u8],
    payment: &coins::Payment<'_>,
) -> Result<Option<u32>> {
    for check in checks {
        match check {
            GrantCheck::SendEnabled => {
                if !send::enabled_for(store, payment.iter().map(|(denom, _)| *denom))? {
                    return Ok(Some(5));
                }
            }
            GrantCheck::Blocked => {
                if send::blocked(to) {
                    return Ok(Some(4));
                }
            }
            GrantCheck::Existing => {
                if let Some(raw) = store.get("acc", &auth::account_key(to))? {
                    let existing: Any = decode(&raw)?;
                    ensure!(
                        !existing.type_url.is_empty(),
                        "missing recipient account type"
                    );
                    return Ok(Some(18));
                }
            }
        }
    }
    Ok(None)
}

pub(in crate::replay) fn apply(
    store: &impl Store,
    now: i64,
    signer: &Authenticated,
    raw: &[u8],
    changes: &mut Changes,
) -> Result<Option<u32>> {
    let checks = GrantKind::Timed.checks(crate::SDK_VERSION)?;
    let msg = request(raw)?;
    ensure!(msg.from_address == signer.sender, "vesting signer mismatch");
    let to = balances::address(&msg.to_address)?;
    let payment = coins::decode_payment(&msg.amount)?;
    if payment.is_empty() || !coins::valid(&payment) {
        return Ok(Some(10));
    }
    let Ok(grant) = Grant::for_message(crate::SDK_VERSION, 0, msg.end_time, now, msg.delayed)
    else {
        return Ok(Some(18));
    };
    if let Some(code) = check_recipient(store, checks, &to, &payment)? {
        return Ok(Some(code));
    }

    let allocation = allocate(|key| store.get("acc", key))?;
    let number = allocation.number;
    ensure!(number != u64::MAX, "account number overflow");
    let base = pb::BaseVestingAccount {
        base_account: Some(BaseAccount {
            address: msg.to_address,
            account_number: number,
            ..Default::default()
        }),
        original_vesting: msg.amount.clone(),
        end_time: grant.end,
        ..Default::default()
    };
    let mut staged = Changes::default();
    staged.set("acc", allocation.key.to_vec(), allocation.value);
    store_account(
        store,
        &mut staged,
        &to,
        number,
        &wrap(base, grant.start),
        None,
    )?;
    for (denom, _) in &payment {
        send::check_hook_for(store, denom)?;
    }
    for (denom, value) in payment {
        if let Err(error) =
            balances::transfer(store, &mut staged, &signer.address, &to, denom, &value)
        {
            if error.is::<balances::InsufficientBalance>() {
                return Ok(Some(5));
            }
            return Err(error);
        }
    }
    changes.extend(staged);
    Ok(None)
}
