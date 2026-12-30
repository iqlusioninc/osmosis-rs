//! A pool whose storage maps the exact query and sudo bytes to replies.
//! A missing key fails the call, so changing a denom or limit is visible.
mod listeners;

use super::super::*;
use super::ADAPTER;
use crate::pools::Hop;
use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
use cosmwasm_std::Binary;
use fees::Int;
use osmosis_state::{Neighbors, Store};
use serde_json::json;
use sha2::{Digest as _, Sha256};

const TRADER: &str = "osmo1terperqs85x46axyye3k533894m8ute577tnju";

struct Empty;

impl Store for Empty {
    fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

impl OrderedStore for Empty {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        bail!("unexpected ordered read")
    }
}

// Keep the keeper's field order in the WAT fixture. Constructing these
// keys through a JSON map would also accept the old sorted payload.
fn input_key(addr: &[u8], denom: &str, minimum: &str) -> Vec<u8> {
    let message = format!(
        r#"{{"swap_exact_amount_in":{{"sender":"{TRADER}","token_in":{{"denom":"{denom}","amount":"7"}},"token_out_denom":"uout","token_out_min_amount":"{minimum}","swap_fee":"0.012300000000000000"}}}}"#
    );
    let mut key = cosmos_sdk_store::wasmd::storage_prefix(addr);
    key.extend_from_slice(message.as_bytes());
    key
}

