mod custom;
mod liquidity;
mod scan;
mod supply;

use std::collections::BTreeMap;

use cosmwasm_std::{Addr, Order};
use osmosis_state::Neighbors;

use super::*;
use anyhow::bail;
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
const CONTRACT: &str = include_str!("../../tests/fixtures/abi.wat");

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
    assert!(matches!(
        host.query(br#"{"custom":{}}"#)?,
        cosmwasm_std::SystemResult::Err(cosmwasm_std::SystemError::UnsupportedRequest { kind })
            if kind == "unknown osmosis query variant"
    ));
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
fn bank_and_stargate_supply_agree_without_an_offset() -> Result<()> {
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

// The outer ABI v8 query reads a request from its own store and forwards
// the inner ContractResult, stripping the SystemResult {"ok":...} wrapper.
#[test]
fn nested_queries_use_the_target_code_and_stop_at_the_depth_limit() -> Result<()> {
    let proxy = CONTRACT
        .replace("(memory (export", r#"(import "env" "query_chain" (func $chain (param i32) (result i32)))
    (memory (export"#)
        .replace("(call $read (i32.const 16))", r#"
        (local $p i32)
        (local.set $p (call $chain (call $read (i32.const 16))))
        (i32.store (local.get $p) (i32.add (i32.load (local.get $p)) (i32.const 6)))
        (i32.store offset=8 (local.get $p) (i32.sub (i32.load offset=8 (local.get $p)) (i32.const 7)))
        (i32.store offset=4 (local.get $p) (i32.load offset=8 (local.get $p)))
        (local.get $p)"#);
    let outer = "osmo1zacxlu90sl6j2zf90uctpddhfmux84ryrw794ywnlcwx2zeh5a4q67qtc9";
    let inner = "osmo12f3qn6lgeqmwt8g09mkaa0s8t7lsme8k284ddwrqv5he4g5uuxyswn0sn7";
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("wasm");
    std::fs::create_dir(&dir)?;
    let mut state = State::default();
    for (code_id, owner, text) in [(1u64, outer, proxy.as_str()), (2, inner, CONTRACT)] {
        let bin = wat::parse_str(text)?;
        let checksum = Sha256::digest(&bin).to_vec();
        std::fs::write(dir.join(hex::encode(&checksum)), bin)?;
        state.0.insert(
            ("wasm".into(), [&[2][..], &address(owner)?].concat()),
            Contract { code_id }.encode_to_vec(),
        );
        state.0.insert(
            ("wasm".into(), [&[1][..], &code_id.to_be_bytes()].concat()),
            Code { checksum }.encode_to_vec(),
        );
    }
    let nested = |target: &str| {
        serde_json::to_vec(&serde_json::json!({
            "wasm":{"smart":{"contract_addr":target, "msg":"e30="}}
        }))
    };
    let key = |owner: &str| -> Result<Vec<u8>> { Ok([&[3][..], &address(owner)?, b"k"].concat()) };
    state.0.insert(("wasm".into(), key(outer)?), nested(inner)?);
    state.0.insert(
        ("wasm".into(), key(inner)?),
        br#"{"ok":"eyJ2YWx1ZSI6N30="}"#.to_vec(),
    );
    let header = ctypes::Header {
        height: 7,
        chain_id: "osmosis-1".to_owned(),
        time: ctypes::Time::from_unix(1_798_380_001, 34),
        ..Default::default()
    };
    let mut vm = Runtime::new(temp.path(), &header)?;
    let data = vm.query(&state, Some(4), outer, b"{}")?;
    assert_eq!(data, br#"{"value":7}"#);
    let mut writes = osmosis_state::Changes::default();
    // The same Wasm proxy forwards both kinds of contract reply.
    // A host error here would prevent the proxy from returning a result.
    writes.set(
        "wasm",
        key(outer)?,
        br#"{"custom":{"denom_admin":{"subdenom":"missing"}}}"#.to_vec(),
    );
    let response = vm.query(&writes.overlay(&state), Some(4), outer, b"{}")?;
    assert_eq!(response, br#"{"admin":""}"#);
    writes.set(
        "wasm",
        key(outer)?,
        br#"{"custom":{"full_denom":{"creator_addr":"invalid"}}}"#.to_vec(),
    );
    assert_eq!(
        vm.query_result(&writes.overlay(&state), 4, outer, b"{}")?,
        cosmwasm_std::ContractResult::Err("codespace: undefined, code: 1".into())
    );
    writes.set("wasm", key(outer)?, nested(outer)?);
    let recursive = vm
        .query(&writes.overlay(&state), Some(4), outer, b"{}")
        .err()
        .context("recursive query succeeded")?;
    assert!(
        format!("{recursive:#}").contains("smart query depth"),
        "{recursive:#}"
    );
    Ok(())
}

#[test]
fn suspended_hosts_share_the_same_block_byte_budget() -> Result<()> {
    let state = State::default();
    let shared = std::rc::Rc::new(std::cell::Cell::new(8));
    let mut parent = Host::new(&state, &[1; 32], true);
    parent.shared_bytes = Some(shared.clone());
    parent.charge(3)?;
    let mut child = Host::new(&state, &[2; 32], false);
    child.shared_bytes = Some(shared.clone());
    child.charge(5)?;
    assert_eq!(shared.get(), 0);
    assert!(parent.charge(1).is_err());
    assert!(child.charge(1).is_err());
    Ok(())
}

#[test]
fn pool_query_matches_the_v33_json_codec() -> Result<()> {
    // Pool 1221 at height 79,256,258. The expected bytes come from
    // ProtoCodec.MarshalJSON(PoolResponse) with the CL model registered.
    let mut state = State::default();
    state
        .0
        .insert(("poolmanager".into(), b"\x021221".to_vec()), vec![8, 2]);
    state.0.insert(
        ("concentratedliquidity".into(), b"\x031221".to_vec()),
        hex::decode(include_str!("../../tests/fixtures/pool-1221.hex").trim())?,
    );
    let mut host = Host::new(&state, &[1; 32], false);
    let query = br#"{"stargate":{"path":"/osmosis.poolmanager.v1beta1.Query/Pool","data":"CMUJ"}}"#;
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) =
        host.query(query)?
    else {
        bail!("pool query failed")
    };
    assert_eq!(
        std::str::from_utf8(&value)?,
        include_str!("../../tests/fixtures/pool-1221.json").trim()
    );
    state
        .0
        .insert(("poolmanager".into(), b"\x021221".to_vec()), vec![8, 1]);
    let mut host = Host::new(&state, &[1; 32], false);
    assert!(host.query(query).is_err());
    Ok(())
}

#[test]
fn contract_pool_responses_for_both_gamm_models_match_go() -> Result<()> {
    let mut state = State::default();
    for (id, raw, want, request) in [
        (
            1u64,
            include_str!("../../tests/fixtures/pool-1.hex"),
            include_str!("../../tests/fixtures/pool-1.json"),
            &[8, 1][..],
        ),
        (
            3700,
            include_str!("../../tests/fixtures/pool-3700.hex"),
            include_str!("../../tests/fixtures/pool-3700.json"),
            &[8, 0xf4, 0x1c][..],
        ),
    ] {
        state.0.insert(
            ("gamm".into(), [&[2][..], &id.to_be_bytes()].concat()),
            hex::decode(raw.trim())?,
        );
        let response = crate::pools::stargate_pool(&state, request)?;
        assert_eq!(std::str::from_utf8(&response)?, want.trim());
    }
    Ok(())
}

// Native estimates and authenticated state are recorded at the same
// height. The v33 Go encoder supplies the protobuf requests and JSON.
#[test]
fn stargate_quote_wire_matches_go_in_both_directions() -> Result<()> {
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};

    let mut rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/osmosis-79256000.json"
    ))?);
    for extra in [
        include_str!("../../../osmosis-verify/tests/fixtures/gamm-79256000.json"),
        include_str!("../../../osmosis-verify/tests/fixtures/routes-79256000.json"),
    ] {
        rpc.0.extend(serde_json::from_str::<
            serde_json::Map<String, serde_json::Value>,
        >(extra)?);
    }
    let hash = hex::decode("D49153E2734C40806855958E4AD94D1D2E9863355794B268CBF12BF42BA3E8EA")?;
    let mut follower = Follower::new(&rpc, 79_256_000, &hash, Config::default())?;
    let verified = follower.advance(&rpc, ctypes::Time::from_unix(1_798_380_900, 0))?;
    let state = osmosis_verify::state::State::new(&rpc, &verified);
    let mut host = Host::new(&state, &[1; 32], false);
    #[derive(serde::Deserialize)]
    struct Case {
        method: String,
        request: String,
        response: String,
    }
    let cases: Vec<Case> =
        serde_json::from_str(include_str!("../../tests/fixtures/quote-queries.json"))?;
    assert_eq!(cases.len(), 12);
    assert_eq!(
        cases.iter().filter(|c| c.method.ends_with("Out")).count(),
        6
    );
    for case in cases {
        let path = format!("/osmosis.poolmanager.v1beta1.Query/{}", case.method);
        let query =
            serde_json::to_vec(&serde_json::json!({"stargate":{"path":path,"data":case.request}}))?;
        let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(result)) =
            host.query(&query)?
        else {
            bail!("quote failed for {path}")
        };
        assert_eq!(result.as_slice(), case.response.as_bytes());
    }
    for bytes in [Vec::new(), vec![0u8; 2049]] {
        let query = serde_json::to_vec(&serde_json::json!({"stargate":{
            "path":"/osmosis.poolmanager.v1beta1.Query/EstimateSwapExactAmountOut",
            "data":cosmwasm_std::Binary::from(bytes),
        }}))?;
        assert!(host.query(&query).is_err());
    }
    Ok(())
}

#[test]
fn recorded_two_hop_stargate_quote_matches_go() -> Result<()> {
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/twap-79256258.json"
    ))?);
    let hash = hex::decode("0DDF47B528D47F82E9BA103A8C201423238BE8443A52438CE6EFEBD0230B2CB1")?;
    let mut follower = Follower::new(&rpc, 79_256_258, &hash, Config::default())?;
    let verified = follower.advance(&rpc, ctypes::Time::from_unix(1_798_381_400, 0))?;
    let state = osmosis_verify::state::State::new(&rpc, &verified);
    let mut host = Host::new(&state, &[1; 32], false);
    // The recording has no empty-valued Balancer module-route proof.
    // Pool 1 is identified by its typed, authenticated GAMM record.
    for (data, want) in [
        ("CAE=", include_str!("../../tests/fixtures/pool-1.json")),
        ("CMUJ", include_str!("../../tests/fixtures/pool-1221.json")),
    ] {
        let query = serde_json::json!({"stargate": {
            "path": "/osmosis.poolmanager.v1beta1.Query/Pool",
            "data": data,
        }});
        let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) =
            host.query(&serde_json::to_vec(&query)?)?
        else {
            bail!("recorded pool query failed")
        };
        assert_eq!(value.as_slice(), want.trim().as_bytes());
    }
    // 3,333,333 units through CL pool 1221, then Balancer pool 1.
    let query = br#"{"stargate":{"path":"/osmosis.poolmanager.v1beta1.Query/EstimateSwapExactAmountIn","data":"GkszMzMzMzMzaWJjLzQ5OEEwNzUxQzc5OEEwRDlBMzg5QUEzNjkxMTIzREFEQTU3REFBNEZFMTY1RDVDNzU4OTQ1MDVCODc2QkE2RTQiCgjFCRIFdW9zbW8iSAgBEkRpYmMvMjczOTRGQjA5MkQyRUNDRDU2MTIzQzc0RjM2RTRDMUY5MjYwMDFDRUFEQTlDQTk3RUE2MjJCMjVGNDFFNUVCMg=="}}"#;
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) =
        host.query(query)?
    else {
        bail!("quote failed")
    };
    assert_eq!(value.as_slice(), br#"{"token_out_amount":"3480579"}"#);
    // The first leg must use the caller's pending state.
    host.changes.remove("poolmanager", b"\x021221".to_vec());
    assert!(host.query(query).is_err());
    Ok(())
}

