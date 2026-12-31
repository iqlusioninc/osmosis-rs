//! Last-share behavior depends on the validator's status before Unbond.

use super::*;
use crate::replay::{Any, run_messages, staking::power};
use celestia_proto::cosmos::base::v1beta1::Coin;
use celestia_proto::cosmos::staking::v1beta1::{DvPairs, UnbondingDelegation};
use ctypes::{Header, PubKey, Time};
use osmosis_state::Neighbors;

struct Empty;

impl Store for Empty {
    fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

impl OrderedStore for Empty {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        Ok(Neighbors {
            left: None,
            right: None,
        })
    }
}

fn header() -> Header {
    Header {
        height: 10,
        time: Time::from_unix(100, 0),
        ..Default::default()
    }
}

fn stake() -> Coin {
    Coin {
        denom: "uosmo".to_owned(),
        amount: "5".to_owned(),
    }
}

fn position(status: BondStatus) -> Result<(Changes, tx::Authenticated)> {
    let address = vec![9; 20];
    let op = bech32::encode("osmovaloper", address.to_base32(), Variant::Bech32)?;
    let owner = bech32::encode("osmo", address.to_base32(), Variant::Bech32)?;
    let msg = MsgUndelegate {
        delegator_address: owner.clone(),
        validator_address: op.clone(),
        amount: Some(stake()),
    };
    let tx = tx::Authenticated {
        sender: owner,
        address,
        gas_wanted: 200_000,
        messages: vec![Any {
            type_url: UNDELEGATE.to_owned(),
            value: msg.encode_to_vec(),
        }],
    };
    let mut input = setup(&op, &tx)?;
    let mut params = Params {
        bond_denom: "uosmo".into(),
        max_entries: 7,
        ..Default::default()
    };
    params.unbonding_time.get_or_insert_default().seconds = 60;
    input.set(STORE, keys::PARAMS.to_vec(), params.encode_to_vec());
    let mut validator = Validator {
        operator_address: op,
        status: status as i32,
        jailed: true,
        tokens: "5".into(),
        delegator_shares: LegacyDec::new(5).as_scaled().to_string(),
        ..Default::default()
    };
    let key = validator.consensus_pubkey.get_or_insert_default();
    key.type_url = "/cosmos.crypto.ed25519.PubKey".into();
    key.value = vec![7u8; 32].encode_to_vec();
    let field = length_prefixed(&tx.address)?;
    let consensus = length_prefixed(&PubKey::Ed25519([7; 32]).address())?;
    input.set(
        STORE,
        address_key(keys::VALIDATORS_BY_CONS_ADDR, &consensus),
        tx.address.clone(),
    );
    input.set(
        STORE,
        address_key(keys::VALIDATORS, &field),
        validator.encode_to_vec(),
    );
    Ok((input, tx))
}

fn deliver(store: &impl OrderedStore, tx: &tx::Authenticated) -> Result<crate::replay::Delivery> {
    run_messages(
        store,
        &header(),
        tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )
}

#[test]
fn final_withdrawal_keeps_the_payout_even_after_removal() -> Result<()> {
    for phase in [BondStatus::Unbonded, BondStatus::Unbonding] {
        let (input, tx) = position(phase)?;
        let parent = input.overlay(&Empty);
        let field = length_prefixed(&tx.address)?;
        let validator = address_key(keys::VALIDATORS, &field);
        let consensus = length_prefixed(&PubKey::Ed25519([7; 32]).address())?;
        let index = address_key(keys::VALIDATORS_BY_CONS_ADDR, &consensus);
        let mut delivery = deliver(&parent, &tx)?;
        assert_eq!(delivery.receipt.code, 0);
        power::finish(&parent, &mut delivery.changes)?;
        let state = delivery.changes.overlay(&parent);
        assert!(
            state
                .get(STORE, &keys::delegation(&field, &field))?
                .is_none()
        );
        let remaining = state.get(STORE, &validator)?;
        if phase == BondStatus::Unbonded {
            assert!(remaining.is_none());
            assert!(state.get(STORE, &index)?.is_none());
            assert!(
                state
                    .get(DIST, &address_key(rewards::CURRENT_REWARDS, &field))?
                    .is_none()
            );
            assert!(state.get(DIST, &rewards::historical(&field, 2))?.is_none());
        } else {
            let kept: Validator = decode(&remaining.context("lost queued validator")?)?;
            assert_eq!(kept.tokens, "0");
            assert_eq!(kept.delegator_shares, "0");
            assert_eq!(kept.status, phase as i32);
            assert_eq!(state.get(STORE, &index)?, Some(tx.address.clone()));
        }
        let record: UnbondingDelegation =
            decode(&read(&state, STORE, &keys::unbonding(&field, &field))?)?;
        assert_eq!(record.entries.len(), 1);
        assert_eq!(record.entries[0].balance, "5");
        let end = crate::replay::begin::timestamp(Time::from_unix(160, 0))?;
        let queued: DvPairs = decode(&read(
            &state,
            STORE,
            &keys::unbonding_queue(end.as_bytes()),
        )?)?;
        assert_eq!(queued.pairs.len(), 1);
        assert_eq!(queued.pairs[0].delegator_address, tx.sender);
    }
    Ok(())
}