fn pool(dir: &std::path::Path) -> Result<Changes> {
    let wat = include_str!("../../../../tests/fixtures/abi.wat").replace(
        "(call $read (i32.const 16))",
        r#"(call $read (local.get 1)))
        (func (export "sudo") (param i32 i32) (result i32)
            (call $read (local.get 1))"#,
    );
    let bytes = wat::parse_str(wat)?;
    let digest = Sha256::digest(&bytes).to_vec();
    std::fs::create_dir(dir.join("wasm"))?;
    std::fs::write(dir.join("wasm").join(hex::encode(&digest)), bytes)?;
    let mut state = Changes::default();
    let addr = balances::address(ADAPTER)?;
    let user = balances::address(TRADER)?;
    let contract = Pool {
        address: ADAPTER.into(),
        pool_id: 9,
        code_id: 4,
        ..Pool::default()
    };
    let module = ModuleAccount {
        base_account: Some(BaseAccount {
            address: ADAPTER.into(),
            ..Default::default()
        }),
        name: ADAPTER.into(),
        permissions: vec![],
    };
    let account = BaseAccount {
        address: TRADER.into(),
        ..Default::default()
    };
    for (address, value) in [
        (&addr, celestia_proto::Any::pack(&module)),
        (&user, celestia_proto::Any::pack(&account)),
    ] {
        state.set(
            "acc",
            cosmos_sdk_store::auth::account_key(address),
            value.encode_to_vec(),
        );
    }
    state.set(
        "cosmwasmpool",
        [&[1][..], &9u64.to_be_bytes()].concat(),
        contract.encode_to_vec(),
    );
    state.set("poolmanager", b"\x029".to_vec(), vec![8, 3]);
    state.set(
        "params",
        b"poolmanager/DefaultTakerFee".to_vec(),
        br#""0.100000000000000000""#.to_vec(),
    );
    state.set("wasm", [&[2][..], &addr].concat(), 4u64.encode_to_vec());
    state.set(
        "wasm",
        [&[1][..], &4u64.to_be_bytes()].concat(),
        digest.encode_to_vec(),
    );
    state.set(
        "bank",
        [balances::prefix(&user)?, b"ucash".to_vec()].concat(),
        b"20".to_vec(),
    );
    state.set(
        "bank",
        [balances::prefix(&addr)?, b"uout".to_vec()].concat(),
        b"5".to_vec(),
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
    let mut reply = |request: serde_json::Value, response: serde_json::Value| -> Result<()> {
        let key = [&[3][..], &addr, &serde_json::to_vec(&request)?].concat();
        state.set("wasm", key, serde_json::to_vec(&response)?);
        Ok(())
    };
    let ok = |value: serde_json::Value| json!({"ok":Binary::from(value.to_string().into_bytes())});
    // Pool 3525 returns a bare boolean for is_active. The v33 keeper
    // never asks the contract that question, so leave the key absent.
    reply(json!({"get_swap_fee":{}}), ok(json!({"swap_fee":"0.0123"})))?;
    let output = json!({"denom":"uout","amount":"3"});
    reply(
        json!({"calc_in_amt_given_out":{
            "token_in_denom":"ucash","token_out":output,"swap_fee":"0.012300000000000000"
        }}),
        ok(json!({"token_in":{"denom":"ucash","amount":"7"}})),
    )?;
    let sudo = |maximum: &str| {
        json!({"swap_exact_amount_out":{
            "sender":TRADER, "token_in_denom":"ucash","token_out":output,
            "token_in_max_amount":maximum, "swap_fee":"0.012300000000000000"
        }})
    };
    for limit in ["6", "8"] {
        reply(sudo(limit), json!({"error":"swap rejected"}))?;
    }
    let response: cosmwasm_std::Response = cosmwasm_std::Response::new()
        .add_message(BankMsg::Send {
            to_address: TRADER.into(),
            amount: vec![Funds::new(3u128, "uout")],
        })
        .set_data(br#"{"token_in_amount":"7"}"#.as_slice());
    reply(sudo("7"), json!({"ok":response}))?;
    reply(sudo("12"), json!({"ok":response}))?;
    let input = json!({"denom":"ucash","amount":"7"});
    reply(
        json!({"calc_out_amt_given_in":{
            "token_in":input,"token_out_denom":"uout","swap_fee":"0.012300000000000000"
        }}),
        ok(json!({"token_out":output})),
    )?;
    for limit in ["3", "4"] {
        state.set(
            "wasm",
            input_key(&addr, "ucash", limit),
            serde_json::to_vec(&json!({"error":"swap rejected"}))?,
        );
    }
    let received: cosmwasm_std::Response = cosmwasm_std::Response::new()
        .add_message(BankMsg::Send {
            to_address: TRADER.into(),
            amount: vec![Funds::new(3u128, "uout")],
        })
        .set_data(br#"{"token_out_amount":"3"}"#.as_slice());
    state.set(
        "wasm",
        input_key(&addr, "uosmo", "2"),
        serde_json::to_vec(&json!({"ok":received}))?,
    );
    state.set(
        "bank",
        [balances::prefix(&user)?, b"uosmo".to_vec()].concat(),
        b"20".to_vec(),
    );
    state.set(
        "poolmanager",
        b"\x03|9|".to_vec(),
        b"\x0a\x0a\x0a\x05uosmo\x12\x015".to_vec(),
    );
    Ok(state)
}

// A contract pool debits both the fee and the net input before sudo.
// With twenty spendable units, the fee fits but the entire payment does not.
#[test]
fn insufficient_contract_input_rolls_back_direct_and_delegated_payments() -> Result<()> {
    use crate::replay::{Any, run_messages, tx};
    use celestia_proto::cosmos::authz::v1beta1::MsgExec;

    let dir = tempfile::tempdir()?;
    let mut fixture = pool(dir.path())?;
    fixture.set(
        "params",
        b"poolmanager/ReducedTakerFeeByWhitelist".to_vec(),
        b"[]".to_vec(),
    );
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let action = swaps::ExactIn {
        sender: TRADER.into(),
        routes: vec![swaps::Route {
            pool_id: 9,
            denom: "uout".into(),
        }],
        token_in: Coin {
            denom: "ucash".into(),
            amount: b"21".to_vec(),
        },
        minimum_output: b"1".to_vec(),
    };
    let direct = Any {
        type_url: swaps::EXACT_IN.into(),
        value: action.encode_to_vec(),
    };
    let exec = MsgExec {
        grantee: TRADER.into(),
        msgs: vec![celestia_proto::Any {
            type_url: direct.type_url.clone(),
            value: direct.value.clone(),
        }],
    };
    for message in [
        Any {
            type_url: crate::replay::contracts::EXEC.into(),
            value: exec.encode_to_vec(),
        },
        direct,
    ] {
        let tx = tx::Authenticated {
            sender: TRADER.into(),
            address: balances::address(TRADER)?,
            messages: vec![message],
            gas_wanted: 500_000,
        };
        let failed = run_messages(&fixture.overlay(&Empty), &header, &tx, Some(&mut vm), 0)?;
        assert_eq!(failed.receipt.code, 5);
        assert!(failed.changes.iter().next().is_none());
        assert!(failed.failed_cache.is_none());
        assert!(failed.touched.swaps.is_empty());
    }
    Ok(())
}

// Submessages can have their own reply handler. Only a confirmed shortfall
// in the outer transfer should become the transaction's SDK result.
#[test]
fn pool_payment_keeps_nested_and_missing_proof_errors_distinct() -> Result<()> {
    struct Missing;
    impl Store for Missing {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            anyhow::bail!("missing bank proof")
        }
    }
    let sender = balances::address(TRADER)?;
    let pool = balances::address(ADAPTER)?;
    let quote = fees::exact_in(&Int::from_u64(20), &fees::LegacyDec::from_str_go("0.1")?)?;
    assert_eq!(quote.fee, Int::from_u64(2));
    let pay = |depth| exact_in::pay_input(&Empty, &sender, &pool, "ucash", &quote, depth);
    let outer = pay(0).err().context("expected fee shortfall")?;
    assert!(outer.is::<UnpaidPoolInput>());
    let child = pay(1).err().context("expected nested debit failure")?;
    assert!(child.is::<balances::InsufficientBalance>());
    assert!(!child.is::<UnpaidPoolInput>());
    let proof = exact_in::pay_input(&Missing, &sender, &pool, "ucash", &quote, 0)
        .err()
        .context("expected missing bank proof")?;
    assert_eq!(proof.to_string(), "missing bank proof");
    assert!(!proof.is::<UnpaidPoolInput>());
    Ok(())
}

// The contract consumes the last seven units of input. Its swap
// succeeds, then poolmanager cannot collect the additional one-unit fee.
#[test]
fn output_fee_failure_reaches_delivery_through_contract_dispatch() -> Result<()> {
    use crate::replay::{Any, run_messages, tx};

    let dir = tempfile::tempdir()?;
    let mut fixture = pool(dir.path())?;
    let address = balances::address(TRADER)?;
    fixture.set(
        "bank",
        [balances::prefix(&address)?, b"ucash".to_vec()].concat(),
        b"7".to_vec(),
    );
    fixture.set(
        "params",
        b"poolmanager/ReducedTakerFeeByWhitelist".to_vec(),
        b"[]".to_vec(),
    );
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let msg = swaps::ExactOut {
        sender: TRADER.into(),
        routes: vec![swaps::Route {
            pool_id: 9,
            denom: "ucash".into(),
        }],
        maximum_input: b"7".to_vec(),
        token_out: Coin {
            denom: "uout".into(),
            amount: b"3".to_vec(),
        },
    };
    let tx = tx::Authenticated {
        sender: TRADER.into(),
        address,
        messages: vec![Any {
            type_url: swaps::EXACT_OUT.into(),
            value: msg.encode_to_vec(),
        }],
        gas_wanted: 500_000,
    };
    let failed = run_messages(&fixture.overlay(&Empty), &header, &tx, Some(&mut vm), 0)?;
    assert_eq!(failed.receipt.code, 5);
    assert!(failed.changes.iter().next().is_none());
    assert!(failed.failed_cache.is_none());
    assert!(failed.touched.swaps.is_empty());
    Ok(())
}

#[test]
fn charged_input_refund_and_rejection_come_from_the_pool() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fixture = pool(dir.path())?;
    let store = fixture.overlay(&Empty);
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut run = |max, split, writes: &mut Changes| {
        let mut activity = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&store, writes, &mut vm, 0, &header, &mut activity);
        let path = swaps::OutputPath {
            input: "ucash",
            specified: Int::from_u64(3),
            hops: vec![Hop {
                pool_id: 9,
                token_out: "uout".to_owned(),
            }],
        };
        dispatch.exact_out(
            TRADER,
            swaps::ContractOutput {
                paths: vec![path],
                maximum: Int::from_u64(max),
                split,
            },
        )
    };
    // Only an explicit rejection below the quoted requirement is a
    // replayable failure. No matching sudo reply exists for five.
    assert!(run(5, false, &mut Changes::default()).is_err());
    assert!(matches!(
        run(6, false, &mut Changes::default())?,
        SwapResult::Rejected
    ));
    assert!(run(8, false, &mut Changes::default()).is_err());
    // A one-path split with limit 12 passes the gross quote of 8
    // to sudo. Only the direct call below sends 12 and succeeds.
    let split = run(12, true, &mut Changes::default());
    assert!(split.is_err_and(|e| {
        e.to_string()
            .contains("contract swap failed: swap rejected")
    }));
    assert_eq!(
        balances::balance(&store, TRADER, "ucash")?,
        Int::from_u64(20)
    );
    let mut writes = Changes::default();
    let SwapResult::Data(data) = run(12, false, &mut writes)? else {
        bail!("swap rejected");
    };
    assert_eq!(data, b"8".to_vec().encode_to_vec());
    let after = writes.overlay(&store);
    assert_eq!(
        balances::balance(&after, TRADER, "ucash")?,
        Int::from_u64(12)
    );
    assert_eq!(balances::balance(&after, TRADER, "uout")?, Int::from_u64(3));
    assert_eq!(
        balances::balance(&after, ADAPTER, "ucash")?,
        Int::from_u64(7)
    );
    assert_eq!(
        balances::balance(&after, ADAPTER, "uout")?,
        Int::from_u64(2)
    );
    Ok(())
}

#[test]
fn input_below_minimum_needs_both_a_quote_and_a_contract_rejection() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut fixture = pool(dir.path())?;
    fixture.set(
        "params",
        b"poolmanager/DefaultTakerFee".to_vec(),
        br#""0.000000000000000000""#.to_vec(),
    );
    let store = fixture.overlay(&Empty);
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    for (min, expected) in [
        (3, None),
        (4, Some(swaps::MinimumOutput::Contract)),
        (5, None),
    ] {
        let mut writes = Changes::default();
        let mut activity = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&store, &mut writes, &mut vm, 0, &header, &mut activity);
        let hop = Hop {
            pool_id: 9,
            token_out: "uout".into(),
        };
        let token = Coin {
            denom: "ucash".into(),
            amount: b"7".to_vec(),
        };
        let error = dispatch
            .swap_input(TRADER, &hop, token, &Int::from_u64(min), 0)
            .err()
            .context("expected a rejected swap")?;
        // Three meets the minimum. Five has no sudo reply. Neither
        // result can certify a code 5 failure.
        assert_eq!(
            error.downcast_ref::<swaps::MinimumOutput>().copied(),
            expected,
            "{error:#}"
        );
        assert_eq!(writes.iter().count(), 0);
    }
    Ok(())
}

