//! A signed payment to six recipients, with both assets going to three
//! of them. Each send observes all earlier writes from the same signer.

use super::recorded::{Recording, check_balances, send_policy};
use super::{Transition, run_messages, send, tx};
use anyhow::Result;
use ctypes::Time;
use osmosis_state::Changes;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const USDC: &str =
    "factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC";

#[test]
fn signed_bank_batch_debits_each_denom_in_order() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/bank-batch-79268404.json"
    ))?);
    let hash = hex::decode("5E821271920086CD9015503BD21057F200639407241D0AAE029F6336FEA6A51D")?;
    let mut chain = Follower::for_replay(&rpc, 79_268_404, &hash, Config::default())?;
    let now = Time::from_unix(1_798_394_400, 0);
    let verified = chain.advance(&rpc, now)?;
    let next = chain.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let mut ante = Changes::default();
    let signed = tx::authenticate(&before, &block.header, &block.data.txs[0].0, 1, &mut ante)?;
    assert_eq!(signed.messages.len(), 9);
    assert!(
        signed
            .messages
            .iter()
            .all(|msg| msg.type_url == send::MSG_SEND)
    );
    let policy = send_policy(
        &rpc,
        &verified,
        include_str!("../../../osmosis-verify/tests/fixtures/bank-79268404.json"),
        &["uosmo", USDC],
    )?;
    let pending = ante.overlay(&before);
    let state = policy.overlay(&pending);
    let delivery = run_messages(
        &state,
        &block.header,
        &signed,
        #[cfg(feature = "wasm")]
        None,
        #[cfg(feature = "wasm")]
        0,
    )?;
    let transition = Transition {
        receipts: vec![delivery.receipt],
        changes: delivery.changes,
    };
    transition.check_results(next.previous_results())?;
    // Nine recipient credits, two sender balances, plus reverse indices.
    check_balances(&after, &transition.changes, 11)?;
    assert_eq!(transition.changes.iter().count(), 22);
    Ok(())
}
