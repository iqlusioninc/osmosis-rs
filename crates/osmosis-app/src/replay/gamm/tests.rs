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

#[test]
fn exits_stableswap_with_scaled_reserves_and_proves_each_keeper_write() -> Result<()> {
    check_pool_change(
        include_str!("../../../../osmosis-verify/tests/fixtures/stable-exit-79284940.json"),
        79_284_940,
        "643BDE78F77485CF62EECFCCFCA2983E9A328A72669FBDB5717E3FE46B50A854",
        "gamm/pool/3060",
        "20092425155716295",
        8,
    )?;
    check_pool_change(
        include_str!("../../../../osmosis-verify/tests/fixtures/stable-exit-79284956.json"),
        79_284_956,
        "3289773FFBDA0D4B825B870143293FE2E71192CB11D59BC8F80EBC18B087B40E",
        "gamm/pool/3060",
        "401848503114326",
        8,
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
    let now = Time::from_unix(1_798_500_000, 0);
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
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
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
    let attempt = |before: &Changes, change: fn(&mut PoolMessage)| -> Result<(Exited, Activity)> {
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
        Ok((decode(&res?)?, activity))
    };
    let (no_limits, both) = attempt(&ante, |m| m.limits.clear())?;
    assert!(both.swaps.is_empty());
    let (one_limit, _) = attempt(&ante, |m| {
        m.limits.remove(0);
        m.limits[0].amount = b"520817".to_vec();
    })?;
    assert_eq!(no_limits.encode_to_vec(), one_limit.encode_to_vec());
    assert_eq!(no_limits.outputs[0].amount, b"79633730187");
    assert_eq!(no_limits.outputs[1].amount, b"520817");

    // Compare the same pool and both inputs with the v33 keeper in
    // scripts/exit_hooks.go. Rounding on the smaller exit removes uosmo.
    assert_eq!(original.shares, b"377819634325086715855");
    let (small, activity) = attempt(&ante, |m| {
        m.limits.clear();
        m.shares = b"3778196343250".to_vec();
    })?;
    assert_eq!(small.outputs.len(), 1);
    assert_eq!(small.outputs[0].amount, b"796");
    assert_eq!(small.outputs[0].denom, no_limits.outputs[0].denom);
    assert_eq!(activity.swaps.len(), 1);
    let trade = &activity.swaps[0];
    assert_eq!(trade.pool, 1470);
    assert_eq!(trade.input, "uosmo");
    assert_eq!(trade.output, small.outputs[0].denom);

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

const SINGLE_FIXTURE: &str =
    include_str!("../../../../osmosis-verify/tests/fixtures/single-join-79272271.json");
const SINGLE_HASH: &str = "F5E80769D0D131127606A57C8DDB56C63B5419DBAADAE9BD3474690FC6D36EE8";

// This transaction came from a 66/34 Balancer pool. Check the GAMM keeper
// before ProtoRev runs so the recorded hook is visible to the test.
#[test]
fn single_asset_join_matches_the_receipt_balances_and_prices() -> Result<()> {
    use super::apply;
    use crate::codec::decode;
    use crate::replay::{Responses, swaps::Activity};

    let rpc = Recording(serde_json::from_str(SINGLE_FIXTURE)?);
    let anchor = hex::decode(SINGLE_HASH)?;
    let mut follower = Follower::new(&rpc, 79_272_271, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_395_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let header = &block.block().header;
    let parent = State::new(&rpc, &block);
    let mut changes = Changes::default();
    let tx = tx::authenticate(
        &parent,
        header,
        &block.block().data.txs[0].0,
        1,
        &mut changes,
    )?;
    let [message] = tx.messages.as_slice() else {
        anyhow::bail!("expected a single GAMM message");
    };
    let mut writes = Changes::default();
    let mut activity = Activity::default();
    let value = apply(
        &changes.overlay(&parent),
        &tx,
        message,
        &mut writes,
        &mut activity,
    )?;
    let [receipt] = next.previous_results() else {
        anyhow::bail!("expected one result");
    };
    assert_eq!(receipt.code, 0);
    assert_eq!(receipt.gas_wanted, tx.gas_wanted);
    let responses: Responses = decode(&receipt.data)?;
    assert_eq!(responses.responses.len(), 1);
    assert_eq!(
        responses.responses[0].type_url,
        format!("{}Response", message.type_url)
    );
    assert_eq!(value, responses.responses[0].value);
    let issued: super::Joined = decode(&value)?;
    assert!(issued.inputs.is_empty());
    assert_eq!(issued.shares, b"28551038794637262564");

    let [trade] = activity.swaps.as_slice() else {
        anyhow::bail!("expected a single ProtoRev hook");
    };
    assert_eq!(trade.pool, 4);
    assert_eq!(
        trade.input,
        "ibc/1480B8FD20AD5FCAE81EA87584D269547DD4D436843C1D20F15E00EB64743EF4"
    );
    assert_eq!(
        trade.output,
        "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
    );
    assert_eq!(activity.prices.len(), 1);
    changes.extend(writes);
    twap::update(
        &parent,
        &mut changes,
        header,
        activity.prices.remove(&4).context("pool 4 price")?,
    )?;
    let after = State::new(&rpc, &next);
    check_balances(&after, &changes, 6)?;
    for (store, key, value) in changes.iter().filter(|(name, _, _)| *name != "bank") {
        let actual = after
            .get(store, key)
            .with_context(|| format!("{store}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{store}/{}", hex::encode(key));
    }
    let result = changes.overlay(&parent);
    assert_eq!(
        crate::bank::supply(&result, "gamm/pool/4")?.to_string(),
        "2817455376090591895403093"
    );
    Ok(())
}

#[test]
fn rejected_single_join_discards_all_pool_balance_and_hook_changes() -> Result<()> {
    use super::{Any, SingleJoin, apply};
    use crate::codec::decode;
    use crate::replay::swaps::Activity;
    use prost::Message as _;

    let rpc = Recording(serde_json::from_str(SINGLE_FIXTURE)?);
    let mut follower = Follower::new(
        &rpc,
        79_272_271,
        &hex::decode(SINGLE_HASH)?,
        Config::default(),
    )?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_395_000, 0))?;
    let parent = State::new(&rpc, &block);
    let mut ante = Changes::default();
    let tx = tx::authenticate(
        &parent,
        &block.block().header,
        &block.block().data.txs[0].0,
        1,
        &mut ante,
    )?;
    let input: SingleJoin = decode(&tx.messages[0].value)?;
    let attempt = |state: &Changes, edit: fn(&mut SingleJoin)| -> Result<Vec<u8>> {
        let mut msg = input.clone();
        edit(&mut msg);
        let message = Any {
            type_url: super::JOIN_EXACT_IN.into(),
            value: msg.encode_to_vec(),
        };
        let mut writes = Changes::default();
        let mut hooks = Activity::default();
        let result = apply(
            &state.overlay(&parent),
            &tx,
            &message,
            &mut writes,
            &mut hooks,
        );
        if result.is_err() {
            assert_eq!(writes.iter().count(), 0);
            assert!(hooks.prices.is_empty());
            assert!(hooks.swaps.is_empty());
        }
        result
    };
    attempt(&ante, |m| {
        m.share_out_min_amount = b"28551038794637262564".to_vec()
    })?;
    assert!(
        attempt(&ante, |m| m.share_out_min_amount =
            b"28551038794637262565".to_vec())
        .is_err()
    );
    assert!(attempt(&ante, |m| m.share_out_min_amount = b"0".to_vec()).is_err());
    assert!(attempt(&ante, |m| m.token_in.amount = b"0".to_vec()).is_err());
    assert!(attempt(&ante, |m| m.token_in.denom = "uosmo".into()).is_err());
    assert!(attempt(&ante, |m| m.sender.clear()).is_err());
    let mut key = crate::bank::prefix(&tx.address)?;
    key.extend_from_slice(input.token_in.denom.as_bytes());
    ante.set("bank", key, b"1".to_vec());
    assert!(attempt(&ante, |_| {}).is_err());
    Ok(())
}
