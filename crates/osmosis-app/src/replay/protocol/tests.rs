//! The profitable 1339 hook from height 79,255,111. Replay the adapter
//! first. The other user path does not touch the pools in this search.

use super::*;
use crate::codec::Coin;
use crate::replay::recorded::Recording;
use crate::replay::{balances, swaps};
use osmosis_state::Store;
use osmosis_verify::chain::{Config as ChainConfig, Follower, Time};
use osmosis_verify::state::State;
use serde_json::Value;

const HEIGHT: i64 = 79_255_110;
const ADAPTER: &str = "osmo1xzphwrc9aahmq7smwaggukwx5w2w8mmtqf5mk0ky0v6hh75paxsszfnlu5";
const MILK: &str =
    "factory/osmo1f5vfcph2dvfeqcqkhetwv75fda69z7e5c2dldm3kvgj23crkv6wqcn47a0/umilkTIA";
const USDC: &str = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4";
const ATOM: &str = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2";

fn user_swap(parent: &impl OrderedStore, time: Time) -> Result<(Changes, swaps::Activity)> {
    let mut setup = Changes::default();
    // Model the preceding contract transfer.
    let mut key = balances::prefix(&balances::address(ADAPTER)?)?;
    key.extend_from_slice(MILK.as_bytes());
    setup.set("bank", key, b"2777297".to_vec());
    let message = swaps::ExactIn {
        sender: ADAPTER.to_owned(),
        routes: vec![
            swaps::Route {
                pool_id: 1339,
                denom: USDC.to_owned(),
            },
            swaps::Route {
                pool_id: 2477,
                denom: ATOM.to_owned(),
            },
        ],
        token_in: Coin {
            denom: MILK.to_owned(),
            amount: b"2777297".to_vec(),
        },
        minimum_output: b"1".to_vec(),
    };
    let trade = swaps::Trade::decode(ADAPTER, swaps::EXACT_IN, &message.encode_to_vec())?;
    let mut activity = swaps::Activity::default();
    let mut user = Changes::default();
    trade.settle(&setup.overlay(parent), &mut user, time, &mut activity)?;
    setup.extend(user);
    assert_eq!(activity.swaps[0].pool, 1339);
    Ok((setup, activity))
}

