//! Execute each block's position changes without reading the
//! post-state until its proposed writes and response have been computed.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

fn check_writes(
    after: &State<'_>,
    changes: &Changes,
    balances: usize,
    records: usize,
) -> Result<()> {
    check_balances(after, changes, balances)?;
    for (name, key, value) in changes.iter() {
        if name == "bank" {
            continue;
        }
        let actual = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{name}/{}", hex::encode(key));
    }
    assert_eq!(
        changes.iter().filter(|(name, _, _)| *name == STORE).count(),
        records
    );
    Ok(())
}

#[test]
fn partial_exit_keeps_the_position_and_carries_spread_rewards() -> Result<()> {
    let changes = replay(
        include_str!("../../../../../osmosis-verify/tests/fixtures/position-79290525.json"),
        79_290_525,
        "E88D5B3F3B6BD376F23C858A8EE84C58102CD8280A87803D8E3895C434DC98C4",
        1_798_412_400,
        5,
    )?;
    let (_, _, raw) = changes
        .iter()
        .find(|(s, k, _)| *s == STORE && *k == b"\x0815053679")
        .context("missing retained position")?;
    let position: Position = decode(raw.context("deleted position")?)?;
    assert_eq!(position.id, 15_053_679);
    assert_eq!(position.liquidity, b"13217587959315559943323662");
    assert!(!changes.iter().any(|(s, k, _)| s == STORE && k == NEXT_ID));
    Ok(())
}

#[test]
fn initial_deposit_restores_a_price_and_records_the_observation() -> Result<()> {
    let changes = replay(
        include_str!("../../../../../osmosis-verify/tests/fixtures/position-79290262.json"),
        79_290_262,
        "81DA3AE6DFB7D7C68477DE254361C0A58D79D8465D3D43164F108CF0061A471F",
        1_798_412_400,
        5,
    )?;
    let (_, _, raw) = changes
        .iter()
        .find(|(s, k, _)| *s == STORE && *k == b"\x032634")
        .context("missing initialized pool")?;
    let pool: Concentrated = decode(raw.context("deleted pool")?)?;
    assert_eq!(pool.current_tick, -34_947_800);
    assert_eq!(
        pool.current_sqrt_price,
        "14325637179442142000000000000000000"
    );
    assert_eq!(pool.current_tick_liquidity, "15357083056361976224022000");
    assert_eq!(changes.iter().filter(|(s, _, _)| *s == "twap").count(), 2);
    // The same pool already owned the pair before its price was restored.
    assert!(!changes.iter().any(|(s, _, _)| s == "protorev"));
    Ok(())
}

#[test]
fn opens_an_active_position_with_two_new_ticks() -> Result<()> {
    let changes = replay(
        include_str!("../../../../../osmosis-verify/tests/fixtures/position-79259425.json"),
        79_259_425,
        "919BC1CC0FE1C80C00F3D8E711D870B695458D2DB72D72DC8B7249F6FF7A14B5",
        1_798_383_834,
        5,
    )?;
    let (_, _, raw) = changes
        .iter()
        .find(|(s, k, _)| *s == STORE && *k == b"\x0815546102")
        .context("missing position")?;
    let position: Position = decode(raw.context("deleted position")?)?;
    assert_eq!(position.pool, 3499);
    assert_eq!(position.lower, -16_796_000);
    assert_eq!(position.upper, -16_607_000);
    assert_eq!(position.liquidity, b"1601540182146778833835105873");
    Ok(())
}

#[test]
fn replaces_an_active_position_and_collects_the_mature_rewards() -> Result<()> {
    let changes = replay(
        include_str!("../../../../../osmosis-verify/tests/fixtures/position-79255797.json"),
        79_255_797,
        "5462FC97E37A27DB70D2C75F2D354ADD548BEB15A09B5178B6BAD1C123150412",
        1_798_380_800,
        9,
    )?;
    assert!(
        !changes
            .iter()
            .any(|(name, key, _)| name == STORE && key.starts_with(&[14]))
    );
    Ok(())
}