#[cfg(all(feature = "wasm", not(feature = "safe-wasm")))]
#[test]
fn wasmd_accepts_uppercase_for_canonicalization_only() {
    use cosmwasm_vm::{BackendApi as _, BackendError, GasInfo};

    let raw = [0x4b; 20];
    let upper = "OSMO1FD95KJ6TFD95KJ6TFD95KJ6TFD95KJ6TYJVZM0";
    assert!(address(upper).is_err());
    assert_eq!(
        Api.addr_canonicalize(upper),
        (Ok(raw.to_vec()), GasInfo::with_cost(560_000))
    );
    assert_eq!(
        Api.addr_humanize(&raw),
        (Ok(upper.to_ascii_lowercase()), GasInfo::with_cost(700_000))
    );
    assert_eq!(
        Api.addr_validate(upper),
        (
            Err(BackendError::user_err("address not normalized")),
            GasInfo::with_cost(1_260_000)
        )
    );
    let (result, gas) = Api.addr_validate("");
    assert!(result.is_err());
    assert_eq!(gas, GasInfo::with_cost(1_260_000));
}

#[test]
fn wasmd_module_reloads_consume_the_block_compilation_budget() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let dir = temp.path().join("wasm");
    std::fs::create_dir(&dir)?;
    let header = ctypes::Header {
        height: 7,
        chain_id: "osmosis-1".to_owned(),
        time: ctypes::Time::from_unix(1_798_380_001, 34),
        ..Default::default()
    };
    let mut vm = Runtime::new(temp.path(), &header)?;
    let mut state = State::default();
    let contract = "osmo1terperqs85x46axyye3k533894m8ute577tnju";
    let addr = address(contract)?;
    state.0.insert(
        ("wasm".into(), [&[2][..], &addr].concat()),
        Contract { code_id: 1 }.encode_to_vec(),
    );
    state.0.insert(
        ("wasm".into(), [&[3][..], &addr, b"k"].concat()),
        br#"{"ok":"e30="}"#.to_vec(),
    );
    let bin = wat::parse_str(CONTRACT)?;
    // Cycle nine distinct checksums through eight resident slots. Each
    // module differs by the name of an empty Wasm custom section.
    for i in 0..=32u8 {
        let mut code = bin.clone();
        code.extend([0, 2, 1, b'a' + i % 9]);
        let checksum = Sha256::digest(&code).to_vec();
        std::fs::write(dir.join(hex::encode(&checksum)), code)?;
        state.0.insert(
            ("wasm".into(), [&[1][..], &1u64.to_be_bytes()].concat()),
            Code { checksum }.encode_to_vec(),
        );
        let result = vm.query(&state, Some(u32::from(i)), contract, b"{}");
        if i == 32 {
            let error = result.err().context("accepted one extra compilation")?;
            assert!(error.to_string().contains("compilation limit"));
        } else {
            assert_eq!(result?, b"{}");
            // Repeated hits must not cost an additional compilation.
            assert_eq!(
                vm.query(&state, Some(u32::from(i)), contract, b"{}")?,
                b"{}"
            );
        }
    }
    Ok(())
}

