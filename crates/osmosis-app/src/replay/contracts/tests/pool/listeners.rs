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
             (call $write (i32.const 16) (local.get 1))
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
