use super::*;
use crate::replay::recorded::Empty;
use cosmos_sdk_store::{tokenfactory, wasmd};
use sha2::{Digest, Sha256};

const RECEIVER: &str = "osmo1q3uc5wl78t23h642tawvkehfh8qxs7njtthvjh";
const CUSTOM: &str = r#"{ "CREATE_DENOM":{"subdenom":"original"}, "create_denom":{"subdenom":"vault/share"}, "unknown": 9007199254740993 }"#;

// The execute and sudo entry points read the response at k. The reply
// records its input at r before returning a second custom message from q.
fn contract(dir: &std::path::Path) -> Result<Changes> {
    let fixture = include_str!("../../../../tests/fixtures/abi.wat").replace(
        "(memory (export",
        r#"(import "env" "db_write" (func $write (param i32 i32)))
        (func (export "execute") (param i32 i32 i32) (result i32)
            (call $read (i32.const 16)))
        (func (export "sudo") (param i32 i32) (result i32)
            (call $read (i32.const 16)))
        (func (export "reply") (param i32 i32) (result i32)
            (i32.store8 (i32.const 64) (i32.const 114))
            (call $write (i32.const 16) (local.get 1))
            (i32.store8 (i32.const 64) (i32.const 113))
            (call $read (i32.const 16)))
        (memory (export"#,
    );
    let binary = wat::parse_str(fixture)?;
    let hash = Sha256::digest(&binary).to_vec();
    let path = dir.join("wasm");
    std::fs::create_dir(&path)?;
    std::fs::write(path.join(hex::encode(&hash)), binary)?;

    let mut state = super::create::fixture(br#"[{"denom":"uosmo","amount":"17"}]"#, b"100")?;
    let address = balances::address(ADAPTER)?;
    state.set("wasm", wasmd::code_key(17), hash.encode_to_vec());
    let prefix = wasmd::storage_prefix(&address);
    let mut put = |slot: u8, response: String| {
        let mut key = prefix.clone();
        key.push(slot);
        state.set("wasm", key, response.into_bytes());
    };
    put(
        b'k',
        format!(
            r#"{{"ok":{{"messages":[{{"id":4,"msg":{{"custom":{CUSTOM}}},"reply_on":"success"}},{{"id":0,"msg":{{"bank":{{"send":{{"to_address":"{RECEIVER}","amount":[{{"denom":"uosmo","amount":"5"}}]}}}}}},"reply_on":"never"}}],"attributes":[],"events":[],"data":null}}}}"#,
        ),
    );
    put(
        b'q',
        r#"{"ok":{"messages":[{"id":0,"msg":{"custom":{"create_denom":{"subdenom":"reply-token"}}},"reply_on":"never"}],"attributes":[],"events":[],"data":null}}"#.into(),
    );
    let params = celestia_proto::cosmos::bank::v1beta1::Params {
        default_send_enabled: true,
        ..Default::default()
    };
    state.set(
        "bank",
        cosmos_sdk_store::bank::PARAMS.to_vec(),
        params.encode_to_vec(),
    );
    Ok(state)
}

#[test]
fn wasm_factory_custom_create_survives_vm_decode_and_has_an_untyped_reply() -> Result<()> {
    let header = Header {
        height: 1,
        time: ctypes::Time::from_unix(1_750_000_005, 0),
        ..Header::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let initial = contract(dir.path())?;
    let state = initial.overlay(&Empty);

    let (_, response) = vm.dispatch(&state, 0, ADAPTER, None, b"{}")?;
    let encoded = serde_json::to_string(&response.messages[0].msg)?;
    assert!(encoded.contains(CUSTOM), "{encoded}");
    assert!(matches!(response.messages[1].msg, CosmosMsg::Bank(_)));

    let mut writes = Changes::default();
    let mut touched = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut touched);
    dispatch.events.start()?;
    dispatch.call(
        ADAPTER,
        Some(MessageInfo {
            sender: Addr::unchecked(RECEIVER),
            funds: Vec::new(),
        }),
        b"{}",
        0,
    )?;

    let after = dispatch.changes.overlay(&state);
    for subdenom in ["vault/share", "reply-token"] {
        let denom = format!("factory/{ADAPTER}/{subdenom}");
        let key = tokenfactory::authority_key(&denom);
        let admin: String = decode(&read(&after, tokenfactory::STORE, &key)?)?;
        assert_eq!(admin, ADAPTER);
    }
    assert_eq!(
        balances::balance(&after, ADAPTER, "uosmo")?.to_string(),
        "61"
    );
    assert_eq!(
        balances::balance(&after, RECEIVER, "uosmo")?.to_string(),
        "5"
    );

    let mut key = wasmd::storage_prefix(&balances::address(ADAPTER)?);
    key.push(b'r');
    let reply: cosmwasm_std::Reply = serde_json::from_slice(&read(&after, "wasm", &key)?)?;
    assert_eq!(reply.id, 4);
    let cosmwasm_std::SubMsgResult::Ok(response) = reply.result else {
        bail!("custom creation rejected")
    };
    assert!(response.msg_responses.is_empty());
    assert!(response.events.is_empty());
    #[expect(
        deprecated,
        reason = "wasmd v0.54.12 includes legacy data in contract replies"
    )]
    let data = response.data;
    assert!(data.is_none());
    assert_eq!(
        dispatch
            .events
            .finish()
            .iter()
            .filter(|event| event.ty == "create_denom")
            .count(),
        2
    );
    Ok(())
}