#[test]
fn cosmwasm_pool_query_matches_signed_state_and_v33_json() -> Result<()> {
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/cosmwasmpool-79257862.json"
    ))?);
    let hash = hex::decode("69EB813184683C07314443DD534A42C60B97FEC4685AA0AA1DBA0229FACACE30")?;
    let mut follower = Follower::new(&rpc, 79_257_862, &hash, Config::default())?;
    let verified = follower.advance(&rpc, ctypes::Time::from_unix(1_798_388_000, 0))?;
    let state = osmosis_verify::state::State::new(&rpc, &verified);
    let mut host = Host::new(&state, &[1; 32], false);
    // PoolRequest(3497), as requested by the trigger execution contract.
    let query = br#"{"stargate":{"path":"/osmosis.poolmanager.v1beta1.Query/Pool","data":"CKkb"}}"#;
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) =
        host.query(query)?
    else {
        bail!("missing contract pool response")
    };
    // ProtoCodec.MarshalJSON(PoolResponse) with x/cosmwasmpool registered.
    let expected = include_str!("../../tests/fixtures/pool-3497.json");
    assert_eq!(value.as_slice(), expected.trim().as_bytes());

    // The route alone is insufficient. Read the current pool record,
    // reject an ID mismatch and respect a deletion in the overlay.
    let key = [&[1][..], &3497_u64.to_be_bytes()].concat();
    let record = state.get("cosmwasmpool", &key)?.context("missing pool")?;
    let other_key = [&[1][..], &3498_u64.to_be_bytes()].concat();
    host.changes.set("cosmwasmpool", other_key, record);
    host.changes
        .set("poolmanager", b"\x023498".to_vec(), vec![8, 3]);
    host.changes
        .remove("gamm", [&[2][..], &3498_u64.to_be_bytes()].concat());
    let other = br#"{"stargate":{"path":"/osmosis.poolmanager.v1beta1.Query/Pool","data":"CKob"}}"#;
    assert!(host.query(other).is_err());
    host.changes.remove("cosmwasmpool", key);
    assert!(host.query(query).is_err());
    Ok(())
}