#[test]
fn exact_input_charges_the_fee_before_sudo_and_rolls_back_both_debits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fixture = pool(dir.path())?;
    let store = fixture.overlay(&Empty);
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut run = |denom: &str, min, writes: &mut Changes| {
        let mut activity = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&store, writes, &mut vm, 0, &header, &mut activity);
        let hop = Hop {
            pool_id: 9,
            token_out: "uout".into(),
        };
        // The only fixture entry takes seven units. Truncating 8 * 0.9
        // leaves one for the collector and seven for the contract.
        let token = Coin {
            denom: denom.into(),
            amount: b"8".to_vec(),
        };
        dispatch.swap_input(TRADER, &hop, token, &Int::from_u64(min), 0)
    };
    let mut writes = Changes::default();
    let rejected = run("ucash", 4, &mut writes)
        .err()
        .context("accepted a low quote")?;
    assert_eq!(
        rejected.downcast_ref::<swaps::MinimumOutput>(),
        Some(&swaps::MinimumOutput::Contract),
        "{rejected:#}"
    );
    assert_eq!(writes.iter().count(), 0);
    assert_eq!(
        run("uosmo", 2, &mut writes)?,
        (Int::from_u64(3), Int::from_u64(1))
    );
    let after = writes.overlay(&store);
    assert_eq!(
        balances::balance(&after, TRADER, "uosmo")?,
        Int::from_u64(12)
    );
    assert_eq!(
        balances::balance(&after, ADAPTER, "uosmo")?,
        Int::from_u64(7)
    );
    let collector = balances::prefix(&balances::module("taker_fee_collector"))?;
    assert_eq!(
        read(&after, "bank", &[collector, b"uosmo".to_vec()].concat())?,
        b"1"
    );
    assert_eq!(balances::balance(&after, TRADER, "uout")?, Int::from_u64(3));
    // The five units of prior volume increase by eight, not seven.
    assert_eq!(
        read(&after, "poolmanager", b"\x03|9|")?,
        b"\x0a\x0b\x0a\x05uosmo\x12\x0213"
    );
    Ok(())
}

