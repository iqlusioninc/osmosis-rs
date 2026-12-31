//! Replay the final transaction in each block, verifying its response and
//! position writes against the next signed header.

use super::{Changes, Result, STORE, Store, Time};
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, tx};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

fn check(fixture: &str, height: i64, anchor: &str, index: usize, balances: usize) -> Result<()> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let mut follower = Follower::new(&rpc, height, &hex::decode(anchor)?, Config::default())?;
    let now = Time::from_unix(1_798_394_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    // The earlier delegation in the claim block has a separate owner.
    let transactions = &block.block().data.txs;
    assert_eq!(transactions.len(), index + 1);
    let mut ante = Changes::default();
    let tx = tx::authenticate(
        &parent,
        header,
        &transactions[index].0,
        u32::try_from(index + 1)?,
        &mut ante,
    )?;
    let delivery = run_messages(
        &ante.overlay(&parent),
        header,
        &tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        u32::try_from(index)?,
    )?;
    let transition = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(&next.previous_results()[index..])?;
    let after = State::new(&rpc, &next);
    check_balances(&after, &transition.changes, balances)?;
    let mut globals = 0;
    let mut records = 0;
    let mut program = false;
    for (name, key, value) in transition.changes.iter() {
        if name == "bank" {
            continue;
        }
        assert_eq!(name, STORE);
        assert_eq!(
            after.get(name, key)?.as_deref(),
            value,
            "{}",
            hex::encode(key)
        );
        if key.starts_with(b"accum||acc||\x0c/") {
            globals += 1;
        }
        if key.starts_with(b"accum||pos||\x0c/") {
            records += 1;
        }
        if key == b"\x04|2639|2|34705|" {
            program = true;
        }
    }
    assert_eq!(globals, 6);
    assert_eq!(records, 6);
    assert!(program);
    Ok(())
}

#[test]
fn collects_vested_incentives_after_spread_rewards() -> Result<()> {
    check(
        include_str!("../../../../osmosis-verify/tests/fixtures/incentives-79270375.json"),
        79_270_375,
        "F2B9BA34086E846DC24A761A8D184F0165C5DE380B96C3F05AB6349905D60838",
        1,
        6,
    )
}

#[test]
fn exiting_early_redistributes_unvested_incentives() -> Result<()> {
    check(
        include_str!("../../../../osmosis-verify/tests/fixtures/incentives-79270871.json"),
        79_270_871,
        "7DAB56DBB4ABA6C4780FC9598B08D42519D3E22E77A3BFC81BB0AD06C6F04C08",
        0,
        3,
    )
}
