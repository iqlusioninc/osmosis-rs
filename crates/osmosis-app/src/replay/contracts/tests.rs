//! The second route at 79,255,111. The two Balancer pools and the input
//! state come from the parent height. Model the preceding transfer into
//! the adapter, then dispatch the native swap it requests.

mod authority;
mod community;
mod create;
mod crossing;
mod custom_factory;
mod force;
mod funds;
mod pool;
mod replies;
mod transfer;

use super::*;
use crate::bank;
use crate::fees::Int;
use cosmwasm_std::AnyMsg;
use osmosis_state::{Neighbors, Store};

pub(super) const ADAPTER: &str = "osmo1xzphwrc9aahmq7smwaggukwx5w2w8mmtqf5mk0ky0v6hh75paxsszfnlu5";
const INPUT: &str =
    "factory/osmo1f5vfcph2dvfeqcqkhetwv75fda69z7e5c2dldm3kvgj23crkv6wqcn47a0/umilkTIA";
const HOP: &str = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4";
const OUTPUT: &str = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2";

#[derive(serde::Deserialize)]
pub(super) struct Parent(Vec<(String, String, Option<String>)>);

impl Store for Parent {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let encoded = hex::encode(key);
        let (_, _, raw) = self
            .0
            .iter()
            .find(|(s, k, _)| s == store && k == &encoded)
            .with_context(|| format!("unexpected read of {store} {encoded}"))?;
        Ok(raw.as_deref().map(hex::decode).transpose()?)
    }
}

impl OrderedStore for Parent {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        bail!("unexpected ordered read")
    }
}

#[test]
fn only_the_registered_pool_can_receive_the_swap_as_a_module() -> Result<()> {
    use crate::replay::Any;
    use celestia_proto::cosmos::auth::v1beta1::BaseAccount;

    // Pool 3497 at height 79,255,002. Only the code ID is needed from
    // ContractInfo. The module account uses the contract's own address.
    let pool = Pool {
        address: "osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0".into(),
        pool_id: 3497,
        code_id: 996,
        ..Pool::default()
    };
    let address = bank::address(&pool.address)?;
    let base = BaseAccount {
        address: pool.address.clone(),
        account_number: 4_684_655,
        ..BaseAccount::default()
    };
    let mut module = ModuleAccount {
        base_account: Some(base.clone()),
        name: pool.address.clone(),
        permissions: Vec::new(),
    };
    let state = |account: &ModuleAccount| {
        let wrapper = Any {
            type_url: "/cosmos.auth.v1beta1.ModuleAccount".into(),
            value: account.encode_to_vec(),
        };
        Parent(vec![
            (
                "acc".into(),
                hex::encode(cosmos_sdk_store::auth::account_key(&address)),
                Some(hex::encode(wrapper.encode_to_vec())),
            ),
            (
                "wasm".into(),
                hex::encode([&[2][..], &address].concat()),
                Some("08e407".into()),
            ),
        ])
    };
    let parent = state(&module);
    assert_eq!(pool.account(&parent)?, address);
    assert!(tx::existing_recipient(&parent, &address).is_err());
    let other = Pool {
        code_id: 997,
        ..pool.clone()
    };
    assert!(other.account(&parent).is_err());

    module.name = "fee_collector".into();
    assert!(pool.account(&state(&module)).is_err());
    module.name.clone_from(&pool.address);
    module.permissions.push("minter".into());
    assert!(pool.account(&state(&module)).is_err());
    module.permissions.clear();
    module.base_account = Some(BaseAccount {
        sequence: 1,
        ..base.clone()
    });
    assert!(pool.account(&state(&module)).is_err());
    module.base_account = Some(BaseAccount {
        address: ADAPTER.into(),
        ..base
    });
    assert!(pool.account(&state(&module)).is_err());
    Ok(())
}

fn message(minimum: &str) -> CosmosMsg {
    let swap = swaps::ExactIn {
        sender: ADAPTER.to_owned(),
        routes: vec![
            swaps::Route {
                pool_id: 1339,
                denom: HOP.to_owned(),
            },
            swaps::Route {
                pool_id: 2477,
                denom: OUTPUT.to_owned(),
            },
        ],
        token_in: Coin {
            denom: INPUT.to_owned(),
            amount: b"2777297".to_vec(),
        },
        minimum_output: minimum.as_bytes().to_vec(),
    };
    CosmosMsg::Any(AnyMsg {
        type_url: swaps::EXACT_IN.into(),
        value: swap.encode_to_vec().into(),
    })
}

