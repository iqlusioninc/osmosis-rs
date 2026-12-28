//! Verify the signed delegate in transaction three of 79,255,753. The other
//! transactions share the fee collector, but none of the message writes.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, begin, run_messages, staking::power};
use osmosis_state::Store as _;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

const HEIGHT: i64 = 79_255_752;

fn check_writes(after: &State<'_>, changes: &Changes, sender: &[u8]) -> Result<()> {
    check_balances(after, changes, 3)?;
    let mut primary = None;
    let mut index = None;
    for (name, key, value) in changes.iter() {
        match (name, key[0]) {
            ("bank", _) => continue,
            (STORE, keys::DELEGATION_BY_VAL_INDEX) => {
                assert_eq!(value, Some([].as_slice()));
                index = Some(key.to_vec());
                continue;
            }
            (STORE, keys::DELEGATION) => {
                let record: Delegation = decode(value.context("removed delegation")?)?;
                let op = operator(&record.validator_address)?;
                primary = Some(keys::delegation_by_validator(
                    &length_prefixed(&op)?,
                    sender,
                ));
                assert_eq!(record.shares, "15100000000000000000000000000");
            }
            _ => {}
        }
        let actual = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{name}/{}", hex::encode(key));
    }
    assert!(primary.is_some());
    assert_eq!(index, primary);
    assert_eq!(changes.iter().count(), 21);
    Ok(())
}

#[test]
fn settles_old_shares_and_updates_the_next_validator_set() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/delegate-79255752.json"
    ))?);
    let anchor = hex::decode("25FC1457A5FA640CFF7F2ED15A6600E14B1322DE4C33F47EF45FAC833C3178A9")?;
    let mut follower = Follower::new(&rpc, HEIGHT, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_380_800, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let effective = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let header = &block.block().header;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, header, &block.block().data.txs[2].0, 3, &mut ante)?;
    let delivery = run_messages(
        &ante.overlay(&parent),
        header,
        &tx,
        #[cfg(feature = "wasm")]
        None,
        #[cfg(feature = "wasm")]
        2,
    )?;
    let mut transition = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(&next.previous_results()[2..3])?;
    power::finish(&parent, &mut transition.changes)?;
    check_writes(&after, &transition.changes, &tx.address)?;

    // H uses the old staking records. H+1 records the new values, although
    // consensus still uses the old set for that height's commit.
    let following = State::new(&rpc, &effective);
    assert_eq!(
        header.next_validators_hash,
        next.block().header.validators_hash
    );
    assert_ne!(
        header.validators_hash,
        next.block().header.next_validators_hash
    );
    assert_eq!(
        next.block().header.next_validators_hash,
        effective.block().header.validators_hash
    );
    for (before, header, after) in [
        (&parent, header, &after),
        (&after, &next.block().header, &following),
    ] {
        let mut changes = Changes::default();
        begin::history(before, header, &mut changes)?;
        assert_eq!(changes.iter().count(), 2);
        for (store, key, value) in changes.iter() {
            assert_eq!(value, after.get(store, key)?.as_deref());
        }
    }
    let mut invalid = next.block().header.clone();
    invalid.next_validators_hash[0] ^= 1;
    let mut changes = Changes::default();
    assert!(begin::history(&after, &invalid, &mut changes).is_err());
    assert_eq!(changes.iter().count(), 0);
    Ok(())
}
