//! The v33 governance message server writes v1 votes for both wire
//! versions. Osmosis configures its own metadata limit in app/keepers.

pub(super) mod cancel;
#[cfg(test)]
mod deadline_tests;
mod deadlines;
#[cfg(test)]
pub(super) use deadlines::execute;
pub(super) use deadlines::finish;
pub(super) mod deposit;
pub(super) mod proposal;
mod tally;

use super::{Any, decode, tx};
use crate::fees::LegacyDec;
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::gov::{v1, v1beta1};
use cosmos_sdk_coins::governance::{SINGLE_WEIGHT, VoteError, validate_weighted};
use cosmos_sdk_store::{governance, length_prefixed};
use osmosis_state::{Changes, Store};
use prost::Message;
use serde_json::{Value, json};

pub(super) const VOTE: &str = "/cosmos.gov.v1.MsgVote";
pub(super) const WEIGHTED: &str = "/cosmos.gov.v1.MsgVoteWeighted";
pub(super) const LEGACY: &str = "/cosmos.gov.v1beta1.MsgVote";
pub(super) const LEGACY_WEIGHTED: &str = "/cosmos.gov.v1beta1.MsgVoteWeighted";
const LIMITS: cosmos_sdk_types::governance::Limits =
    cosmos_sdk_types::governance::Limits::new(crate::SDK_VERSION, 10_200);

fn single(msg: v1::MsgVote) -> v1::Vote {
    v1::Vote {
        proposal_id: msg.proposal_id,
        voter: msg.voter,
        options: vec![v1::WeightedVoteOption {
            option: msg.option,
            weight: SINGLE_WEIGHT.to_owned(),
        }],
        metadata: msg.metadata,
    }
}

fn ballot(message: &Any) -> Result<v1::Vote> {
    match message.type_url.as_str() {
        VOTE => Ok(single(decode(&message.value)?)),
        LEGACY => {
            let msg: v1beta1::MsgVote = decode(&message.value)?;
            Ok(single(v1::MsgVote {
                proposal_id: msg.proposal_id,
                voter: msg.voter,
                option: msg.option,
                metadata: String::new(),
            }))
        }
        WEIGHTED => {
            let msg: v1::MsgVoteWeighted = decode(&message.value)?;
            Ok(v1::Vote {
                proposal_id: msg.proposal_id,
                voter: msg.voter,
                options: msg.options,
                metadata: msg.metadata,
            })
        }
        LEGACY_WEIGHTED => {
            let msg: v1beta1::MsgVoteWeighted = decode(&message.value)?;
            let mut options = Vec::with_capacity(msg.options.len());
            for option in msg.options {
                // v1beta1 carries the scaled integer for sdk.Dec, whereas
                // v1 preserves the decimal string exactly as submitted.
                let wire = option.weight.as_bytes();
                let weight = LegacyDec::unmarshal(wire)?;
                ensure!(weight.marshal() == wire, "noncanonical legacy vote weight");
                options.push(v1::WeightedVoteOption {
                    option: option.option,
                    weight: weight.to_string(),
                });
            }
            Ok(v1::Vote {
                proposal_id: msg.proposal_id,
                voter: msg.voter,
                options,
                metadata: String::new(),
            })
        }
        _ => anyhow::bail!("unexpected governance vote"),
    }
}

pub(super) fn apply(
    store: &impl Store,
    tx: &tx::Authenticated,
    message: &Any,
    changes: &mut Changes,
) -> Result<Option<u32>> {
    let vote = ballot(message)?;
    ensure!(vote.voter == tx.sender, "governance voter mismatch");
    if let Err(error) =
        validate_weighted(vote.options.iter().map(|o| (o.option, o.weight.as_str())))
    {
        return Ok(Some(match error {
            VoteError::Empty => 18, // sdk.ErrInvalidRequest
            _ => 7,                 // gov.ErrInvalidVote
        }));
    }
    let index = governance::voting_period(crate::SDK_VERSION, vote.proposal_id)
        .context("missing voting period index for Osmosis")?;
    if store.get("gov", &index)?.is_none() {
        return Ok(Some(3)); // gov.ErrInactiveProposal
    }
    if LIMITS.check_metadata(vote.metadata.len()).is_err() {
        return Ok(Some(15)); // gov.ErrMetadataTooLong
    }
    let key = governance::vote(vote.proposal_id, &length_prefixed(&tx.address)?);
    changes.set("gov", key, vote.encode_to_vec());
    Ok(None)
}

/// Osmosis v33's aminojson omits a zero proposal ID only for legacy
/// MsgVote. An absent options slice is null on v1beta1 and omitted on v1.
pub(super) fn legacy(message: &Any) -> Result<Value> {
    let vote = ballot(message)?;
    let name = match message.type_url.as_str() {
        VOTE => "cosmos-sdk/v1/MsgVote",
        WEIGHTED => "cosmos-sdk/v1/MsgVoteWeighted",
        LEGACY => "cosmos-sdk/MsgVote",
        LEGACY_WEIGHTED => "cosmos-sdk/MsgVoteWeighted",
        _ => anyhow::bail!("unexpected governance vote"),
    };
    let mut value = json!({});
    if message.type_url != LEGACY || vote.proposal_id != 0 {
        value["proposal_id"] = json!(vote.proposal_id.to_string());
    }
    if !vote.voter.is_empty() {
        value["voter"] = json!(vote.voter);
    }
    if !vote.metadata.is_empty() {
        value["metadata"] = json!(vote.metadata);
    }
    if matches!(message.type_url.as_str(), VOTE | LEGACY) {
        let option = vote.options[0].option;
        if option != 0 {
            value["option"] = json!(option);
        }
    } else if !vote.options.is_empty() {
        let mut options = Vec::with_capacity(vote.options.len());
        for choice in vote.options {
            let mut item = json!({});
            if choice.option != 0 {
                item["option"] = json!(choice.option);
            }
            if !choice.weight.is_empty() {
                item["weight"] = json!(choice.weight);
            }
            options.push(item);
        }
        value["options"] = Value::Array(options);
    } else if message.type_url == LEGACY_WEIGHTED {
        value["options"] = Value::Null;
    }
    Ok(json!({"type":name,"value":value}))
}
