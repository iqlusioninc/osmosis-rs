//! The first transaction at 78,560,476 tops up the original deposit on
//! proposal 1074. The other transactions do not touch this proposal or payer.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use celestia_proto::cosmos::gov::v1;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

#[test]
fn deposit_activates_proposal_and_moves_the_deadline() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/deposit-78560475.json"
    ))?);
    let anchor = hex::decode("01457E08E074528D9ECED6F8B8D04F5455790A314C25262223D602E87B4CAFA0")?;
    let mut follower = Follower::new(&rpc, 78_560_475, &anchor, Config::default())?;
    let now = Time::from_unix(1_797_763_500, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let mut ante = Changes::default();
    let admitted = tx::authenticate_at(
        &parent,
        block.block(),
        0,
        &mut ante,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?;
    assert_eq!(admitted.tx.messages.len(), 1);
    assert_eq!(
        admitted.tx.messages[0].type_url,
        "/cosmos.gov.v1beta1.MsgDeposit"
    );
    let delivery = run_admitted(
        &ante.overlay(&parent),
        &mut BlockContext::new(&block.block().header),
        &admitted,
        &[],
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(delivery.receipt.code, 0);
    let candidate = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    candidate.check_results(&next.previous_results()[..1])?;
    let after = State::new(&rpc, &next);
    check_balances(&after, &candidate.changes, 2)?;
    let mut prefixes = Vec::new();
    for (name, key, value) in candidate.changes.iter() {
        if name == "bank" {
            continue;
        }
        assert_eq!(name, "gov");
        assert_eq!(value, after.get(name, key)?.as_deref());
        prefixes.push(key[0]);
        let previous = parent.get(name, key)?;
        match key[0] {
            0 => {
                let proposal: v1::Proposal = decode(value.context("missing proposal")?)?;
                assert_eq!(proposal.id, 1074);
                assert_eq!(proposal.status, v1::ProposalStatus::VotingPeriod as i32);
                assert_eq!(proposal.total_deposit[0].amount, "30000000000");
                let start = proposal.voting_start_time.context("missing start")?;
                let end = proposal.voting_end_time.context("missing deadline")?;
                assert_eq!(start.nanos, 218_390_997);
                assert_eq!(end.nanos, start.nanos);
                assert_eq!(end.seconds - start.seconds, 5 * 86400);
            }
            1 | 4 => assert!(previous.is_none()),
            2 => {
                assert!(previous.is_some());
                assert!(value.is_none());
            }
            16 => {
                let old: v1::Deposit = decode(&previous.context("missing old deposit")?)?;
                let new: v1::Deposit = decode(value.context("missing new deposit")?)?;
                assert_eq!(old.amount[0].amount, "7500000000");
                assert_eq!(new.amount[0].amount, "30000000000");
                assert_eq!(new.depositor, admitted.tx.sender);
            }
            _ => anyhow::bail!("unexpected governance write"),
        }
    }
    prefixes.sort_unstable();
    assert_eq!(prefixes, [0, 1, 2, 4, 16]);
    Ok(())
}

// Keep the signed prestate and vary the messages to test the keeper's
// minimum, the voting-period index seen by later messages, and rollback.
#[test]
fn deposits_see_prior_payments_and_roll_back_on_a_later_rejection() -> Result<()> {
    use celestia_proto::cosmos::base::v1beta1::Coin;
    use cosmos_sdk_store::governance as keys;
    use prost::Name as _;

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/deposit-78560475.json"
    ))?);
    let anchor = hex::decode("01457E08E074528D9ECED6F8B8D04F5455790A314C25262223D602E87B4CAFA0")?;
    let mut follower = Follower::new(&rpc, 78_560_475, &anchor, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_797_763_500, 0))?;
    let state = State::new(&rpc, &block);
    let mut ante = Changes::default();
    let header = &block.block().header;
    let signer = tx::authenticate(&state, header, &block.block().data.txs[0].0, 1, &mut ante)?;
    let run = |messages| -> Result<Delivery> {
        run_messages(
            &ante.overlay(&state),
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
    let pay = |denom: &str, amount: &str| Any {
        type_url: v1::MsgDeposit::type_url(),
        value: v1::MsgDeposit {
            proposal_id: 1074,
            depositor: signer.sender.clone(),
            amount: vec![Coin {
                denom: denom.to_owned(),
                amount: amount.to_owned(),
            }],
        }
        .encode_to_vec(),
    };
    let floor = || pay("uosmo", "300000000");
    let partial = run(vec![floor()])?;
    assert_eq!(partial.receipt.code, 0);
    let proposal = |delivery: &Delivery| -> Result<v1::Proposal> {
        decode(
            &delivery
                .changes
                .get(&state, "gov", &keys::proposal(1074))?
                .context("proposal")?,
        )
    };
    let pending = proposal(&partial)?;
    assert_eq!(pending.status, v1::ProposalStatus::DepositPeriod as i32);
    assert_eq!(pending.total_deposit[0].amount, "7800000000");
    assert!(pending.voting_start_time.is_none());
    let vote = Any {
        type_url: v1::MsgVote::type_url(),
        value: v1::MsgVote {
            proposal_id: 1074,
            voter: signer.sender.clone(),
            option: 1,
            metadata: String::new(),
        }
        .encode_to_vec(),
    };
    let opened = run(vec![floor(), pay("uosmo", "22200000000"), vote.clone()])?;
    assert_eq!(opened.receipt.code, 0);
    let active = proposal(&opened)?;
    assert_eq!(active.status, v1::ProposalStatus::VotingPeriod as i32);
    assert_eq!(active.total_deposit[0].amount, "30000000000");
    // An unsupported protobuf integer cannot be assigned the handler's
    // ErrInvalidCoins code. The SDK decoder runs before this handler.
    assert!(run(vec![pay("uosmo", "not-a-number")]).is_err());
    assert!(run(vec![pay("uosmo", "0300000000")]).is_err());

    for (bad, code) in [
        (vote, 3),
        (pay("uosmo", "299999999"), 16),
        (pay("uion", "30000000000"), 23),
        (pay("uosmo", "0"), 10),
        (pay("uosmo", "-1"), 10),
        (pay("uosmo", "100000000000000000000"), 5),
    ] {
        let rejected = run(vec![floor(), bad])?;
        assert_eq!(rejected.receipt.code, code);
        assert_eq!(rejected.changes.iter().count(), 0);
    }
    Ok(())
}