#[test]
fn all_delegations_matches_wasmd_on_six_proven_positions() -> Result<()> {
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/delegations-79258586.json"
    ))?);
    let hash = hex::decode("AF0EF1F8908B8A3B484ADC58B4822092B87C8C49993C7C6EEF6331DBF713F20C")?;
    let mut follower = Follower::new(&rpc, 79_258_586, &hash, Config::default())?;
    let verified = follower.advance(&rpc, ctypes::Time::from_unix(1_798_383_660, 0))?;
    let state = osmosis_verify::state::State::new(&rpc, &verified);
    let owner = "osmo1dv8wz09tckslr2wy5z86r46dxvegylhpt97r9yd6qc3kyc6tv42qa89dr9";
    let request = serde_json::to_vec(
        &serde_json::json!({"staking":{"all_delegations":{"delegator":owner}}}),
    )?;
    let mut host = Host::new(&state, &address(owner)?, false);
    let response = host.query(&request)?;
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) = response else {
        bail!("staking query failed")
    };
    let expected = include_str!("../../tests/fixtures/delegations-79258586.json");
    assert_eq!(value.as_slice(), expected.trim().as_bytes());
    // A missing validator for a live delegation must stop the query.
    let mut missing = osmosis_state::Changes::default();
    missing.remove(
        "staking",
        hex::decode("2114098375a6e0998b322bcda44557d15988fdacf800")?,
    );
    let base = missing.overlay(&state);
    let mut host = Host::new(&base, &address(owner)?, false);
    assert!(host.query(&request).is_err());
    Ok(())
}

