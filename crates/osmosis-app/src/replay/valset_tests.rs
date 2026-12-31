//! Signature, response and state proofs for the v33 preference keeper.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

#[test]
fn replacement_and_delegation_in_one_transaction() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/valsetpref-79280845.json"
    ))?);
    let hash = hex::decode("0EC7F89C2BE96DD0B3C9E43FC29C9C7CA2E0F1810889BE1FABAAEB93480A428A")?;
    let mut follower = Follower::new(&rpc, 79_280_845, &hash, Config::default())?;
    let now = Time::from_unix(1_798_405_200, 0);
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
    assert_eq!(admitted.tx.messages.len(), 2);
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
    candidate.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    check_balances(&after, &candidate.changes, 3)?;
    let mut preference_writes = 0;
    let mut delegations = 0;
    let mut index = None;
    let mut expected_index = None;
    for (name, key, value) in candidate.changes.iter() {
        match name {
            "bank" => continue,
            "valsetpref" => {
                assert_ne!(parent.get(name, key)?.as_deref(), value);
                preference_writes += 1;
            }
            "staking" if key.first() == Some(&cosmos_sdk_store::staking::DELEGATION) => {
                delegations += 1;
                assert_eq!(key.len(), 43);
                expected_index = Some(cosmos_sdk_store::staking::delegation_by_validator(
                    &key[22..],
                    &admitted.tx.address,
                ));
            }
            "staking"
                if key.first() == Some(&cosmos_sdk_store::staking::DELEGATION_BY_VAL_INDEX) =>
            {
                assert!(index.replace(key.to_vec()).is_none());
                assert_eq!(value, Some(&[][..]));
                continue;
            }
            _ => {}
        }
        assert_eq!(
            after.get(name, key)?.as_deref(),
            value,
            "{name} {}",
            hex::encode(key)
        );
    }
    assert_eq!(preference_writes, 1);
    assert_eq!(delegations, 1);
    assert_eq!(index, expected_index);
    Ok(())
}
