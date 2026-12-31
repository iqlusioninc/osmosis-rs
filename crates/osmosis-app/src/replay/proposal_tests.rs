//! Proposal 1074 on Osmosis. Its first payment opened the deposit period.
//! Submission records the IBC recovery message for later execution.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use celestia_proto::cosmos::gov::v1;
use celestia_proto::ibc::core::client::v1::MsgRecoverClient;
use cosmos_sdk_store::governance as keys;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;
use prost::Name as _;

const BLOCK: &str = include_str!("../../../osmosis-verify/tests/fixtures/proposal-78450082.json");
const ANCHOR: &str = "4B4BAE2B25493A7E7529B0EA32C47C4F6964248A9376029D31AB598E83762318";

#[test]
fn proposal_matches_the_signed_amino_transaction_and_post_state() -> Result<()> {
    let rpc = Recording(serde_json::from_str(BLOCK)?);
    let mut follower = Follower::new(&rpc, 78_450_082, &hex::decode(ANCHOR)?, Config::default())?;
    let now = Time::from_unix(1_797_663_150, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    assert_eq!(block.block().data.txs.len(), 1);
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
    let message = &admitted.tx.messages[0];
    assert_eq!(message.type_url, v1::MsgSubmitProposal::type_url());
    let submit: v1::MsgSubmitProposal = decode(&message.value)?;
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
    changes.extend(delivery.changes);
    let candidate = Transition {
        changes,
        receipts: vec![delivery.receipt],
    };
    candidate.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    check_balances(&after, &candidate.changes, 3)?;
    let mut prefixes = Vec::new();
    let mut counters = 0;
    let mut accounts = 0;
    for (name, key, value) in candidate.changes.iter() {
        match name {
            "bank" => continue,
            "acc" => accounts += 1,
            "wasm" => counters += 1,
            "gov" => {
                prefixes.push(key[0]);
                let previous = parent.get(name, key)?;
                match key[0] {
                    keys::PROPOSALS => {
                        assert!(previous.is_none());
                        let proposal: v1::Proposal = decode(value.context("missing proposal")?)?;
                        assert_eq!(proposal.id, 1074);
                        assert_eq!(proposal.status, v1::ProposalStatus::DepositPeriod as i32);
                        assert_eq!(proposal.messages, submit.messages);
                        assert_eq!(proposal.messages[0].type_url, MsgRecoverClient::type_url());
                        assert_eq!(proposal.proposer, submit.proposer);
                        assert_eq!(proposal.total_deposit, submit.initial_deposit);
                        assert!(proposal.voting_start_time.is_none());
                        let end = proposal
                            .deposit_end_time
                            .context("missing deposit deadline")?;
                        assert_eq!(end.seconds, 1_797_663_066 + 14 * 86400);
                        assert_eq!(end.nanos, 797_952_611);
                    }
                    keys::PROPOSAL_ID => {
                        assert_eq!(previous.as_deref(), Some(1074_u64.to_be_bytes().as_slice()));
                        assert_eq!(value, Some(1075_u64.to_be_bytes().as_slice()));
                    }
                    keys::VOTING_PERIOD => assert!(value.is_none()),
                    keys::DEPOSITS | keys::INACTIVE_QUEUE => {
                        assert!(previous.is_none());
                        assert!(value.is_some());
                    }
                    _ => anyhow::bail!("unexpected proposal key"),
                }
            }
            _ => anyhow::bail!("unexpected proposal write to {name}"),
        }
        assert_eq!(value, after.get(name, key)?.as_deref());
    }
    assert_eq!(accounts, 2);
    assert_eq!(counters, 1);
    prefixes.sort_unstable();
    assert_eq!(prefixes, [0, 2, 3, 4, 16]);
    Ok(())
}

fn deliver_proposal(
    store: &impl OrderedStore,
    header: &ctypes::Header,
    tx: &tx::Authenticated,
    proposal: &v1::MsgSubmitProposal,
    vote: bool,
) -> Result<Delivery> {
    let mut messages = vec![Any {
        type_url: v1::MsgSubmitProposal::type_url(),
        value: proposal.encode_to_vec(),
    }];
    if vote {
        messages.push(Any {
            type_url: v1::MsgVote::type_url(),
            value: v1::MsgVote {
                proposal_id: 1074,
                voter: tx.sender.clone(),
                option: 1,
                metadata: String::new(),
            }
            .encode_to_vec(),
        });
    }
    run_messages(
        store,
        header,
        &tx::Authenticated {
            sender: tx.sender.clone(),
            address: tx.address.clone(),
            messages,
            gas_wanted: tx.gas_wanted,
        },
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )
}

// Reuse the signed prestate and vary the message after authentication.
#[test]
fn submission_applies_both_deposit_rules_and_rolls_back_as_a_unit() -> Result<()> {
    let rpc = Recording(serde_json::from_str(BLOCK)?);
    let mut follower = Follower::new(&rpc, 78_450_082, &hex::decode(ANCHOR)?, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_797_663_150, 0))?;
    let state = State::new(&rpc, &block);
    let header = &block.block().header;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&state, header, &block.block().data.txs[0].0, 1, &mut ante)?;
    let proposal: v1::MsgSubmitProposal = decode(&tx.messages[0].value)?;
    let payer = cosmos_sdk_store::length_prefixed(&tx.address)?;
    let balance = cosmos_sdk_store::bank::balance_key(&payer, b"uosmo");
    ante.set("bank", balance, b"200000000000".to_vec());
    let run = |proposal: &v1::MsgSubmitProposal, vote| {
        deliver_proposal(&ante.overlay(&state), header, &tx, proposal, vote)
    };
    let rejected = |delivery: Delivery, code| {
        assert_eq!(delivery.receipt.code, code);
        assert_eq!(delivery.changes.iter().count(), 0);
    };
    rejected(run(&proposal, true)?, 3);
    let mut partial = proposal.clone();
    partial.initial_deposit[0].amount = "7499999999".into();
    rejected(run(&partial, false)?, 16);
    partial.initial_deposit[0].denom = "uatom".into();
    rejected(run(&partial, false)?, 16);
    partial.metadata = "{}".into();
    rejected(run(&partial, false)?, 5);

    let mut params: v1::Params = decode(
        &state
            .get("gov", &[keys::PARAMS])?
            .context("gov parameters")?,
    )?;
    params.min_deposit_ratio = "0.500000000000000000".into();
    let mut adjusted = Changes::default();
    adjusted.set("gov", vec![keys::PARAMS], params.encode_to_vec());
    rejected(
        deliver_proposal(
            &adjusted.overlay(&ante.overlay(&state)),
            header,
            &tx,
            &proposal,
            false,
        )?,
        16,
    );

    let mut fast = proposal;
    fast.expedited = true;
    rejected(run(&fast, false)?, 16);
    fast.initial_deposit[0].amount = "100000000000".into();
    let delivered = run(&fast, true)?;
    assert_eq!(delivered.receipt.code, 0);
    let changed = delivered.changes.overlay(&state);
    let proposal: v1::Proposal = decode(
        &changed
            .get("gov", &keys::proposal(1074))?
            .context("expedited proposal")?,
    )?;
    assert!(proposal.expedited);
    let start = proposal.voting_start_time.context("voting start")?;
    let end = proposal.voting_end_time.context("voting end")?;
    assert_eq!(end.seconds - start.seconds, 86400);
    assert_eq!(end.nanos, start.nanos);
    assert!(changed.get("gov", &keys::vote(1074, &payer))?.is_some());
    Ok(())
}