// The receiving index has empty values. The proof backend must stop
// when a range borders one of those values. Model only this exact
// prefix here. Full database replay reads the committed index.
struct ReceivingIndex<'a> {
    state: &'a dyn OrderedStore,
    prefix: Vec<u8>,
    incoming: bool,
}

impl Store for ReceivingIndex<'_> {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.state.get(store, key)
    }
}

impl OrderedStore for ReceivingIndex<'_> {
    fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
        self.state.neighbors(store, key)
    }

    fn first_in_range(
        &self,
        store: &str,
        start: &[u8],
        end: &[u8],
        reverse: bool,
    ) -> Result<Option<osmosis_state::Leaf>> {
        assert_eq!(store, "staking");
        assert!(!reverse);
        assert_eq!(start, self.prefix);
        assert_eq!(Some(end.to_vec()), cosmos_sdk_store::prefix_end(start));
        let mut key = self.prefix.clone();
        key.push(20);
        key.extend_from_slice(&[4; 20]);
        Ok(self.incoming.then_some(osmosis_state::Leaf {
            key,
            value: Vec::new(),
        }))
    }
}

fn delegation_query(state: &dyn OrderedStore, query: &[u8]) -> Result<cosmwasm_std::Binary> {
    let mut host = Host::new(state, &[7; 32], true);
    host.height = Some(79_258_587);
    let response = host.query(query)?;
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) = response else {
        bail!("staking delegation query failed")
    };
    assert_eq!(host.changes.iter().count(), 0);
    Ok(value)
}

