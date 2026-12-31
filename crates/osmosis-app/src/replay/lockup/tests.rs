//! Verify the signed response, escrow movement and both sum trees.
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, tx};
use anyhow::{Context as _, Result};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn signed_addition_to_period_lock() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/period-lock-79270277.json"
    ))?);
    let hash = hex::decode("27F56D1CA9580D1E0C32D4384C6F9287318C32469F7095F52533CF41F73A9BF7")?;
    let mut chain = Follower::for_replay(&rpc, 79_270_277, &hash, Config::default())?;
    let now = Time::from_unix(1_798_394_400, 0);
    let verified = chain.advance(&rpc, now)?;
    let next = chain.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let mut ante = Changes::default();
    let signed = tx::authenticate(&before, &block.header, &block.data.txs[0].0, 1, &mut ante)?;
    assert_eq!(signed.messages.len(), 1);
    assert_eq!(signed.messages[0].type_url, "/osmosis.lockup.MsgLockTokens");
    let parent = ante.overlay(&before);
    let delivered = run_messages(
        &parent,
        &block.header,
        &signed,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    let transition = Transition {
        receipts: vec![delivered.receipt],
        changes: delivered.changes,
    };
    transition.check_results(&next.previous_results()[..1])?;
    check_balances(&after, &transition.changes, 2)?;
    let mut updates = 0;
    for (store, key, value) in transition.changes.iter() {
        if store == "bank" {
            continue;
        }
        assert_eq!(store, "lockup");
        assert_ne!(value, before.get(store, key)?.as_deref());
        assert_eq!(
            value,
            after.get(store, key)?.as_deref(),
            "{}",
            hex::encode(key)
        );
        updates += 1;
    }
    // Period lock plus one leaf and one parent for each accumulation.
    assert_eq!(updates, 5);

    // If the final tree check fails, the bank transfer and previous tree
    // must not become visible to the next message.
    let mut altered = Changes::default();
    altered.set("lockup", b"\x20/node/\x00\x01".to_vec(), vec![]);
    let mut attempted = Changes::default();
    let failure = super::apply(
        &altered.overlay(&parent),
        &signed,
        &signed.messages[0].value,
        &mut attempted,
    );
    let err = failure
        .err()
        .context("accepted invalid accumulation root")?;
    assert_eq!(err.to_string(), "invalid accumulation node size");
    assert_eq!(attempted.iter().count(), 0);

    // Deposits with an intermediary account also need a superfluid
    // delegation. Stop before crediting the ordinary lock.
    let mut linked = Changes::default();
    let id = 1_662_250_u64.to_be_bytes();
    linked.set(
        "superfluid",
        [b"\x05".as_slice(), &id].concat(),
        vec![1; 20],
    );
    let err = super::apply(
        &linked.overlay(&parent),
        &signed,
        &signed.messages[0].value,
        &mut attempted,
    )
    .err()
    .context("accepted superfluid lock")?;
    assert_eq!(err.to_string(), "superfluid delegation unsupported");
    assert_eq!(attempted.iter().count(), 0);
    Ok(())
}

#[test]
fn signed_unlock_moves_duration_and_time_indexes() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/unlock-79297074.json"
    ))?);
    let hash = hex::decode("22C9FF994718DF7CE45ABC8CBAB92C23A1F9800D4BA24681CEA7EEE5B576861A")?;
    let mut chain = Follower::for_replay(&rpc, 79_297_074, &hash, Config::default())?;
    let now = Time::from_unix(1_798_416_120, 0);
    let verified = chain.advance(&rpc, now)?;
    let next = chain.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let mut ante = Changes::default();
    let signed = tx::authenticate(&before, &block.header, &block.data.txs[0].0, 1, &mut ante)?;
    assert_eq!(signed.messages.len(), 1);
    assert_eq!(
        signed.messages[0].type_url,
        "/osmosis.lockup.MsgBeginUnlocking"
    );
    let delivered = run_messages(
        &ante.overlay(&before),
        &block.header,
        &signed,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    let transition = Transition {
        receipts: vec![delivered.receipt],
        changes: delivered.changes,
    };
    transition.check_results(next.previous_results())?;
    let mut moved = [0; 3];
    for (store, key, value) in transition.changes.iter() {
        assert_eq!(store, "lockup");
        let old = before.get(store, key)?;
        assert_eq!(
            value,
            after.get(store, key)?.as_deref(),
            "{}",
            hex::encode(key)
        );
        // Four historical timestamp references can already be absent.
        if key[0] == 3 && key[2] >= 11 {
            assert!(old.is_none());
            assert!(value.is_none());
            continue;
        }
        assert_ne!(value, old.as_deref());
        match key[0] {
            2 => moved[0] += 1,
            3 => {
                assert!(value.is_none());
                moved[1] += 1;
            }
            4 => {
                assert_eq!(value, Some(1_765_137u64.to_be_bytes().as_slice()));
                moved[2] += 1;
            }
            _ => anyhow::bail!("unexpected unlock write"),
        }
    }
    assert_eq!(moved, [1, 4, 8]);
    Ok(())
}

