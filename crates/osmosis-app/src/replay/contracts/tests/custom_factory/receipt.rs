use super::super::*;
use crate::replay::{meter::Meter, recorded::Empty};
use cosmos_sdk_store::{bank as bank_keys, tokenfactory};
use cosmwasm_std::Event;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct GoEvent {
    #[serde(rename = "type")]
    ty: String,
    attributes: Vec<GoAttribute>,
}

#[derive(Deserialize)]
struct GoAttribute {
    key: String,
    value: String,
}

type EventRows<'a> = Vec<(&'a str, Vec<(&'a str, &'a str)>)>;

fn event_rows(events: &[Event]) -> EventRows<'_> {
    events
        .iter()
        .map(|event| {
            (
                event.ty.as_str(),
                event
                    .attributes
                    .iter()
                    .map(|attr| (attr.key.as_str(), attr.value.as_str()))
                    .collect(),
            )
        })
        .collect()
}

fn go_event_rows(events: &[GoEvent]) -> EventRows<'_> {
    events
        .iter()
        .filter(|event| event.ty != "message")
        .map(|event| {
            (event.ty.as_str(), {
                let mut attrs = event
                    .attributes
                    .iter()
                    .map(|attr| (attr.key.as_str(), attr.value.as_str()))
                    .collect::<Vec<_>>();
                // A nested Wasm reply sees the SDK attributes in stable key order.
                attrs.sort_by_key(|attr| attr.0);
                attrs
            })
        })
        .collect()
}

pub(super) fn prep(contract: &str, other: &str, seed: Option<&str>) -> Result<Changes> {
    let mut state = Changes::default();
    let creator = balances::address(contract)?;
    tx::ensure_recipient(&Empty, &mut state, &creator)?;
    tx::ensure_recipient(&Empty, &mut state, &balances::address(other)?)?;
    for (module, permissions) in [
        ("tokenfactory", ["minter", "burner"].as_slice()),
        ("distribution", [].as_slice()),
        ("protorev", [].as_slice()),
    ] {
        tx::create_module_account(
            &Empty,
            &mut state,
            &balances::module(module),
            module,
            permissions,
        )?;
    }
    state.set(
        "params",
        b"tokenfactory/DenomCreationFee".to_vec(),
        b"[]".to_vec(),
    );
    state.set(
        "params",
        b"tokenfactory/DenomCreationGasConsume".to_vec(),
        br#""1000000""#.to_vec(),
    );
    if let Some(seed) = seed {
        let mut changes = Changes::default();
        let subdenom = if seed == "duplicate" {
            "duplicate"
        } else {
            "coin"
        };
        let msg = crate::replay::registration::Create::new(contract, subdenom.to_owned());
        msg.run(&state.overlay(&Empty), &[], &mut changes, None)?;
        state.extend(changes);
        let denom = format!("factory/{contract}/{subdenom}");
        if seed == "mint" {
            balances::mint(&Empty, &mut state, &creator, &denom, &Int::from(7u64))?;
        } else if seed == "admin" {
            state.set(
                tokenfactory::STORE,
                tokenfactory::authority_key(&denom),
                other.to_owned().encode_to_vec(),
            );
        }
    }
    Ok(state)
}

fn snapshot(
    store: &impl Store,
    contract: &str,
    other: &str,
    expected: &BTreeMap<String, String>,
) -> Result<()> {
    let Some(denom) = expected.get("denom") else {
        return Ok(());
    };
    let admin: String = decode(
        &store
            .get(tokenfactory::STORE, &tokenfactory::authority_key(denom))?
            .unwrap_or_default(),
    )?;
    let creator_key = tokenfactory::creator_key(contract, denom);
    assert_eq!(
        store.get(tokenfactory::STORE, &creator_key)?.as_deref(),
        Some(denom.as_bytes()),
        "{denom} creator index"
    );
    let key = bank_keys::denom_key(bank_keys::DENOM_METADATA, denom.as_bytes());
    let metadata: celestia_proto::cosmos::bank::v1beta1::Metadata =
        decode(&store.get("bank", &key)?.unwrap_or_default())?;
    for (key, value) in [
        ("admin", admin),
        ("metadata_base", metadata.base),
        ("supply", balances::supply(store, denom)?.to_string()),
        (
            "contract",
            balances::balance(store, contract, denom)?.to_string(),
        ),
        ("other", balances::balance(store, other, denom)?.to_string()),
        (
            "distribution",
            balances::balance(store, &events::module("distribution")?, denom)?.to_string(),
        ),
    ] {
        assert_eq!(Some(&value), expected.get(key), "{denom} {key}");
    }
    Ok(())
}

