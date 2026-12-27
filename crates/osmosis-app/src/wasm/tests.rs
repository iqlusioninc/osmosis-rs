use std::collections::BTreeMap;

use cosmwasm_std::Order;
use osmosis_state::Neighbors;

use super::*;
use sha2::{Digest as _, Sha256};

#[derive(Default)]
struct State(BTreeMap<(String, Vec<u8>), Vec<u8>>);

impl Store for State {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.0.get(&(name.to_owned(), key.to_vec())).cloned())
    }
}

impl OrderedStore for State {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        bail!("unexpected neighbor read")
    }
}

// A small ABI v8 contract. The response is read from the contract's own
// storage key "k" through the VM import, including the reply allocation.
const CONTRACT: &str = r#"(module
    (import "env" "db_read" (func $read (param i32) (result i32)))
    (memory (export "memory") 2)
    (global $heap (mut i32) (i32.const 1024))
    (func (export "interface_version_8"))
    (func (export "allocate") (param $n i32) (result i32)
      (local $p i32)
      (local.set $p (global.get $heap))
      (i32.store (local.get $p) (i32.add (local.get $p) (i32.const 12)))
      (i32.store offset=4 (local.get $p) (local.get $n))
      (i32.store offset=8 (local.get $p) (i32.const 0))
      (global.set $heap (i32.add (local.get $p) (i32.add (local.get $n) (i32.const 12))))
      (local.get $p))
    (func (export "deallocate") (param i32))
    (data (i32.const 16) "\40\00\00\00\01\00\00\00\01\00\00\00")
    (data (i32.const 64) "k")
    (func (export "query") (param i32 i32) (result i32)
      (call $read (i32.const 16))))"#;

#[test]
fn query_uses_only_its_own_keys_and_checksum_matched_bytecode() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let bin = wat::parse_str(CONTRACT)?;
    let checksum = Sha256::digest(&bin).to_vec();
    let dir = temp.path().join("wasm");
    std::fs::create_dir(&dir)?;
    let path = dir.join(hex::encode(&checksum));
    std::fs::write(&path, bin)?;
    let mut state = State::default();
    let body = ctypes::Header {
        height: 7,
        chain_id: "osmosis-1".to_owned(),
        time: ctypes::Time::from_unix(1_798_380_001, 34),
        ..Default::default()
    };
    state.0.insert(
        (
            "staking".into(),
            [&[0x50][..], &7i64.to_be_bytes()].concat(),
        ),
        History {
            header: Some(body.to_proto()),
        }
        .encode_to_vec(),
    );
    let contract = "osmo1terperqs85x46axyye3k533894m8ute577tnju";
    let addr = address(contract)?;
    state.0.insert(
        ("wasm".into(), [&[2][..], &addr].concat()),
        Contract { code_id: 9 }.encode_to_vec(),
    );
    state.0.insert(
        ("wasm".into(), [&[1][..], &9u64.to_be_bytes()].concat()),
        Code { checksum }.encode_to_vec(),
    );
    state
        .0
        .insert(("wasm".into(), b"k".to_vec()), b"outside".to_vec());
    let raw = br#"{"ok":"eyJvayI6dHJ1ZX0="}"#;
    state.0.insert(
        ("wasm".into(), [&[3][..], &addr, b"k"].concat()),
        raw.to_vec(),
    );
    let result = query_at(&state, temp.path(), 7, contract, b"{}")?;
    assert_eq!(result, br#"{"ok":true}"#);
    std::fs::write(&path, b"invalid")?;
    let error = query_at(&state, temp.path(), 7, contract, b"{}")
        .err()
        .context("accepted corrupt code")?;
    assert!(error.to_string().contains("checksum mismatch"));
    std::fs::File::create(&path)?.set_len(u64::try_from(MAX_CODE_BYTES)? + 1)?;
    let error = query_at(&state, temp.path(), 7, contract, b"{}")
        .err()
        .context("accepted oversized code")?;
    assert!(error.to_string().contains("file size"));
    Ok(())
}

