//! Exercise keeper deadlines on a local ordered store. Run the votes
//! against the pre-rotation stake, including a last-block override.

use super::*;
use crate::bank as balances;
use crate::replay::recorded::Empty;
use anyhow::Context as _;
use bech32::{ToBase32 as _, Variant};
use celestia_proto::cosmos::{base::v1beta1::Coin, staking::v1beta1 as stake};
use cosmos_sdk_coins::staking::{BONDED_POOL, BondStatus};
use cosmos_sdk_store::{address_key, bank, governance as keys, staking};
use ctypes::Time;

const ID: u64 = 37;
const USER: [u8; 20] = [12; 20];
const VALIDATOR: [u8; 20] = [21; 20];
const VOTING: i32 = v1::ProposalStatus::VotingPeriod as i32;
const DEPOSIT: i32 = v1::ProposalStatus::DepositPeriod as i32;

fn address(prefix: &str, raw: &[u8]) -> Result<String> {
    Ok(bech32::encode(prefix, raw.to_base32(), Variant::Bech32)?)
}
fn at(nanos: i32) -> Time {
    Time::from_unix(1_790_000_000, nanos)
}
fn deadline(queue: u8) -> Vec<u8> {
    keys::queue_key(queue, at(90).seconds, 90, ID)
}
fn balance(owner: &[u8]) -> Result<Vec<u8>> {
    Ok(bank::balance_key(&length_prefixed(owner)?, b"uosmo"))
}
fn ballot(state: &mut Changes, addr: &[u8], choice: i32) -> Result<()> {
    let vote = single(v1::MsgVote {
        proposal_id: ID,
        voter: address("osmo", addr)?,
        option: choice,
        ..Default::default()
    });
    state.set(
        "gov",
        keys::vote(ID, &length_prefixed(addr)?),
        vote.encode_to_vec(),
    );
    Ok(())
}

fn state(active: bool, fast: bool, burn: bool) -> Result<Changes> {
    let mut base = Changes::default();
    let mut params = v1::Params {
        quorum: "0.4".into(),
        threshold: "0.5".into(),
        expedited_threshold: "0.667".into(),
        veto_threshold: "0.33".into(),
        burn_proposal_deposit_prevote: burn,
        burn_vote_quorum: burn,
        burn_vote_veto: burn,
        ..Default::default()
    };
    params.voting_period.get_or_insert_default().seconds = 3600;
    base.set("gov", vec![keys::PARAMS], params.encode_to_vec());
    let coins = vec![Coin {
        denom: "uosmo".into(),
        amount: "17".into(),
    }];
    let mut proposal = v1::Proposal {
        id: ID,
        status: if active { VOTING } else { DEPOSIT },
        expedited: fast,
        total_deposit: coins.clone(),
        ..Default::default()
    };
    let queue = if active {
        let start = proposal.voting_start_time.get_or_insert_default();
        start.seconds = at(90).seconds - 600;
        start.nanos = 45;
        let end = proposal.voting_end_time.get_or_insert_default();
        end.seconds = at(90).seconds;
        end.nanos = 90;
        base.set(
            "gov",
            keys::voting_period(crate::SDK_VERSION, ID)
                .context("missing voting index")?
                .to_vec(),
            vec![1],
        );
        keys::ACTIVE_QUEUE
    } else {
        let end = proposal.deposit_end_time.get_or_insert_default();
        end.seconds = at(90).seconds;
        end.nanos = 90;
        keys::INACTIVE_QUEUE
    };
    base.set("gov", deadline(queue), ID.to_be_bytes().to_vec());
    base.set("gov", keys::proposal(ID).to_vec(), proposal.encode_to_vec());
    let entry = v1::Deposit {
        proposal_id: ID,
        depositor: address("osmo", &USER)?,
        amount: coins,
    };
    base.set(
        "gov",
        keys::deposit(ID, &length_prefixed(&USER)?),
        entry.encode_to_vec(),
    );
    base.set("bank", balance(&balances::module("gov"))?, b"17".to_vec());
    base.set(
        "bank",
        bank::denom_key(bank::SUPPLY, b"uosmo"),
        b"100000017".to_vec(),
    );
    Ok(base)
}

