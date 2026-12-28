//! Check a signed join and exit against the following header and proven keeper state.

use anyhow::{Context as _, Result};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, twap, tx};

#[test]
fn joins_a_balancer_pool_and_commits_the_actual_minted_shares() -> Result<()> {
    check_pool_change(
        include_str!("../../../../osmosis-verify/tests/fixtures/join-79259903.json"),
        79_259_903,
        "61777C215A5E5C97072DA032A2705C0EA6BD3AFFAE42E039E8F8B3FC7811F18A",
        "gamm/pool/976",
        "66202746004361520884511",
        8,
    )
}

#[test]
fn exits_a_balancer_pool_and_burns_only_the_input_shares() -> Result<()> {
    check_pool_change(
        include_str!("../../../../osmosis-verify/tests/fixtures/exit-79260043.json"),
        79_260_043,
        "8113E9260207FBDCC42F45BD213237047789B6F9DB4AAE442912997816122906",
        "gamm/pool/1470",
        "620148806336261961044196",
        7,
    )
}

fn check_pool_change(
    fixture: &str,
    height: i64,
    hash: &str,
    denom: &str,
    supply: &str,
    count: usize,
) -> Result<()> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let anchor = hex::decode(hash)?;
    let mut follower = Follower::new(&rpc, height, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_385_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let [raw] = block.block().data.txs.as_slice() else {
        anyhow::bail!("expected one pool transaction");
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
    check_balances(&after, changes, count)?;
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
    assert_eq!(crate::bank::supply(&result, denom)?.to_string(), supply);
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
    use super::{Joined, PoolMessage, apply};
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
    let original: PoolMessage = decode(&tx.messages[0].value)?;
    let mut unrestricted = original.clone();
    unrestricted.limits.clear();
    let mut exact = original.clone();
    exact.limits[0].amount = b"2276724387482999997".to_vec();
    exact.limits[1].amount = b"3734367".to_vec();
    for msg in [unrestricted, exact] {
        let response: Joined = decode(&apply(
            &ante.overlay(&parent),
            &tx,
            &super::Any {
                type_url: super::JOIN.into(),
                value: msg.encode_to_vec(),
            },
            &mut Changes::default(),
            &mut Activity::default(),
        )?)?;
        assert_eq!(response.shares, b"18065961821079114002754");
        assert_eq!(response.inputs[0].amount, b"2276724387482999997");
        assert_eq!(response.inputs[1].amount, b"3734367");
    }
    let reject = |state: &Changes, change: fn(&mut PoolMessage)| {
        let mut msg = original.clone();
        change(&mut msg);
        let mut writes = Changes::default();
        let mut touched = Activity::default();
        assert!(
            apply(
                &state.overlay(&parent),
                &tx,
                &super::Any {
                    type_url: super::JOIN.into(),
                    value: msg.encode_to_vec()
                },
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

#[test]
fn exits_accept_a_subset_of_minimums_and_roll_back_failed_burns() -> Result<()> {
    use super::{Any, EXIT, Exited, PoolMessage, apply};
    use crate::codec::decode;
    use crate::replay::swaps::Activity;
    use prost::Message as _;

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/exit-79260043.json"
    ))?);
    let anchor = hex::decode("8113E9260207FBDCC42F45BD213237047789B6F9DB4AAE442912997816122906")?;
    let mut follower = Follower::new(&rpc, 79_260_043, &anchor, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_385_000, 0))?;
    let parent = State::new(&rpc, &block);
    let mut ante = Changes::default();
    let tx = tx::authenticate(
        &parent,
        &block.block().header,
        &block.block().data.txs[0].0,
        1,
        &mut ante,
    )?;
    let original: PoolMessage = decode(&tx.messages[0].value)?;
    let attempt = |before: &Changes, change: fn(&mut PoolMessage)| -> Result<Exited> {
        let mut msg = original.clone();
        change(&mut msg);
        let message = Any {
            type_url: EXIT.into(),
            value: msg.encode_to_vec(),
        };
        let mut writes = Changes::default();
        let mut activity = Activity::default();
        let res = apply(
            &before.overlay(&parent),
            &tx,
            &message,
            &mut writes,
            &mut activity,
        );
        if res.is_err() {
            assert_eq!(writes.iter().count(), 0);
            assert!(activity.prices.is_empty());
            assert!(activity.swaps.is_empty());
        }
        decode(&res?)
    };
    let no_limits = attempt(&ante, |m| m.limits.clear())?;
    let one_limit = attempt(&ante, |m| {
        m.limits.remove(0);
        m.limits[0].amount = b"520817".to_vec();
    })?;
    assert_eq!(no_limits.encode_to_vec(), one_limit.encode_to_vec());
    assert_eq!(no_limits.outputs[0].amount, b"79633730187");
    assert_eq!(no_limits.outputs[1].amount, b"520817");
    assert!(attempt(&ante, |m| m.limits[1].amount = b"520818".to_vec()).is_err());
    assert!(attempt(&ante, |m| m.limits[0].amount = b"0".to_vec()).is_err());
    assert!(attempt(&ante, |m| m.limits[1].denom = "uother".into()).is_err());
    assert!(attempt(&ante, |m| m.limits.reverse()).is_err());
    assert!(attempt(&ante, |m| m.shares = b"620526625970587047760051".to_vec()).is_err());
    let mut hook = Changes::default();
    let key = cosmos_sdk_store::tokenfactory::before_send_hook_key(&original.limits[0].denom);
    hook.set("tokenfactory", key, b"contract".to_vec());
    assert!(attempt(&hook, |_| {}).is_err());
    let mut key = crate::bank::prefix(&tx.address)?;
    key.extend_from_slice(b"gamm/pool/1470");
    ante.set("bank", key, b"1".to_vec());
    assert!(attempt(&ante, |_| {}).is_err());
    Ok(())
}
