//! Each reply schedules another successful self-call. The last sibling must
//! run after that chain and observe its state and result.

use super::*;
use cosmos_sdk_store::wasmd;
use cosmwasm_std::{Binary, ContractResult, Response, SubMsg, WasmMsg};
use sha2::{Digest as _, Sha256};

fn next(id: u64) -> SubMsg {
    SubMsg::reply_on_success(
        WasmMsg::Execute {
            contract_addr: ADAPTER.into(),
            msg: Binary::from(b"{}"),
            funds: vec![],
        },
        id,
    )
}

fn contract(dir: &std::path::Path) -> Result<Changes> {
    // An execution returns record k. A reply reads a record keyed by
    // the single decimal digit in its {"id":N,...} input and logs the
    // complete input under r for an independent ordering check.
    let text = include_str!("../../../../tests/fixtures/abi.wat").replace(
        "(memory (export",
        r#"(import "env" "db_write" (func $write (param i32 i32)))
        (func (export "execute") (param i32 i32 i32) (result i32)
            ;; Read the current response before optionally storing the next
            ;; one. Plain {} calls continue to return the same response.
            (call $read (i32.const 16))
            (if (i32.gt_u (i32.load offset=8 (local.get 2)) (i32.const 2))
                (then (call $write (i32.const 16) (local.get 2)))))
        (func (export "reply") (param i32 i32) (result i32)
            (i32.store8 (i32.const 64) (i32.const 114))
            (call $write (i32.const 16) (local.get 1))
            (i32.store8 (i32.const 64) (i32.load8_u offset=6 (i32.load (local.get 1))))
            (call $read (i32.const 16)))
        (memory (export"#,
    );
    let bin = wat::parse_str(text)?;
    let checksum = Sha256::digest(&bin).to_vec();
    let path = dir.join("wasm");
    std::fs::create_dir(&path)?;
    std::fs::write(path.join(hex::encode(&checksum)), bin)?;
    let mut state = Changes::default();
    let address = balances::address(ADAPTER)?;
    state.set("wasm", wasmd::contract_key(&address), 17u64.encode_to_vec());
    state.set("wasm", wasmd::code_key(17), checksum.encode_to_vec());
    let mut put = |id: u8, response: Response| -> Result<()> {
        let mut key = wasmd::storage_prefix(&address);
        key.push(id);
        let bytes = serde_json::to_vec(&ContractResult::Ok(response))?;
        state.set("wasm", key, bytes);
        Ok(())
    };
    put(b'k', Response::new())?;
    for id in 0..8 {
        put(
            b'0' + id,
            Response::new().add_submessage(next(u64::from(id + 1))),
        )?;
    }
    put(b'8', Response::new().set_data(b"deep"))?;
    put(b'9', Response::new().set_data(b"last"))?;
    Ok(state)
}

#[test]
fn serial_reply_chain_preserves_order_data_and_the_message_budget() -> Result<()> {
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 79_257_821,
        time: ctypes::Time::from_unix(1_798_383_660, 0),
        ..Default::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let parent = Parent(vec![]);
    let initial = contract(dir.path())?;
    let state = initial.overlay(&parent);
    let mut changes = Changes::default();
    let mut touched = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut changes, &mut vm, 0, &header, &mut touched);
    let response = Response::new().set_data(b"initial").add_submessage(next(0));
    let data = dispatch.respond(ADAPTER, Changes::default(), response.clone(), 0)?;
    assert_eq!(data.as_deref(), Some(&b"deep"[..]));
    assert_eq!(dispatch.remaining, MAX_MESSAGES - 9);
    let both = response.clone().add_submessage(next(9));
    let data = dispatch.respond(ADAPTER, Changes::default(), both, 0)?;
    assert_eq!(data.as_deref(), Some(&b"last"[..]));
    assert_eq!(dispatch.remaining, MAX_MESSAGES - 19);
    let mut key = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    key.push(b'r');
    let view = dispatch.changes.overlay(&state);
    let last: cosmwasm_std::Reply = serde_json::from_slice(&read(&view, "wasm", &key)?)?;
    assert_eq!(last.id, 9);
    let depth = dispatch.respond(ADAPTER, Changes::default(), response.clone(), MAX_DEPTH);
    assert!(depth.is_err_and(|e| e.to_string().contains("depth")));
    dispatch.remaining = 1;
    let exhausted = dispatch.respond(ADAPTER, Changes::default(), response, 0);
    assert!(exhausted.is_err_and(|e| e.to_string().contains("too many contract messages")));
    Ok(())
}

// A child changes its own storage, then sends a second call which returns
// a contract error. The parent should see the original store and the Go
// deterministic error string. Both calls still cost dispatch budget.
#[test]
fn handled_child_rejection_discards_the_entire_child_branch() -> Result<()> {
    use cosmwasm_std::{Reply, ReplyOn, SubMsgResult};
    for mode in [ReplyOn::Always, ReplyOn::Error] {
        let header = Header {
            chain_id: "osmosis-1".into(),
            height: 79_265_504,
            time: ctypes::Time::from_unix(1_798_391_000, 0),
            ..Default::default()
        };
        let dir = tempfile::tempdir()?;
        let mut vm = Runtime::new(dir.path(), &header)?;
        let parent = Parent(vec![]);
        let mut initial = contract(dir.path())?;
        let mut key = wasmd::storage_prefix(&balances::address(ADAPTER)?);
        key.push(b'k');
        let mut logged = wasmd::storage_prefix(&balances::address(ADAPTER)?);
        logged.push(b'r');
        let outer: Response =
            Response::new()
                .add_attribute("side", "child")
                .add_message(WasmMsg::Execute {
                    contract_addr: ADAPTER.into(),
                    msg: Binary::from(b"{}"),
                    funds: vec![],
                });
        let original = serde_json::to_vec(&ContractResult::Ok(outer))?;
        initial.set("wasm", key.clone(), original.clone());
        let state = initial.overlay(&parent);
        let mut changes = Changes::default();
        let mut touched = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&state, &mut changes, &mut vm, 0, &header, &mut touched);
        let mut sub = SubMsg::reply_on_error(
            WasmMsg::Execute {
                contract_addr: ADAPTER.into(),
                msg: Binary::from(br#"{"error":"insufficient output"}"#),
                funds: vec![],
            },
            9,
        )
        .with_payload(Binary::from(b"keep me"));
        // The error handler's reply survives. The failed child's
        // attributes must disappear even when it also requested success.
        dispatch.events.start()?;
        sub.reply_on = mode;
        let mut before = Changes::default();
        before.set("wasm", vec![77], vec![1]);
        let result = dispatch.respond(ADAPTER, before, Response::new().add_submessage(sub), 0)?;
        assert_eq!(result.as_deref(), Some(&b"last"[..]));
        assert_eq!(dispatch.remaining, MAX_MESSAGES - 2);
        let after = dispatch.changes.overlay(&state);
        assert_eq!(read(&after, "wasm", &key)?, original);
        assert_eq!(read(&after, "wasm", &[77])?, vec![1]);
        let reply: Reply = serde_json::from_slice(&read(&after, "wasm", &logged)?)?;
        assert_eq!(reply.id, 9);
        assert_eq!(reply.payload.as_slice(), b"keep me");
        assert_eq!(reply.gas_used, 0);
        assert_eq!(
            reply.result,
            SubMsgResult::Err("insufficient output: execute wasm contract failed".into())
        );
        assert_eq!(dispatch.changes.iter().count(), 2);
        let events = dispatch.events.finish();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].ty, "reply");
    }
    Ok(())
}