#[test]
fn custom_factory_go_receipts() -> Result<()> {
    let header = Header {
        height: 1,
        time: ctypes::Time::from_unix(1_750_000_005, 0),
        ..Header::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut differences = Vec::new();
    let rows = include_str!("go-receipts.tsv").lines().skip(1);
    assert_eq!(rows.clone().count(), 21);
    let mut cases = std::collections::BTreeSet::new();
    for row in rows {
        let (name, _) = row.split_once('\t').context("missing case name")?;
        ensure!(
            !name.is_empty() && cases.insert(name),
            "invalid or repeated case {name}"
        );
        if let Err(error) = check_row(&mut vm, &header, row) {
            let name = row.split('\t').next().unwrap_or_default();
            differences.push(format!("{name}: {error:#}"));
        }
    }
    ensure!(differences.is_empty(), "{}", differences.join("\n"));
    Ok(())
}

fn check_row(vm: &mut Runtime<'_>, header: &Header, row: &str) -> Result<()> {
    let columns = row.splitn(9, '\t').collect::<Vec<_>>();
    let [
        name,
        outcome,
        code,
        _,
        gas,
        expected_events,
        expected_state,
        input,
        fallback_calls,
    ] = columns.as_slice()
    else {
        bail!("invalid custom factory fixture row");
    };
    let raw = serde_json::value::RawValue::from_string(serde_json::from_str(input)?)?;
    let expected_state: BTreeMap<String, String> = serde_json::from_str(expected_state)?;
    let expected_events: Option<Vec<GoEvent>> = serde_json::from_str(expected_events)?;
    let other = expected_state
        .get("other_addr")
        .map(String::as_str)
        .unwrap_or("osmo1yg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zxmp5v2");
    let contract = expected_state
        .get("contract_addr")
        .map(String::as_str)
        .unwrap_or("osmo1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3fxyjya");
    let seed = match *name {
        "burn-ignored-bad-from" => Some("mint"),
        "stale-admin-burn" => Some("admin"),
        "duplicate-existing-denom-preseeded" => Some("duplicate"),
        name if name.starts_with("mint-") || name.starts_with("change-admin-") => Some("create"),
        _ => None,
    };
    let initial = prep(contract, other, seed)?;
    let state = initial.overlay(&Empty);
    let mut writes = Changes::default();
    let mut activity = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, vm, 0, header, &mut activity);
    dispatch.pool_meter = Some(Meter::new(u64::MAX));
    dispatch.events.start()?;
    let result = dispatch.dispatch_child_raw(
        contract,
        cosmwasm_std::SubMsg::new(CosmosMsg::Custom(raw)),
        0,
    );
    if *fallback_calls == "1" {
        let error = result
            .err()
            .context("unknown custom variant was dispatched")?;
        ensure!(
            rejection_code(&error).is_none(),
            "unknown custom variant classified as a keeper rejection"
        );
        ensure!(dispatch.changes.iter().count() == 0, "unexpected writes");
        return Ok(());
    }
    if *outcome == "error" {
        let error = result
            .err()
            .with_context(|| format!("expected {name} failure"))?;
        assert_eq!(
            rejection_code(&error),
            Some(code.parse()?),
            "{name}: {error:#}"
        );
        assert_eq!(dispatch.changes.iter().count(), 0, "{name}");
    } else {
        assert!(result.with_context(|| format!("Go case {name}"))?.is_none());
    }
    let charged = dispatch
        .pool_meter
        .as_ref()
        .context("missing meter")?
        .test_consumed();
    let expected_gas = gas.parse::<u64>()?;
    ensure!(
        charged == expected_gas,
        "Rust gas {charged}, Go gas {expected_gas}"
    );
    assert_eq!(
        event_rows(&dispatch.events.finish()),
        go_event_rows(expected_events.as_deref().unwrap_or_default()),
        "{name}"
    );
    snapshot(
        &dispatch.changes.overlay(&state),
        contract,
        other,
        &expected_state,
    )
}