#[test]
fn full_range_replacement_adds_the_reopened_liquidity() -> Result<()> {
    let changes = replay(
        include_str!("../../../../../osmosis-verify/tests/fixtures/position-79258457.json"),
        79_258_457,
        "E0A5CECA7271BE4FA55E714E5713CD09E28B6079BB4C55831523DD418D4C80EC",
        1_798_383_120,
        7,
    )?;
    let total = changes
        .iter()
        .find(|(name, key, _)| *name == STORE && *key == b"\x0e3502")
        .and_then(|(_, _, value)| value)
        .context("missing full-range total")?;
    assert_eq!(Vec::<u8>::decode(total)?, b"8550295598112075084559984");
    Ok(())
}

fn replay(
    fixture: &str,
    height: i64,
    hash: &str,
    seconds: i64,
    balances: usize,
) -> Result<Changes> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let anchor = hex::decode(hash)?;
    let mut follower = Follower::new(&rpc, height, &anchor, Config::default())?;
    let now = Time::from_unix(seconds, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let [raw] = block.block().data.txs.as_slice() else {
        anyhow::bail!("expected a single transaction");
    };
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, header, &raw.0, 1, &mut ante)?;
    let delivery = run_messages(
        &ante.overlay(&parent),
        header,
        &tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    let mut transition = Transition {
        changes: ante,
        receipts: vec![delivery.receipt],
    };
    transition.changes.extend(delivery.changes);
    transition.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    if tx.messages[0].type_url == withdraw::WITHDRAW {
        check_writes(&after, &transition.changes, balances, 21)?;
        return Ok(transition.changes);
    }
    if tx.messages[0].type_url == create::CREATE {
        if !delivery.touched.prices.is_empty() {
            for prices in delivery.touched.prices.into_values() {
                crate::replay::twap::update(&parent, &mut transition.changes, header, prices)?;
            }
            check_writes(&after, &transition.changes, balances, 24)?;
            return Ok(transition.changes);
        }
        check_writes(&after, &transition.changes, balances, 23)?;
        rejected_openings(&parent, header.time, &tx)?;
        one_asset_openings(&parent, header.time, &tx)?;
        return Ok(transition.changes);
    }
    check_writes(&after, &transition.changes, balances, 34)?;

    let mut message: Add = decode(&tx.messages[0].value)?;
    let mut shadow = Changes::default();
    shadow.set(
        STORE,
        format!("\x0d{}", message.id).into_bytes(),
        17u64.to_be_bytes().to_vec(),
    );
    shadow.set(STORE, b"\x1017".to_vec(), message.id.to_be_bytes().to_vec());
    shadow.set(
        "lockup",
        [b"\x02\xff".as_slice(), &17u64.to_be_bytes()].concat(),
        vec![8, 17],
    );
    let locked = super::apply(
        &shadow.overlay(&parent),
        header.time,
        &tx,
        &message.encode_to_vec(),
        &mut Changes::default(),
    );
    assert!(locked.is_err_and(|e| e.to_string().contains("locked position")));
    message.minimum1 = b"1410670".to_vec();
    let mut writes = Changes::default();
    let impossible = super::apply(
        &parent,
        header.time,
        &tx,
        &message.encode_to_vec(),
        &mut writes,
    );
    assert!(impossible.is_err_and(|e| e.to_string().contains("token1 minimum")));
    assert_eq!(writes.iter().count(), 0);
    Ok(transition.changes)
}