#[test]
fn contract_swaps_use_the_active_sender_and_only_publish_successful_hops() -> Result<()> {
    let parent = Parent(serde_json::from_str(include_str!(
        "../../../tests/fixtures/contract-route-79255110.json"
    ))?);
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 79_255_111,
        time: ctypes::Time::from_unix(1_798_380_096, 35_861_320),
        ..Default::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut changes = Changes::default();
    let mut key = bank::prefix(&bank::address(ADAPTER)?)?;
    key.extend_from_slice(INPUT.as_bytes());
    changes.set("bank", key, b"2777297".to_vec());
    let mut touched = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&parent, &mut changes, &mut vm, 0, &header, &mut touched);
    let other = "osmo1terperqs85x46axyye3k533894m8ute577tnju";
    let wrong = dispatch.message(other, message("1"), 1);
    assert!(wrong.is_err_and(|e| e.to_string().contains("signer mismatch")));
    let protected = dispatch.message(ADAPTER, message("867147"), 1);
    assert!(protected.is_err_and(|e| e.downcast_ref() == Some(&swaps::MinimumOutput::Gamm)));
    assert_eq!(dispatch.changes.iter().count(), 1);
    assert!(dispatch.touched.prices.is_empty());
    assert!(dispatch.touched.swaps.is_empty());

    // Only propagate the typed price error if the parent would not
    // get a chance to handle it in a reply.
    for mode in [
        ReplyOn::Always,
        ReplyOn::Error,
        ReplyOn::Success,
        ReplyOn::Never,
    ] {
        let mut sub = cosmwasm_std::SubMsg::new(message("867147"));
        sub.reply_on = mode.clone();
        let response = cosmwasm_std::Response::new().add_submessage(sub);
        let err = dispatch
            .respond(ADAPTER, Changes::default(), response, 0)
            .err()
            .context("swap should have failed")?;
        assert_eq!(
            err.is::<swaps::MinimumOutput>(),
            matches!(mode, ReplyOn::Success | ReplyOn::Never)
        );
        assert_eq!(dispatch.changes.iter().count(), 1);
        assert!(dispatch.touched.swaps.is_empty());
    }
    dispatch.message(ADAPTER, message("1"), 1)?;
    assert!(touched.prices.contains_key(&1339));
    assert!(touched.prices.contains_key(&2477));
    assert_eq!(
        touched.swaps.iter().map(|s| s.pool).collect::<Vec<_>>(),
        [1339, 2477]
    );
    let after = changes.overlay(&parent);
    assert!(bank::balance(&after, ADAPTER, INPUT)?.is_zero());
    assert!(bank::balance(&after, ADAPTER, HOP)?.is_zero());
    assert_eq!(
        bank::balance(&after, ADAPTER, OUTPUT)?,
        Int::from_u64(867_146)
    );
    Ok(())
}

#[test]
fn repeated_native_pool_uses_the_first_hops_settled_reserves() -> Result<()> {
    use crate::pools::{Kind, quote};

    // Use the recorded Balancer pool in both directions. Model a default
    // fee for the additional reverse pair.
    let parent = Parent(serde_json::from_str(include_str!(
        "../../../tests/fixtures/contract-route-79255110.json"
    ))?);
    let mut base = Changes::default();
    base.remove("poolmanager", format!("\x04|{HOP}|{INPUT}").into_bytes());
    let mut key = bank::prefix(&bank::address(ADAPTER)?)?;
    key.extend_from_slice(INPUT.as_bytes());
    base.set("bank", key, b"2777297".to_vec());
    let store = base.overlay(&parent);
    let route = |denom: &str| swaps::Route {
        pool_id: 1339,
        denom: denom.into(),
    };
    let trade = |input: &str, value: &Int, routes: Vec<swaps::Route>| {
        let msg = swaps::ExactIn {
            sender: ADAPTER.into(),
            routes,
            token_in: Coin {
                denom: input.into(),
                amount: value.marshal(),
            },
            minimum_output: b"1".to_vec(),
        };
        swaps::Trade::decode(ADAPTER, swaps::EXACT_IN, &msg.encode_to_vec())
    };
    let start = Int::from_u64(2_777_297);
    let time = ctypes::Time::from_unix(1_798_380_096, 35_861_320);
    let mut first = Changes::default();
    trade(INPUT, &start, vec![route(HOP)])?.settle(
        &store,
        &mut first,
        time,
        &mut swaps::Activity::default(),
    )?;
    let after = first.overlay(&store);
    let received = bank::balance(&after, ADAPTER, HOP)?;
    let stale = quote(&store, 1339, HOP, INPUT, &received, Kind::ExactIn)?;
    let current = quote(&after, 1339, HOP, INPUT, &received, Kind::ExactIn)?;
    assert_ne!(stale.output(), current.output());

    let mut writes = Changes::default();
    let mut activity = swaps::Activity::default();
    let response = trade(INPUT, &start, vec![route(HOP), route(INPUT)])?.settle(
        &store,
        &mut writes,
        time,
        &mut activity,
    )?;
    assert_eq!(response, current.output().marshal().encode_to_vec());
    assert_eq!(
        bank::balance(&writes.overlay(&store), ADAPTER, INPUT)?,
        *current.output()
    );
    assert!(bank::balance(&writes.overlay(&store), ADAPTER, HOP)?.is_zero());
    assert_eq!(activity.prices.len(), 1);
    assert_eq!(activity.swaps.len(), 2);
    Ok(())
}

