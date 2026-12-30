//! x/gov deposits. The two message versions share the protobuf fields
//! and v1 keeper. The signer distinguishes their legacy Amino encodings.

use super::{Any, decode, tx};
use crate::replay::{balances, send};
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::{base::v1beta1::Coin, gov::v1};
use cosmos_sdk_coins::{
    CoinTotals,
    governance::{self, DepositRule},
};
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{governance as keys, length_prefixed};
use cosmos_sdk_types::time::{
    duration_from_proto, split_unix_nanos, unix_nanos, validate_timestamp,
};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use prost::Message;
use serde_json::{Value, json};

pub(in crate::replay) const DEPOSIT: &str = "/cosmos.gov.v1.MsgDeposit";
pub(in crate::replay) const LEGACY_DEPOSIT: &str = "/cosmos.gov.v1beta1.MsgDeposit";
const STORE: &str = "gov";

pub(in crate::replay) fn legacy(message: &Any) -> Result<Value> {
    let msg: v1::MsgDeposit = decode(&message.value)?;
    let modern = message.type_url == DEPOSIT;
    let name = if modern {
        "cosmos-sdk/v1/MsgDeposit"
    } else {
        "cosmos-sdk/MsgDeposit"
    };
    let coins = legacy_coins(&msg.amount)?;
    let amounts = if modern && coins.is_empty() {
        Value::Null
    } else {
        Value::Array(coins)
    };
    let mut value = json!({"amount":amounts,"proposal_id":msg.proposal_id.to_string()});
    if !msg.depositor.is_empty() {
        value["depositor"] = json!(msg.depositor);
    }
    Ok(json!({"type":name,"value":value}))
}

pub(super) fn legacy_coins(input: &[Coin]) -> Result<Vec<Value>> {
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

pub(super) type Payment<'a> = Vec<(&'a str, Int)>;

// The wire decoder runs before the keeper. Stop on an unsupported wire
// spelling, leaving the keeper's error code for decoded invalid coins.
pub(super) fn decode_payment(coins: &[Coin]) -> Result<Payment<'_>> {
    let mut result = Vec::with_capacity(coins.len());
    for coin in coins {
        let raw = coin.amount.as_bytes();
        let n = Int::unmarshal(raw)?;
        ensure!(n.marshal() == raw, "noncanonical governance amount");
        result.push((coin.denom.as_str(), n));
    }
    Ok(result)
}

fn valid(coins: &Payment<'_>) -> bool {
    let mut previous = "";
    for (denom, n) in coins {
        if !n.is_positive() || crate::fees::validate_next(previous, denom).is_err() {
            return false;
        }
        previous = denom;
    }
    true
}

pub(super) fn payment(coins: &[Coin]) -> Result<Payment<'_>> {
    let result = decode_payment(coins)?;
    ensure!(valid(&result), "invalid stored governance amount");
    Ok(result)
}

fn parts<'a>(coins: &'a [(&str, Int)]) -> impl Iterator<Item = (&'a str, &'a Int)> {
    coins.iter().map(|(d, n)| (*d, n))
}

fn add(previous: &[Coin], paid: &Payment<'_>) -> Result<Vec<Coin>> {
    let mut total = CoinTotals::default();
    for (d, n) in payment(previous)? {
        total.add(d.to_owned(), n)?;
    }
    for (d, n) in paid {
        total.add((*d).to_owned(), n.clone())?;
    }
    Ok(total
        .into_iter()
        .map(|(denom, n)| Coin {
            denom,
            amount: n.to_string(),
        })
        .collect())
}

pub(super) fn deadline(time: Time, seconds: i64, nanos: i32) -> Result<Time> {
    let span = duration_from_proto(seconds, nanos).context("invalid governance period")?;
    let (seconds, nanos) =
        split_unix_nanos(unix_nanos(time.seconds, time.nanos) + i128::from(span));
    let seconds = i64::try_from(seconds)?;
    validate_timestamp(seconds, nanos).context("invalid governance deadline")?;
    Ok(Time::from_unix(seconds, nanos))
}

fn activate(
    proposal: &mut v1::Proposal,
    params: &v1::Params,
    time: Time,
    changes: &mut Changes,
) -> Result<()> {
    let period = if proposal.expedited {
        params.expedited_voting_period
    } else {
        params.voting_period
    }
    .context("missing governance voting period")?;
    let until = deadline(time, period.seconds, period.nanos)?;
    let start = proposal.voting_start_time.get_or_insert_default();
    start.seconds = time.seconds;
    start.nanos = time.nanos;
    let end = proposal.voting_end_time.get_or_insert_default();
    end.seconds = until.seconds;
    end.nanos = until.nanos;
    proposal.status = v1::ProposalStatus::VotingPeriod as i32;
    let old = proposal
        .deposit_end_time
        .context("missing deposit deadline")?;
    let id = proposal.id;
    changes.remove(
        STORE,
        keys::queue_key(keys::INACTIVE_QUEUE, old.seconds, old.nanos, id),
    );
    changes.set(
        STORE,
        keys::queue_key(keys::ACTIVE_QUEUE, end.seconds, end.nanos, id),
        id.to_be_bytes().to_vec(),
    );
    Ok(())
}