fn bonded(base: &mut Changes) -> Result<()> {
    let params = stake::Params {
        max_validators: 1,
        bond_denom: "uosmo".into(),
        ..Default::default()
    };
    base.set("staking", staking::PARAMS.to_vec(), params.encode_to_vec());
    base.set(
        "bank",
        balance(&balances::module(BONDED_POOL))?,
        b"100000000".to_vec(),
    );
    let op = address("osmovaloper", &VALIDATOR)?;
    let field = length_prefixed(&VALIDATOR)?;
    let validator = stake::Validator {
        operator_address: op.clone(),
        status: BondStatus::Bonded as i32,
        tokens: "100000000".into(),
        delegator_shares: "100000000000000000000000000".into(),
        ..Default::default()
    };
    base.set(
        "staking",
        address_key(staking::VALIDATORS, &field),
        validator.encode_to_vec(),
    );
    base.set(
        "staking",
        staking::power_index(100, &field),
        VALIDATOR.to_vec(),
    );
    let d = stake::Delegation {
        delegator_address: address("osmo", &USER)?,
        validator_address: op,
        shares: "40000000000000000000000000".into(),
    };
    base.set(
        "staking",
        staking::delegation(&length_prefixed(&USER)?, &field),
        d.encode_to_vec(),
    );
    ballot(base, &VALIDATOR, 1)
}

#[test]
fn expired_deposits_run_at_the_boundary_and_burn_only_when_configured() -> Result<()> {
    for burn in [false, true] {
        let parent = state(false, false, burn)?;
        let store = parent.overlay(&Empty);
        let mut writes = Changes::default();
        finish(&store, at(89), &mut writes)?;
        assert_eq!(writes.iter().count(), 0);
        finish(&store, at(90), &mut writes)?;
        let after = writes.overlay(&store);
        assert!(after.get("gov", &keys::proposal(ID))?.is_none());
        assert!(
            after
                .get("gov", &keys::deposit(ID, &length_prefixed(&USER)?))?
                .is_none()
        );
        assert!(after.get("gov", &deadline(keys::INACTIVE_QUEUE))?.is_none());
        assert!(
            after
                .get("bank", &balance(&balances::module("gov"))?)?
                .is_none()
        );
        assert_eq!(
            after.get("bank", &balance(&USER)?)?,
            (!burn).then(|| b"17".to_vec())
        );
        let supply = balances::supply(&after, "uosmo")?;
        assert_eq!(
            supply.to_string(),
            if burn { "100000000" } else { "100000017" }
        );
    }
    Ok(())
}

#[test]
fn final_block_ballots_override_bonded_power_before_rotation() -> Result<()> {
    for (choice, fast, status) in [
        (3, false, v1::ProposalStatus::Passed),
        (3, true, v1::ProposalStatus::VotingPeriod),
        (4, false, v1::ProposalStatus::Rejected),
        (4, true, v1::ProposalStatus::VotingPeriod),
    ] {
        let mut base = state(true, fast, true)?;
        bonded(&mut base)?;
        let store = base.overlay(&Empty);
        let mut writes = Changes::default();
        ballot(&mut writes, &USER, choice)?;
        finish(&store, at(90), &mut writes)?;
        let after = writes.overlay(&store);
        let bytes = after
            .get("gov", &keys::proposal(ID))?
            .context("lost proposal")?;
        let value: v1::Proposal = decode(&bytes)?;
        assert_eq!(value.status, status as i32);
        assert!(!value.expedited);
        let result = value.final_tally_result.context("lost tally")?;
        assert_eq!(result.yes_count, "60000000");
        assert_eq!(result.no_count, if choice == 3 { "40000000" } else { "0" });
        assert_eq!(
            result.no_with_veto_count,
            if choice == 4 { "40000000" } else { "0" }
        );
        for addr in [USER, VALIDATOR] {
            assert!(
                after
                    .get("gov", &keys::vote(ID, &length_prefixed(&addr)?))?
                    .is_none()
            );
        }
        assert!(after.get("gov", &deadline(keys::ACTIVE_QUEUE))?.is_none());
        let voting = keys::voting_period(crate::SDK_VERSION, ID).context("index")?;
        assert_eq!(after.get("gov", &voting)?.is_some(), fast);
        assert_eq!(
            after
                .get("gov", &keys::deposit(ID, &length_prefixed(&USER)?))?
                .is_some(),
            fast
        );
        let until = keys::queue_key(keys::ACTIVE_QUEUE, at(90).seconds + 3000, 45, ID);
        assert_eq!(after.get("gov", &until)?.is_some(), fast);
        assert_eq!(
            after.get("bank", &balance(&USER)?)?.is_some(),
            !fast && choice == 3
        );
        assert_eq!(
            balances::supply(&after, "uosmo")?.to_string(),
            if !fast && choice == 4 {
                "100000000"
            } else {
                "100000017"
            }
        );
    }
    Ok(())
}