#[test]
fn error_only_success_commits_and_host_errors_do_not_trigger_a_reply() -> Result<()> {
    use cosmwasm_std::ReplyOn;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 79_265_504,
        time: ctypes::Time::from_unix(1_798_391_000, 0),
        ..Default::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let parent = Parent(vec![]);
    let initial = contract(dir.path())?;
    let state = initial.overlay(&parent);
    let mut changes = Changes::default();
    let mut touched = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut changes, &mut vm, 0, &header, &mut touched);
    let sub = |message: &'static [u8]| {
        let mut sub = SubMsg::new(WasmMsg::Execute {
            contract_addr: ADAPTER.into(),
            msg: Binary::from(message),
            funds: vec![],
        });
        sub.id = 9;
        sub.reply_on = ReplyOn::Error;
        sub
    };
    let invalid = dispatch.dispatch_child(ADAPTER, sub(b"invalid"), 0);
    assert!(invalid.is_err_and(|e| e.to_string().contains("invalid contract JSON")));
    assert_eq!(dispatch.changes.iter().count(), 0);
    let updated = br#"{"error":"later"}"#;
    let next = dispatch.dispatch_child(ADAPTER, sub(updated), 0)?;
    assert!(next.is_none());
    let mut key = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    key.push(b'k');
    assert_eq!(
        read(&dispatch.changes.overlay(&state), "wasm", &key)?,
        updated
    );
    assert_eq!(dispatch.changes.iter().count(), 1);
    Ok(())
}

