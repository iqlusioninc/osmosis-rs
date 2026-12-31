use super::super::{Body, Raw};
use super::*;
use crate::replay::{
    Transition,
    recorded::{Recording, check_balances},
    run_messages, tx,
};
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

#[test]
fn charges_the_escrow_in_ante_and_preserves_the_bundle() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/auction-79256285.json"
    ))?);
    let anchor = hex::decode("BF5293A4440C27F97FDEC291D45BC8B1AD53B610108BC0B18CB685A287DB57AF")?;
    let mut follower = Follower::new(&rpc, 79_256_285, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_381_200, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &verified);
    let block = verified.block();
    let mut ante = Changes::default();
    let tx = tx::authenticate_at(
        &parent,
        block,
        0,
        &mut ante,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?
    .tx;
    let delivery = run_messages(
        &ante.overlay(&parent),
        &block.header,
        &tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(delivery.changes.iter().count(), 0);
    let transition = Transition {
        changes: ante,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(&next.previous_results()[..1])?;

    // Only the auction touches these two balances in this block.
    // Other transactions share the ordinary fee recipient and payer.
    let mut charge = Changes::default();
    apply(&parent, block, 0, &tx, &mut charge)?;
    assert_eq!(charge.iter().count(), 4);
    for (name, key, value) in charge.iter() {
        let actual = transition.changes.get(&parent, name, key)?;
        assert_eq!(actual.as_deref(), value);
    }
    check_balances(&State::new(&rpc, &next), &charge, 2)?;

    let mut rejected = Changes::default();
    assert!(apply(&parent, block, 1, &tx, &mut rejected).is_err());
    let mut bid: Bid = decode(&tx.messages[0].value)?;
    assert_eq!(bid.coin.amount, b"600000");
    let mut params: Params = decode(&read(&parent, "auction", &[1])?)?;
    params.proposer_fee = b"1".to_vec();
    assert!(extract(&parent, &tx, &bid.coin, &params, &mut rejected).is_err());
    params.proposer_fee = b"0".to_vec();
    bid.coin.amount = b"99999".to_vec();
    assert!(extract(&parent, &tx, &bid.coin, &params, &mut rejected).is_err());
    let mut bad = block.clone();
    bad.header.height += 1;
    assert!(validate_bundle(&bad, &bid, &params).is_err());
    bid.transactions[0].pop();
    assert!(validate_bundle(block, &bid, &params).is_err());
    bid.transactions.clear();
    assert!(validate_bundle(block, &bid, &params).is_err());
    assert_eq!(rejected.iter().count(), 0);
    Ok(())
}

#[test]
fn a_winning_bundle_can_end_with_multiple_bidder_transactions() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/bundle-79257798.json"
    ))?);
    let anchor = hex::decode("4FFB307426BDE2B70D6A52ED63BB434F945FA4C46869A6DAB5E6C6AE3E4826B1")?;
    let mut follower = Follower::for_replay(&rpc, 79_257_798, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_383_660, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &verified);
    let block = verified.block();
    let mut ante = Changes::default();
    let mut tx = tx::authenticate_at(
        &parent,
        block,
        0,
        &mut ante,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?
    .tx;
    let delivery = run_messages(
        &ante.overlay(&parent),
        &block.header,
        &tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(delivery.changes.iter().count(), 0);
    Transition {
        changes: ante,
        receipts: vec![delivery.receipt],
    }
    .check_results(&next.previous_results()[..1])?;
    let mut charge = Changes::default();
    apply(&parent, block, 0, &tx, &mut charge)?;
    check_balances(&State::new(&rpc, &next), &charge, 2)?;

    let mut params: Params = decode(&read(&parent, "auction", &[1])?)?;
    assert!(params.front_running_protection);
    assert_eq!(params.max_bundle, 5);
    let mut bid: Bid = decode(&tx.messages[0].value)?;
    assert_eq!(bid.transactions.len(), 4);
    let mut rejected = Changes::default();
    params.max_bundle = 3;
    let mut override_params = Changes::default();
    override_params.set("auction", vec![1], params.encode_to_vec());
    assert!(
        apply(
            &override_params.overlay(&parent),
            block,
            0,
            &tx,
            &mut rejected
        )
        .is_err()
    );

    let mut bad = block.clone();
    bad.data.txs.truncate(4);
    assert!(apply(&parent, &bad, 0, &tx, &mut rejected).is_err());
    let mut bad = block.clone();
    bad.data.txs.swap(3, 4);
    assert!(apply(&parent, &bad, 0, &tx, &mut rejected).is_err());

    // Isolate the keeper checks after signature verification. Matching
    // bytes are insufficient if an outside signer follows the bidder.
    let mut bad = block.clone();
    bad.data.txs.swap(1, 2);
    bid.transactions.swap(0, 1);
    tx.messages[0].value = bid.encode_to_vec();
    assert!(apply(&parent, &bad, 0, &tx, &mut rejected).is_err());
    params.max_bundle = 4;
    params.front_running_protection = false;
    validate_bundle(&bad, &bid, &params)?;
    bid.transactions.swap(0, 1);
    let mut bad = block.clone();
    let mut raw: Raw = decode(&bid.transactions[3])?;
    let mut body: Body = decode(&raw.body)?;
    body.timeout = Some(body.timeout() + 1);
    raw.body = body.encode_to_vec();
    bid.transactions[3] = raw.encode_to_vec();
    bad.data.txs[4].0.clone_from(&bid.transactions[3]);
    tx.messages[0].value = bid.encode_to_vec();
    assert!(apply(&parent, &bad, 0, &tx, &mut rejected).is_err());
    // Timeout matching is mandatory even without front-running protection.
    assert!(validate_bundle(&bad, &bid, &params).is_err());
    bid.transactions[3] = block.data.txs[0].0.clone();
    bad.data.txs[4].0.clone_from(&bid.transactions[3]);
    assert!(validate_bundle(&bad, &bid, &params).is_err());
    assert_eq!(rejected.iter().count(), 0);
    Ok(())
}