#[derive(Deserialize)]
struct CappedState {
    contract: String,
    contract_addr: String,
    denom: String,
    other: String,
    other_addr: String,
    supply: String,
}

#[test]
fn capped_factory_matches_wasmd_dispatcher_gas_and_rollback() -> Result<()> {
    let header = Header {
        height: 1,
        time: ctypes::Time::from_unix(1_750_000_005, 0),
        ..Header::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let rows = include_str!("go-capped-receipts.tsv");
    assert_eq!(rows.lines().count(), 23);
    for row in rows.lines().skip(1) {
        let name = row.split('\t').next().unwrap_or_default();
        check_capped_row(&mut vm, &header, row)
            .with_context(|| format!("Go capped case {name}"))?;
    }
    Ok(())
}

fn check_capped_row(vm: &mut Runtime<'_>, header: &Header, row: &str) -> Result<()> {
    use crate::replay::meter::pool::PoolOutOfGas;
    use cosmwasm_std::SubMsg;

    let columns = row.splitn(23, '\t').collect::<Vec<_>>();
    let [
        name,
        parent_limit,
        parent_remaining,
        parent_before,
        requested,
        cap_applied,
        outcome,
        code,
        _,
        parent_after,
        parent_charged,
        increment,
        increment_charged,
        events,
        expected_state,
        input,
        post,
        final_code,
        _,
        final_gas,
        block_charge,
        post_increment,
        final_state,
    ] = columns.as_slice()
    else {
        bail!("invalid Go capped custom factory row");
    };
    let expected: CappedState = serde_json::from_str(expected_state)?;
    let raw = serde_json::value::RawValue::from_string(serde_json::from_str(input)?)?;
    let expected_events: Vec<GoEvent> = serde_json::from_str(events)?;
    let mut initial = prep(
        &expected.contract_addr,
        &expected.other_addr,
        Some("create"),
    )?;
    initial.set(
        "params",
        b"smartaccount/IsSmartAccountActive".to_vec(),
        b"true".to_vec(),
    );
    let state = initial.overlay(&Empty);

    let parent_limit: u64 = parent_limit.parse()?;
    let before: u64 = parent_before.parse()?;
    let requested: u64 = requested.parse()?;
    let mut parent = Meter::new(parent_limit);
    parent.test_charge(before)?;
    assert_eq!(
        parent_limit - before,
        parent_remaining.parse::<u64>()?,
        "{name}"
    );
    assert_eq!(
        parent.submessage_limit(requested).is_some(),
        cap_applied.parse::<bool>()?,
        "{name}"
    );

    let mut sub = SubMsg::new(CosmosMsg::Custom(raw));
    sub.gas_limit = Some(requested);
    let mut writes = Changes::default();
    let mut activity = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, vm, 0, header, &mut activity);
    dispatch.pool_meter = Some(parent);
    dispatch.events.start()?;
    let result = dispatch.respond_raw(
        &expected.contract_addr,
        Changes::default(),
        WireResponse::new().add_submessage(sub),
        0,
    );
    match (*outcome, &result) {
        ("ok", Ok(None)) => {}
        ("parent_oog_panic", Err(error)) => {
            let exhausted = error
                .downcast_ref::<PoolOutOfGas>()
                .context("expected parent gas failure")?;
            assert_eq!(exhausted.0, parent_after.parse::<u64>()?, "{name}");
            assert_eq!(dispatch.changes.iter().count(), 0, "{name}");
        }
        ("returned_error", Err(error)) => {
            assert_eq!(
                rejection_code(error),
                Some(code.parse()?),
                "{name}: {error:#}"
            );
            assert_eq!(dispatch.changes.iter().count(), 0, "{name}");
        }
        _ => bail!("invalid Go capped outcome {outcome} for {result:?}"),
    }
    let consumed = dispatch
        .pool_meter
        .as_ref()
        .context("missing parent meter")?
        .test_consumed();
    assert_eq!(consumed, parent_after.parse::<u64>()?, "{name}");
    assert_eq!(consumed - before, increment.parse::<u64>()?, "{name}");
    assert_eq!(
        consumed.min(parent_limit),
        parent_charged.parse::<u64>()?,
        "{name}"
    );
    assert_eq!(
        consumed.min(parent_limit) - before,
        increment_charged.parse::<u64>()?,
        "{name}"
    );
    assert_eq!(
        event_rows(&dispatch.events.finish()),
        go_event_rows(&expected_events),
        "{name}"
    );
    check_capped_state(&dispatch.changes.overlay(&state), &expected)?;
    let tx = crate::replay::tx::Authenticated {
        sender: String::new(),
        address: Vec::new(),
        messages: vec![crate::replay::Any {
            type_url: crate::replay::contracts::EXEC.to_owned(),
            value: Vec::new(),
        }],
        gas_wanted: i64::try_from(parent_limit)?,
    };
    let (status, used, actual_post, writes) = match dispatch.finish_capped_factory(result) {
        Ok(None) => (0, dispatch.gas_used, "ok", std::mem::take(dispatch.changes)),
        Ok(Some(_)) => bail!("unexpected capped reply"),
        Err(error) => {
            let stage = if *outcome == "parent_oog_panic" {
                "skipped_dispatch_panic"
            } else if error.is::<PoolOutOfGas>() {
                "parent_oog_panic"
            } else {
                "ok"
            };
            let failed = dispatch.failed_execution(&tx, error)?;
            (
                failed.receipt.code,
                failed.receipt.gas_used,
                stage,
                failed.changes,
            )
        }
    };
    let used = u64::try_from(used.context("missing final gas")?)?;
    assert_eq!(actual_post, *post, "{name}");
    assert_eq!(status, final_code.parse::<u32>()?, "{name}");
    assert_eq!(used, final_gas.parse::<u64>()?, "{name}");
    assert_eq!(
        used.min(parent_limit),
        block_charge.parse::<u64>()?,
        "{name}"
    );
    assert_eq!(used - consumed, post_increment.parse::<u64>()?, "{name}");
    check_capped_state(&writes.overlay(&state), &serde_json::from_str(final_state)?)
}