// Failed reply callbacks are wrapped by wasmd. That wrapper removes the
// deterministic marker, so the next parent receives only the SDK code.
#[test]
fn nested_reply_failure_is_redacted_for_the_outer_parent() -> Result<()> {
    use cosmwasm_std::{Reply, SubMsgResult};

    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 79_265_504,
        time: ctypes::Time::from_unix(1_798_391_000, 0),
        ..Default::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let parent = Parent(vec![]);
    let mut initial = contract(dir.path())?;
    let key = |k| {
        let mut bytes = wasmd::storage_prefix(&balances::address(ADAPTER)?);
        bytes.push(k);
        Ok::<_, anyhow::Error>(bytes)
    };
    // Child 1 calls child 2. The success reply from child 2 is rejected
    // by child 1, independently of the outer contract's error handler.
    let nested = Response::new().add_submessage(next(7));
    initial.set(
        "wasm",
        key(b'k')?,
        serde_json::to_vec(&ContractResult::Ok(nested))?,
    );
    initial.set(
        "wasm",
        key(b'7')?,
        br#"{"error":"private reply text"}"#.to_vec(),
    );
    let state = initial.overlay(&parent);
    let mut changes = Changes::default();
    let mut touched = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut changes, &mut vm, 0, &header, &mut touched);
    let success: Response = Response::new();
    let sub = SubMsg::reply_on_error(
        WasmMsg::Execute {
            contract_addr: ADAPTER.into(),
            msg: Binary::from(serde_json::to_vec(&ContractResult::Ok(success))?),
            funds: vec![],
        },
        9,
    );
    let data = dispatch.respond(
        ADAPTER,
        Changes::default(),
        Response::new().add_submessage(sub),
        0,
    )?;
    assert_eq!(data.as_deref(), Some(&b"last"[..]));
    let view = dispatch.changes.overlay(&state);
    let reply: Reply = serde_json::from_slice(&read(&view, "wasm", &key(b'r')?)?)?;
    assert_eq!(reply.id, 9);
    assert_eq!(
        reply.result,
        SubMsgResult::Err("codespace: wasm, code: 5".into())
    );
    assert_eq!(dispatch.changes.iter().count(), 1);
    Ok(())
}

