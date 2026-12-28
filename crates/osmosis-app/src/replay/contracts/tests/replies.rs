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
            (call $read (i32.const 16)))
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
    drop(view);
    let depth = dispatch.respond(ADAPTER, Changes::default(), response.clone(), MAX_DEPTH);
    assert!(depth.is_err_and(|e| e.to_string().contains("depth")));
    dispatch.remaining = 1;
    let exhausted = dispatch.respond(ADAPTER, Changes::default(), response, 0);
    assert!(exhausted.is_err_and(|e| e.to_string().contains("too many contract messages")));
    Ok(())
}
