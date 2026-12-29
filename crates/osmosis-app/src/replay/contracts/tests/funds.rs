//! At 79,267,888 the signer could pay the fee, but the remaining
//! balance could no longer cover the funds attached to the execution.

use super::*;
use crate::replay::recorded::{Recording, check_balances, send_policy};
use crate::replay::{Transition, run_messages};
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

#[test]
fn attached_funds_follow_the_fee_debit_and_keep_only_ante_writes() -> Result<()> {
    let mut rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/attached-funds-79267887.json"
    ))?);
    let hash = hex::decode("D56298EC1B073D1B40EF9A86682631F900A84766B1D370E4BE0D51CC6CD0ACB3")?;
    let mut chain = Follower::for_replay(&rpc, 79_267_887, &hash, Config::default())?;
    let now = Time::from_unix(1_798_400_000, 0);
    let verified = chain.advance(&rpc, now)?;
    let next = chain.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let mut ante = Changes::default();
    let tx = tx::authenticate(&before, &block.header, &block.data.txs[0].0, 1, &mut ante)?;
    assert_eq!(
        bank::balance(&before, &tx.sender, "uosmo")?,
        Int::from_u64(656_283_280)
    );
    let policy = send_policy(
        &rpc,
        &verified,
        include_str!("../../../../../osmosis-verify/tests/fixtures/bank-79267887.json"),
        &["uosmo"],
    )?;
    let pending = ante.overlay(&before);
    let state = policy.overlay(&pending);
    assert_eq!(
        bank::balance(&state, &tx.sender, "uosmo")?,
        Int::from_u64(656_239_143)
    );

    // No Wasm code is needed. The funds transfer precedes execution.
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &block.header)?;
    let delivery = run_messages(&state, &block.header, &tx, Some(&mut vm), 0)?;
    assert_eq!(delivery.receipt.code, 5);
    assert_eq!(delivery.changes.iter().count(), 0);
    let transition = Transition {
        receipts: vec![delivery.receipt],
        changes: ante,
    };
    transition.check_results(next.previous_results())?;
    check_balances(&after, &transition.changes, 2)?;
    let mut verified_writes = 0;
    for (store, key, value) in transition.changes.iter().filter(|(s, _, _)| *s != "bank") {
        assert_eq!(after.get(store, key)?.as_deref(), value);
        assert!(store == "acc" || (store == "wasm" && key == [8]));
        verified_writes += 1;
    }
    assert_eq!(verified_writes, 3);
    assert_eq!(transition.changes.iter().count(), 7);

    // A missing policy proof must stop replay even with a proven shortfall.
    let prior = rpc.0.len();
    rpc.0.retain(|path, _| !path.contains("data=0x05&"));
    assert_eq!(rpc.0.len() + 1, prior);
    let missing = State::new(&rpc, &verified);
    let pending = transition.changes.overlay(&missing);
    let state = policy.overlay(&pending);
    let result = run_messages(&state, &block.header, &tx, Some(&mut vm), 0);
    assert!(result.is_err_and(|e| format!("{e:#}").contains("missing proof")));
    Ok(())
}
