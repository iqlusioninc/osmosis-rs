use super::*;
use crate::replay::{
    meter::{Meter, pool::PoolOutOfGas},
    recorded::Empty,
    registration::supply::force::{FORCE, ForceTransfer},
};
use cosmos_sdk_store::tokenfactory;
use cosmwasm_std::{ReplyOn, SubMsg, SubMsgResult};

const OWNER: &str = "osmo1p64w6kc8f3le84x4jqytugpqxyrcxfquwufz3g";
const RECIPIENT: &str = "osmo1q3uc5wl78t23h642tawvkehfh8qxs7njtthvjh";

fn header() -> Header {
    Header {
        height: 1,
        time: ctypes::Time::from_unix(1_750_000_005, 0),
        ..Header::default()
    }
}

fn denom() -> String {
    format!("factory/{ADAPTER}/test")
}

fn fixture() -> Result<Changes> {
    let denom = denom();
    let mut state = Changes::default();
    state.set(
        tokenfactory::STORE,
        tokenfactory::authority_key(&denom),
        ADAPTER.to_owned().encode_to_vec(),
    );
    balances::adjust(
        &Empty,
        &mut state,
        &balances::address(OWNER)?,
        &denom,
        &amount(b"10")?,
    )?;
    Ok(state)
}

fn force(sender: &str, amount: &[u8], policy: ReplyOn) -> SubMsg {
    let msg = ForceTransfer {
        sender: sender.into(),
        amount: Coin {
            denom: denom(),
            amount: amount.to_vec(),
        },
        from: OWNER.into(),
        to: RECIPIENT.into(),
    };
    let envelope = AnyMsg {
        type_url: FORCE.into(),
        value: msg.encode_to_vec().into(),
    };
    #[expect(deprecated, reason = "wasmvm v2.2.11 treats Stargate as an Any alias")]
    let msg = if policy == ReplyOn::Never {
        CosmosMsg::Stargate {
            type_url: envelope.type_url,
            value: envelope.value,
        }
    } else {
        CosmosMsg::Any(envelope)
    };
    SubMsg {
        id: 9,
        msg,
        gas_limit: None,
        reply_on: policy,
        payload: b"force".as_slice().into(),
    }
}

#[test]
fn wasm_factory_force_dispatches_and_returns_sdk_reply() -> Result<()> {
    let header = header();
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let initial = fixture()?;
    let state = initial.overlay(&Empty);
    for policy in [ReplyOn::Never, ReplyOn::Success] {
        let mut activity = swaps::Activity::default();
        let mut writes = Changes::default();
        let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut activity);
        dispatch.events.start()?;
        let wants_reply = policy == ReplyOn::Success;
        let reply = dispatch.dispatch_child(ADAPTER, force(ADAPTER, b"3", policy), 0)?;
        if wants_reply {
            let reply = reply.context("missing force transfer reply")?;
            assert_eq!(reply.id, 9);
            assert_eq!(reply.payload.as_slice(), b"force");
            assert_eq!(reply.gas_used, 0);
            let SubMsgResult::Ok(response) = reply.result else {
                anyhow::bail!("force transfer rejected");
            };
            assert!(response.events.is_empty());
            #[expect(deprecated, reason = "wasmd v0.54.12 still emits legacy response data")]
            let data = response.data;
            assert!(data.is_none());
            assert_eq!(response.msg_responses.len(), 1);
            assert_eq!(
                response.msg_responses[0].type_url,
                format!("{FORCE}Response")
            );
            assert!(response.msg_responses[0].value.is_empty());
        } else {
            assert!(reply.is_none());
        }

        let events = dispatch.events.finish();
        assert_eq!(
            events
                .iter()
                .map(|event| event.ty.as_str())
                .collect::<Vec<_>>(),
            ["coin_spent", "coin_received", "transfer", "force_transfer"]
        );
        let event = &events[3];
        assert_eq!(event.attributes[0].value, format!("3{}", denom()));
        assert_eq!(event.attributes[1].value, OWNER);
        assert_eq!(event.attributes[2].value, RECIPIENT);
        let after = dispatch.changes.overlay(&state);
        assert_eq!(balances::balance(&after, OWNER, &denom())?.to_string(), "7");
        assert_eq!(
            balances::balance(&after, RECIPIENT, &denom())?.to_string(),
            "3"
        );
    }
    Ok(())
}

#[test]
fn wasm_factory_force_preserves_parent_on_rejection() -> Result<()> {
    let header = header();
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let initial = fixture()?;
    let state = initial.overlay(&Empty);
    let mut activity = swaps::Activity::default();
    let mut writes = Changes::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut activity);
    for (sender, value, policy, reason) in [
        (OWNER, &b"1"[..], ReplyOn::Never, "factory signer mismatch"),
        (
            ADAPTER,
            &b"11"[..],
            ReplyOn::Never,
            "force transfer rejected",
        ),
        (
            ADAPTER,
            &b"11"[..],
            ReplyOn::Always,
            "contract error replies unsupported",
        ),
    ] {
        let error = dispatch
            .dispatch_child(ADAPTER, force(sender, value, policy), 0)
            .err()
            .context("force transfer succeeded")?;
        assert!(error.to_string().contains(reason), "{error:#}");
        let code = (reason == "force transfer rejected").then_some(5);
        assert_eq!(crate::replay::contracts::rejection_code(&error), code);
        assert_eq!(dispatch.changes.iter().count(), 0);
    }

    dispatch.pool_meter = Some(Meter::new(1));
    let error = dispatch
        .dispatch_child(ADAPTER, force(ADAPTER, b"1", ReplyOn::Never), 0)
        .err()
        .context("force transfer exceeded the test gas limit")?;
    assert_eq!(
        error.downcast_ref::<PoolOutOfGas>().map(|error| error.0),
        Some(1000)
    );
    assert_eq!(dispatch.changes.iter().count(), 0);
    Ok(())
}

#[test]
fn wasm_factory_force_halts_on_an_unmodeled_bank_hook() -> Result<()> {
    let header = header();
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut initial = fixture()?;
    initial.set(
        tokenfactory::STORE,
        tokenfactory::before_send_hook_key(&denom()),
        ADAPTER.as_bytes().to_vec(),
    );
    let state = initial.overlay(&Empty);
    let mut writes = Changes::default();
    let mut activity = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut activity);
    let error = dispatch
        .dispatch_child(ADAPTER, force(ADAPTER, b"1", ReplyOn::Never), 0)
        .err()
        .context("force transfer skipped its bank hook")?;
    assert!(error.to_string().contains("before-send hook unsupported"));
    assert_eq!(crate::replay::contracts::rejection_code(&error), None);
    assert_eq!(dispatch.changes.iter().count(), 0);
    Ok(())
}