#[test]
#[allow(
    deprecated,
    reason = "compare both v33 input envelopes and reply fields"
)]
fn native_reply_uses_the_encoded_swap_response_without_wasm_events() -> Result<()> {
    use cosmwasm_std::Binary;

    let request = message("1");
    let (url, bytes) = sdk_envelope(&request).context("missing SDK request")?;
    let legacy = CosmosMsg::<cosmwasm_std::Empty>::Stargate {
        type_url: url.to_owned(),
        value: bytes.into(),
    };
    assert_eq!(sdk_envelope(&legacy), Some((url, bytes)));
    let raw = b"867146".to_vec().encode_to_vec();
    let reply = success_reply(
        91,
        Binary::from(b"route"),
        Some(format!("{url}Response")),
        raw.clone(),
        Vec::new(),
    );
    assert_eq!(reply.id, 91);
    assert_eq!(reply.payload.as_slice(), b"route");
    assert_eq!(reply.gas_used, 0);
    let result = reply.result.into_result().map_err(anyhow::Error::msg)?;
    assert!(result.events.is_empty());
    assert_eq!(result.data.as_deref(), Some(raw.as_slice()));
    assert_eq!(result.msg_responses.len(), 1);
    assert_eq!(
        result.msg_responses[0].type_url,
        "/osmosis.poolmanager.v1beta1.MsgSwapExactAmountInResponse"
    );
    assert_eq!(result.msg_responses[0].value.as_slice(), raw);
    Ok(())
}

fn mixed_route(input: &[u64]) -> Result<swaps::ContractInput> {
    let mut parent = Parent(vec![(
        "params".into(),
        hex::encode(b"poolmanager/ReducedTakerFeeByWhitelist"),
        Some(hex::encode(b"[]")),
    )]);
    let mut routes = Vec::new();
    for (i, &id) in input.iter().enumerate() {
        parent.0.push((
            "gamm".into(),
            hex::encode([&[2][..], &id.to_be_bytes()].concat()),
            None,
        ));
        parent.0.push((
            "poolmanager".into(),
            hex::encode(format!("\x02{id}")),
            Some(if id == 3497 { "0803" } else { "0802" }.into()),
        ));
        routes.push(swaps::Route {
            pool_id: id,
            denom: if i + 1 == input.len() { OUTPUT } else { HOP }.into(),
        });
    }
    let swap = swaps::ExactIn {
        sender: ADAPTER.to_owned(),
        routes,
        token_in: Coin {
            denom: INPUT.into(),
            amount: b"12".to_vec(),
        },
        minimum_output: b"8".to_vec(),
    };
    let trade = swaps::Trade::decode(ADAPTER, swaps::EXACT_IN, &swap.encode_to_vec())?;
    trade
        .contract_input(&parent)?
        .context("expected VM input route")
}

#[test]
fn a_single_contract_pool_keeps_its_input_and_minimum() -> Result<()> {
    let path = mixed_route(&[3497])?;
    let output = path.settle(|input, leg, amount, minimum, _| {
        assert!(leg.contract);
        assert_eq!(leg.hop.pool_id, 3497);
        assert_eq!(input, INPUT);
        assert_eq!(amount, &Int::from_u64(12));
        assert_eq!(leg.hop.token_out, OUTPUT);
        assert_eq!(minimum, &Int::from_u64(8));
        Ok(Int::from_u64(8))
    })?;
    assert_eq!(output, b"8".to_vec().encode_to_vec());
    Ok(())
}

