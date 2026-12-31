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
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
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

#[test]
fn failed_send_keeps_the_alternative_fee_and_sequence() -> Result<()> {
    use super::run_admitted;
    use cosmos_sdk_store::auth;
    use osmosis_state::Store;
    use prost::Message;

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/failed-send-79271162.json"
    ))?);
    let hash = hex::decode("BDAB4F50C0C9F997F485D2C5C45E76AF257780F362B0EB6D3FD406E0701F13E7")?;
    let mut chain = Follower::for_replay(&rpc, 79_271_162, &hash, Config::default())?;
    let now = Time::from_unix(1_798_473_600, 0);
    let verified = chain.advance(&rpc, now)?;
    let next = chain.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let policy = send_policy(
        &rpc,
        &verified,
        include_str!("../../../osmosis-verify/tests/fixtures/bank-79271162.json"),
        &["uosmo"],
    )?;
    let route = super::recorded::balancer_route(
        &rpc,
        &verified,
        include_str!("../../../osmosis-verify/tests/fixtures/balancer-79271162.json"),
        1700,
    )?;
    let before = route.overlay(&before);
    let mut ante = Changes::default();
    let admitted = tx::authenticate_at(
        &before,
        block,
        0,
        &mut ante,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?;
    let pending = ante.overlay(&before);
    let state = policy.overlay(&pending);
    let delivery = run_admitted(
        &state,
        &mut crate::replay::BlockContext::new(&block.header),
        &admitted,
        &[],
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(delivery.receipt.gas_used, Some(98_224));
    assert_eq!(delivery.receipt.code, 5);
    assert_eq!(delivery.changes.iter().count(), 0);
    let transition = Transition {
        receipts: vec![delivery.receipt],
        changes: delivery.changes,
    };
    transition.check_results(next.previous_results())?;
    let mut wrong = next.previous_results().to_vec();
    wrong[0].gas_used -= 1;
    assert!(transition.check_results(&wrong).is_err());
    check_balances(&after, &ante, 2)?;
    let owner = &admitted.tx.address;
    let account = auth::account_key(owner);
    assert_eq!(pending.get("acc", &account)?, after.get("acc", &account)?);
    assert_ne!(before.get("acc", &account)?, after.get("acc", &account)?);
    let key = [super::balances::prefix(owner)?, b"uosmo".to_vec()].concat();
    assert_eq!(before.get("bank", &key)?, after.get("bank", &key)?);

    // A broken balance record must stop replay even for a rejected send.
    let mut broken = Changes::default();
    broken.set("bank", key, b"invalid".to_vec());
    assert!(
        run_messages(
            &broken.overlay(&state),
            &block.header,
            &admitted.tx,
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )
        .is_err()
    );
    // The SDK reverts the entire message cache after a later failure.
    let mut tx = admitted.tx;
    let original = tx.messages[0].clone();
    let mut small: send::Send = super::decode(&original.value)?;
    small.coins[0].amount = b"1".to_vec();
    tx.messages[0].value = small.encode_to_vec();
    let batch = |tx: &tx::Authenticated| {
        run_messages(
            &state,
            &block.header,
            tx,
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )
    };
    let prefix = batch(&tx)?;
    assert_eq!(prefix.receipt.code, 0);
    assert!(prefix.changes.iter().next().is_some());
    tx.messages.push(original);
    let failed = batch(&tx)?;
    assert_eq!(failed.receipt.code, 5);
    assert_eq!(failed.changes.iter().count(), 0);
    Ok(())
}