#[test]
fn redelegating_after_removal_rolls_back_both_positions() -> Result<()> {
    let (mut input, mut tx) = position(BondStatus::Unbonded)?;
    let source: MsgUndelegate = decode(&tx.messages[0].value)?;
    let dest = [12u8; 20];
    let field = length_prefixed(&dest)?;
    let op = bech32::encode("osmovaloper", dest.to_base32(), Variant::Bech32)?;
    let target = Validator {
        operator_address: op.clone(),
        status: BondStatus::Unbonded as i32,
        jailed: true,
        tokens: "2".into(),
        delegator_shares: LegacyDec::new(2).as_scaled().to_string(),
        ..Default::default()
    };
    input.set(
        STORE,
        address_key(keys::VALIDATORS, &field),
        target.encode_to_vec(),
    );
    input.set(
        DIST,
        address_key(rewards::CURRENT_REWARDS, &field),
        ValidatorCurrentRewards {
            period: 2,
            rewards: vec![],
        }
        .encode_to_vec(),
    );
    input.set(
        DIST,
        rewards::historical(&field, 1),
        ValidatorHistoricalRewards {
            reference_count: 1,
            cumulative_reward_ratio: vec![],
        }
        .encode_to_vec(),
    );
    tx.messages[0] = Any {
        type_url: REDELEGATE.to_owned(),
        value: MsgBeginRedelegate {
            delegator_address: tx.sender.clone(),
            validator_src_address: source.validator_address,
            validator_dst_address: op,
            amount: Some(stake()),
        }
        .encode_to_vec(),
    };
    let delivery = deliver(&input.overlay(&Empty), &tx)?;
    assert_eq!(delivery.receipt.code, 3);
    assert!(delivery.receipt.data.is_empty());
    assert_eq!(delivery.changes.iter().count(), 0);
    Ok(())
}

#[test]
fn an_immediate_removal_cannot_hide_an_active_rank() -> Result<()> {
    let (input, tx) = position(BondStatus::Unbonded)?;
    let parent = input.overlay(&Empty);
    let field = length_prefixed(&tx.address)?;
    let mut delivery = deliver(&parent, &tx)?;
    for (index, reason) in [
        (keys::last_validator_power(&field), "voting power"),
        (keys::power_index(0, &field), "ranked"),
    ] {
        let mut rank = Changes::default();
        rank.set(STORE, index, tx.address.clone());
        let result = power::finish(&rank.overlay(&parent), &mut delivery.changes);
        assert!(result.is_err_and(|e| e.to_string().contains(reason)));
    }
    Ok(())
}

#[test]
fn a_partially_read_history_does_not_publish_a_withdrawal() -> Result<()> {
    let (mut input, tx) = position(BondStatus::Unbonded)?;
    let mut malformed = address_key(rewards::HISTORICAL_REWARDS, &length_prefixed(&tx.address)?);
    malformed.push(7);
    input.set(DIST, malformed, vec![9]);
    let mut writes = Changes::default();
    let header = header();
    let mut block = crate::replay::BlockContext::new(&header);
    let result = undelegate(
        &input.overlay(&Empty),
        &mut block,
        &tx,
        &tx.messages[0].value,
        &mut writes,
    );
    assert!(result.is_err_and(|e| e.to_string().contains("validator history key")));
    assert_eq!(writes.iter().count(), 0);
    Ok(())
}
