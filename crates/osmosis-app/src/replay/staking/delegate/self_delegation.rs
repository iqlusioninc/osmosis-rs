//! Modeled same-height operator stake. The SDK suite also checks the
//! minimum boundary against the Go keeper on all supported releases.
use super::*;
use bech32::{ToBase32 as _, Variant};
use celestia_proto::cosmos::distribution::v1beta1::{
    DelegatorStartingInfo, FeePool, ValidatorCurrentRewards, ValidatorHistoricalRewards,
    ValidatorOutstandingRewards,
};
use cosmos_sdk_store::distribution as rewards;

struct Unexpected;

impl Store for Unexpected {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        anyhow::bail!("unexpected read {store}/{}", hex::encode(key))
    }
}

impl OrderedStore for Unexpected {
    fn neighbors(&self, store: &str, key: &[u8]) -> Result<osmosis_state::Neighbors> {
        anyhow::bail!("unexpected seek {store}/{}", hex::encode(key))
    }
}

const DIST: &str = "distribution";

fn setup(operator: &str, tx: &tx::Authenticated) -> Result<Changes> {
    let field = length_prefixed(&tx.address)?;
    let mut input = Changes::default();
    input.set(DIST, vec![0], FeePool::default().encode_to_vec());
    let validator = Validator {
        operator_address: operator.to_owned(),
        tokens: "10".into(),
        delegator_shares: LegacyDec::new(10).as_scaled().to_string(),
        status: BondStatus::Bonded as i32,
        min_self_delegation: "3".into(),
        ..Default::default()
    };
    let delegation = Delegation {
        validator_address: operator.to_owned(),
        delegator_address: tx.sender.clone(),
        shares: LegacyDec::new(5).as_scaled().to_string(),
    };
    input.set(
        STORE,
        address_key(keys::VALIDATORS, &field),
        validator.encode_to_vec(),
    );
    input.set(
        STORE,
        keys::delegation(&field, &field),
        delegation.encode_to_vec(),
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
            reference_count: 2,
            cumulative_reward_ratio: vec![],
        }
        .encode_to_vec(),
    );
    input.set(
        DIST,
        rewards::starting_info(&field, &field),
        DelegatorStartingInfo {
            previous_period: 1,
            height: 10,
            stake: delegation.shares,
        }
        .encode_to_vec(),
    );
    input.set(
        DIST,
        address_key(rewards::OUTSTANDING_REWARDS, &field),
        ValidatorOutstandingRewards::default().encode_to_vec(),
    );
    Ok(input)
}

#[test]
fn operator_redeeming_below_the_minimum_is_jailed_before_end_block() -> Result<()> {
    let address = vec![9; 20];
    let op = bech32::encode("osmovaloper", address.to_base32(), Variant::Bech32)?;
    let tx = tx::Authenticated {
        sender: bech32::encode("osmo", address.to_base32(), Variant::Bech32)?,
        address,
        messages: Vec::new(),
        gas_wanted: 0,
    };
    let input = setup(&op, &tx)?;
    let base = input.overlay(&Unexpected);
    let pos = Position::load(&base, (&tx).into(), &op)?;
    let mut paid = Changes::default();
    let payout = pos.redeem(
        &base,
        &mut paid,
        &mut crate::replay::BlockContext::new(&ctypes::Header {
            height: 10,
            ..Default::default()
        }),
        &tx,
        &Int::from_u64(2),
    )?;
    assert_eq!(payout, Int::from_u64(2));
    let state = paid.overlay(&base);
    let pos = Position::load(&state, (&tx).into(), &op)?;
    assert_eq!(pos.held, Some(LegacyDec::new(3)));
    assert_eq!(pos.tokens, Int::from_u64(8));
    assert_eq!(pos.supply, LegacyDec::new(8));
    assert!(!pos.validator.jailed);

    let mut further = Changes::default();
    let amount = pos.redeem(
        &state,
        &mut further,
        &mut crate::replay::BlockContext::new(&ctypes::Header {
            height: 10,
            ..Default::default()
        }),
        &tx,
        &Int::one(),
    )?;
    assert_eq!(amount, Int::one());
    let after = further.overlay(&state);
    let jailed = Position::load(&after, (&tx).into(), &op)?;
    assert!(jailed.validator.jailed);
    assert_eq!(jailed.status()?, BondStatus::Bonded);
    assert_eq!(jailed.tokens, Int::from_u64(7));
    assert_eq!(jailed.supply, LegacyDec::new(7));
    assert_eq!(jailed.held, Some(LegacyDec::new(2)));
    // A later message in the same block sees the jail. Its stake is
    // still in the bonded pool until the end-block transition.
    let mut remainder = Changes::default();
    let amount = jailed.redeem(
        &after,
        &mut remainder,
        &mut crate::replay::BlockContext::new(&ctypes::Header {
            height: 10,
            ..Default::default()
        }),
        &tx,
        &Int::one(),
    )?;
    assert_eq!(amount, Int::one());
    let final_position = Position::load(&remainder.overlay(&after), (&tx).into(), &op)?;
    assert!(final_position.validator.jailed);
    assert_eq!(final_position.held, Some(LegacyDec::new(1)));
    assert_eq!(final_position.tokens, Int::from_u64(6));
    Ok(())
}

mod final_shares;