#[test]
fn the_v33_pool_model_only_queries_the_spread_factor() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut state = pool(dir.path())?;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut check = |state: &Changes| {
        let mut activity = swaps::Activity::default();
        let mut writes = Changes::default();
        let store = state.overlay(&Empty);
        let mut dispatch = Dispatch::new(&store, &mut writes, &mut vm, 0, &header, &mut activity);
        let (pool, _) = dispatch.check_pool(9)?;
        dispatch.pool_spread(&pool.address).map(drop)
    };
    check(&state)?;
    let address = balances::address(ADAPTER)?;
    let key = [&[3][..], &address, br#"{"get_swap_fee":{}}"#].concat();
    for fee in ["0", "0.01", "0.000000000000000001"] {
        let value = Binary::from(serde_json::to_vec(&json!({"swap_fee":fee}))?);
        state.set(
            "wasm",
            key.clone(),
            serde_json::to_vec(&json!({"ok":value}))?,
        );
        check(&state)?;
    }
    for invalid in [
        json!({"swap_fee":"0.0000000000000000001"}),
        json!({"swap_fee":"no rate"}),
        json!({"swap_fee":0.01}),
        json!({}),
    ] {
        let value = Binary::from(serde_json::to_vec(&invalid)?);
        state.set(
            "wasm",
            key.clone(),
            serde_json::to_vec(&json!({"ok":value}))?,
        );
        assert!(check(&state).is_err());
    }
    state.remove("wasm", key);
    assert!(check(&state).is_err());
    Ok(())
}

// The Wasm swap payout at 79,259,256 created this account. Model only
// that leg in two payments to exercise the pending account and index.
#[test]
fn contract_payout_allocates_the_new_recipient_once() -> Result<()> {
    use celestia_proto::cosmos::bank::v1beta1::Params;
    use cosmos_sdk_store::{auth, bank};
    const NEXT: u64 = 4_735_540;
    const FROM: &str = "osmo10a3k4hvk37cc4hnxctw4p95fhscd2z6h2rmx0aukc6rm8u9qqx9smfsh7u";
    const TO: &str = "osmo1sx3d5efvxsvxmrjw4ajqjnxqrc9rjrq2s85mm4";
    let number = auth::next_number_key(crate::SDK_VERSION);
    let mut state = Changes::default();
    state.set("acc", number.to_vec(), NEXT.to_be_bytes().to_vec());
    state.set(
        "bank",
        bank::PARAMS.to_vec(),
        Params {
            default_send_enabled: true,
            ..Default::default()
        }
        .encode_to_vec(),
    );
    balances::adjust(
        &Empty,
        &mut state,
        &balances::address(FROM)?,
        "uosmo",
        &Int::from_u64(819_195_715),
    )?;
    let store = state.overlay(&Empty);
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 79_259_256,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut activity = swaps::Activity::default();
    let payment = |amount: u128| {
        CosmosMsg::Bank(BankMsg::Send {
            to_address: TO.into(),
            amount: vec![Funds::new(amount, "uosmo")],
        })
    };
    let mut collision = Changes::default();
    collision.set("acc", auth::number_key(NEXT), vec![0; 20]);
    let mut refused = Dispatch::new(&store, &mut collision, &mut vm, 0, &header, &mut activity);
    let err = refused
        .message(FROM, payment(819_195_715), 1)
        .err()
        .context("accepted an occupied account number")?;
    assert!(err.to_string().contains("already allocated"), "{err}");
    assert_eq!(collision.iter().count(), 1);
    let mut writes = Changes::default();
    let mut dispatch = Dispatch::new(&store, &mut writes, &mut vm, 0, &header, &mut activity);
    dispatch.message(FROM, payment(819_195_714), 1)?;
    dispatch.message(FROM, payment(1), 1)?;
    let after = writes.overlay(&store);
    let address = balances::address(TO)?;
    let recipient = BaseAccount {
        address: TO.into(),
        account_number: NEXT,
        ..Default::default()
    };
    assert_eq!(
        read(&after, "acc", &auth::account_key(&address))?,
        celestia_proto::Any::pack(&recipient).encode_to_vec()
    );
    assert_eq!(read(&after, "acc", &auth::number_key(NEXT))?, address);
    assert_eq!(read(&after, "acc", number)?, (NEXT + 1).to_be_bytes());
    assert_eq!(
        balances::balance(&after, TO, "uosmo")?,
        Int::from_u64(819_195_715)
    );
    assert_eq!(balances::balance(&after, FROM, "uosmo")?, Int::zero());
    Ok(())
}

