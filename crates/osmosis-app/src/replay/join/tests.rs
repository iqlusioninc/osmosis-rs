//! Check one signed join against the following header and proven keeper state.

use anyhow::{Context as _, Result};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, twap, tx};

#[test]
fn joins_a_balancer_pool_and_commits_the_actual_minted_shares() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/join-79259903.json"
    ))?);
    let anchor = hex::decode("61777C215A5E5C97072DA032A2705C0EA6BD3AFFAE42E039E8F8B3FC7811F18A")?;
    let mut follower = Follower::new(&rpc, 79_259_903, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_385_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let [raw] = block.block().data.txs.as_slice() else {
        anyhow::bail!("expected one join transaction");
    };
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, header, &raw.0, 1, &mut ante)?;
    let delivery = run_messages(
        &ante.overlay(&parent),
        header,
        &tx,
        #[cfg(feature = "wasm")]
        None,
        #[cfg(feature = "wasm")]
        0,
    )?;
    assert!(delivery.touched.swaps.is_empty());
    assert_eq!(delivery.touched.prices.len(), 1);
    let mut transition = Transition {
        changes: ante,
        receipts: vec![delivery.receipt],
    };
    transition.changes.extend(delivery.changes);
    for prices in delivery.touched.prices.into_values() {
        twap::update(&parent, &mut transition.changes, header, prices)?;
    }
    transition.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    let changes = &transition.changes;
    check_balances(&after, changes, 8)?;
    for (name, key, value) in changes.iter() {
        if name == "bank" {
            continue;
        }
        let actual = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{name}/{}", hex::encode(key));
    }
    let result = changes.overlay(&parent);
    assert_eq!(
        crate::bank::supply(&result, "gamm/pool/976")?.to_string(),
        "66202746004361520884511"
    );
    assert_eq!(
        changes
            .iter()
            .filter(|(name, _, _)| *name == "gamm")
            .count(),
        3
    );
    assert_eq!(
        changes
            .iter()
            .filter(|(name, _, _)| *name == "twap")
            .count(),
        2
    );
    Ok(())
}

#[test]
fn join_limits_and_debits_apply_atomically() -> Result<()> {
    use super::{JoinPool, Joined, apply};
    use crate::codec::decode;
    use crate::replay::swaps::Activity;
    use prost::Message as _;

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/join-79259903.json"
    ))?);
    let anchor = hex::decode("61777C215A5E5C97072DA032A2705C0EA6BD3AFFAE42E039E8F8B3FC7811F18A")?;
    let mut follower = Follower::new(&rpc, 79_259_903, &anchor, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_385_000, 0))?;
    let parent = State::new(&rpc, &block);
    let raw = &block.block().data.txs[0].0;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, &block.block().header, raw, 1, &mut ante)?;
    let original: JoinPool = decode(&tx.messages[0].value)?;
    let mut unrestricted = original.clone();
    unrestricted.limits.clear();
    let mut exact = original.clone();
    exact.limits[0].amount = b"2276724387482999997".to_vec();
    exact.limits[1].amount = b"3734367".to_vec();
    for msg in [unrestricted, exact] {
        let response: Joined = decode(&apply(
            &ante.overlay(&parent),
            &tx,
            &msg.encode_to_vec(),
            &mut Changes::default(),
            &mut Activity::default(),
        )?)?;
        assert_eq!(response.shares, b"18065961821079114002754");
        assert_eq!(response.inputs[0].amount, b"2276724387482999997");
        assert_eq!(response.inputs[1].amount, b"3734367");
    }
    let reject = |state: &Changes, change: fn(&mut JoinPool)| {
        let mut msg = original.clone();
        change(&mut msg);
        let mut writes = Changes::default();
        let mut touched = Activity::default();
        assert!(
            apply(
                &state.overlay(&parent),
                &tx,
                &msg.encode_to_vec(),
                &mut writes,
                &mut touched
            )
            .is_err()
        );
        assert_eq!(writes.iter().count(), 0);
        assert!(touched.prices.is_empty());
        assert!(touched.swaps.is_empty());
    };
    reject(&ante, |m| m.sender.clear());
    reject(&ante, |m| m.shares = b"0".to_vec());
    reject(&ante, |m| m.shares = b"1".to_vec());
    reject(&ante, |m| m.limits.truncate(1));
    reject(&ante, |m| m.limits.reverse());
    reject(&ante, |m| m.limits.push(m.limits[1].clone()));
    reject(&ante, |m| m.limits[1].denom = "uosmo".into());
    reject(&ante, |m| m.limits[1].amount = b"3734366".to_vec());

    // A failed second debit must discard the first debit and pool changes.
    let mut key = crate::bank::prefix(&tx.address)?;
    key.extend_from_slice(original.limits[1].denom.as_bytes());
    ante.set("bank", key, b"3734366".to_vec());
    reject(&ante, |_| {});
    Ok(())
}
