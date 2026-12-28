//! Execute each block's position addition without reading the
//! post-state until its proposed writes and response have been computed.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

fn check_writes(after: &State<'_>, changes: &Changes, balances: usize) -> Result<()> {
    check_balances(after, changes, balances)?;
    for (name, key, value) in changes.iter() {
        if name == "bank" {
            continue;
        }
        let actual = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{name}/{}", hex::encode(key));
    }
    assert_eq!(
        changes.iter().filter(|(name, _, _)| *name == STORE).count(),
        34
    );
    Ok(())
}

#[test]
fn replaces_an_active_position_and_collects_the_mature_rewards() -> Result<()> {
    let changes = replay(
        include_str!("../../../../../osmosis-verify/tests/fixtures/position-79255797.json"),
        79_255_797,
        "5462FC97E37A27DB70D2C75F2D354ADD548BEB15A09B5178B6BAD1C123150412",
        1_798_380_800,
        9,
    )?;
    assert!(
        !changes
            .iter()
            .any(|(name, key, _)| name == STORE && key.starts_with(&[14]))
    );
    Ok(())
}

#[test]
fn full_range_replacement_adds_the_reopened_liquidity() -> Result<()> {
    let changes = replay(
        include_str!("../../../../../osmosis-verify/tests/fixtures/position-79258457.json"),
        79_258_457,
        "E0A5CECA7271BE4FA55E714E5713CD09E28B6079BB4C55831523DD418D4C80EC",
        1_798_383_120,
        7,
    )?;
    let total = changes
        .iter()
        .find(|(name, key, _)| *name == STORE && *key == b"\x0e3502")
        .and_then(|(_, _, value)| value)
        .context("missing full-range total")?;
    assert_eq!(Vec::<u8>::decode(total)?, b"8550295598112075084559984");
    Ok(())
}

fn replay(
    fixture: &str,
    height: i64,
    hash: &str,
    seconds: i64,
    balances: usize,
) -> Result<Changes> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let anchor = hex::decode(hash)?;
    let mut follower = Follower::new(&rpc, height, &anchor, Config::default())?;
    let now = Time::from_unix(seconds, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let [raw] = block.block().data.txs.as_slice() else {
        anyhow::bail!("expected a single transaction");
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
    let mut transition = Transition {
        changes: ante,
        receipts: vec![delivery.receipt],
    };
    transition.changes.extend(delivery.changes);
    transition.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    check_writes(&after, &transition.changes, balances)?;

    let mut message: Add = decode(&tx.messages[0].value)?;
    let mut shadow = Changes::default();
    shadow.set(
        STORE,
        format!("\x0d{}", message.id).into_bytes(),
        17u64.to_be_bytes().to_vec(),
    );
    let locked = super::apply(
        &shadow.overlay(&parent),
        header.time,
        &tx,
        &message.encode_to_vec(),
        &mut Changes::default(),
    );
    assert!(locked.is_err_and(|e| e.to_string().contains("locked position")));
    message.minimum1 = b"1410670".to_vec();
    let mut writes = Changes::default();
    let impossible = super::apply(
        &parent,
        header.time,
        &tx,
        &message.encode_to_vec(),
        &mut writes,
    );
    assert!(impossible.is_err_and(|e| e.to_string().contains("token1 minimum")));
    assert_eq!(writes.iter().count(), 0);
    Ok(transition.changes)
}