#[test]
fn mixed_routes_forward_the_actual_output_and_apply_the_minimum_last() -> Result<()> {
    for ids in [[3497, 3505], [3505, 3497]] {
        let path = mixed_route(&ids)?;
        let mut visited = vec![];
        let result = path.settle(|input, leg, amount, minimum, _| {
            assert_eq!(leg.contract, leg.hop.pool_id == 3497);
            visited.push(leg.hop.pool_id);
            if visited.len() == 1 {
                assert_eq!(input, INPUT);
                assert_eq!(leg.hop.token_out, HOP);
                assert_eq!(minimum, &Int::from_u64(1));
                return Ok(Int::from_u64(3));
            }
            assert_eq!(input, HOP);
            assert_eq!(leg.hop.token_out, OUTPUT);
            assert_eq!(amount, &Int::from_u64(3));
            assert_eq!(minimum, &Int::from_u64(8));
            Ok(Int::from_u64(7))
        });
        assert_eq!(visited, ids);
        assert!(result.is_err_and(|e| e.is::<swaps::MinimumOutput>()));
    }
    Ok(())
}

#[test]
fn reply_keeps_ordered_events_and_typed_execute_response() -> Result<()> {
    use cosmwasm_std::{Binary, Event, Response, SubMsgResult};
    let mut events = events::Events::default();
    events.transfer("ignored", "outside", "1uosmo")?;
    events.start()?;
    assert!(events.start().is_err());
    events.transfer("from", "to", "1uosmo")?;
    let response = Response::<cosmwasm_std::Empty>::new()
        .add_attribute("z", "first")
        .add_attribute(" a", " middle ")
        .add_attribute("z", "last")
        .add_event(Event::new(" custom ").add_attribute("amount", "7"));
    events.call("execute", "dest", &response)?;
    let reply = execute_reply(17, Binary::from(b"payload"), b"a".to_vec(), events.finish());
    assert_eq!(reply.id, 17);
    assert_eq!(reply.payload.as_slice(), b"payload");
    let SubMsgResult::Ok(ok) = reply.result else {
        bail!("expected successful reply")
    };
    assert_eq!(ok.msg_responses[0].value.as_slice(), b"\x0a\x01a");
    assert_eq!(
        ok.events.iter().map(|e| e.ty.as_str()).collect::<Vec<_>>(),
        [
            "coin_spent",
            "coin_received",
            "transfer",
            "execute",
            "wasm",
            "wasm-custom"
        ]
    );
    assert_eq!(
        ok.events[4]
            .attributes
            .iter()
            .map(|a| (a.key.as_str(), a.value.as_str()))
            .collect::<Vec<_>>(),
        [
            ("_contract_address", "dest"),
            ("a", "middle"),
            ("z", "first"),
            ("z", "last")
        ]
    );
    events.start()?;
    assert!(events.finish().is_empty());
    Ok(())
}

#[test]
fn reply_uses_the_keeper_event_type_and_error_text() -> Result<()> {
    use cosmwasm_std::{Event, Response};
    let mut events = events::Events::default();
    events.start()?;
    let custom = Event::new(" 猫 ").add_attribute(" k ", "  ");
    events.call(
        "execute",
        ADAPTER,
        &Response::<cosmwasm_std::Empty>::new().add_event(custom),
    )?;
    let captured = events.finish();
    assert_eq!(captured[1].ty, "wasm-猫");
    assert_eq!(captured[1].attributes[1].key, "k");
    assert_eq!(captured[1].attributes[1].value, "");
    for (response, reason) in [
        (
            Response::<cosmwasm_std::Empty>::new().add_event(Event::new(" é ")),
            "Event type too short: 'é'",
        ),
        (
            Response::new().add_attribute("  ", " orig "),
            "Empty attribute key. Value:  orig ",
        ),
        (
            Response::new().add_attribute(" _sys ", "3"),
            "Attribute key starts with reserved prefix _: '_sys'",
        ),
    ] {
        let mut events = events::Events::default();
        events.start()?;
        let err = events
            .call("execute", ADAPTER, &response)
            .err()
            .context("accepted an invalid keeper event")?;
        assert_eq!(err.to_string(), reason);
    }
    Ok(())
}

