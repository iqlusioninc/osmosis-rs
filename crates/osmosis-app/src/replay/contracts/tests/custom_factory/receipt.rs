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

fn prep(contract: &str, other: &str, seed: Option<&str>) -> Result<Changes> {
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
