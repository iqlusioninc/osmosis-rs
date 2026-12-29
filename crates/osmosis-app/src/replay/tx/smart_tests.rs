//! Verified owner registration and delegated swaps with a complete authenticator.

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
    // Store the sudo request under its initial (a, t, c, o) and read the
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
    for byte in b"budp" {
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

#[test]
fn owner_registers_an_all_of_with_authenticated_keeper_state() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/register-79257884.json"
    ))?);
    let hash = hex::decode("EB86ED074094DFEBCE887E01986B368B2699FAC0464EED7BB174D1513F3A1F5F")?;
    let mut follower = Follower::for_replay(&rpc, 79_257_884, &hash, Config::default())?;
    let now = Time::from_unix(1_798_383_660, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &block.header)?;
    let contract = recording_contract(dir.path())?;
    let parent = contract.overlay(&before);
    let mut writes = Changes::default();
    let admission = authenticate_at(&parent, block, 0, &mut writes, Some(&mut vm))?;
    assert!(admission.hooks.is_none());
    let staged = writes.overlay(&parent);
    let mut tx = admission.tx;
    let mut reject = Changes::default();
    reject.set("wasm", key(b'p')?, br#"{"error":"denied"}"#.to_vec());
    let error = crate::replay::run_messages(
        &reject.overlay(&staged),
        &block.header,
        &tx,
        Some(&mut vm),
        0,
    )
    .err()
    .context("accepted denied registration")?;
    assert!(format!("{error:#}").contains("denied"), "{error:#}");
    let record = format!("[2]|{}|611200|", tx.sender).into_bytes();
    assert!(staged.get("smartaccount", &record)?.is_none());
    for (store, key, value) in [
        (
            "params",
            b"smartaccount/IsSmartAccountActive".to_vec(),
            b"false".to_vec(),
        ),
        ("smartaccount", record.clone(), vec![1]),
        ("smartaccount", b"[1]|".to_vec(), u64::MAX.encode_to_vec()),
    ] {
        let mut invalid = Changes::default();
        invalid.set(store, key, value);
        assert!(
            crate::replay::run_messages(
                &invalid.overlay(&staged),
                &block.header,
                &tx,
                Some(&mut vm),
                0
            )
            .is_err()
        );
    }
    let delivery = crate::replay::run_messages(&staged, &block.header, &tx, Some(&mut vm), 0)?;
    let transition = crate::replay::Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(next.previous_results())?;
    let final_state = transition.changes.overlay(&staged);
    for (store, key) in [
        ("smartaccount", b"[1]|".to_vec()),
        ("smartaccount", record),
        ("acc", auth::account_key(&tx.address)),
        (
            "bank",
            [balances::prefix(&tx.address)?, b"uosmo".to_vec()].concat(),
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
        assert_eq!(read(&final_state, store, &key)?, read(&after, store, &key)?);
    }
    assert_eq!(
        read(&final_state, "smartaccount", b"[1]|")?,
        611_201u64.encode_to_vec()
    );
    let hook: serde_json::Value =
        serde_json::from_slice(&read(&final_state, "wasm", &key(b'o')?)?)?;
    assert_eq!(
        hook,
        serde_json::json!({"on_authenticator_added":{
            "account":tx.sender, "authenticator_id":"611200.1",
            "authenticator_params":"eyJsaW1pdCI6IjUwMDAwMDAwMDAiLCJyZXNldF9wZXJpb2QiOiJkYXkiLCJ0aW1lX2xpbWl0Ijp7ImVuZCI6IjE3OTg5ODcyNjcwMDAwMDAwMDAifX0="
        }})
    );
    tx.sender = CONTRACT.to_owned();
    assert!(crate::replay::run_messages(&staged, &block.header, &tx, Some(&mut vm), 0).is_err());
    let mut tampered: Raw = decode(&block.data.txs[0].0)?;
    // Changing one byte of the configuration must change the signed
    // Amino document even when the envelope and account are intact.
    let mut body: Body = decode(&tampered.body)?;
    let data = &mut body.messages[0].value;
    let end = data.last_mut().context("empty registration")?;
    *end ^= 1;
    tampered.body = body.encode_to_vec();
    let mut writes = Changes::default();
    let err = authenticate(
        &parent,
        &block.header,
        &tampered.encode_to_vec(),
        1,
        &mut writes,
    )
    .err()
    .context("accepted a modified signed registration")?;
    assert!(
        err.to_string().contains("invalid legacy Amino signature"),
        "{err:#}"
    );
    assert_eq!(writes.iter().count(), 0);
    Ok(())
}

#[test]
fn owner_rotates_a_contract_authenticator_after_a_swap() -> Result<()> {
    use crate::replay::{Responses, run_messages};

    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/register-79259561.json"
    ))?);
    let hash = hex::decode("462B1C522A30D57D7E826E0E53CA3799220BE2F14F43FFFB0D7B11C1E1BD5B64")?;
    let mut follower = Follower::for_replay(&rpc, 79_259_561, &hash, Config::default())?;
    let now = Time::from_unix(1_798_384_000, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &block.header)?;
    let contract = recording_contract(dir.path())?;
    let parent = contract.overlay(&before);
    let mut writes = Changes::default();
    let admission = authenticate_at(&parent, block, 0, &mut writes, Some(&mut vm))?;
    assert!(admission.hooks.is_none());
    let staged = writes.overlay(&parent);
    let mut tx = admission.tx;
    assert_eq!(tx.messages.len(), 3);

    // Verify the complete signed transaction, then exercise the two
    // authenticator messages independently of the preceding swap.
    let swap = tx.messages.remove(0);
    assert!(swap.type_url.ends_with(".MsgSplitRouteSwapExactAmountIn"));
    let old = format!("[2]|{}|602722|", tx.sender).into_bytes();
    let new = format!("[2]|{}|611201|", tx.sender).into_bytes();
    let mut reject = Changes::default();
    reject.set("wasm", key(b'p')?, br#"{"error":"denied"}"#.to_vec());
    let error = run_messages(
        &reject.overlay(&staged),
        &block.header,
        &tx,
        Some(&mut vm),
        0,
    )
    .err()
    .context("accepted denied removal")?;
    assert!(format!("{error:#}").contains("denied"), "{error:#}");
    assert!(staged.get("smartaccount", &old)?.is_some());
    assert!(staged.get("smartaccount", &new)?.is_none());

    let add = tx.messages.pop().context("missing addition")?;
    let removal = run_messages(&staged, &block.header, &tx, Some(&mut vm), 0)?;
    let removed = removal.changes.overlay(&staged);
    assert!(removed.get("smartaccount", &old)?.is_none());
    assert_eq!(
        read(&removed, "smartaccount", b"[1]|")?,
        611_201u64.encode_to_vec()
    );
    let hook: serde_json::Value = serde_json::from_slice(&read(&removed, "wasm", &key(b'o')?)?)?;
    assert_eq!(
        hook,
        serde_json::json!({"on_authenticator_removed":{
            "account":tx.sender, "authenticator_id":"602722.1",
            "authenticator_params":"eyJsaW1pdCI6IjUwMDAwMDAwMDAiLCJyZXNldF9wZXJpb2QiOiJkYXkiLCJ0aW1lX2xpbWl0Ijp7ImVuZCI6IjE3OTE3MDQ0MzIwMDAwMDAwMDAifX0="
        }})
    );
    assert!(run_messages(&removed, &block.header, &tx, Some(&mut vm), 0).is_err());

    tx.messages.push(add);
    let rotation = run_messages(&staged, &block.header, &tx, Some(&mut vm), 0)?;
    let state = rotation.changes.overlay(&staged);
    for item in [b"[1]|".to_vec(), old, new] {
        assert_eq!(
            state.get("smartaccount", &item)?,
            after.get("smartaccount", &item)?
        );
    }
    let result = next.previous_results().first().context("missing result")?;
    assert_eq!(rotation.receipt.code, result.code);
    assert_eq!(rotation.receipt.gas_wanted, result.gas_wanted);
    let expected: Responses = decode(&result.data)?;
    let observed: Responses = decode(&rotation.receipt.data)?;
    assert_eq!(expected.responses.len(), 3);
    assert_eq!(observed.responses, expected.responses[1..]);
    tx.sender = CONTRACT.into();
    assert!(run_messages(&staged, &block.header, &tx, Some(&mut vm), 0).is_err());
    Ok(())
}