#[test]
fn nested_success_delivers_only_child_events_and_merges_them_before_its_reply() -> Result<()> {
    use cosmwasm_std::{Reply, ReplyOn, SubMsgResult};

    for mode in [ReplyOn::Always, ReplyOn::Success] {
        let header = Header {
            chain_id: "osmosis-1".into(),
            height: 79_265_504,
            time: ctypes::Time::from_unix(1_798_391_000, 0),
            ..Default::default()
        };
        let dir = tempfile::tempdir()?;
        let mut vm = Runtime::new(dir.path(), &header)?;
        let parent = Parent(vec![]);
        let mut initial = contract(dir.path())?;
        let key = |k| {
            let mut bytes = wasmd::storage_prefix(&balances::address(ADAPTER)?);
            bytes.push(k);
            Ok::<_, anyhow::Error>(bytes)
        };
        const OTHER: &str = "osmo1m8wg4vxkefhs374qxmmqpyusgz289wmulex5qdwpfx7jnrxzer5s9cv83q";
        let mut sub = next(8);
        sub.reply_on = mode.clone();
        let CosmosMsg::Wasm(WasmMsg::Execute { contract_addr, .. }) = &mut sub.msg else {
            bail!("expected child execution");
        };
        *contract_addr = OTHER.into();
        let first = Response::new()
            .add_attribute("layer", "first")
            .add_submessage(sub);
        initial.set(
            "wasm",
            key(b'k')?,
            serde_json::to_vec(&ContractResult::Ok(first))?,
        );
        let second: Response = Response::new()
            .add_attribute("z", "tail")
            .add_attribute("a", "first")
            .add_attribute("a", "second");
        let child = balances::address(OTHER)?;
        initial.set("wasm", wasmd::contract_key(&child), 17u64.encode_to_vec());
        let mut child_key = wasmd::storage_prefix(&child);
        child_key.push(b'k');
        initial.set(
            "wasm",
            child_key,
            serde_json::to_vec(&ContractResult::Ok(second))?,
        );
        let mut top = next(9);
        top.reply_on = mode;
        let state = initial.overlay(&parent);
        let mut changes = Changes::default();
        let mut touched = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&state, &mut changes, &mut vm, 0, &header, &mut touched);
        dispatch.events.start()?;
        dispatch
            .events
            .call("before", ADAPTER, &Response::<cosmwasm_std::Empty>::new())?;
        // The inner reply is logged by the Wasm fixture. Inspect it
        // before the outer reply can overwrite the same key.
        let outer = dispatch
            .dispatch_child(ADAPTER, top, 0)?
            .context("missing outer reply")?;
        let view = dispatch.changes.overlay(&state);
        let inner: Reply = serde_json::from_slice(&read(&view, "wasm", &key(b'r')?)?)?;
        assert_eq!(inner.id, 8);
        assert_eq!(outer.id, 9);
        let SubMsgResult::Ok(inner) = inner.result else {
            bail!("inner submessage failed")
        };
        let SubMsgResult::Ok(outer) = outer.result else {
            bail!("outer submessage failed")
        };
        assert_eq!(inner.events.len(), 2);
        assert_eq!(inner.events[0].ty, "execute");
        assert_eq!(inner.events[0].attributes[0].value, OTHER);
        assert_eq!(outer.events[0].attributes[0].value, ADAPTER);
        let sorted: Vec<_> = inner.events[1]
            .attributes
            .iter()
            .map(|a| (a.key.as_str(), a.value.as_str()))
            .collect();
        assert_eq!(
            sorted,
            vec![
                ("_contract_address", OTHER),
                ("a", "first"),
                ("a", "second"),
                ("z", "tail")
            ]
        );
        assert_eq!(
            outer
                .events
                .iter()
                .map(|e| e.ty.as_str())
                .collect::<Vec<_>>(),
            ["execute", "wasm", "execute", "wasm", "reply"]
        );
        assert_eq!(&outer.events[2..4], inner.events.as_slice());
        assert_eq!(outer.events[1].attributes[1].value, "first");
        let parent_events = dispatch.events.finish();
        assert_eq!(parent_events[0].ty, "before");
        assert_eq!(&parent_events[1..], outer.events.as_slice());
        assert_eq!(dispatch.remaining, MAX_MESSAGES - 1);
    }
    Ok(())
}