#[test]
fn a_contract_send_debits_only_the_contract_and_obeys_bank_policy() -> Result<()> {
    use crate::replay::send::{MSG_SEND, Send};
    use cosmos_sdk_store::{bank, tokenfactory};

    let dir = tempfile::tempdir()?;
    let fixture = pool(dir.path())?;
    let store = fixture.overlay(&Empty);
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut dispatch = |sender: &str, writes: &mut Changes| {
        let mut activity = swaps::Activity::default();
        let mut dispatcher = Dispatch::new(&store, writes, &mut vm, 0, &header, &mut activity);
        let msg = Send {
            from: sender.into(),
            to: TRADER.into(),
            coins: vec![Coin {
                denom: "uout".into(),
                amount: b"3".to_vec(),
            }],
        };
        let message = CosmosMsg::Any(cosmwasm_std::AnyMsg {
            type_url: MSG_SEND.to_owned(),
            value: msg.encode_to_vec().into(),
        });
        dispatcher.message(ADAPTER, message, 1)
    };
    let mut writes = Changes::default();
    assert!(dispatch(TRADER, &mut writes).is_err());
    assert_eq!(writes.iter().count(), 0);
    for (name, key, value) in [
        (
            "bank",
            bank::denom_key(bank::SEND_ENABLED, b"uout"),
            false.encode_to_vec(),
        ),
        (
            tokenfactory::STORE,
            tokenfactory::before_send_hook_key("uout"),
            b"hook".to_vec(),
        ),
    ] {
        let mut denied = Changes::default();
        denied.set(name, key, value);
        assert!(dispatch(ADAPTER, &mut denied).is_err());
        assert_eq!(denied.iter().count(), 1);
    }
    dispatch(ADAPTER, &mut writes)?;
    let result = writes.overlay(&store);
    assert_eq!(
        crate::bank::balance(&result, ADAPTER, "uout")?,
        Int::from_u64(2)
    );
    assert_eq!(
        crate::bank::balance(&result, TRADER, "uout")?,
        Int::from_u64(3)
    );
    Ok(())
}

#[test]
fn sumtree_v2_verifies_a_rejection_with_its_own_query_schema() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut state = pool(dir.path())?;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let prefix = cosmos_sdk_store::wasmd::storage_prefix(&balances::address(ADAPTER)?);
    let key = |method: &str| -> Result<Vec<u8>> {
        let request = json!({(method):{
            "token_in":{"denom":"ucash","amount":"7"},
            "token_out_denom":"uout","swap_fee":"0.012300000000000000"
        }});
        Ok([prefix.as_slice(), &serde_json::to_vec(&request)?].concat())
    };
    state.remove("wasm", key("calc_out_amt_given_in")?);
    let data = Binary::from(br#"{"token_out":{"amount":"3","denom":"uout"}}"#.as_slice());
    state.set(
        "wasm",
        key("calc_out_amount_given_in")?,
        serde_json::to_vec(&json!({"ok":data}))?,
    );
    for (version, expected) in [
        ("1.0.0", None),
        ("2.0.0", Some(swaps::MinimumOutput::Contract)),
    ] {
        state.set(
            "wasm",
            [prefix.as_slice(), b"contract_info"].concat(),
            serde_json::to_vec(
                &json!({"version":version,"contract":"crates.io:sumtree-orderbook"}),
            )?,
        );
        let store = state.overlay(&Empty);
        let mut writes = Changes::default();
        let mut activity = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&store, &mut writes, &mut vm, 0, &header, &mut activity);
        let hop = Hop {
            pool_id: 9,
            token_out: "uout".into(),
        };
        let token = Coin {
            denom: "ucash".into(),
            amount: b"8".to_vec(),
        };
        let error = dispatch
            .swap_input(TRADER, &hop, token, &Int::from_u64(4), 0)
            .err()
            .context("expected rejection")?;
        assert_eq!(
            error.downcast_ref::<swaps::MinimumOutput>().copied(),
            expected,
            "{error:#}"
        );
        assert_eq!(writes.iter().count(), 0);
    }
    Ok(())
}

