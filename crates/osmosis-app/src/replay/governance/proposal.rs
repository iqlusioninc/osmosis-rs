//! v1 proposal submission. Recording an action and executing it after
//! a successful vote are separate keeper operations.

use super::{Any, decode, deposit, tx};
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::gov::v1;
use celestia_proto::ibc::core::client::v1::MsgRecoverClient;
use cosmos_sdk_store::governance as keys;
use ctypes::Time;
use osmosis_state::{Changes, Store};
use prost::Name as _;
use serde_json::{Value, json};

const STORE: &str = "gov";
pub(in crate::replay) const SUBMIT: &str = "/cosmos.gov.v1.MsgSubmitProposal";

fn recovery(msg: &celestia_proto::Any) -> Result<MsgRecoverClient> {
    ensure!(
        msg.type_url == MsgRecoverClient::type_url(),
        "unsupported governance action {}",
        msg.type_url
    );
    decode(&msg.value)
}

fn legacy_action(msg: &celestia_proto::Any) -> Result<Value> {
    let action = recovery(msg)?;
    let mut value = json!({});
    for (key, field) in [
        ("signer", action.signer),
        ("subject_client_id", action.subject_client_id),
        ("substitute_client_id", action.substitute_client_id),
    ] {
        if !field.is_empty() {
            value[key] = json!(field);
        }
    }
    Ok(json!({"type":"cosmos-sdk/MsgRecoverClient","value":value}))
}

pub(in crate::replay) fn legacy(message: &Any) -> Result<Value> {
    let msg: v1::MsgSubmitProposal = decode(&message.value)?;
    let coins = deposit::legacy_coins(&msg.initial_deposit)?;
    let mut value = json!({"initial_deposit":coins});
    if !msg.messages.is_empty() {
        value["messages"] = Value::Array(
            msg.messages
                .iter()
                .map(legacy_action)
                .collect::<Result<_>>()?,
        );
    }
    for (key, field) in [
        ("proposer", msg.proposer),
        ("metadata", msg.metadata),
        ("title", msg.title),
        ("summary", msg.summary),
    ] {
        if !field.is_empty() {
            value[key] = json!(field);
        }
    }
    if msg.expedited {
        value["expedited"] = json!(true);
    }
    Ok(json!({"type":"cosmos-sdk/v1/MsgSubmitProposal","value":value}))
}

pub(in crate::replay) enum Outcome {
    Submitted(u64),
    Rejected(u32),
}

// Governance checks the action and its signer now. The IBC keeper
// consults the two clients only if the proposal eventually passes.
fn validate_action(action: &MsgRecoverClient) -> Option<u32> {
    use cosmos_sdk_ibc::host::Identifier;
    use cosmos_sdk_types::address::bech32::Codec;

    let Ok(signer) = Codec::Sdk("osmo").decode(action.signer.as_bytes()) else {
        return Some(12);
    };
    let subject = &action.subject_client_id;
    let substitute = &action.substitute_client_id;
    if subject == substitute
        || [subject, substitute].iter().any(|id| {
            crate::IBC_HOST
                .validate_identifier(Identifier::Client, id.as_bytes())
                .is_err()
        })
    {
        return Some(12);
    }
    if signer != crate::bank::module(STORE) {
        return Some(13);
    }
    None
}

fn next_id(store: &impl Store) -> Result<u64> {
    let raw = store
        .get(STORE, &[keys::PROPOSAL_ID])?
        .context("missing next governance proposal ID")?;
    let bytes: [u8; 8] = raw.as_slice().try_into()?;
    Ok(u64::from_be_bytes(bytes))
}

fn pending(
    msg: v1::MsgSubmitProposal,
    id: u64,
    params: &v1::Params,
    time: Time,
) -> Result<v1::Proposal> {
    let period = params
        .max_deposit_period
        .context("missing governance deposit period")?;
    let until = deposit::deadline(time, period.seconds, period.nanos)?;
    let mut proposal = v1::Proposal {
        id,
        messages: msg.messages,
        status: v1::ProposalStatus::DepositPeriod as i32,
        final_tally_result: Some(v1::TallyResult {
            yes_count: "0".into(),
            abstain_count: "0".into(),
            no_count: "0".into(),
            no_with_veto_count: "0".into(),
        }),
        title: msg.title,
        summary: msg.summary,
        metadata: msg.metadata,
        proposer: msg.proposer,
        expedited: msg.expedited,
        ..Default::default()
    };
    let start = proposal.submit_time.get_or_insert_default();
    start.seconds = time.seconds;
    start.nanos = time.nanos;
    let end = proposal.deposit_end_time.get_or_insert_default();
    end.seconds = until.seconds;
    end.nanos = until.nanos;
    Ok(proposal)
}

pub(in crate::replay) fn apply(
    store: &impl Store,
    time: Time,
    tx: &tx::Authenticated,
    message: &Any,
    changes: &mut Changes,
) -> Result<Outcome> {
    use cosmos_sdk_json::governance::{MetadataError, check_metadata};
    use cosmos_sdk_types::governance::LengthError;

    let mut msg: v1::MsgSubmitProposal = decode(&message.value)?;
    ensure!(msg.proposer == tx.sender, "governance proposer mismatch");
    // The SDK unpacks each Any before invoking the message server. An
    // unknown action cannot be assigned a later keeper rejection code.
    let actions = msg
        .messages
        .iter()
        .map(recovery)
        .collect::<Result<Vec<_>>>()?;
    let coins = std::mem::take(&mut msg.initial_deposit);
    let paid = deposit::decode_payment(&coins)?;
    if msg.title.is_empty() || msg.summary.is_empty() {
        return Ok(Outcome::Rejected(18));
    }
    if let Err(error) = check_metadata(
        crate::SDK_VERSION,
        !msg.messages.is_empty(),
        msg.metadata.as_bytes(),
        msg.title.as_bytes(),
        msg.summary.as_bytes(),
    ) {
        return Ok(Outcome::Rejected(match error {
            MetadataError::NoMessages => 11,
            MetadataError::Title(_) | MetadataError::Summary(_) => 5,
        }));
    }
    let params = deposit::params(store)?;
    if let Some(code) = deposit::validate_initial(&params, msg.expedited, &paid)? {
        return Ok(Outcome::Rejected(code));
    }
    if let Err(error) =
        super::LIMITS.check_proposal(msg.metadata.len(), msg.title.len(), msg.summary.len())
    {
        return Ok(Outcome::Rejected(match error {
            LengthError::Metadata(_) => 15,
            LengthError::Summary(_) => 22,
        }));
    }
    for action in &actions {
        if let Some(code) = validate_action(action) {
            return Ok(Outcome::Rejected(code));
        }
    }
    let id = next_id(store)?;
    let proposal = pending(msg, id, &params, time)?;
    let end = proposal
        .deposit_end_time
        .context("missing deposit deadline")?;
    let mut staged = Changes::default();
    let next = id.checked_add(1).context("proposal ID exhausted")?;
    staged.set(STORE, vec![keys::PROPOSAL_ID], next.to_be_bytes().to_vec());
    staged.set(
        STORE,
        keys::queue_key(keys::INACTIVE_QUEUE, end.seconds, end.nanos, id),
        id.to_be_bytes().to_vec(),
    );
    if let Some(code) = deposit::credit(store, time, tx, proposal, &params, &paid, &mut staged)? {
        return Ok(Outcome::Rejected(code));
    }
    changes.extend(staged);
    Ok(Outcome::Submitted(id))
}