pub(in crate::replay) fn apply(
    store: &impl Store,
    time: Time,
    tx: &tx::Authenticated,
    message: &Any,
    changes: &mut Changes,
) -> Result<Option<u32>> {
    let msg: v1::MsgDeposit = decode(&message.value)?;
    ensure!(msg.depositor == tx.sender, "governance depositor mismatch");
    // The SDK validates the amount before reading the proposal.
    let paid = decode_payment(&msg.amount)?;
    if paid.is_empty() || !valid(&paid) {
        return Ok(Some(10));
    }
    let id = msg.proposal_id;
    let proposal_key = keys::proposal(id);
    let proposal: v1::Proposal = decode(
        &store
            .get(STORE, &proposal_key)?
            .context("missing governance proposal")?,
    )?;
    ensure!(proposal.id == id, "mismatched proposal ID");
    let pending = v1::ProposalStatus::DepositPeriod as i32;
    let voting = v1::ProposalStatus::VotingPeriod as i32;
    if proposal.status != pending && proposal.status != voting {
        return Ok(Some(3));
    }
    credit(store, time, tx, proposal, &params(store)?, &paid, changes)
}

pub(super) fn params(store: &impl Store) -> Result<v1::Params> {
    decode(
        &store
            .get(STORE, &[keys::PARAMS])?
            .context("missing governance parameters")?,
    )
}

fn minimum(params: &v1::Params, expedited: bool) -> Result<Payment<'_>> {
    payment(if expedited {
        &params.expedited_min_deposit
    } else {
        &params.min_deposit
    })
}

fn allowed(params: &v1::Params, paid: &Payment<'_>) -> bool {
    governance::deposit_denoms_allowed(
        crate::SDK_VERSION,
        params.min_deposit.iter().map(|c| c.denom.as_str()),
        paid.iter().map(|(d, _)| *d),
    )
}

// SubmitProposal validates the rounded initial minimum first. The
// later AddDeposit step also applies the per-payment rule below.
pub(super) fn validate_initial(
    params: &v1::Params,
    expedited: bool,
    paid: &Payment<'_>,
) -> Result<Option<u32>> {
    if !valid(paid) {
        return Ok(Some(10));
    }
    let minimum = minimum(params, expedited)?;
    let ratio = LegacyDec::from_str_go(&params.min_initial_deposit_ratio)?;
    if governance::deposit_shortfall(
        crate::SDK_VERSION,
        DepositRule::Initial,
        parts(paid),
        parts(&minimum),
        &ratio,
    )?
    .is_some()
    {
        return Ok(Some(16));
    }
    Ok((!allowed(params, paid)).then_some(23))
}

pub(super) fn credit(
    store: &impl Store,
    time: Time,
    tx: &tx::Authenticated,
    mut proposal: v1::Proposal,
    params: &v1::Params,
    paid: &Payment<'_>,
    changes: &mut Changes,
) -> Result<Option<u32>> {
    let id = proposal.id;
    let proposal_key = keys::proposal(id);
    let pending = v1::ProposalStatus::DepositPeriod as i32;
    let voting = v1::ProposalStatus::VotingPeriod as i32;
    let minimum = minimum(params, proposal.expedited)?;
    let ratio = LegacyDec::from_str_go(&params.min_deposit_ratio)?;
    if !allowed(params, paid) {
        return Ok(Some(23));
    }
    if governance::deposit_shortfall(
        crate::SDK_VERSION,
        DepositRule::Each,
        parts(paid),
        parts(&minimum),
        &ratio,
    )?
    .is_some()
    {
        return Ok(Some(16));
    }
    let mut staged = Changes::default();
    let module = balances::module(STORE);
    for (denom, _) in paid {
        send::check_hook_for(store, denom)?;
    }
    for (denom, value) in paid {
        if let Err(error) =
            balances::transfer(store, &mut staged, &tx.address, &module, denom, value)
        {
            if error.is::<balances::InsufficientBalance>() {
                return Ok(Some(5));
            }
            return Err(error);
        }
    }
    proposal.total_deposit = add(&proposal.total_deposit, paid)?;
    if proposal.status == pending
        && governance::is_all_gte(parts(&payment(&proposal.total_deposit)?), parts(&minimum))
    {
        activate(&mut proposal, params, time, &mut staged)?;
    }
    let index =
        keys::voting_period(crate::SDK_VERSION, id).context("missing voting period index")?;
    if proposal.status == voting {
        staged.set(STORE, index.to_vec(), vec![1]);
    } else {
        staged.remove(STORE, index.to_vec());
    }
    staged.set(STORE, proposal_key.to_vec(), proposal.encode_to_vec());
    let key = keys::deposit(id, &length_prefixed(&tx.address)?);
    let mut entry = match store.get(STORE, &key)? {
        Some(raw) => decode::<v1::Deposit>(&raw)?,
        None => v1::Deposit {
            proposal_id: id,
            depositor: tx.sender.clone(),
            amount: Vec::new(),
        },
    };
    ensure!(
        entry.proposal_id == id && entry.depositor == tx.sender,
        "mismatched governance deposit"
    );
    entry.amount = add(&entry.amount, paid)?;
    staged.set(STORE, key, entry.encode_to_vec());
    changes.extend(staged);
    Ok(None)
}