#[test]
fn query_cannot_write_or_escape_its_prefix() -> Result<()> {
    let state = State::default();
    let mut host = Host::new(&state, &[0x55; 32], false);
    assert!(host.set(b"k", Some(vec![1])).is_err());
    assert!(host.set(b"k", None).is_err());
    assert!(host.next(0).is_err());
    let id = host.scan(Some(b"x"), Some(b"x"), Order::Ascending)?;
    assert_eq!(host.next(id)?, None);
    assert!(host.query(br#"{"custom":{}}"#).is_err());
    assert!(host.charge(usize::MAX).is_err());
    assert_eq!(host.changes.iter().count(), 0);
    Ok(())
}

#[test]
fn contract_writes_stay_in_the_candidate_and_are_visible_to_later_calls() -> Result<()> {
    use cosmwasm_std::MessageInfo;
    let temp = tempfile::tempdir()?;
    // "r" holds the reply and "k" the location to update.
    let text = CONTRACT.replace(
        "(memory (export",
        r#"(import "env" "db_write" (func $write (param i32 i32)))
        (data (i32.const 32) "\41\00\00\00\01\00\00\00\01\00\00\00")
        (data (i32.const 65) "r")
        (func (export "execute") (param i32 i32 i32) (result i32)
            (call $write (i32.const 16) (i32.const 32))
            (call $read (i32.const 32)))
        (memory (export"#,
    );
    let bin = wat::parse_str(text)?;
    let checksum = Sha256::digest(&bin).to_vec();
    let dir = temp.path().join("wasm");
    std::fs::create_dir(&dir)?;
    std::fs::write(dir.join(hex::encode(&checksum)), bin)?;
    let mut state = State::default();
    let contract = "osmo1terperqs85x46axyye3k533894m8ute577tnju";
    let addr = address(contract)?;
    state.0.insert(
        ("wasm".into(), [&[2][..], &addr].concat()),
        Contract { code_id: 9 }.encode_to_vec(),
    );
    state.0.insert(
        ("wasm".into(), [&[1][..], &9u64.to_be_bytes()].concat()),
        Code { checksum }.encode_to_vec(),
    );
    let raw = br#"{"ok":{"messages":[],"attributes":[],"events":[],"data":"AQI="}}"#;
    state.0.insert(
        ("wasm".into(), [&[3][..], &addr, b"r"].concat()),
        raw.to_vec(),
    );
    let header = ctypes::Header {
        height: 7,
        chain_id: "osmosis-1".to_owned(),
        time: ctypes::Time::from_unix(1_798_380_001, 34),
        ..Default::default()
    };
    let mut vm = Runtime::new(temp.path(), &header)?;
    let info = MessageInfo {
        sender: Addr::unchecked(contract),
        funds: vec![],
    };
    let (changes, response) = vm.dispatch(&state, 0, contract, Some(info), b"{}")?;
    assert_eq!(response.data.context("missing reply")?.as_slice(), [1, 2]);
    let key = [&[3][..], &addr, b"k"].concat();
    assert_eq!(changes.iter().count(), 1);
    assert_eq!(state.get("wasm", &key)?, None);
    let candidate = changes.overlay(&state);
    assert_eq!(candidate.get("wasm", &key)?, Some(b"r".to_vec()));
    assert_eq!(candidate.get("wasm", b"k")?, None);
    Ok(())
}

#[test]
fn bank_query_reads_a_legacy_coin_with_the_denom_from_the_key() -> Result<()> {
    let owner = "osmo1terperqs85x46axyye3k533894m8ute577tnju";
    let mut state = State::default();
    let key = [&[2, 20][..], &address(owner)?, b"uosmo"].concat();
    state
        .0
        .insert(("bank".into(), key), b"\x0a\x04coin\x12\x041000".to_vec());
    let mut host = Host::new(&state, &[0x55; 32], false);
    let request = serde_json::json!({"bank":{"balance":{"address":owner, "denom":"uosmo"}}});
    let response = host.query(&serde_json::to_vec(&request)?)?;
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) = response else {
        bail!("bank query failed")
    };
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&value)?,
        serde_json::json!({"amount":{"denom":"uosmo","amount":"1000"}})
    );
    Ok(())
}

#[test]
fn bank_and_stargate_supply_return_the_same_go_coin_bytes() -> Result<()> {
    let mut state = State::default();
    state.0.insert(
        ("bank".into(), b"\x00uosmo".to_vec()),
        b"845203111893063".to_vec(),
    );
    let mut host = Host::new(&state, &[0x55; 32], false);
    for request in [
        &br#"{"bank":{"supply":{"denom":"uosmo"}}}"#[..],
        // Base64 of the protobuf string field containing uosmo.
        &br#"{"stargate":{"path":"/cosmos.bank.v1beta1.Query/SupplyOf","data":"CgV1b3Ntbw=="}}"#[..],
    ] {
        let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) =
            host.query(request)?
        else {
            bail!("supply query failed")
        };
        assert_eq!(
            value.as_slice(),
            br#"{"amount":{"denom":"uosmo","amount":"845203111893063"}}"#
        );
    }
    assert!(
        host.query(br#"{"stargate":{"path":"/cosmos.bank.v1beta1.Query/SupplyOf","data":"CgU="}}"#)
            .is_err()
    );
    assert!(
        host.query(
            br#"{"stargate":{"path":"/cosmos.bank.v1beta1.Query/Balance","data":"CgV1b3Ntbw=="}}"#
        )
        .is_err()
    );
    Ok(())
}