#[test]
fn reject_invalid_or_excessive_reply_attributes() -> Result<()> {
    use cosmwasm_std::Response;
    for response in [
        Response::<cosmwasm_std::Empty>::new().add_attribute(" _reserved", "x"),
        Response::new().add_attribute(" ", "x"),
        Response::new().add_attribute("price", "x".repeat(1 << 20)),
    ] {
        let mut events = events::Events::default();
        events.start()?;
        assert!(events.call("execute", ADAPTER, &response).is_err());
    }
    Ok(())
}

#[test]
fn direct_and_delegated_balancer_minimums_discard_every_hop() -> Result<()> {
    use crate::replay::{Any, run_messages};
    use celestia_proto::cosmos::authz::v1beta1::MsgExec;

    let parent = Parent(serde_json::from_str(include_str!(
        "../../../tests/fixtures/contract-route-79255110.json"
    ))?);
    let header = Header {
        chain_id: "osmosis-1".to_owned(),
        height: 79_255_111,
        time: ctypes::Time::from_unix(1_798_380_096, 35_861_320),
        ..Header::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let sender = bank::address(ADAPTER)?;
    let mut key = bank::prefix(&sender)?;
    key.extend_from_slice(INPUT.as_bytes());
    let mut ante = Changes::default();
    ante.set("bank", key, b"2777297".to_vec());
    let CosmosMsg::Any(swap) = message("867147") else {
        bail!("expected an SDK swap");
    };
    let delegated = MsgExec {
        grantee: ADAPTER.into(),
        msgs: vec![celestia_proto::any::Any {
            type_url: swaps::EXACT_IN.into(),
            value: swap.value.to_vec(),
        }],
    };
    for (url, value) in [
        (swaps::GAMM_EXACT_IN, swap.value.to_vec()),
        (swaps::EXACT_IN, swap.value.to_vec()),
        (EXEC, delegated.encode_to_vec()),
    ] {
        let tx = tx::Authenticated {
            sender: ADAPTER.into(),
            address: sender.clone(),
            messages: vec![Any {
                type_url: url.into(),
                value,
            }],
            gas_wanted: 1_000_000,
        };
        let delivered = run_messages(&ante.overlay(&parent), &header, &tx, Some(&mut vm), 0)?;
        assert_eq!(delivered.receipt.code, 7);
        assert_eq!(delivered.receipt.gas_wanted, tx.gas_wanted);
        assert!(delivered.receipt.data.is_empty());
        assert_eq!(delivered.changes.iter().count(), 0);
        assert!(delivered.touched.prices.is_empty());
        assert!(delivered.touched.swaps.is_empty());
        assert_eq!(
            bank::balance(&ante.overlay(&parent), ADAPTER, INPUT)?,
            Int::from_u64(2_777_297)
        );
    }
    Ok(())
}

#[test]
fn a_later_minimum_reverts_the_first_swap_and_both_hooks() -> Result<()> {
    use crate::replay::{Any, run_messages};
    let parent = Parent(serde_json::from_str(include_str!(
        "../../../tests/fixtures/contract-route-79255110.json"
    ))?);
    let header = Header {
        chain_id: "osmosis-1".to_owned(),
        height: 79_255_111,
        time: ctypes::Time::from_unix(1_798_380_096, 35_861_320),
        ..Header::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let sender = bank::address(ADAPTER)?;
    let mut key = bank::prefix(&sender)?;
    key.extend_from_slice(INPUT.as_bytes());
    let mut ante = Changes::default();
    // The first trade can return 867146. The same trade against its
    // changed reserves falls below that minimum in the second message.
    ante.set("bank", key, b"5554594".to_vec());
    let CosmosMsg::Any(swap) = message("867146") else {
        bail!("expected an SDK swap");
    };
    let msg = Any {
        type_url: swaps::EXACT_IN.into(),
        value: swap.value.to_vec(),
    };
    let tx = tx::Authenticated {
        sender: ADAPTER.into(),
        address: sender,
        messages: vec![msg.clone(), msg],
        gas_wanted: 2_000_000,
    };
    let store = ante.overlay(&parent);
    let delivered = run_messages(&store, &header, &tx, Some(&mut vm), 0)?;
    assert_eq!(delivered.receipt.code, 7);
    assert_eq!(delivered.receipt.gas_wanted, tx.gas_wanted);
    assert!(delivered.receipt.data.is_empty());
    assert_eq!(delivered.changes.iter().count(), 0);
    assert!(delivered.touched.prices.is_empty());
    assert!(delivered.touched.swaps.is_empty());
    let after = delivered.changes.overlay(&store);
    assert_eq!(
        bank::balance(&after, ADAPTER, INPUT)?,
        Int::from_u64(5_554_594)
    );
    assert!(bank::balance(&after, ADAPTER, OUTPUT)?.is_zero());
    Ok(())
}

// The smart-account post handler observes the message cache even when
// GAMM rejects the minimum. Only the taker fee has moved at that point.
#[test]
fn smart_gamm_limit_confirms_after_the_fee_and_discards_the_cache() -> Result<()> {
    use crate::pools::{Kind, quote};
    use crate::replay::{Any, run_messages, tx};

    let parent = Parent(serde_json::from_str(include_str!(
        "../../../tests/fixtures/contract-route-79255110.json"
    ))?);
    let mut base = Changes::default();
    let address = bank::address(ADAPTER)?;
    let mut key = bank::prefix(&address)?;
    key.extend_from_slice(INPUT.as_bytes());
    let start = Int::from_u64(2_777_297);
    base.set("bank", key, start.marshal());
    let store = base.overlay(&parent);
    let hop = quote(&store, 1339, INPUT, HOP, &start, Kind::ExactIn)?;
    assert!(hop.input().fee.is_positive());
    let min = hop.output().checked_add(&Int::from_u64(1))?;
    let swap = swaps::ExactIn {
        sender: ADAPTER.into(),
        routes: vec![swaps::Route {
            pool_id: 1339,
            denom: HOP.into(),
        }],
        token_in: Coin {
            denom: INPUT.into(),
            amount: start.marshal(),
        },
        minimum_output: min.marshal(),
    };
    let tx = tx::Authenticated {
        sender: ADAPTER.into(),
        address,
        messages: vec![Any {
            type_url: swaps::EXACT_IN.into(),
            value: swap.encode_to_vec(),
        }],
        gas_wanted: 500_000,
    };
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 79_255_111,
        time: ctypes::Time::from_unix(1_798_380_096, 35_861_320),
        ..Default::default()
    };
    let mut expected = Changes::default();
    bank::transfer(
        &store,
        &mut expected,
        &tx.address,
        &bank::module("taker_fee_collector"),
        INPUT,
        &hop.input().fee,
    )?;
    let failed = run_messages(&store, &header, &tx, None, 0)?;
    assert_eq!(failed.receipt.code, 7);
    assert_eq!(failed.changes.iter().count(), 0);
    let mut called = false;
    let confirmed = failed.confirm(|cache| {
        called = true;
        assert!(cache.iter().eq(expected.iter()));
        let mut writes = Changes::default();
        writes.set("wasm", vec![1], vec![2]);
        Ok(writes)
    })?;
    assert!(called);
    assert_eq!(confirmed.changes.iter().count(), 0);
    assert!(confirmed.touched.swaps.is_empty());
    assert!(confirmed.touched.prices.is_empty());

    // A two-hop route has also settled its first pool. The final pool
    // did not transfer its output and the first hop remains reversible.
    let CosmosMsg::Any(route) = message("867147") else {
        bail!("expected a poolmanager swap");
    };
    let mut tx = tx;
    tx.messages[0].value = route.value.to_vec();
    let last = quote(&store, 2477, HOP, OUTPUT, hop.output(), Kind::ExactIn)?;
    let reverted = run_messages(&store, &header, &tx, None, 0)?;
    assert_eq!(reverted.receipt.code, 7);
    let confirmed = reverted.confirm(|cache| {
        let overlay = cache.overlay(&store);
        assert!(bank::balance(&overlay, ADAPTER, INPUT)?.is_zero());
        assert_eq!(
            bank::balance(&overlay, ADAPTER, HOP)?,
            hop.output().checked_sub(&last.input().fee)?
        );
        assert!(bank::balance(&overlay, ADAPTER, OUTPUT)?.is_zero());
        Ok(Changes::default())
    })?;
    assert_eq!(confirmed.changes.iter().count(), 0);
    assert!(confirmed.touched.swaps.is_empty());
    assert!(confirmed.touched.prices.is_empty());
    Ok(())
}
