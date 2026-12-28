//! Check the last hop of a split path against its two signed commitments.

use super::*;
use crate::concentrated::{self, Kind};
use crate::pools;
use crate::replay::recorded::Recording;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const TOKEN: &str = "ibc/D1542AA8762DB13087D8364F3EA6509FD6F009A34F00426AF9E4F9FA85CBBF1F";

#[test]
fn crossing_flips_outside_growth_and_charges_each_range() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/crossing-79255664.json"
    ))?);
    let anchor = hex::decode("B74D79B984CE7310C27DDF2EF7BD1FBA162899D70027034396F1E686B04C97D6")?;
    let mut follower = Follower::new(&rpc, 79_255_664, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_380_800, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let mut pool = pools::concentrated(&parent, 1090)?;
    let mut quote = concentrated::quote(
        &parent,
        1090,
        TOKEN,
        "uosmo",
        &Int::from_u64(40_351),
        Kind::ExactIn,
    )?;
    // The swap event excludes both fees. The quote's net amount
    // still includes the spread paid to the pool's reward address.
    assert_eq!(quote.input.fee, Int::from_u64(81));
    assert_eq!(quote.input.net, Int::from_u64(40_270));
    assert_eq!(quote.spread.ceil()?.truncate_int(), Int::from_u64(80));
    assert_eq!(quote.output, Int::from_u64(858_595_151));
    assert_eq!(quote.ticks_crossed, 1);
    assert_eq!(quote.charges.len(), 2);
    assert_eq!(quote.charges[0].crossed, Some(-41_320_000));
    assert_ne!(quote.charges[0].liquidity, quote.charges[1].liquidity);
    let mut changes = Changes::default();
    let time = block.block().header.time;
    apply(&parent, &mut changes, &mut pool, time, TOKEN, &quote)?;
    changes.set(STORE, b"\x031090".to_vec(), pool.encode_to_vec());
    let after = State::new(&rpc, &next);
    assert_eq!(changes.iter().count(), 9);
    for (name, key, value) in changes.iter() {
        assert_eq!(
            value,
            after.get(name, key)?.as_deref(),
            "{}",
            hex::encode(key)
        );
    }

    // Crossing again at this block time cannot emit more incentives.
    let mut same_time = Changes::default();
    advance_uptimes(&parent, &mut same_time, &mut pool, time)?;
    assert_eq!(same_time.iter().count(), 0);

    // A zero spread and no crossings still change the IAVL leaf version.
    quote.spread = LegacyDec::zero();
    quote.charges.truncate(1);
    quote.charges[0].crossed = None;
    quote.charges[0].spread = LegacyDec::zero();
    quote.ticks_crossed = 0;
    apply(&parent, &mut same_time, &mut pool, time, TOKEN, &quote)?;
    let key = b"accum||acc||\x0b/1090";
    assert_eq!(
        same_time.iter().collect::<Vec<_>>(),
        vec![(STORE, key.as_slice(), parent.get(STORE, key)?.as_deref())]
    );
    Ok(())
}

#[test]
fn spread_uses_the_scale_before_truncating() -> Result<()> {
    let one = LegacyDec::one();
    let three = LegacyDec::from_int(&Int::from_u64(3));
    let scale = Int::from_u64(10);
    assert_eq!(
        spread_per_share(&one, &three, &scale)?.marshal(),
        b"3333333333333333333"
    );
    assert!(spread_per_share(&one, &LegacyDec::zero(), &scale)?.is_zero());
    Ok(())
}

#[test]
fn invalid_outside_growth_is_rejected() -> Result<()> {
    let mut prior = encode(&[DecCoin::new("uosmo", LegacyDec::one())]);
    assert!(opposite(&mut prior, &[]).is_err());
    Ok(())
}
