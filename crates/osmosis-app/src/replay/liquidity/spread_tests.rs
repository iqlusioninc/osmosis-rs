//! Authenticating a spread claim includes the record left for the next
//! withdrawal. Check the response and balances against the next header.

use super::{Changes, Result, STORE, Store, Time};
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, tx};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

fn verify_claim(
    fixture: &str,
    height: i64,
    hash: &str,
    positions: usize,
    redistributes: bool,
) -> Result<()> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let mut follower = Follower::new(&rpc, height, &hex::decode(hash)?, Config::default())?;
    let now = Time::from_unix(1_798_388_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let [raw] = block.block().data.txs.as_slice() else {
        anyhow::bail!("expected one claim");
    };
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, header, &raw.0, 1, &mut ante)?;
    // A bad final record or an unsupported transfer hook invalidates
    // the complete message, including any earlier successful claims.
    let mut blocked = Changes::default();
    if redistributes {
        blocked.remove(STORE, b"\x0815192388".to_vec());
    } else {
        let denom = "factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC";
        let key = cosmos_sdk_store::tokenfactory::before_send_hook_key(denom);
        blocked.set("tokenfactory", key, vec![1]);
    }
    let mut rejected = Changes::default();
    let bad = super::position::claim::apply(
        &blocked.overlay(&ante.overlay(&parent)),
        header.time,
        &tx,
        &tx.messages[0],
        &mut rejected,
    );
    assert!(bad.is_err());
    assert_eq!(rejected.iter().count(), 0);
    let delivery = run_messages(
        &ante.overlay(&parent),
        header,
        &tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    let transition = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    check_balances(&after, &transition.changes, 4)?;
    let mut updated = 0;
    let mut global = 0;
    for (name, key, value) in transition.changes.iter() {
        if name == "bank" {
            continue;
        }
        assert_eq!(name, STORE);
        assert!(value.is_some());
        assert_eq!(after.get(name, key)?.as_deref(), value);
        if key.starts_with(b"accum||acc||") {
            global += 1;
        } else {
            assert!(key.starts_with(b"accum||pos||"));
            updated += 1;
        }
    }
    assert_eq!(updated, positions);
    assert_eq!(global, usize::from(redistributes));
    Ok(())
}

#[test]
fn redistribute_dust_between_five_claims_in_pool_1728() -> Result<()> {
    verify_claim(
        include_str!("../../../../osmosis-verify/tests/fixtures/spread-79256364.json"),
        79_256_364,
        "E508DA9B75CFB32EC95D48B1C755788D1B88520197A9614DF478D610C2C1276F",
        5,
        true,
    )
}

#[test]
fn scale_down_each_coin_and_leave_pool_3499_unchanged() -> Result<()> {
    verify_claim(
        include_str!("../../../../osmosis-verify/tests/fixtures/spread-79256876.json"),
        79_256_876,
        "AD22ACEDA8BBB6F629B0795B03571A1887AC622CAD9DE4765F908EA342D66076",
        1,
        false,
    )
}
