//! A pool whose storage maps the exact query and sudo bytes to replies.
//! A missing key fails the call, so changing a denom or limit is visible.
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
    let mut reply = |request: serde_json::Value, response: serde_json::Value| -> Result<()> {
        let key = [&[3][..], &addr, &serde_json::to_vec(&request)?].concat();
        state.set("wasm", key, serde_json::to_vec(&response)?);
        Ok(())
    };
    let ok = |value: serde_json::Value| json!({"ok":Binary::from(value.to_string().into_bytes())});
    reply(json!({"is_active":{}}), ok(json!({"is_active":true})))?;
    reply(json!({"get_swap_fee":{}}), ok(json!({"swap_fee":"0"})))?;
    let output = json!({"denom":"uout","amount":"3"});
    reply(
        json!({"calc_in_amt_given_out":{
            "token_in_denom":"ucash","token_out":output,"swap_fee":"0.000000000000000000"
        }}),
        ok(json!({"token_in":{"denom":"ucash","amount":"7"}})),
    )?;
    let sudo = |maximum: &str| {
        json!({"swap_exact_amount_out":{
            "sender":TRADER, "token_in_denom":"ucash","token_out":output,
            "token_in_max_amount":maximum, "swap_fee":"0.000000000000000000"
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
    reply(sudo("12"), json!({"ok":response}))?;
    let input = json!({"denom":"ucash","amount":"7"});
    reply(
        json!({"calc_out_amt_given_in":{
            "token_in":input,"token_out_denom":"uout","swap_fee":"0.000000000000000000"
        }}),
        ok(json!({"token_out":output})),
    )?;
    let sudo_input = |minimum: &str| {
        json!({"swap_exact_amount_in":{
            "sender":TRADER,"token_in":input,"token_out_denom":"uout",
            "token_out_min_amount":minimum,"swap_fee":"0.000000000000000000"
        }})
    };
    for limit in ["3", "4"] {
        reply(sudo_input(limit), json!({"error":"swap rejected"}))?;
    }
    Ok(state)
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
    let mut run = |max, writes: &mut Changes| {
        let mut activity = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&store, writes, &mut vm, 0, &header, &mut activity);
        let path = swaps::ContractOutput {
            input: "ucash",
            maximum: Int::from_u64(max),
            specified: Int::from_u64(3),
            hops: vec![Hop {
                pool_id: 9,
                token_out: "uout".to_owned(),
            }],
        };
        dispatch.exact_out(TRADER, path)
    };
    // Only an explicit rejection below the quoted requirement is a
    // replayable failure. No matching sudo reply exists for five.
    assert!(run(5, &mut Changes::default()).is_err());
    assert!(matches!(
        run(6, &mut Changes::default())?,
        SwapResult::Rejected
    ));
    assert!(run(8, &mut Changes::default()).is_err());
    assert_eq!(
        balances::balance(&store, TRADER, "ucash")?,
        Int::from_u64(20)
    );
    let mut writes = Changes::default();
    let SwapResult::Data(data) = run(12, &mut writes)? else {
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