#[test]
fn invalid_queue_and_late_deposit_errors_discard_the_entire_transition() -> Result<()> {
    for stale in [false, true] {
        let mut base = state(true, false, false)?;
        bonded(&mut base)?;
        if stale {
            base.set(
                "gov",
                deadline(keys::ACTIVE_QUEUE),
                (ID + 1).to_be_bytes().to_vec(),
            );
        } else {
            base.remove("bank", balance(&balances::module("gov"))?);
        }
        let mut writes = Changes::default();
        ballot(&mut writes, &USER, 3)?;
        let key = keys::vote(ID, &length_prefixed(&USER)?);
        let before = writes.get(&Empty, "gov", &key)?;
        assert!(finish(&base.overlay(&Empty), at(90), &mut writes).is_err());
        assert_eq!(writes.iter().count(), 1);
        assert_eq!(writes.get(&Empty, "gov", &key)?, before);
    }
    Ok(())
}

#[test]
fn proposal_cancellation_preserves_rounding_and_discards_failed_payments() -> Result<()> {
    use crate::replay::run_messages;
    let owner = address("osmo", &USER)?;
    let msg = v1::MsgCancelProposal {
        proposal_id: ID,
        proposer: owner.clone(),
    };
    let auth = tx::Authenticated {
        sender: owner.clone(),
        address: USER.to_vec(),
        messages: vec![Any {
            type_url: "/cosmos.gov.v1.MsgCancelProposal".into(),
            value: msg.encode_to_vec(),
        }],
        gas_wanted: 10_000,
    };
    let mut base = state(true, false, false)?;
    let key = keys::proposal(ID);
    let mut proposal: v1::Proposal =
        decode(&crate::replay::read(&base.overlay(&Empty), "gov", &key)?)?;
    proposal.proposer = owner;
    base.set("gov", key.to_vec(), proposal.encode_to_vec());
    let mut params = deposit::params(&base.overlay(&Empty))?;
    params.proposal_cancel_ratio = "0.5".into();
    base.set("gov", vec![keys::PARAMS], params.encode_to_vec());
    ballot(&mut base, &USER, 1)?;
    let cancel = |base: &Changes, now: Time| {
        let header = ctypes::Header {
            height: 42,
            time: now,
            ..Default::default()
        };
        run_messages(
            &base.overlay(&Empty),
            &header,
            &auth,
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )
    };
    let late = cancel(&base, at(91))?;
    assert_eq!(late.receipt.code, 20);
    assert_eq!(late.changes.iter().count(), 0);
    let outcome = cancel(&base, at(90))?;
    assert_eq!(outcome.receipt.code, 0);
    let parent = base.overlay(&Empty);
    let after = outcome.changes.overlay(&parent);
    assert!(after.get("gov", &key)?.is_none());
    assert!(after.get("gov", &deadline(keys::ACTIVE_QUEUE))?.is_none());
    assert!(
        after
            .get("gov", &keys::vote(ID, &length_prefixed(&USER)?))?
            .is_none()
    );
    assert_eq!(after.get("bank", &balance(&USER)?)?, Some(b"9".to_vec()));
    let supply = bank::denom_key(bank::SUPPLY, b"uosmo");
    assert_eq!(after.get("bank", &supply)?, Some(b"100000009".to_vec()));

    // The burn fails after the refund. Neither the refund nor the
    // proposal removal is allowed to escape the payment cache.
    base.remove("bank", supply);
    assert!(cancel(&base, at(90)).is_err());
    assert_eq!(base.overlay(&Empty).get("bank", &balance(&USER)?)?, None);
    assert!(base.overlay(&Empty).get("gov", &key)?.is_some());
    Ok(())
}
