//! Signed swaps with a delegated key still require the complete authenticator.

use super::*;
use crate::replay::recorded::Recording;
use ctypes::Time;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const FIXTURE: &str = include_str!("../../../../osmosis-verify/tests/fixtures/smart-79256431.json");
const HASH: &str = "55DCD12083A31A84DDCD0C792331DA47F9040FD61DAB83BA51A7C8110E53C3F1";

#[test]
fn signed_delegated_swap_requires_the_contract_and_the_selected_key() -> Result<()> {
    let rpc = Recording(serde_json::from_str(FIXTURE)?);
    let mut follower = Follower::new(&rpc, 79_256_431, &hex::decode(HASH)?, Config::default())?;
    let verified = follower.advance(&rpc, Time::from_unix(1_798_388_000, 0))?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let bytes = &block.data.txs[0].0;
    let mut changes = Changes::default();
    let error = authenticate(&before, &block.header, bytes, 1, &mut changes)
        .err()
        .context("accepted a delegated swap without a runtime")?;
    assert!(
        error.to_string().contains("smart account requires"),
        "{error:#}"
    );
    assert_eq!(changes.iter().count(), 0);

    let mut wrong: Raw = decode(bytes)?;
    wrong.signatures[0][12] ^= 1;
    let err = authenticate(
        &before,
        &block.header,
        &wrong.encode_to_vec(),
        1,
        &mut changes,
    )
    .err()
    .context("accepted a changed delegated signature")?;
    assert!(
        err.to_string().contains("invalid direct signature"),
        "{err:#}"
    );
    assert_eq!(changes.iter().count(), 0);
    Ok(())
}

const CONTRACT: &str = "osmo10xqv8rlpkflywm92k5wdmplzy7khtasl9c2c08psmvlu543k724sy94k74";

fn key(byte: u8) -> Result<Vec<u8>> {
    let mut key = wasmd::storage_prefix(&balances::address(CONTRACT)?);
    key.push(byte);
    Ok(key)
}

fn recording_contract(dir: &std::path::Path) -> Result<Changes> {
    // Store the sudo request under its initial (a, t, c) and read the
    // configured reply from the next byte. Every call attempts a write.
    let text = include_str!("../../../tests/fixtures/abi.wat").replace(
        "(memory (export",
        r#"(import "env" "db_write" (func $write (param i32 i32)))
        (func (export "sudo") (param i32 i32) (result i32)
            (local $initial i32)
            (local.set $initial (i32.load8_u offset=2 (i32.load (local.get 1))))
            (i32.store8 (i32.const 64) (local.get $initial))
            (call $write (i32.const 16) (local.get 1))
            (i32.store8 (i32.const 64) (i32.add (local.get $initial) (i32.const 1)))
            (call $read (i32.const 16)))
        (memory (export"#,
    );
    let wasm = wat::parse_str(text)?;
    let checksum = Sha256::digest(&wasm).to_vec();
    std::fs::create_dir(dir.join("wasm"))?;
    std::fs::write(dir.join("wasm").join(hex::encode(&checksum)), wasm)?;
    let mut contract = Changes::default();
    contract.set(
        "wasm",
        wasmd::contract_key(&balances::address(CONTRACT)?),
        852u64.encode_to_vec(),
    );
    contract.set("wasm", wasmd::code_key(852), checksum.encode_to_vec());
    for byte in b"bud" {
        contract.set(
            "wasm",
            key(*byte)?,
            br#"{"ok":{"messages":[],"attributes":[],"events":[],"data":null}}"#.to_vec(),
        );
    }
    Ok(contract)
}

#[test]
fn authenticate_discards_writes_and_tracks_only_after_fees() -> Result<()> {
    let rpc = Recording(serde_json::from_str(FIXTURE)?);
    let mut follower = Follower::new(&rpc, 79_256_431, &hex::decode(HASH)?, Config::default())?;
    let now = Time::from_unix(1_798_388_000, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &block.header)?;
    let contract = recording_contract(dir.path())?;
    let parent = contract.overlay(&before);
    for (byte, phase) in [
        (b'b', "authenticator check"),
        (b'u', "authenticator tracking"),
    ] {
        let mut reject = Changes::default();
        reject.set("wasm", key(byte)?, br#"{"error":"denied"}"#.to_vec());
        let mut changes = Changes::default();
        let error = authenticate_at(
            &reject.overlay(&parent),
            block,
            0,
            &mut changes,
            Some(&mut vm),
        )
        .err()
        .context("accepted a rejected hook")?;
        assert!(error.to_string().contains(phase), "{error:#}");
        assert_eq!(changes.iter().count(), 0);
    }
    let mut writes = Changes::default();
    let admission = authenticate_at(&parent, block, 0, &mut writes, Some(&mut vm))?;
    let owner = &admission.tx.address;
    let staged = writes.overlay(&parent);
    for (store, key) in [
        ("acc", auth::account_key(owner)),
        (
            "bank",
            [balances::prefix(owner)?, b"uosmo".to_vec()].concat(),
        ),
        (
            "bank",
            [
                balances::prefix(&balances::module("fee_collector"))?,
                b"uosmo".to_vec(),
            ]
            .concat(),
        ),
        ("wasm", wasmd::TX_COUNTER.to_vec()),
    ] {
        assert_eq!(read(&staged, store, &key)?, read(&after, store, &key)?);
    }
    let auth_key = key(b'a')?;
    assert!(
        !writes
            .iter()
            .any(|(name, k, _)| name == "wasm" && k == auth_key)
    );
    let tracked: serde_json::Value = serde_json::from_slice(&read(&staged, "wasm", &key(b't')?)?)?;
    let msg = &tracked["track"];
    assert_eq!(msg["authenticator_id"], "610924.1");
    assert_eq!(msg["account"], admission.tx.sender);
    assert_eq!(msg["fee_payer"], admission.tx.sender);
    assert_eq!(msg["fee"][0]["amount"], "83660");
    assert_eq!(msg["msg"]["type_url"], crate::replay::swaps::EXACT_IN);
    let hooks = admission.hooks.context("missing confirmation")?;
    let mut reject = Changes::default();
    reject.set("wasm", key(b'd')?, br#"{"error":"denied"}"#.to_vec());
    assert!(hooks.confirm(&mut vm, &reject.overlay(&staged), 0).is_err());
    let final_writes = hooks.confirm(&mut vm, &staged, 0)?;
    let confirmed: serde_json::Value =
        serde_json::from_slice(&read(&final_writes.overlay(&staged), "wasm", &key(b'c')?)?)?;
    assert_eq!(confirmed["confirm_execution"], *msg);
    Ok(())
}