fn check_capped_state(after: &impl Store, expected: &CappedState) -> Result<()> {
    assert_eq!(
        balances::supply(after, &expected.denom)?.to_string(),
        expected.supply
    );
    for (owner, expected_amount) in [
        (&expected.contract_addr, &expected.contract),
        (&expected.other_addr, &expected.other),
    ] {
        assert_eq!(
            &balances::balance(after, owner, &expected.denom)?.to_string(),
            expected_amount
        );
    }
    Ok(())
}

#[test]
fn capped_factory_reads_the_live_parent_meter_after_the_wasm_response() -> Result<()> {
    use crate::replay::meter::pool::{CappedSubmessageOutOfGas, PoolOutOfGas};
    use cosmos_sdk_store::wasmd;

    let header = Header {
        height: 1,
        time: ctypes::Time::from_unix(1_750_000_005, 0),
        ..Header::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut initial = super::contract(dir.path())?;
    initial.set(
        "params",
        b"tokenfactory/DenomCreationFee".to_vec(),
        b"[]".to_vec(),
    );
    let mut key = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    key.push(b'k');
    initial.set(
        wasmd::STORE,
        key,
        br#"{"ok":{"messages":[{"id":0,"msg":{"custom":{"create_denom":{"subdenom":"capped"}}},"gas_limit":1,"reply_on":"never"}],"attributes":[{"key":"action","value":"capped"}],"events":[],"data":null}}"#.to_vec(),
    );
    let state = initial.overlay(&Empty);
    let mut execution = |limit| -> Result<_> {
        let mut writes = Changes::default();
        let mut activity = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut activity);
        dispatch.pool_meter = Some(Meter::new(limit));
        let error = dispatch
            .execute(super::RECEIVER, ADAPTER, Vec::new(), b"{}", 0)
            .err()
            .context("accepted insufficient gas")?;
        let meter = dispatch.pool_meter.as_ref().context("lost parent meter")?;
        assert_eq!(dispatch.changes.iter().count(), 0);
        Ok((error, meter.test_consumed()))
    };
    let (isolated, consumed) = execution(u64::MAX)?;
    assert!(isolated.is::<CappedSubmessageOutOfGas>(), "{isolated:#}");
    assert!(consumed > 1);
    // The same VM response spends the same prefix. With exactly one
    // unit remaining, wasmd borrows that parent meter.
    let (parent, actual) = execution(consumed)?;
    assert!(parent.is::<PoolOutOfGas>(), "{parent:#}");
    assert!(actual > consumed);
    Ok(())
}

