//! Rebuild the reply to a concentrated swap from the signed 79,255,664
//! parent. The following proof checks the tick written by the swap.

use super::ADAPTER;
use crate::concentrated::{self, Kind};
use crate::fees::Int;
use crate::pools::{self, Estimate, Hop};
use crate::replay::contracts::events::Events;
use crate::replay::liquidity;
use crate::replay::recorded::Recording;
use crate::replay::twap::Prices;
use anyhow::Result;
use cosmwasm_std::Event;
use osmosis_state::{Changes, Store};
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

const TOKEN: &str = "ibc/D1542AA8762DB13087D8364F3EA6509FD6F009A34F00426AF9E4F9FA85CBBF1F";
const STORE: &str = "concentratedliquidity";

#[test]
fn reply_reports_updated_tick_before_the_pool_transfers() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/crossing-79255664.json"
    ))?);
    let anchor = hex::decode("B74D79B984CE7310C27DDF2EF7BD1FBA162899D70027034396F1E686B04C97D6")?;
    let mut follower = Follower::new(&rpc, 79_255_664, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_380_800, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let mut pool = pools::concentrated(&parent, 1090)?;
    let quote = concentrated::quote(
        &parent,
        1090,
        TOKEN,
        "uosmo",
        &Int::from_u64(40_351),
        Kind::ExactIn,
    )?;
    let mut step = Changes::default();
    liquidity::apply(
        &parent,
        &mut step,
        &mut pool,
        block.block().header.time,
        TOKEN,
        &quote,
    )?;
    let tick = concentrated::tick_key(1090, -41_320_000);
    let state = step.overlay(&parent);
    let after = State::new(&rpc, &next);
    assert_ne!(state.get(STORE, &tick)?, parent.get(STORE, &tick)?);
    assert_eq!(state.get(STORE, &tick)?, after.get(STORE, &tick)?);
    let hop = Hop {
        pool_id: 1090,
        token_out: "uosmo".into(),
    };
    let prices = Prices::concentrated(&pool)?;
    let estimate = Estimate::Concentrated(quote);
    let mut events = Events::default();
    events.start()?;
    events.native(&state, ADAPTER, TOKEN, &hop, &estimate, &prices)?;
    let events = events.finish();
    assert_eq!(
        events.iter().map(|e| e.ty.as_str()).collect::<Vec<_>>(),
        [
            "coin_spent",
            "coin_received",
            "transfer",
            "cross_tick",
            "coin_spent",
            "coin_received",
            "transfer",
            "coin_spent",
            "coin_received",
            "transfer",
            "coin_spent",
            "coin_received",
            "transfer",
            "token_swapped",
        ]
    );
    // v33 prints spread as DecCoins and uptime as compact gogo text.
    let expected = Event::new("cross_tick")
        .add_attribute("module", "concentratedliquidity")
        .add_attribute("pool_id", "1090")
        .add_attribute(
            "spread_reward_growth",
            format!("0.002654137060372573{TOKEN},8.113200660718449398uosmo"),
        )
        .add_attribute("tick_idx", "-41320000")
        .add_attribute(
            "uptime_growth",
            concat!(
                "list:<uptime_growth_outside:<denom:\"uosmo\" amount:\"231164826514260029\" > > ",
                "list:<> list:<> list:<> list:<> list:<> ",
            ),
        );
    assert_eq!(events[3], expected);

    step.remove(STORE, tick.to_vec());
    let mut missing = Events::default();
    missing.start()?;
    assert!(
        missing
            .native(
                &step.overlay(&parent),
                ADAPTER,
                TOKEN,
                &hop,
                &estimate,
                &prices
            )
            .is_err()
    );
    Ok(())
}
