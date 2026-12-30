//! A join and a share exit within a signed seven-message transaction.

use super::{SingleJoin, apply, balances, decode, swaps::Activity, tx};
use crate::replay::{Responses, recorded::Recording};
use anyhow::{Context as _, Result};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const POOL: u64 = 679;
const SHARES: &str = "gamm/pool/679";
const FIXTURE: &str =
    include_str!("../../../../osmosis-verify/tests/fixtures/single-exit-79292972.json");

#[test]
fn exit_swaps_three_coins_against_successive_reserves() -> Result<()> {
    let rpc = Recording(serde_json::from_str(FIXTURE)?);
    let anchor = hex::decode("9A6BECCBA16364601ED464351915EA368E525D82F137A5549859CBC07DEAFB93")?;
    let mut follower = Follower::new(&rpc, 79_292_972, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_413_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let mut changes = Changes::default();
    let tx = tx::authenticate(
        &parent,
        &block.block().header,
        &block.block().data.txs[0].0,
        1,
        &mut changes,
    )?;
    let receipt = &next.previous_results()[0];
    assert_eq!(receipt.code, 0);
    let responses: Responses = decode(&receipt.data)?;
    assert_eq!(responses.responses.len(), 7);
    // Start the isolated keeper check at message 3. The previous message
    // credits the signer with 3,458,022 units of this join's input coin.
    let join: SingleJoin = decode(&tx.messages[3].value)?;
    assert_eq!(join.pool, POOL);
    balances::adjust(
        &parent,
        &mut changes,
        &tx.address,
        &join.token_in.denom,
        &crate::fees::Int::from_u64(3_458_022),
    )?;
    let mut activity = Activity::default();
    for index in [3, 4] {
        let message = &tx.messages[index];
        if index == 4 {
            check_limits(&changes.overlay(&parent), &tx, message)?;
        }
        let mut writes = Changes::default();
        let value = apply(
            &changes.overlay(&parent),
            &tx,
            message,
            &mut writes,
            &mut activity,
        )?;
        let response = &responses.responses[index];
        assert_eq!(response.type_url, format!("{}Response", message.type_url));
        assert_eq!(value, response.value);
        changes.extend(writes);
    }
    assert_eq!(activity.swaps.len(), 6);
    let swaps = &activity.swaps[3..];
    assert_eq!(swaps.len(), 3);
    assert!(swaps.windows(2).all(|pair| pair[0].input < pair[1].input));
    assert!(
        swaps
            .iter()
            .all(|s| s.pool == POOL && s.output == swaps[0].output)
    );
    assert_eq!(activity.prices.len(), 1);
    // A second transaction in this block uses pool 679 again. Supply
    // only that hop's recorded net input, then reprice it against the
    // just-exited pool before comparing all four reserves with proofs.
    let mut last = Changes::default();
    let input = &swaps[1].input;
    let hop = crate::pools::Hop {
        pool_id: POOL,
        token_out: swaps[2].input.clone(),
    };
    let net = crate::fees::Int::from_u64(1_812_796);
    let local = changes.overlay(&parent);
    let quote = crate::pools::quote_with_fee(
        &local,
        POOL,
        input,
        &hop.token_out,
        &net,
        crate::pools::Kind::ExactIn,
        crate::fees::QuoteFees::Protocol,
    )?;
    assert_eq!(quote.output().to_string(), "1815014");
    // The next trader's other pools and balances are outside this
    // keeper fixture. Only compare pool state and LP shares below.
    balances::adjust(&local, &mut last, &tx.address, input, &net)?;
    super::swaps::settle_gamm(&local, &mut last, &tx.address, input, &hop, &quote)?;
    changes.extend(last);
    let after = State::new(&rpc, &next);
    let local = changes.overlay(&parent);
    let key = [&[2][..], &POOL.to_be_bytes()].concat();
    let raw = local.get("gamm", &key)?.context("pool 679")?;
    assert_eq!(Some(raw), after.get("gamm", &key)?);
    assert_eq!(
        balances::supply(&local, SHARES)?,
        balances::supply(&after, SHARES)?
    );
    assert_eq!(
        balances::balance(&local, &tx.sender, SHARES)?,
        balances::balance(&after, &tx.sender, SHARES)?
    );
    let super::twap::Prices::Gamm(pool) = activity.prices.get(&POOL).context("pool prices")? else {
        anyhow::bail!("expected GAMM pool");
    };
    for denom in pool.denoms() {
        assert_eq!(
            balances::balance(&local, pool.address(), denom)?,
            balances::balance(&after, pool.address(), denom)?,
        );
    }
    Ok(())
}

/// The signed minimum covers the total, including the original withdrawal.
/// A late shortfall must roll back the LP burn, all swaps and every hook.
fn check_limits(
    store: &impl osmosis_state::OrderedStore,
    tx: &tx::Authenticated,
    message: &super::Any,
) -> Result<()> {
    use prost::Message as _;

    let mut exit: super::exit::ExitSwap = decode(&message.value)?;
    let legacy = super::legacy(message)?;
    assert_eq!(legacy["type"], "osmosis/gamm/exit-swap-share-amount-in");
    assert_eq!(legacy["value"]["pool_id"], "679");
    assert_eq!(legacy["value"]["share_in_amount"], "356786968228204736");
    assert_eq!(legacy["value"]["token_out_min_amount"], "1114514034");
    assert_eq!(legacy["value"]["token_out_denom"], exit.token_out_denom);
    let mut writes = Changes::default();
    let mut activity = Activity::default();
    let mut attempt = message.clone();
    exit.token_out_min_amount = b"1114625498".to_vec();
    attempt.value = exit.encode_to_vec();
    let Err(error) = apply(store, tx, &attempt, &mut writes, &mut activity) else {
        anyhow::bail!("exit below its minimum succeeded");
    };
    assert_eq!(error.to_string(), "exit swap below minimum");
    assert_eq!(writes.iter().count(), 0);
    assert!(activity.prices.is_empty());
    assert!(activity.swaps.is_empty());
    exit.token_out_min_amount = b"1114625497".to_vec();
    attempt.value = exit.encode_to_vec();
    let result = apply(store, tx, &attempt, &mut writes, &mut activity)?;
    assert_eq!(result, b"1114625497".to_vec().encode_to_vec());
    Ok(())
}