// This signed split route spends the same token in the swap and the fee.
// Only the non-native collector's balance is final immediately after ante.
#[test]
fn registered_ibc_fee_reaches_the_collector_and_both_kept_hooks() -> Result<()> {
    const DENOM: &str = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2";
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/smart-fee-79269755.json"
    ))?);
    let anchor = hex::decode("C6EE2CE028A0E2F31284FD17CFF150E233CCABE25499B1F4C9AE3A53E29E14C9")?;
    let mut follower = Follower::new(&rpc, 79_269_755, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_395_000, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &block.header)?;
    let contract = recording_contract(dir.path())?;
    let parent = contract.overlay(&before);
    let mut removed = Changes::default();
    removed.remove(
        "txfees",
        [b"fee_tokens".as_slice(), DENOM.as_bytes()].concat(),
    );
    let mut writes = Changes::default();
    assert!(
        authenticate_at(
            &removed.overlay(&parent),
            block,
            0,
            &mut writes,
            Some(&mut vm)
        )
        .is_err()
    );
    assert_eq!(writes.iter().count(), 0);
    let admission = authenticate_at(&parent, block, 0, &mut writes, Some(&mut vm))?;
    let owner = &admission.tx.address;
    let staged = writes.overlay(&parent);
    let balance_key = |who: &[u8]| -> Result<_> {
        Ok([balances::prefix(who)?, DENOM.as_bytes().to_vec()].concat())
    };
    let collector = balance_key(&balances::module("non_native_fee_collector"))?;
    assert_eq!(
        read(&staged, "bank", &collector)?,
        read(&after, "bank", &collector)?
    );
    let account = auth::account_key(owner);
    assert_eq!(
        read(&staged, "acc", &account)?,
        read(&after, "acc", &account)?
    );
    let balance = balance_key(owner)?;
    let original = balances::stored_amount(&read(&before, "bank", &balance)?)?;
    let paid = balances::stored_amount(&read(&staged, "bank", &balance)?)?;
    assert_eq!(original.checked_sub(&paid)?.to_string(), "2240");
    let tracked: serde_json::Value = serde_json::from_slice(&read(&staged, "wasm", &key(b't')?)?)?;
    let msg = &tracked["track"];
    assert_eq!(msg["authenticator_id"], "611205.1");
    assert_eq!(msg["fee_payer"], admission.tx.sender);
    assert_eq!(msg["fee"][0]["amount"], "2240");
    assert_eq!(msg["fee"][0]["denom"], DENOM);
    let hooks = admission.hooks.context("missing confirmation")?;
    let final_writes = hooks.confirm(&mut vm, &staged, 0)?;
    let confirmed: serde_json::Value =
        serde_json::from_slice(&read(&final_writes.overlay(&staged), "wasm", &key(b'c')?)?)?;
    assert_eq!(confirmed["confirm_execution"], *msg);
    Ok(())
}