#[test]
fn post_swap_profit_points_and_writes_match_signed_state() -> Result<()> {
    let mut rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/limits-79255110.json"
    ))?);
    rpc.0
        .extend(serde_json::from_str::<serde_json::Map<String, Value>>(
            include_str!("../../../../osmosis-verify/tests/fixtures/protocol-79255110.json"),
        )?);
    rpc.0
        .extend(serde_json::from_str::<serde_json::Map<String, Value>>(
            include_str!("../../../../osmosis-verify/tests/fixtures/fee-share-inputs.json"),
        )?);
    let anchor = hex::decode("95EE6B28C8EE82D05E12DEB5B5709AA43F7ACF140BA0BC8D63FA6FDEAE80CF83")?;
    let mut follower = Follower::new(&rpc, HEIGHT, &anchor, ChainConfig::default())?;
    let now = Time::from_unix(1_798_380_300, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let (user, activity) = user_swap(&parent, header.time)?;
    let store = user.overlay(&parent);
    let hooks = &activity.swaps[..1];

    let mut budget = Budget {
        spent: 0,
        remaining: 30,
        attempts: 0,
    };
    let cfg = Config::load(&store)?;
    let selection = best_route(&store, &cfg, &hooks[0], &mut budget)?
        .context("expected a trade after the user swap")?;
    assert_eq!(selection.input, Int::from_u64(5_000_000));
    assert_eq!(selection.profit, Int::from_u64(3_144));
    assert_eq!(budget.spent, 11);
    assert_eq!(budget.remaining, 19);
    assert_eq!(
        selection.hops.iter().map(|h| h.pool_id).collect::<Vec<_>>(),
        [1464, 1339, 1460]
    );

    let mut prices = BTreeMap::new();
    let post = run(&store, header, &[], hooks, &mut prices)?;
    // An auction bid has no user swaps. Earlier BeginBlock swaps still
    // use its post-handler and the same per-block point budget.
    let mut epoch_prices = BTreeMap::new();
    let epoch = run(&store, header, hooks, &[], &mut epoch_prices)?;
    assert!(post.iter().eq(epoch.iter()));
    assert!(prices.keys().eq(epoch_prices.keys()));
    let many = vec![hooks[0].clone(); MAX_SWAPS + 1];
    assert!(run(&store, header, &[], &many, &mut BTreeMap::new()).is_err());

    assert_eq!(
        prices.keys().copied().collect::<Vec<_>>(),
        [1339, 1460, 1464]
    );
    let after = State::new(&rpc, &next);
    let mut verified = 0;
    let mut indices = BTreeMap::new();
    let mut balances = BTreeMap::new();
    for (name, key, value) in post.iter() {
        if name == "bank" && key.first() == Some(&3) {
            // The reverse index values are empty. The balance checks
            // below cover the corresponding updates and deletions.
            assert!(value.is_none_or(<[u8]>::is_empty));
            indices.insert(key.to_vec(), value.is_some());
            continue;
        }
        let committed = after
            .get(name, key)
            .with_context(|| format!("{name}/{}", hex::encode(key)))?;
        assert_eq!(value, committed.as_deref(), "{name}/{}", hex::encode(key));
        if name == "bank" && key.first() == Some(&2) {
            let (owner, denom) = key[1..].split_at(1 + usize::from(key[1]));
            balances.insert([&[3][..], denom, &[0], owner].concat(), committed.is_some());
        }
        verified += 1;
    }
    assert_eq!(verified, 29);
    assert_eq!(indices.len(), 10);
    assert_eq!(indices, balances);
    assert_eq!(
        post.get(&store, "bank", b"\x00uosmo")?,
        store.get("bank", b"\x00uosmo")?
    );

    // A route that would exceed the remaining block budget is skipped,
    // even if the fresh transaction budget would cover all three pools.
    let mut limited = Changes::default();
    limited.set(STORE, vec![14, 14], (HEIGHT + 1).to_be_bytes().to_vec());
    limited.set(STORE, vec![13, 13], 90u64.to_be_bytes().to_vec());
    let mut prices = BTreeMap::new();
    let skipped = run(&limited.overlay(&store), header, &[], hooks, &mut prices)?;
    assert_eq!(skipped.iter().count(), 0);
    assert!(prices.is_empty());

    // The protocol account must be exempt at settlement.
    let mut restricted = Changes::default();
    restricted.set(
        "params",
        b"poolmanager/ReducedTakerFeeByWhitelist".to_vec(),
        b"[]".to_vec(),
    );
    let mut prices = BTreeMap::new();
    let rejected = run(&restricted.overlay(&store), header, &[], hooks, &mut prices);
    assert!(rejected.is_err_and(|e| e.to_string().contains("not exempt")));
    assert!(prices.is_empty());
    Ok(())
}

#[test]
fn a_proven_end_of_liquidity_skips_the_route_but_a_missing_proof_stops_replay() -> Result<()> {
    use crate::fees::QuoteFees;
    use crate::pools::NoQuote;

    let mut rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/exhausted-79255679.json"
    ))?);
    let anchor = hex::decode("D21DC5096C3118F47B6097C8F1978C7C2509C4910A0DE42C2B94E23F773D22B3")?;
    let mut follower = Follower::new(&rpc, 79_255_679, &anchor, ChainConfig::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_380_800, 0))?;
    let parent = State::new(&rpc, &block);
    let pool = pools::concentrated(&parent, 1996)?;
    assert_eq!(pool.current_tick, 68_570_400);
    // The first leg reaches its lower boundary, removing all active
    // liquidity. No estimate of the return leg should be needed.
    let step = Int::from_u64(1_000_000);
    let hops = [
        Hop {
            pool_id: pool.id,
            token_out: pool.token1,
        },
        Hop {
            pool_id: pool.id,
            token_out: pool.token0,
        },
    ];
    let estimate = pools::route_with_fee(
        &parent,
        OSMO,
        &hops,
        &step,
        Kind::ExactIn,
        QuoteFees::Protocol,
    );
    assert!(matches!(
        estimate
            .err()
            .context("expected exhausted direction")?
            .downcast_ref::<NoQuote>(),
        Some(NoQuote::NoTicks(1996))
    ));
    assert!(matches!(
        protorev::search(&parent, &hops, &step, 10)?,
        Search::Unprofitable
    ));

    let mut probe = crate::concentrated::tick_key(1996, 68_570_399).to_vec();
    probe.push(0);
    let missing = format!("data=0x{}&", hex::encode(probe));
    let before = rpc.0.len();
    rpc.0.retain(|path, _| !path.contains(&missing));
    assert_eq!(rpc.0.len(), before - 1);
    let error = protorev::search(&State::new(&rpc, &block), &hops, &step, 10)
        .err()
        .context("missing proof accepted")?;
    assert!(format!("{error:#}").contains("missing proof"));
    Ok(())
}
