//! Governance votes from Osmosis v33, one signed directly and one with
//! legacy Amino. Both blocks have one transaction voting on proposal 1074.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use celestia_proto::cosmos::gov::v1;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

#[test]
fn direct_vote_matches_the_v1_keeper() -> Result<()> {
    check_vote(
        include_str!("../../../osmosis-verify/tests/fixtures/votes-79021540.json"),
        79_021_540,
        "E9F7230B66F8F617F6EF4761A5D350236C5159602B308D9BC63444611148778E",
        1_798_177_832,
        "/cosmos.gov.v1.MsgVote",
    )
}

#[test]
fn amino_vote_matches_the_v1_keeper() -> Result<()> {
    check_vote(
        include_str!("../../../osmosis-verify/tests/fixtures/votes-79039009.json"),
        79_039_009,
        "E79A993CA933599D71A8F794DBADC378B1D16B0E67897D32D48E89903AD8F7E3",
        1_798_192_874,
        "/cosmos.gov.v1beta1.MsgVote",
    )
}

fn check_vote(fixture: &str, height: i64, hash: &str, now: i64, url: &str) -> Result<()> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let mut follower = Follower::new(&rpc, height, &hex::decode(hash)?, Config::default())?;
    let now = Time::from_unix(now, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let mut changes = Changes::default();
    let admitted = tx::authenticate_at(
        &parent,
        block.block(),
        0,
        &mut changes,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?;
    assert_eq!(admitted.tx.messages.len(), 1);
    assert_eq!(admitted.tx.messages[0].type_url, url);
    let delivery = run_admitted(
        &changes.overlay(&parent),
        &mut BlockContext::new(&block.block().header),
        &admitted,
        &[],
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(delivery.receipt.code, 0);
    assert_eq!(delivery.changes.iter().count(), 1);
    changes.extend(delivery.changes);
    let candidate = Transition {
        changes,
        receipts: vec![delivery.receipt],
    };
    candidate.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    check_balances(&after, &candidate.changes, 2)?;
    let mut counters = 0;
    let mut accounts = 0;
    let mut votes = 0;
    for (name, key, value) in candidate.changes.iter() {
        match name {
            "bank" => continue,
            "acc" => accounts += 1,
            "wasm" => {
                assert_eq!(key, cosmos_sdk_store::wasmd::TX_COUNTER);
                counters += 1;
            }
            "gov" => {
                assert!(parent.get(name, key)?.is_none());
                let vote: v1::Vote = decode(value.context("missing vote")?)?;
                assert_eq!(vote.proposal_id, 1074);
                assert_eq!(vote.voter, admitted.tx.sender);
                assert_eq!(vote.options.len(), 1);
                assert_eq!(vote.options[0].option, 1);
                assert_eq!(vote.options[0].weight, "1.000000000000000000");
                assert!(vote.metadata.is_empty());
                votes += 1;
            }
            _ => anyhow::bail!("unexpected vote write to {name}"),
        }
        assert_eq!(value, after.get(name, key)?.as_deref());
    }
    assert_eq!(accounts, 2);
    assert_eq!(counters, 1);
    assert_eq!(votes, 1);
    Ok(())
}

fn wrap<M: prost::Name>(msg: &M) -> Any {
    Any {
        type_url: M::type_url(),
        value: msg.encode_to_vec(),
    }
}

fn choice(option: i32, weight: &str) -> v1::WeightedVoteOption {
    v1::WeightedVoteOption {
        option,
        weight: weight.into(),
    }
}

// The v33 aminojson codec distinguishes an absent legacy options slice
// from an absent v1 slice. A zero proposal ID depends on the message too.
#[test]
fn vote_amino_matches_go_omissions_and_weights() -> Result<()> {
    use super::governance::legacy;
    use celestia_proto::cosmos::gov::v1beta1;
    use serde_json::json;
    assert_eq!(
        legacy(&wrap(&v1::MsgVote::default()))?["value"],
        json!({"proposal_id":"0"})
    );
    assert_eq!(
        legacy(&wrap(&v1beta1::MsgVote::default()))?["value"],
        json!({})
    );
    assert_eq!(
        legacy(&wrap(&v1::MsgVoteWeighted::default()))?["value"],
        json!({"proposal_id":"0"})
    );
    assert_eq!(
        legacy(&wrap(&v1beta1::MsgVoteWeighted::default()))?["value"],
        json!({"options":null,"proposal_id":"0"})
    );
    let modern = v1::MsgVoteWeighted {
        voter: "osmo1voter".into(),
        proposal_id: 1,
        metadata: "a&b".into(),
        options: vec![choice(1, "0.5"), choice(2, "0.500")],
    };
    assert_eq!(
        legacy(&wrap(&modern))?,
        json!({
            "type":"cosmos-sdk/v1/MsgVoteWeighted",
            "value":{"metadata":"a&b","options":[{"option":1,"weight":"0.5"},{"option":2,"weight":"0.500"}],"proposal_id":"1","voter":"osmo1voter"}
        })
    );
    let old = v1beta1::MsgVoteWeighted {
        voter: modern.voter,
        proposal_id: 1,
        options: vec![v1beta1::WeightedVoteOption {
            option: 2,
            weight: "1000000000000000000".into(),
        }],
    };
    assert_eq!(
        legacy(&wrap(&old))?,
        json!({
            "type":"cosmos-sdk/MsgVoteWeighted",
            "value":{"options":[{"option":2,"weight":"1.000000000000000000"}],"proposal_id":"1","voter":"osmo1voter"}
        })
    );
    Ok(())
}

// These message variations are synthetic. Use the recorded proposal's
// authenticated voting index and signer, without claiming a signature on
// the variants themselves.
#[test]
fn replacement_and_rollback_follow_the_v33_voting_index() -> Result<()> {
    use celestia_proto::cosmos::gov::v1beta1;
    use cosmos_sdk_store::{governance as keys, length_prefixed};
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/votes-79021540.json"
    ))?);
    let hash = hex::decode("E9F7230B66F8F617F6EF4761A5D350236C5159602B308D9BC63444611148778E")?;
    let mut follower = Follower::new(&rpc, 79_021_540, &hash, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_177_832, 0))?;
    let state = State::new(&rpc, &block);
    let mut ante = Changes::default();
    let header = &block.block().header;
    let signer = tx::authenticate(&state, header, &block.block().data.txs[0].0, 1, &mut ante)?;
    let key = keys::vote(1074, &length_prefixed(&signer.address)?);
    let run = |overlay: &Changes, messages| -> Result<Delivery> {
        run_messages(
            &overlay.overlay(&state),
            header,
            &tx::Authenticated {
                sender: signer.sender.clone(),
                address: signer.address.clone(),
                messages,
                gas_wanted: signer.gas_wanted,
            },
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )
    };
    let mut vote = v1::MsgVoteWeighted {
        proposal_id: 1074,
        voter: signer.sender.clone(),
        options: vec![choice(2, "0.25"), choice(4, "0.750")],
        metadata: "é".repeat(5_100),
    };
    let first = run(&ante, vec![wrap(&vote)])?;
    assert_eq!(first.receipt.code, 0);
    let read = |d: &Delivery| -> Result<v1::Vote> {
        assert_eq!(d.changes.iter().count(), 1);
        decode(
            &d.changes
                .get(&state, "gov", &key)?
                .context("missing vote")?,
        )
    };
    let stored = read(&first)?;
    assert_eq!(stored.options, vote.options);
    assert_eq!(stored.metadata, vote.metadata);
    let legacy = v1beta1::MsgVoteWeighted {
        proposal_id: 1074,
        voter: vote.voter.clone(),
        options: vec![v1beta1::WeightedVoteOption {
            option: 3,
            weight: "1000000000000000000".into(),
        }],
    };
    let replacement = run(&ante, vec![wrap(&vote), wrap(&legacy)])?;
    assert_eq!(replacement.receipt.code, 0);
    let stored = read(&replacement)?;
    assert!(stored.metadata.is_empty());
    assert_eq!(stored.options, [choice(3, "1.000000000000000000")]);

    // Validate the ballot before the proposal, then check metadata bytes.
    let mut inactive = Changes::default();
    inactive.remove(
        "gov",
        keys::voting_period(crate::SDK_VERSION, 1074)
            .context("proposal index")?
            .to_vec(),
    );
    vote.metadata.push('!');
    let rejected = run(&ante, vec![wrap(&legacy), wrap(&vote)])?;
    assert_eq!(rejected.receipt.code, 15);
    assert_eq!(rejected.changes.iter().count(), 0);
    assert!(rejected.receipt.data.is_empty());
    assert_eq!(run(&inactive, vec![wrap(&vote)])?.receipt.code, 3);
    for options in [
        vec![choice(1, "1"), choice(1, "1")],
        vec![choice(5, "1")],
        vec![choice(1, "0.9")],
        vec![choice(1, "0.9"), choice(2, "0.2")],
    ] {
        vote.options = options;
        assert_eq!(run(&inactive, vec![wrap(&vote)])?.receipt.code, 7);
    }
    vote.options.clear();
    assert_eq!(run(&inactive, vec![wrap(&vote)])?.receipt.code, 18);
    Ok(())
}
