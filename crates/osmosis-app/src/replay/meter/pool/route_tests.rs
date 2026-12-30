//! Two v33 concentrated pools, with one transient route and one post-handler.
use anyhow::{Context as _, Result};
use osmosis_state::Changes;
use prost::Message as _;
use serde::Deserialize;

use super::{KV, Meter, PoolOutOfGas, supported};
use crate::replay::{
    Any, Delivery, balances,
    recorded::{Empty, Rows, records, store_delta},
    swaps::{Activity, ExactIn, Trade},
    tx::Authenticated,
};

#[derive(Deserialize)]
struct Fixture {
    time: String,
    sender: String,
    msg: String,
    type_url: String,
    before: Rows,
    #[serde(rename = "final")]
    after: Rows,
    message_gas: u64,
    gas_used: u64,
    amount_out: String,
    transient_route: Vec<Leg>,
}

#[derive(Deserialize)]
struct Leg {
    pool: u64,
    token_in: String,
    token_out: String,
}

#[test]
fn pool_meter_prices_the_entire_concentrated_route_and_post_handler() -> Result<()> {
    check_route(include_str!("native-gas.json"))
}

#[test]
fn pool_meter_reads_the_updated_pool_when_it_prices_its_own_volume() -> Result<()> {
    check_route(include_str!("native-gas-reverse.json"))
}

fn check_route(raw: &str) -> Result<()> {
    let case: Fixture = serde_json::from_str(raw)?;
    let parent = records(&case.before)?;
    let store = parent.overlay(&Empty);
    let (seconds, nanos) = cosmos_sdk_types::time::parse_rfc3339_nano(case.time.as_bytes())
        .context("invalid block time")?;
    let time = ctypes::Time::from_unix(seconds, nanos);
    let msg = hex::decode(&case.msg)?;
    let route = ExactIn::decode(msg.as_slice())?;
    assert_eq!(route.routes.len(), 2);
    assert!(supported(&store, &route)?);
    let trade = Trade::decode(&case.sender, &case.type_url, &msg)?;
    let mut writes = Changes::default();
    let mut touched = Activity::default();
    let mut meter = Meter::new(case.gas_used);
    let (response, gas) =
        trade.settle_metered_input(&store, &mut writes, time, &mut touched, &mut meter)?;
    assert_eq!(gas, Some(i64::try_from(case.gas_used)?));
    assert_eq!(meter.test_consumed(), case.gas_used);
    assert_eq!(
        response,
        case.amount_out.as_bytes().to_vec().encode_to_vec()
    );
    assert_eq!(store_delta(&store, &writes, true)?, case.after);
    assert_eq!(touched.swaps.len(), case.transient_route.len());
    for (actual, expected) in touched.swaps.iter().zip(case.transient_route) {
        assert_eq!(actual.pool, expected.pool);
        assert_eq!(actual.input, expected.token_in);
        assert_eq!(actual.output, expected.token_out);
    }

    // The account check reads after both hops. Exceeding the budget there
    // discards the swaps and their transient activity, including fee writes.
    let limit = case.message_gas;
    let mut meter = Meter::new(limit);
    let mut writes = Changes::default();
    let error = trade
        .settle_metered_input(
            &store,
            &mut writes,
            time,
            &mut Activity::default(),
            &mut meter,
        )
        .err()
        .context("the first post-handler read must exceed the budget")?;
    let charged = limit + KV.read_cost_flat;
    assert_eq!(
        error.downcast_ref::<PoolOutOfGas>().map(|e| e.0),
        Some(charged)
    );
    let tx = Authenticated {
        address: balances::address(&case.sender)?,
        sender: case.sender,
        messages: vec![Any {
            type_url: case.type_url,
            value: msg,
        }],
        gas_wanted: i64::try_from(limit)?,
    };
    let failed = Delivery::failed_direct_swap(&tx, writes, error)?;
    assert_eq!(failed.receipt.code, 11);
    assert_eq!(failed.receipt.gas_used, Some(i64::try_from(charged)?));
    assert!(failed.changes.iter().next().is_none());
    assert!(failed.touched.swaps.is_empty());
    Ok(())
}

#[test]
fn native_meter_skips_mixed_and_oversized_routes() -> Result<()> {
    let case: Fixture = serde_json::from_str(include_str!("native-gas.json"))?;
    let mut parent = records(&case.before)?;
    let mut route = ExactIn::decode(hex::decode(case.msg)?.as_slice())?;
    let last = route.routes[1].pool_id;
    parent.set("poolmanager", crate::pools::route_key(last), vec![8, 3]);
    assert!(!supported(&parent.overlay(&Empty), &route)?);

    // A later pool may be missing. Earlier ante or payment errors
    // must still be evaluated before the failing hop.
    parent.remove("poolmanager", crate::pools::route_key(last));
    assert!(!supported(&parent.overlay(&Empty), &route)?);

    // Do not look up any pool for a route beyond the replay bound.
    route
        .routes
        .resize(crate::pools::MAX_HOPS + 1, route.routes[0].clone());
    assert!(!supported(&Empty, &route)?);
    Ok(())
}