#[test]
fn single_delegation_matches_wasmd_and_go_rewards() -> Result<()> {
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};

    let mut rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/position-79258586.json"
    ))?);
    // The unproved Go answer is only an expectation. Remove it before
    // constructing the authenticated state used by the contract query.
    let path = rpc
        .0
        .keys()
        .find(|path| path.contains("Query/DelegationRewards"))
        .cloned()
        .context("missing recorded Go reward")?;
    let go = rpc.0.remove(&path).context("missing recorded Go reward")?;
    assert_eq!(go["response"]["height"], "79258586");
    let encoded = go["response"]["value"]
        .as_str()
        .context("missing Go response bytes")?;
    let wire = cosmwasm_std::Binary::from_base64(encoded)?;
    let reward: celestia_proto::cosmos::distribution::v1beta1::QueryDelegationRewardsResponse =
        crate::codec::decode(&wire)?;
    assert_eq!(reward.rewards.len(), 1);
    assert_eq!(reward.rewards[0].denom, "uosmo");
    assert_eq!(reward.rewards[0].amount, "4348558581305700000000");

    let hash = hex::decode("AF0EF1F8908B8A3B484ADC58B4822092B87C8C49993C7C6EEF6331DBF713F20C")?;
    let mut follower = Follower::new(&rpc, 79_258_586, &hash, Config::default())?;
    let verified = follower.advance(&rpc, ctypes::Time::from_unix(1_798_383_660, 0))?;
    let state = osmosis_verify::state::State::new(&rpc, &verified);
    let cases = include_str!("../../tests/fixtures/position-79258586.jsonl");
    assert_eq!(cases.lines().count(), 4);
    for line in cases.lines() {
        let (request, expected): (serde_json::Value, String) = serde_json::from_str(line)?;
        let query = serde_json::to_vec(&request)?;
        if expected == "{}" {
            assert_eq!(delegation_query(&state, &query)?.as_slice(), b"{}");
            continue;
        }
        let Err(err) = delegation_query(&state, &query) else {
            bail!("proof backend accepted empty index neighbors");
        };
        assert!(
            err.to_string()
                .contains("non-membership verification failed")
        );
        let lookup = &request["staking"]["delegation"];
        let owner = address(lookup["delegator"].as_str().context("owner")?)?;
        let validator =
            crate::replay::staking::operator(lookup["validator"].as_str().context("operator")?)?;
        let mut prefix = vec![0x36, 20];
        prefix.extend_from_slice(&validator);
        prefix.push(u8::try_from(owner.len())?);
        prefix.extend_from_slice(&owner);
        let mut view = ReceivingIndex {
            state: &state,
            prefix,
            incoming: false,
        };
        assert_eq!(
            delegation_query(&view, &query)?.as_slice(),
            expected.as_bytes()
        );
        view.incoming = true;
        let mut blocked: serde_json::Value = serde_json::from_str(&expected)?;
        blocked["delegation"]["can_redelegate"]["amount"] = serde_json::json!("0");
        let actual: serde_json::Value = serde_json::from_slice(&delegation_query(&view, &query)?)?;
        assert_eq!(actual, blocked);
    }
    Ok(())
}

#[test]
fn contract_storage_counts_prefixed_keys_and_stops_at_the_first_overrun() -> Result<()> {
    use cosmos_sdk_gas::TransactionGas;
    let state = State::default();
    let addr = [7u8; 32];
    let mut host = Host::new(&state, &addr, true);
    // Read a missing key and write it once. Both operations include
    // the store prefix and contract address, including on a cached read.
    let cost = 1_000 + 3 * 34 + 2_000 + 30 * (34 + 5);
    host.storage_meter = Some(TransactionGas::new(cost));
    assert!(host.get(b"k")?.is_none());
    host.set(b"k", Some(b"value".to_vec()))?;
    assert_eq!(
        host.storage_meter.as_ref().context("meter")?.consumed(),
        cost
    );
    assert!(
        host.get(b"k")
            .err()
            .context("expected read failure")?
            .is::<TransferOutOfGas>()
    );

    let mut host = Host::new(&state, &addr, true);
    host.storage_meter = Some(TransactionGas::new(2_000 + 30 * 34));
    assert!(
        host.set(b"k", Some(vec![1]))
            .err()
            .context("expected write failure")?
            .is::<TransferOutOfGas>()
    );
    assert_eq!(host.changes.iter().count(), 0);
    Ok(())
}

