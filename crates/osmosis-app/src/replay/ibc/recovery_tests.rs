//! Proposal 1074 changed a Tendermint client at height 79,042,036.

use super::*;
use crate::replay::recorded::Recording;
use celestia_proto::cosmos::gov::v1;
use celestia_proto::ibc::core::client::v1::MsgRecoverClient;
use cosmos_sdk_store::governance as keys;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;
use prost::Name as _;

const BLOCK: &str =
    include_str!("../../../../osmosis-verify/tests/fixtures/recovery-79042035.json");
const ANCHOR: &str = "7639371DA1EDCF52C14538D4C3B33224D0EC4784C2B601FBB9961968C8807CC6";

fn proposal(store: &impl Store, expected: v1::ProposalStatus) -> Result<v1::Proposal> {
    let value: v1::Proposal = decode(&read(store, "gov", &keys::proposal(1074))?)?;
    assert_eq!(value.id, 1074);
    assert_eq!(value.status, expected as i32);
    assert_eq!(value.messages.len(), 1);
    assert_eq!(value.messages[0].type_url, MsgRecoverClient::type_url());
    Ok(value)
}

#[test]
fn an_expired_subject_is_rejected_before_header_decoding() -> Result<()> {
    let rpc = Recording(serde_json::from_str(BLOCK)?);
    let mut follower = Follower::new(&rpc, 79_042_035, &hex::decode(ANCHOR)?, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_195_420, 0))?;
    let parent = State::new(&rpc, &block);
    let before = proposal(&parent, v1::ProposalStatus::VotingPeriod)?;
    let action: MsgRecoverClient = decode(&before.messages[0].value)?;
    let request = Update {
        id: action.subject_client_id.clone(),
        message: Any {
            type_url: HEADER.into(),
            value: vec![0xff],
        },
        signer: "relayer".into(),
    };
    let mut changes = Changes::default();
    let result = apply(
        &parent,
        &block.block().header,
        &request.signer,
        &request.encode_to_vec(),
        &mut changes,
    );
    let error = result.err().context("accepted an expired subject")?;
    assert_eq!(error.to_string(), "expired IBC client");
    assert_eq!(changes.iter().count(), 0);
    Ok(())
}

#[test]
fn the_voting_deadline_has_an_expired_subject_and_an_active_substitute() -> Result<()> {
    let rpc = Recording(serde_json::from_str(BLOCK)?);
    let mut follower = Follower::new(&rpc, 79_042_035, &hex::decode(ANCHOR)?, Config::default())?;
    let now = Time::from_unix(1_798_195_420, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let before = proposal(&parent, v1::ProposalStatus::VotingPeriod)?;
    let action: MsgRecoverClient = decode(&before.messages[0].value)?;
    let id = &action.subject_client_id;
    let substitute = &action.substitute_client_id;
    let time = block.block().header.time;
    let subject = Client::load(&parent, id)?;
    let (status, old) = subject.status(&parent, time, id)?;
    assert_eq!(status, tm_store::ClientStatus::Expired);
    assert!(old.is_some());
    let (active, tip) = active_client(&parent, time, substitute)?;
    assert_eq!(wire_height(&subject.latest), WireHeight::new(1, 12_090_071));
    assert_eq!(wire_height(&active.latest), WireHeight::new(1, 12_827_134));

    let after = State::new(&rpc, &next);
    let passed = proposal(&after, v1::ProposalStatus::Passed)?;
    assert_eq!(before.messages, passed.messages);
    let key = host::full_consensus_state_key(id, wire_height(&active.latest));
    assert!(parent.get(STORE, &key)?.is_none());
    assert_eq!(Consensus::load(&after, &key)?, tip);
    Ok(())
}

#[test]
fn a_passed_proposal_reproduces_the_five_authenticated_ibc_writes() -> Result<()> {
    let rpc = Recording(serde_json::from_str(BLOCK)?);
    let mut follower = Follower::new(&rpc, 79_042_035, &hex::decode(ANCHOR)?, Config::default())?;
    let now = Time::from_unix(1_798_195_420, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let before = proposal(&parent, v1::ProposalStatus::VotingPeriod)?;
    let expected = proposal(&after, v1::ProposalStatus::Passed)?;
    let action: MsgRecoverClient = decode(&before.messages[0].value)?;
    let time = block.block().header.time;
    let mut actual = before.clone();
    let mut changes = Changes::default();
    crate::replay::governance::execute(&parent, time, &mut actual, &mut changes)?;
    assert_eq!(actual.status, expected.status);
    assert_eq!(actual.failed_reason, expected.failed_reason);
    // Tally and deposits are handled by the caller.
    actual.final_tally_result = expected.final_tally_result.clone();
    assert_eq!(actual, expected);
    let subject = &action.subject_client_id;
    let substitute = &action.substitute_client_id;
    let latest = WireHeight::new(1, 12_827_134);
    let keys = tm_store::ConsensusKeys::new(subject, latest);
    assert_eq!(changes.iter().count(), 5);
    let state_key = host::full_client_state_key(subject);
    for key in [
        state_key,
        keys.state(),
        keys.processed_height(),
        keys.processed_time(),
        keys.iteration(),
    ] {
        let value = after.get(STORE, &key)?.context("missing subject write")?;
        assert_ne!(parent.get(STORE, &key)?.as_ref(), Some(&value));
        assert_eq!(changes.get(&parent, STORE, &key)?.as_ref(), Some(&value));
    }
    let substitute_key = host::full_client_state_key(substitute);
    assert_eq!(
        parent.get(STORE, &substitute_key)?,
        after.get(STORE, &substitute_key)?
    );

    // Missing metadata or an unsupported later action must not publish
    // an earlier client state into the block cache.
    let mut broken = Changes::default();
    broken.remove(
        STORE,
        tm_store::ConsensusKeys::new(substitute, latest).processed_time(),
    );
    let mut failed = Changes::default();
    let mut rejected = before.clone();
    crate::replay::governance::execute(&broken.overlay(&parent), time, &mut rejected, &mut failed)?;
    assert_eq!(rejected.status, v1::ProposalStatus::Failed as i32);
    assert_eq!(
        rejected.failed_reason,
        concat!(
            "client recovery failed: failed to validate substitute client: ",
            "unable to retrieve processed time for substitute client latest height: ",
            "unable to update light client"
        )
    );
    assert_eq!(failed.iter().count(), 0);
    // The second action sees the first one's staged recovery. The now
    // active subject fails that action, discarding both messages.
    let mut repeated = before.clone();
    repeated.messages.extend_from_slice(&before.messages);
    crate::replay::governance::execute(&parent, time, &mut repeated, &mut failed)?;
    assert_eq!(repeated.status, v1::ProposalStatus::Failed as i32);
    assert_eq!(
        repeated.failed_reason,
        "client recovery failed: cannot recover Active subject client: invalid recovery client"
    );
    assert_eq!(failed.iter().count(), 0);
    let mut bundle = before;
    bundle.messages.push(celestia_proto::Any {
        type_url: "/unknown".into(),
        value: vec![],
    });
    assert!(crate::replay::governance::execute(&parent, time, &mut bundle, &mut failed).is_err());
    assert_eq!(failed.iter().count(), 0);
    Ok(())
}