#[test]
#[expect(deprecated, reason = "wasmd v0.54 replies still include legacy data")]
fn bank_replies_report_only_the_dispatched_messages() -> Result<()> {
    use cosmos_sdk_store::bank;
    use cosmwasm_std::SubMsg;

    let dir = tempfile::tempdir()?;
    let fixture = pool(dir.path())?;
    let store = fixture.overlay(&Empty);
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut activity = swaps::Activity::default();
    let mut writes = Changes::default();
    let mut dispatch = Dispatch::new(&store, &mut writes, &mut vm, 0, &header, &mut activity);
    let sub = |amount| {
        SubMsg::reply_always(
            BankMsg::Send {
                to_address: TRADER.into(),
                amount,
            },
            77,
        )
        .with_payload(Binary::from(b"next"))
    };
    let send = || sub(vec![Funds::new(3u128, "uout")]);
    dispatch.events.start()?;
    let reply = dispatch
        .dispatch_child(ADAPTER, send(), 1)?
        .context("missing bank reply")?;
    assert_eq!(reply.id, 77);
    assert_eq!(reply.payload.as_slice(), b"next");
    assert_eq!(reply.gas_used, 0);
    let response = reply.result.into_result().map_err(anyhow::Error::msg)?;
    assert!(response.data.is_none());
    assert!(response.events.is_empty());
    assert_eq!(response.msg_responses.len(), 1);
    assert_eq!(
        response.msg_responses[0].type_url,
        "/cosmos.bank.v1beta1.MsgSendResponse"
    );
    assert!(response.msg_responses[0].value.is_empty());
    // The enclosing Wasm call still sees all three events on the SDK context.
    let events = dispatch.events.finish();
    assert_eq!(
        events.iter().map(|e| e.ty.as_str()).collect::<Vec<_>>(),
        ["coin_spent", "coin_received", "transfer"]
    );
    let empty = dispatch
        .dispatch_child(ADAPTER, sub(vec![]), 1)?
        .context("missing empty bank reply")?;
    let response = empty.result.into_result().map_err(anyhow::Error::msg)?;
    assert!(response.msg_responses.is_empty());
    assert!(response.data.is_none());
    assert!(response.events.is_empty());
    assert_eq!(
        balances::balance(&dispatch.changes.overlay(&store), TRADER, "uout")?,
        Int::from_u64(3)
    );
    dispatch.changes.set(
        "bank",
        bank::denom_key(bank::SEND_ENABLED, b"uout"),
        false.encode_to_vec(),
    );
    let denied = dispatch
        .dispatch_child(ADAPTER, send(), 1)
        .err()
        .context("disabled bank send")?;
    assert!(format!("{denied:#}").contains("sends disabled"));
    Ok(())
}

// Direct MsgExecuteContract calls may attach funds to a pool account.
// This path must not turn ordinary bank recipients into modules.
#[test]
fn direct_funds_reach_only_a_registered_pool_contract() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let fixture = pool(dir.path())?;
    let parent = fixture.overlay(&Empty);
    let addr = balances::address(ADAPTER)?;
    assert!(tx::existing_recipient(&parent, &addr).is_err());
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 79_263_104,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut run = |model: &Changes, writes: &mut Changes| -> Result<()> {
        let store = model.overlay(&parent);
        let mut activity = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&store, writes, &mut vm, 0, &header, &mut activity);
        dispatch.attach_funds(TRADER, ADAPTER, &[Funds::new(7u128, "ucash")])
    };
    let mut writes = Changes::default();
    run(&Changes::default(), &mut writes)?;
    let after = writes.overlay(&parent);
    assert_eq!(
        balances::balance(&after, TRADER, "ucash")?,
        Int::from_u64(13)
    );
    assert_eq!(
        balances::balance(&after, ADAPTER, "ucash")?,
        Int::from_u64(7)
    );
    assert!(writes.iter().all(|(name, _, _)| name == "bank"));

    let mut missing = Changes::default();
    missing.remove("wasm", cosmos_sdk_store::wasmd::contract_key(&addr));
    let mut rejected = Changes::default();
    assert!(run(&missing, &mut rejected).is_err());
    assert_eq!(rejected.iter().count(), 0);

    let mut privileged = Changes::default();
    let key = cosmos_sdk_store::auth::account_key(&addr);
    let wrapper: crate::replay::Any = decode(&read(&parent, "acc", &key)?)?;
    let mut module: ModuleAccount = decode(&wrapper.value)?;
    module.permissions.push("minter".into());
    privileged.set(
        "acc",
        key,
        celestia_proto::Any::pack(&module).encode_to_vec(),
    );
    assert!(run(&privileged, &mut rejected).is_err());
    assert_eq!(rejected.iter().count(), 0);
    Ok(())
}