// Two legs of the route at 79,292,500 use the same contract in opposite
// directions. Pool registration and directional fees come from proofs.
// The read-only v33 EstimateSwapExactAmountOut returns 926103 on this pair.
#[test]
fn contract_output_query_prices_each_visit_in_reverse_order() -> Result<()> {
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};
    use serde_json::{Value, json};

    const A: &str = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4";
    const B: &str = "ibc/D189335C6E4A68B513C10AB227BF1C1D38C746766278BA3EEB4FB14124F1D858";
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/pool-1212-79292499.json"
    ))?);
    let hash = hex::decode("47447EB27F3A06831B84D31BD26C9D27B71973DD3C65DF0AF26C312914837D08")?;
    let mut follower = Follower::new(&rpc, 79_292_499, &hash, Config::default())?;
    let verified = follower.advance(&rpc, ctypes::Time::from_unix(1_798_412_250, 0))?;
    let state = osmosis_verify::state::State::new(&rpc, &verified);
    let query = br#"{"stargate":{"path":"/osmosis.poolmanager.v1beta1.Query/EstimateSwapExactAmountOut","data":"GkkIvAkSRGliYy80OThBMDc1MUM3OThBMEQ5QTM4OUFBMzY5MTEyM0RBREE1N0RBQTRGRTE2NUQ1Qzc1ODk0NTA1Qjg3NkJBNkU0GkkIvAkSRGliYy9EMTg5MzM1QzZFNEE2OEI1MTNDMTBBQjIyN0JGMUMxRDM4Qzc0Njc2NjI3OEJBM0VFQjRGQjE0MTI0RjFEODU4Iko5MjYxMDNpYmMvNDk4QTA3NTFDNzk4QTBEOUEzODlBQTM2OTExMjNEQURBNTdEQUE0RkUxNjVENUM3NTg5NDUwNUI4NzZCQTZFNA=="}}"#;

    // Supply the transmuter's responses without shipping its Wasm code.
    let mut calls = 0;
    let mut smart = |_: &dyn OrderedStore, address: &str, msg: &[u8]| -> Result<Vec<u8>> {
        assert_eq!(
            address,
            "osmo10c8y69yylnlwrhu32ralf08ekladhfknfqrjsy9yqc9ml8mlxpqq2sttzk"
        );
        let index = calls;
        calls += 1;
        let request: Value = serde_json::from_slice(msg)?;
        if index == 0 || index == 2 {
            assert_eq!(request, json!({"get_swap_fee":{}}));
            return Ok(br#"{"swap_fee":"0"}"#.to_vec());
        }
        let (input, output) = if index == 1 { (B, A) } else { (A, B) };
        assert_eq!(
            request,
            json!({"calc_in_amt_given_out":{
                "token_in_denom":input,"token_out":{"denom":output,"amount":"926103"},
                "swap_fee":"0.000000000000000000"
            }})
        );
        Ok(serde_json::to_vec(
            &json!({"token_in":{"denom":input,"amount":"926103"}}),
        )?)
    };
    let mut host = Host::new(&state, &[1; 32], false);
    assert!(host.query(query).is_err());
    host.smart = Some(&mut smart);
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) =
        host.query(query)?
    else {
        bail!("missing estimate")
    };
    assert_eq!(value.as_slice(), br#"{"token_in_amount":"926103"}"#);
    assert_eq!(calls, 4);
    Ok(())
}

#[test]
fn metered_balance_bills_the_raw_bank_leaf_even_for_legacy_coins() -> Result<()> {
    use cosmos_sdk_gas::TransactionGas;
    let owner = "osmo1terperqs85x46axyye3k533894m8ute577tnju";
    let key = [&[2, 20][..], &address(owner)?, b"uosmo"].concat();
    let request = serde_json::to_vec(
        &serde_json::json!({"bank":{"balance":{"address":owner,"denom":"uosmo"}}}),
    )?;
    for raw in [
        None,
        Some(&b"1000"[..]),
        Some(&b"\x0a\x04coin\x12\x041000"[..]),
    ] {
        let mut state = State::default();
        if let Some(value) = raw {
            state.0.insert(("bank".into(), key.clone()), value.to_vec());
        }
        let price = 1000 + 3 * u64::try_from(key.len() + raw.unwrap_or_default().len())?;
        let mut host = Host::new(&state, &[7; 32], true);
        host.storage_meter = Some(TransactionGas::new(price));
        let response = host.query(&request)?;
        assert!(matches!(
            response,
            cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(_))
        ));
        assert!(!host.unmetered_query);
        assert_eq!(
            host.storage_meter.as_ref().context("meter")?.consumed(),
            price
        );
        let error = host.query(&request).err().context("parent limit")?;
        assert!(error.is::<TransferOutOfGas>());
    }
    Ok(())
}
