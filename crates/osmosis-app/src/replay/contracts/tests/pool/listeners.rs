//! Exercise the same bank and tokenfactory calls as scripts/record_listeners.go.
//! Each sudo records its exact input under "k" before returning the Go response.

use super::*;
use cosmos_sdk_store::{tokenfactory, wasmd};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Case {
    calls: Vec<Call>,
    failed: bool,
    sender: u64,
    recipient: u64,
    last: String,
    events: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Call {
    input: String,
    limit: u64,
    error: String,
}

fn listener(dir: &std::path::Path) -> Result<Changes> {
    let mut state = pool(dir)?;
    let wat = include_str!("../../../../../tests/fixtures/abi.wat")
        .replace(
            "(memory (export",
            r#"(import "env" "db_write" (func $write (param i32 i32)))
        (memory (export"#,
        )
        .replace(
            "(call $read (i32.const 16))",
            r#"(call $read (i32.const 16)))
           (func (export "sudo") (param i32 i32) (result i32)
             (local $n i32)
             (call $write (i32.const 16) (local.get 1))
             (local.set $n (i32.const 30000))
             (loop $count
                (br_if $count (local.tee $n (i32.sub (local.get $n) (i32.const 1)))))
             (call $read (local.get 1))"#,
        );
    let code = wat::parse_str(wat)?;
    let digest = Sha256::digest(&code).to_vec();
    std::fs::write(dir.join("wasm").join(hex::encode(&digest)), code)?;
    state.set(wasmd::STORE, wasmd::code_key(4), digest.encode_to_vec());
    state.set(
        tokenfactory::STORE,
        tokenfactory::before_send_hook_key("uout"),
        ADAPTER.as_bytes().to_vec(),
    );
    Ok(state)
}

fn run(
    view: &impl OrderedStore,
    writes: &mut Changes,
    vm: &mut Runtime<'_>,
    header: &Header,
) -> Result<Vec<String>> {
    let mut activity = swaps::Activity::default();
    let mut dispatcher = Dispatch::new(view, writes, vm, 0, header, &mut activity);
    dispatcher.events.start()?;
    dispatcher.bank_send(ADAPTER, TRADER, &[Funds::new(3u128, "uout")])?;
    Ok(dispatcher
        .events
        .finish()
        .into_iter()
        .map(|e| e.ty)
        .collect())
}

#[test]
fn bank_hooks_use_distinct_go_payloads_and_private_events() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fixture = listener(dir.path())?;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let prefix = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    let key = |body: &str| [prefix.as_slice(), body.as_bytes()].concat();
    let cases: Vec<Case> = serde_json::from_str(include_str!("listeners.json"))?;
    assert_eq!(cases.len(), 4);
    for case in cases {
        let mut state = Changes::default();
        for call in case.calls {
            assert_eq!(call.limit, hooks::LISTENER_GAS);
            let result = if call.error.is_empty() {
                json!({"ok":{"messages":[],"attributes":[{"key":"listener","value":"seen"}],"events":[],"data":null}})
            } else {
                json!({"error":call.error})
            };
            state.set(wasmd::STORE, key(&call.input), serde_json::to_vec(&result)?);
        }
        let mut writes = Changes::default();
        let parent = fixture.overlay(&Empty);
        let base = state.overlay(&parent);
        let outcome = run(&base, &mut writes, &mut vm, &header);
        if case.failed {
            let err = outcome.err().context("missing rejection")?;
            assert!(err.is::<crate::wasm::ContractRejection>(), "{err:#}");
            assert_eq!(writes.iter().count(), 0);
        } else {
            let mut expected = case.events.context("missing bank events")?;
            // Wasmd removes the SDK message event when dispatching a submessage.
            assert_eq!(expected.pop().as_deref(), Some("message"));
            assert_eq!(outcome?, expected);
        }
        let after = writes.overlay(&base);
        assert_eq!(
            crate::bank::balance(&after, ADAPTER, "uout")?,
            Int::from_u64(case.sender)
        );
        assert_eq!(
            crate::bank::balance(&after, TRADER, "uout")?,
            Int::from_u64(case.recipient)
        );
        let last = after.get(wasmd::STORE, &key("k"))?.unwrap_or_default();
        assert_eq!(last, case.last.as_bytes());
    }
    Ok(())
}

#[test]
fn bank_hooks_never_suppress_unsupported_tracking_calls() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut state = listener(dir.path())?;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let prefix = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    let key = |body: &str| [prefix.as_slice(), body.as_bytes()].concat();
    let cases: Vec<Case> = serde_json::from_str(include_str!("listeners.json"))?;
    let calls = &cases[0].calls;
    state.set(
        wasmd::STORE,
        key(&calls[0].input),
        serde_json::to_vec(
            &json!({"ok":cosmwasm_std::Response::<cosmwasm_std::Empty>::default()}),
        )?,
    );
    let mut writes = Changes::default();
    let err = run(&state.overlay(&Empty), &mut writes, &mut vm, &header)
        .err()
        .context("accepted missing VM output")?;
    assert!(!err.is::<crate::wasm::ContractRejection>());
    assert_eq!(writes.iter().count(), 0);
    let nested: cosmwasm_std::Response = cosmwasm_std::Response::new().add_message(BankMsg::Send {
        to_address: TRADER.into(),
        amount: vec![Funds::new(1u128, "uout")],
    });
    state.set(
        wasmd::STORE,
        key(&calls[1].input),
        serde_json::to_vec(&json!({"ok":nested}))?,
    );
    let err = run(&state.overlay(&Empty), &mut writes, &mut vm, &header)
        .err()
        .context("accepted nested listener payment")?;
    assert_eq!(
        err.to_string(),
        "nested tokenfactory listener messages unsupported"
    );
    assert_eq!(writes.iter().count(), 0);
    Ok(())
}

#[test]
fn bank_hooks_use_local_escrow_and_share_the_parent_meter() -> Result<()> {
    use crate::replay::meter::Meter;
    use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;
    use cosmos_sdk_ibc::transfer::SendAction;

    let dir = tempfile::tempdir()?;
    let mut fixture = listener(dir.path())?;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let prefix = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    let key = |body: &str| [prefix.as_slice(), body.as_bytes()].concat();
    let cases: Vec<Case> = serde_json::from_str(include_str!("listeners.json"))?;
    let response = serde_json::to_vec(
        &json!({"ok":cosmwasm_std::Response::<cosmwasm_std::Empty>::default()}),
    )?;
    for call in &cases[0].calls {
        fixture.set(wasmd::STORE, key(&call.input), response.clone());
    }
    // The bank sees the resolved local balance, even for a total-balance send.
    let msg = MsgTransfer {
        token: Some(celestia_proto::cosmos::base::v1beta1::Coin {
            denom: "uout".into(),
            amount:
                "115792089237316195423570985008687907853269984665640564039457584007913129639935"
                    .into(),
        }),
        sender: ADAPTER.into(),
        receiver: "foreign".into(),
        ..Default::default()
    };
    let action = SendAction::Escrow(balances::address(TRADER)?.as_slice().try_into()?);
    let base = fixture.overlay(&Empty);
    let mut gas = Meter::new(500_000);
    let writes = hooks::outbound(
        &mut vm,
        0,
        &base,
        &msg,
        action,
        &Int::from_u64(3),
        Some(&mut gas),
    )?;
    assert_eq!(
        writes.get(&base, wasmd::STORE, &key("k"))?.as_deref(),
        Some(cases[0].last.as_bytes())
    );
    let consumed = 500_000 - gas.listener_limit(u64::MAX);
    assert!(consumed > 0);
    // wasmd traps at the exact VM limit, even when ordinary SDK gas
    // would still allow the charge. One spare SDK unit is sufficient.
    let mut enough = Meter::new(consumed + 1);
    hooks::outbound(
        &mut vm,
        0,
        &base,
        &msg,
        action,
        &Int::from_u64(3),
        Some(&mut enough),
    )?;
    assert_eq!(enough.listener_limit(u64::MAX), 1);
    let mut short = Meter::new(consumed);
    let err = hooks::outbound(
        &mut vm,
        0,
        &base,
        &msg,
        action,
        &Int::from_u64(3),
        Some(&mut short),
    )
    .err()
    .context("child exceeded remaining gas")?;
    assert!(!err.is::<crate::wasm::ContractRejection>());
    Ok(())
}

#[test]
fn bank_hooks_vm_exhaustion_respects_external_storage_charges() -> Result<()> {
    use crate::wasm::{SudoGas, TransferOutOfGas};
    use cosmos_sdk_gas::TransactionGas;
    let dir = tempfile::tempdir()?;
    let mut fixture = listener(dir.path())?;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let prefix = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    let msg = b"{}";
    let response = serde_json::to_vec(
        &json!({"ok":cosmwasm_std::Response::<cosmwasm_std::Empty>::default()}),
    )?;
    fixture.set(wasmd::STORE, [prefix.as_slice(), msg].concat(), response);
    let base = fixture.overlay(&Empty);
    let mut gas = SudoGas::new(TransactionGas::new(100_000));
    let (_, result) = vm.metered_sudo(&base, 0, ADAPTER, msg, &mut gas)?;
    assert!(matches!(result, cosmwasm_std::ContractResult::Ok(_)));
    // The first storage write succeeds. The VM must stop during the loop,
    // before reading the result from the second storage key.
    let mut probe = TransactionGas::new(100_000);
    let write = cosmos_sdk_gas::GasConfig::kv().write(prefix.len() + 1, msg.len(), |cost| {
        probe
            .consume_store(cost)
            .map_err(|err| anyhow::anyhow!("sample write cost: {err:?}"))
    });
    write?;
    let first = probe.consumed() + 5;
    cosmos_sdk_gas::GasConfig::kv().read(
        prefix.len() + msg.len(),
        || base.get(wasmd::STORE, &[prefix.as_slice(), msg].concat()),
        |cost| {
            probe
                .consume_store(cost)
                .map_err(|err| anyhow::anyhow!("sample read cost: {err:?}"))
        },
    )?;
    // With just enough budget for both host operations, the final
    // callback itself drains the VM. Wasmer reports a runtime error.
    for limit in [first, probe.consumed() + 5] {
        let mut tight = SudoGas::new(TransactionGas::new(limit));
        let err = vm
            .metered_sudo(&base, 0, ADAPTER, msg, &mut tight)
            .err()
            .context("VM overran transaction")?;
        assert_eq!(
            err.downcast_ref::<TransferOutOfGas>()
                .context("expected VM exhaustion")?
                .0,
            Some(limit)
        );
    }
    Ok(())
}

#[test]
fn bank_hooks_validate_events_even_without_a_reply() -> Result<()> {
    let invalid: cosmwasm_std::Response = serde_json::from_value(
        json!({"messages":[], "attributes":[{"key":"_private","value":"reserved"}],"events":[], "data":null}),
    )?;
    assert!(
        events::Events::default()
            .call("sudo", ADAPTER, &invalid)
            .is_err()
    );
    let short = cosmwasm_std::Response::<cosmwasm_std::Empty>::new()
        .add_event(cosmwasm_std::Event::new("xy"));
    assert!(
        events::Events::default()
            .call("sudo", ADAPTER, &short)
            .is_err()
    );
    Ok(())
}

#[test]
fn bank_hooks_reject_bad_events_before_dispatching_nested_messages() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fixture = listener(dir.path())?;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let prefix = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    let key = |body: &str| [prefix.as_slice(), body.as_bytes()].concat();
    let cases: Vec<Case> = serde_json::from_str(include_str!("listeners.json"))?;
    let calls = &cases[0].calls;
    let nested: cosmwasm_std::Response = cosmwasm_std::Response::new().add_message(BankMsg::Send {
        to_address: TRADER.into(),
        amount: vec![Funds::new(1u128, "uout")],
    });
    let ok = serde_json::to_vec(
        &json!({"ok":cosmwasm_std::Response::<cosmwasm_std::Empty>::default()}),
    )?;
    let parent = fixture.overlay(&Empty);
    for invalid in [
        nested.clone().add_attribute(" _internal", "x"),
        nested.add_event(cosmwasm_std::Event::new(" é ")),
    ] {
        let bad = serde_json::to_vec(&json!({"ok":invalid}))?;
        for blocking in [true, false] {
            let mut state = Changes::default();
            state.set(
                wasmd::STORE,
                key(&calls[0].input),
                if blocking { bad.clone() } else { ok.clone() },
            );
            state.set(wasmd::STORE, key(&calls[1].input), bad.clone());
            let base = state.overlay(&parent);
            let mut writes = Changes::default();
            let result = run(&base, &mut writes, &mut vm, &header);
            if blocking {
                let err = result.err().context("accepted invalid blocking event")?;
                assert_eq!(crate::replay::contracts::rejection_code(&err), Some(21));
                assert_eq!(writes.iter().count(), 0);
            } else {
                result?;
                let after = writes.overlay(&base);
                assert_eq!(
                    after.get(wasmd::STORE, &key("k"))?.as_deref(),
                    Some(calls[1].input.as_bytes())
                );
                assert_eq!(
                    crate::bank::balance(&after, TRADER, "uout")?,
                    Int::from_u64(cases[0].recipient)
                );
            }
        }
    }
    Ok(())
}