fn rejected_openings(store: &impl OrderedStore, now: Time, tx: &tx::Authenticated) -> Result<()> {
    let original: create::Create = decode(&tx.messages[0].value)?;
    let reject = |msg: &create::Create, shadow: &Changes, reason: &str| -> Result<()> {
        let mut writes = Changes::default();
        let error = create::apply(
            &shadow.overlay(store),
            now,
            tx,
            &msg.encode_to_vec(),
            &mut writes,
            &mut swaps::Activity::default(),
        )
        .err()
        .context("accepted invalid position")?;
        assert!(format!("{error:#}").contains(reason), "{error:#}");
        assert_eq!(writes.iter().count(), 0);
        Ok(())
    };
    let mut shadow = Changes::default();
    let mut invalid = original.clone();
    invalid.sender.clear();
    reject(&invalid, &shadow, "signer mismatch")?;
    let mut invalid = original.clone();
    invalid.lower += 1;
    reject(&invalid, &shadow, "spacing")?;
    let mut invalid = original.clone();
    invalid.minimum0 = b"128392495".to_vec();
    reject(&invalid, &shadow, "token0 minimum")?;
    let mut invalid = original.clone();
    invalid.provided[0].denom = "uatom".into();
    reject(&invalid, &shadow, "unknown position denomination")?;

    // A collision discovered after all six uptime records were prepared
    // must leave both pool and bank state untouched.
    shadow.set(
        STORE,
        b"accum||pos||\x0b/3499||\x0a|15546102".to_vec(),
        vec![1],
    );
    reject(&original, &shadow, "accumulator already exists")?;
    shadow.set(STORE, b"\x0815546102".to_vec(), vec![1]);
    reject(&original, &shadow, "position index already exists")?;
    Ok(())
}

// Move the fixture's price to each side of the two new ticks. A passive
// position must not enter active liquidity or touch the unused currency.
fn one_asset_openings(store: &impl OrderedStore, now: Time, tx: &tx::Authenticated) -> Result<()> {
    let key = b"\x033499";
    let mut pool: Concentrated = decode(&read(store, STORE, key)?)?;
    for (tick, power, denom, unused) in [
        (-18_000_000, 35, &pool.token0, &pool.token1),
        (0, 36, &pool.token1, &pool.token0),
    ] {
        let mut msg: create::Create = decode(&tx.messages[0].value)?;
        msg.provided.retain(|coin| coin.denom == *denom);
        assert_eq!(msg.provided.len(), 1);
        msg.minimum0 = b"0".to_vec();
        msg.minimum1 = b"0".to_vec();
        pool.current_tick = tick;
        pool.current_sqrt_price = format!("1{}", "0".repeat(power));
        let mut shadow = Changes::default();
        shadow.set(STORE, key.to_vec(), pool.encode_to_vec());
        let parent = shadow.overlay(store);
        let mut writes = Changes::default();
        create::apply(
            &parent,
            now,
            tx,
            &msg.encode_to_vec(),
            &mut writes,
            &mut swaps::Activity::default(),
        )?;
        let after: Concentrated = decode(&read(&writes.overlay(&parent), STORE, key)?)?;
        assert_eq!(after.current_tick_liquidity, pool.current_tick_liquidity);
        assert!(
            writes
                .iter()
                .any(|(m, k, _)| m == STORE && k == format!("\x13{denom}").as_bytes())
        );
        assert!(
            !writes
                .iter()
                .any(|(m, k, _)| m == STORE && k == format!("\x13{unused}").as_bytes())
        );
        // Each balance write has a corresponding denomination index.
        let keys: Vec<_> = writes
            .iter()
            .filter_map(|(m, key, _)| (m == "bank").then_some(key))
            .collect();
        assert_eq!(keys.len(), 4);
        let mut primary = keys
            .iter()
            .filter(|k| k[0] == cosmos_sdk_store::bank::BALANCES);
        assert_eq!(primary.clone().count(), 2);
        assert!(primary.all(|k| k.ends_with(denom.as_bytes())));

        if tick == 0 {
            msg.minimum0 = b"1".to_vec();
        } else {
            msg.minimum1 = b"1".to_vec();
        }
        let mut rejected = Changes::default();
        assert!(
            create::apply(
                &parent,
                now,
                tx,
                &msg.encode_to_vec(),
                &mut rejected,
                &mut swaps::Activity::default()
            )
            .is_err_and(|e| e.to_string().contains("minimum"))
        );
        assert_eq!(rejected.iter().count(), 0);
    }
    Ok(())
}