#[test]
fn orderbook_liquidity_requires_matching_sudo_and_query_rejections() -> Result<()> {
    use crate::replay::{Any, Delivery};

    const EMPTY_BOOK: &str = "Orderbook ran out of liquidity during market order";
    let dir = tempfile::tempdir()?;
    let mut state = pool(dir.path())?;
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 1,
        time: ctypes::Time::from_unix(1_798_380_000, 0),
        ..Default::default()
    };
    let mut vm = Runtime::new(dir.path(), &header)?;
    let owner = balances::address(TRADER)?;
    let tx = tx::Authenticated {
        sender: TRADER.to_owned(),
        address: owner,
        messages: vec![Any {
            type_url: EXEC.to_owned(),
            value: vec![],
        }],
        gas_wanted: 1_828_500,
    };
    let prefix = cosmos_sdk_store::wasmd::storage_prefix(&balances::address(ADAPTER)?);
    let token = json!({"denom":"ucash","amount":"7"});
    let spread = "0.012300000000000000";
    let key = |request| -> Result<Vec<u8>> {
        Ok([prefix.as_slice(), &serde_json::to_vec(&request)?].concat())
    };
    let sudo = input_key(&balances::address(ADAPTER)?, "ucash", "4");
    let query = |name: &str| {
        key(json!({(name):{
            "token_in":token,"token_out_denom":"uout","swap_fee":spread,
        }}))
    };
    let reject = |msg: &str| serde_json::to_vec(&json!({"error":msg}));
    for (version, execution, quote, recognized) in [
        ("2.0.0", EMPTY_BOOK, Some(EMPTY_BOOK), true),
        ("2.0.0", "another error", Some(EMPTY_BOOK), false),
        ("2.0.0", EMPTY_BOOK, Some("another error"), false),
        ("2.0.0", "", Some(""), false),
        ("2.0.0", EMPTY_BOOK, None, false),
        ("1.0.0", EMPTY_BOOK, Some(EMPTY_BOOK), false),
    ] {
        state.set(
            "wasm",
            [prefix.as_slice(), b"contract_info"].concat(),
            serde_json::to_vec(
                &json!({"version":version,"contract":"crates.io:sumtree-orderbook"}),
            )?,
        );
        state.set("wasm", sudo.clone(), reject(execution)?);
        for method in ["calc_out_amount_given_in", "calc_out_amt_given_in"] {
            if let Some(reason) = quote {
                state.set("wasm", query(method)?, reject(reason)?);
            } else {
                state.remove("wasm", query(method)?);
            }
        }
        let store = state.overlay(&Empty);
        let mut writes = Changes::default();
        let mut activity = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&store, &mut writes, &mut vm, 0, &header, &mut activity);
        let hop = Hop {
            pool_id: 9,
            token_out: "uout".into(),
        };
        let input = Coin {
            denom: "ucash".into(),
            amount: b"8".to_vec(),
        };
        let error = dispatch
            .swap_input(TRADER, &hop, input, &Int::from_u64(4), 0)
            .err()
            .context("expected a rejected order")?;
        assert_eq!(writes.iter().count(), 0);
        assert!(!error.is::<swaps::MinimumOutput>());
        let result = Delivery::failed_execution(&tx, error.context("authorized swap"));
        if recognized {
            let failed = result?;
            assert_eq!(
                failed.receipt.code,
                cosmos_sdk_wasmd::errors::EXECUTE_FAILED
            );
            assert_eq!(failed.receipt.gas_wanted, tx.gas_wanted);
            assert!(failed.receipt.data.is_empty());
            assert!(failed.changes.iter().next().is_none());
            assert!(failed.failed_cache.is_none());
        } else {
            assert!(result.is_err(), "{version}: {execution:?} {quote:?}");
        }
    }
    Ok(())
}

#[test]
fn pool_meter_prices_the_first_bank_payout_with_the_selected_allowance() -> Result<()> {
    use crate::wasm::SudoGas;
    use cosmos_sdk_gas::TransactionGas;
    use cosmwasm_std::{BankMsg, Response, SubMsg};
    let dir = tempfile::tempdir()?;
    let fixture = pool(dir.path())?;
    let store = fixture.overlay(&Empty);
    let payout = |limit| {
        let mut sub = SubMsg::new(BankMsg::Send {
            to_address: TRADER.into(),
            amount: vec![Funds::new(3u128, "uout")],
        });
        sub.gas_limit = limit;
        sub
    };
    let price = |gas: &mut SudoGas, response: &mut Response| {
        exact_in::price_payout(gas, &store, ADAPTER, response)
    };
    let mut probe = SudoGas::new(TransactionGas::new(u64::MAX));
    price(
        &mut probe,
        &mut Response::new().add_submessage(payout(None)),
    )?;
    let cost = probe.meter.consumed();
    assert!(cost > 0);
    let bank = crate::replay::send::Send {
        from: ADAPTER.to_owned(),
        to: TRADER.to_owned(),
        coins: vec![Coin {
            denom: "uout".to_owned(),
            amount: b"3".to_vec(),
        }],
    };
    let mut encoded = SubMsg::new(CosmosMsg::Any(cosmwasm_std::AnyMsg {
        type_url: crate::replay::send::MSG_SEND.to_owned(),
        value: bank.encode_to_vec().into(),
    }));
    encoded.gas_limit = Some(cost);
    let mut response = Response::new().add_submessage(encoded);
    let mut meter = SudoGas::new(TransactionGas::new(cost + 1));
    assert!(price(&mut meter, &mut response)?);
    assert_eq!(meter.meter.consumed(), cost);
    assert!(response.messages[0].gas_limit.is_none());
    for cap in [0, cost - 1, cost, cost + 1, cost + 2] {
        let mut gas = SudoGas::new(TransactionGas::new(cost + 1));
        let mut response = Response::new()
            .add_submessage(payout(Some(cap)))
            .add_submessage(payout(Some(1)));
        let result = price(&mut gas, &mut response);
        if cap < cost {
            assert!(result.is_err());
            assert_eq!(response.messages[0].gas_limit, Some(cap));
        } else {
            assert!(!result?);
            assert!(response.messages[0].gas_limit.is_none());
        }
        assert_eq!(response.messages[1].gas_limit, Some(1));
        assert_eq!(gas.meter.consumed(), cap.min(cost));
        assert!(!gas.meter.is_past_limit());
    }
    // Equality with the remaining allowance runs directly on the parent.
    let mut gas = SudoGas::new(TransactionGas::new(cost - 1));
    let mut response = Response::new().add_submessage(payout(Some(cost - 1)));
    assert!(price(&mut gas, &mut response).is_err());
    assert!(gas.meter.is_past_limit());
    assert_eq!(gas.meter.consumed(), cost);
    assert_eq!(
        crate::bank::balance(&store, ADAPTER, "uout")?,
        Int::from_u64(5)
    );
    assert_eq!(crate::bank::balance(&store, TRADER, "uout")?, Int::zero());
    Ok(())
}