#[test]
fn proposal_validation_preserves_route_and_authority_checks() -> Result<()> {
    let rpc = Recording(serde_json::from_str(BLOCK)?);
    let mut follower = Follower::new(&rpc, 78_450_082, &hex::decode(ANCHOR)?, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_797_663_150, 0))?;
    let state = State::new(&rpc, &block);
    let header = &block.block().header;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&state, header, &block.block().data.txs[0].0, 1, &mut ante)?;
    let mut proposal: v1::MsgSubmitProposal = decode(&tx.messages[0].value)?;
    let mut recovery: MsgRecoverClient = decode(&proposal.messages[0].value)?;
    let check = |proposal: &v1::MsgSubmitProposal| -> Result<u32> {
        let delivery = deliver_proposal(&ante.overlay(&state), header, &tx, proposal, false)?;
        if delivery.receipt.code != 0 {
            assert_eq!(delivery.changes.iter().count(), 0);
        }
        Ok(delivery.receipt.code)
    };
    recovery.signer.clone_from(&tx.sender);
    proposal.messages[0].value = recovery.encode_to_vec();
    assert_eq!(check(&proposal)?, 13);
    recovery
        .subject_client_id
        .clone_from(&recovery.substitute_client_id);
    proposal.messages[0].value = recovery.encode_to_vec();
    assert_eq!(check(&proposal)?, 12);
    proposal.messages[0].type_url = "/unimplemented".into();
    assert!(check(&proposal).is_err());
    let mut unknown = proposal.clone();
    unknown.title.clear();
    assert!(check(&unknown).is_err());
    proposal.messages.clear();
    assert_eq!(check(&proposal)?, 0);
    proposal.metadata.clear();
    assert_eq!(check(&proposal)?, 11);
    Ok(())
}
