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
        #[cfg(feature = "wasm")]
        None,
        #[cfg(feature = "wasm")]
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