#[test]
fn begin_unlocking_matches_v33_keeper() -> Result<()> {
    use super::unlock::{self, Outcome};
    use crate::replay::recorded::Empty;
    use serde::Deserialize;
    use std::collections::BTreeMap;
    type Rows = BTreeMap<String, String>;
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Case {
        name: String,
        sender: String,
        request: String,
        amino: serde_json::Value,
        parent: Rows,
        code: u32,
        response: String,
        writes: Rows,
    }
    let cases: Vec<Case> = serde_json::from_str(include_str!("unlock.json"))?;
    assert_eq!(cases.len(), 10);
    let now = Time::from_unix(1_750_000_000, 987_654_321);
    for case in cases {
        let mut records = Changes::default();
        for (key, value) in case.parent {
            records.set("lockup", hex::decode(key)?, hex::decode(value)?);
        }
        let parent = records.overlay(&Empty);
        let raw = hex::decode(&case.request)?;
        assert_eq!(unlock::legacy(&raw)?, case.amino, "{}", case.name);
        let auth = tx::Authenticated {
            sender: case.amino["value"]["owner"]
                .as_str()
                .context("owner")?
                .to_owned(),
            address: hex::decode(case.sender)?,
            messages: Vec::new(),
            gas_wanted: 0,
        };
        let mut changes = Changes::default();
        let result = unlock::begin(&parent, now, &auth, &raw, &mut changes)
            .with_context(|| case.name.clone())?;
        let (code, output) = match result {
            Outcome::Started(response) => (0, hex::encode(response)),
            Outcome::Rejected(code) => {
                assert_eq!(changes.iter().count(), 0, "{}", case.name);
                (code, String::new())
            }
        };
        assert_eq!(code, case.code, "{}", case.name);
        assert_eq!(output, case.response, "{}", case.name);
        let mut net = Rows::new();
        for (store, key, value) in changes.iter() {
            assert_eq!(store, "lockup");
            if parent.get(store, key)?.as_deref() != value {
                net.insert(
                    hex::encode(key),
                    value.map(hex::encode).unwrap_or_else(|| "-".into()),
                );
            }
        }
        assert_eq!(net, case.writes, "{}", case.name);
        // A duplicate in the last index must discard the whole staged
        // split, including the changed amount and the last lock ID.
        if case.name == "split" {
            let key = net.keys().next_back().context("unlock index")?;
            assert!(key.starts_with("04ff0e"));
            records.set("lockup", hex::decode(key)?, 54u64.to_be_bytes().to_vec());
            let mut attempted = Changes::default();
            let result = unlock::begin(&records.overlay(&Empty), now, &auth, &raw, &mut attempted)?;
            assert!(matches!(result, Outcome::Rejected(18)));
            assert_eq!(attempted.iter().count(), 0);
        }
    }
    Ok(())
}

// Compare the complete net changes, including deletion of secondary
// indexes, module balances and the supply of burned position shares.
#[test]
fn maturity_matches_the_v33_end_blocker() -> Result<()> {
    use crate::replay::recorded::{Empty, Rows, records, store_delta};
    use serde::Deserialize;
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Case {
        height: i64,
        offset: i64,
        #[serde(rename = "Final")]
        expected: Rows,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Fixture {
        parent: Rows,
        cases: Vec<Case>,
    }
    let fixture: Fixture = serde_json::from_str(include_str!("maturity.json"))?;
    assert_eq!(fixture.cases.len(), 7);
    let parent = records(&fixture.parent)?;
    let store = parent.overlay(&Empty);
    for case in fixture.cases {
        let (seconds, nanos) = cosmos_sdk_types::time::split_unix_nanos(
            1_749_999_999_123_456_789_i128 + i128::from(case.offset),
        );
        let now = Time::from_unix(i64::try_from(seconds)?, nanos);
        let writes = super::maturity::finish(&store, case.height, now)?;
        let got = store_delta(&store, &writes, true)?;
        assert_eq!(
            got.len(),
            case.expected.len(),
            "height {} at {now:?}",
            case.height
        );
        assert_eq!(got, case.expected, "height {} at {now:?}", case.height);
    }
    Ok(())
}

#[test]
fn maturity_defers_only_the_excess_payout_until_the_next_pass() -> Result<()> {
    use super::{PeriodLock, STORE, unlock};
    use crate::replay::recorded::{Empty, Rows, records, store_delta};
    use prost::Message;
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Batch {
        count: u64,
        template: String,
        parent: Rows,
        first: Rows,
        second: Rows,
    }
    let batch: Batch = serde_json::from_str(include_str!("batch.json"))?;
    assert_eq!(batch.count, 1_001);
    let mut parent = records(&batch.parent)?;
    let mut lock = PeriodLock::decode(hex::decode(&batch.template)?.as_slice())?;
    let now = Time::from_unix(lock.end.seconds, lock.end.nanos);
    let owner = crate::bank::address(&lock.owner)?;
    let duration = super::duration_from_proto(lock.duration.seconds, lock.duration.nanos)?;
    for id in 1..=batch.count {
        lock.id = id;
        parent.set(STORE, unlock::lock_key(id), lock.encode_to_vec());
        for key in unlock::references(&lock, &owner, 4, u64::try_from(duration)?) {
            parent.set(STORE, key, id.to_be_bytes().to_vec());
        }
    }
    for (height, expected) in [
        (120, &batch.first),
        (239, &batch.first),
        (240, &batch.second),
    ] {
        let delta = super::maturity::finish(&parent.overlay(&Empty), height, now)?;
        if height == 239 {
            assert_eq!(delta.iter().count(), 0);
        }
        parent.extend(delta);
        assert_eq!(
            store_delta(&Empty, &parent, true)?,
            *expected,
            "height {height}"
        );
    }
    Ok(())
}
