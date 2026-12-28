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
        #[cfg(feature = "wasm")]
        None,
    )?
    .tx;
    let delivery = run_messages(
        &ante.overlay(&parent),
        &block.header,
        &tx,
        #[cfg(feature = "wasm")]
        None,
        #[cfg(feature = "wasm")]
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
    assert!(validate_bundle(&bad, &bid).is_err());
    bid.transactions[0].pop();
    assert!(validate_bundle(block, &bid).is_err());
    bid.transactions.clear();
    assert!(validate_bundle(block, &bid).is_err());
    assert_eq!(rejected.iter().count(), 0);
    Ok(())
}