#[test]
fn pool_meter_prices_a_factory_burn_before_the_payout() -> Result<()> {
    use crate::wasm::SudoGas;
    use bech32::{ToBase32 as _, Variant};
    use cosmos_sdk_gas::TransactionGas;
    use cosmos_sdk_store::{auth, bank, tokenfactory};
    use cosmwasm_std::{AnyMsg, BankMsg, Response, SubMsg};

    let dir = tempfile::tempdir()?;
    let mut fixture = pool(dir.path())?;
    let factory = balances::module(tokenfactory::STORE);
    let account = ModuleAccount {
        base_account: Some(BaseAccount {
            address: bech32::encode("osmo", factory.to_base32(), Variant::Bech32)?,
            ..Default::default()
        }),
        name: tokenfactory::STORE.into(),
        permissions: vec!["burner".into()],
    };
    fixture.set(
        "acc",
        auth::account_key(&factory),
        celestia_proto::Any::pack(&account).encode_to_vec(),
    );
    let denom = format!("factory/{ADAPTER}/ucredit");
    fixture.set(
        tokenfactory::STORE,
        tokenfactory::authority_key(&denom),
        ADAPTER.to_owned().encode_to_vec(),
    );
    fixture.set(
        "bank",
        bank::denom_key(bank::SUPPLY, denom.as_bytes()),
        b"35".to_vec(),
    );
    let credit = [
        balances::prefix(&balances::address(ADAPTER)?)?,
        denom.as_bytes().to_vec(),
    ]
    .concat();
    fixture.set("bank", credit.clone(), b"8".to_vec());
    let store = fixture.overlay(&Empty);
    let mut burn = ADAPTER.to_owned().encode_to_vec();
    prost::encoding::message::encode(
        2,
        &Coin {
            denom,
            amount: b"8".to_vec(),
        },
        &mut burn,
    );
    // A module lookup on the address text precedes the transfer
    // using its decoded bytes. Keep both records in the same store.
    let mut source = Changes::default();
    source.set(
        "acc",
        auth::account_key(ADAPTER.as_bytes()),
        celestia_proto::Any::pack(&account).encode_to_vec(),
    );
    let error = factory::apply(
        &source.overlay(&store),
        ADAPTER,
        &burn,
        factory::Action::Burn,
    )
    .err()
    .context("expected a rejected module burn")?;
    assert!(error.to_string().contains("module account"));
    let burn = SubMsg::new(CosmosMsg::<cosmwasm_std::Empty>::Any(AnyMsg {
        type_url: factory::BURN.into(),
        value: burn.into(),
    }));
    let payout = BankMsg::Send {
        to_address: TRADER.to_owned(),
        amount: vec![Funds::new(3u128, "uout")],
    };
    let mut response = Response::new()
        .add_submessage(burn.clone())
        .add_message(payout.clone());
    let mut gas = SudoGas::new(TransactionGas::new(500_000));
    assert!(exact_in::price_payout(
        &mut gas,
        &store,
        ADAPTER,
        &mut response
    )?);
    let full = gas.meter.consumed();
    assert_eq!(store.get("bank", &credit)?, Some(b"8".to_vec()));
    let mut gas = SudoGas::new(TransactionGas::new(full - 1));
    assert!(exact_in::price_payout(&mut gas, &store, ADAPTER, &mut response).is_err());
    assert_eq!(gas.meter.consumed(), full);

    let mut capped = burn;
    capped.gas_limit = Some(1);
    let mut response = Response::new().add_submessage(capped).add_message(payout);
    let mut gas = SudoGas::new(TransactionGas::new(full + 1));
    assert!(exact_in::price_payout(&mut gas, &store, ADAPTER, &mut response).is_err());
    assert_eq!(gas.meter.consumed(), 1);
    assert_eq!(response.messages[0].gas_limit, Some(1));
    Ok(())
}