#[test]
fn capped_factory_stops_without_a_proven_parent_or_when_a_reply_may_run() -> Result<()> {
    let header = Header {
        height: 1,
        time: ctypes::Time::from_unix(1_750_000_005, 0),
        ..Header::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut writes = Changes::default();
    let mut activity = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&Empty, &mut writes, &mut vm, 0, &header, &mut activity);
    let mut sub =
        cosmwasm_std::SubMsg::new(CosmosMsg::Custom(serde_json::value::RawValue::from_string(
            r#"{"create_denom":{"subdenom":"capped"}}"#.to_owned(),
        )?));
    sub.gas_limit = Some(1_500_000);
    let error = dispatch
        .dispatch_child_raw(ADAPTER, sub.clone(), 0)
        .err()
        .context("accepted unmetered capped message")?;
    assert_eq!(rejection_code(&error), None);
    dispatch.pool_meter = Some(Meter::new(2_000_000));
    for reply_on in [ReplyOn::Success, ReplyOn::Error, ReplyOn::Always] {
        sub.reply_on = reply_on;
        let error = dispatch
            .dispatch_child_raw(ADAPTER, sub.clone(), 0)
            .err()
            .context("accepted a capped reply")?;
        assert_eq!(rejection_code(&error), None);
    }
    sub.reply_on = ReplyOn::Never;
    let error = dispatch
        .dispatch_child_raw(ADAPTER, sub.clone(), 1)
        .err()
        .context("accepted a nested capped message")?;
    assert_eq!(rejection_code(&error), None);
    let response = crate::wasm::WireResponse::new()
        .add_submessage(sub.clone())
        .add_submessage(sub.clone());
    let error = dispatch
        .respond_raw(ADAPTER, Changes::default(), response, 0)
        .err()
        .context("accepted a capped message with siblings")?;
    assert_eq!(rejection_code(&error), None);
    assert_eq!(dispatch.changes.iter().count(), 0);
    let meter = dispatch
        .pool_meter
        .as_ref()
        .context("missing parent meter")?;
    assert_eq!(meter.test_consumed(), 0);

    let initial = super::super::create::fixture(br#"[{"denom":"uosmo","amount":"17"}]"#, b"100")?;
    let state = initial.overlay(&Empty);
    let mut paid = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut activity);
    paid.pool_meter = Some(Meter::new(2_000_000));
    let error = paid
        .dispatch_child_raw(ADAPTER, sub, 0)
        .err()
        .context("accepted capped creation with a configured fee")?;
    assert_eq!(rejection_code(&error), None);
    assert_eq!(paid.changes.iter().count(), 0);
    Ok(())
}
