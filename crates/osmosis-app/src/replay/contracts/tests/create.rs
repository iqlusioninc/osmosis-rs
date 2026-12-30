use super::*;
use crate::replay::{
    meter::{Meter, pool::PoolOutOfGas},
    recorded::Empty,
    registration::CREATE,
};
use cosmos_sdk_store::{bank, tokenfactory, wasmd};
use cosmwasm_std::{ReplyOn, SubMsg, SubMsgResult};

#[derive(Message)]
struct Create {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(string, tag = "2")]
    subdenom: String,
}

fn header() -> Header {
    Header {
        height: 1,
        time: ctypes::Time::from_unix(1_750_000_005, 0),
        ..Header::default()
    }
}

pub(super) fn fixture(fee: &[u8], balance: &[u8]) -> Result<Changes> {
    let mut state = Changes::default();
    let creator = balances::address(ADAPTER)?;
    let distribution = balances::module("distribution");
    tx::create_module_account(&Empty, &mut state, &distribution, "distribution", &[])?;
    tx::ensure_recipient(&Empty, &mut state, &creator)?;
    state.set("wasm", wasmd::contract_key(&creator), 17u64.encode_to_vec());
    state.set("distribution", vec![0], Vec::new());
    state.set(
        "params",
        b"tokenfactory/DenomCreationFee".to_vec(),
        fee.to_vec(),
    );
    state.set(
        "params",
        b"tokenfactory/DenomCreationGasConsume".to_vec(),
        br#""1000000""#.to_vec(),
    );
    balances::adjust(&Empty, &mut state, &creator, "uosmo", &amount(balance)?)?;
    Ok(state)
}

fn sub(sender: &str, subdenom: &str, reply: ReplyOn) -> SubMsg {
    let message = Create {
        sender: sender.into(),
        subdenom: subdenom.into(),
    };
    let value = message.encode_to_vec().into();
    #[expect(deprecated, reason = "wasmvm v2.2.11 recognizes the Stargate alias")]
    let msg = if reply == ReplyOn::Never {
        CosmosMsg::Stargate {
            type_url: CREATE.into(),
            value,
        }
    } else {
        CosmosMsg::Any(AnyMsg {
            type_url: CREATE.into(),
            value,
        })
    };
    SubMsg {
        id: 3,
        msg,
        gas_limit: None,
        reply_on: reply,
        payload: Default::default(),
    }
}

const FEE: &[u8] = br#"[{"denom":"uosmo","amount":"17"}]"#;

#[test]
fn wasm_factory_create_writes_registration_and_returns_the_sdk_response() -> Result<()> {
    let header = header();
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let initial = fixture(FEE, b"100")?;
    let state = initial.overlay(&Empty);
    let mut writes = Changes::default();
    let mut touched = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut touched);
    dispatch.events.start()?;

    let reply = dispatch
        .dispatch_child(ADAPTER, sub(ADAPTER, "vault/share", ReplyOn::Success), 0)?
        .context("missing creation reply")?;
    assert_eq!(reply.id, 3);
    assert_eq!(reply.gas_used, 0);
    let SubMsgResult::Ok(response) = reply.result else {
        bail!("creation rejected")
    };
    let denom = format!("factory/{ADAPTER}/vault/share");
    assert_eq!(response.msg_responses.len(), 1);
    assert_eq!(
        response.msg_responses[0].type_url,
        format!("{CREATE}Response")
    );
    assert_eq!(
        response.msg_responses[0].value.as_slice(),
        denom.encode_to_vec()
    );
    assert!(response.events.is_empty());
    #[expect(deprecated, reason = "wasmd v0.54.12 still returns legacy reply data")]
    let legacy = response.data.context("missing legacy creation response")?;
    assert_eq!(legacy.as_slice(), denom.encode_to_vec());

    {
        let after = dispatch.changes.overlay(&state);
        let metadata: celestia_proto::cosmos::bank::v1beta1::Metadata = decode(&read(
            &after,
            "bank",
            &bank::denom_key(bank::DENOM_METADATA, denom.as_bytes()),
        )?)?;
        assert_eq!(metadata.base, denom);
        assert_eq!(metadata.denom_units[0].denom, denom);
        let admin: String = decode(&read(
            &after,
            tokenfactory::STORE,
            &tokenfactory::authority_key(&denom),
        )?)?;
        assert_eq!(admin, ADAPTER);
        assert_eq!(
            read(
                &after,
                tokenfactory::STORE,
                &tokenfactory::creator_key(ADAPTER, &denom)
            )?,
            denom.as_bytes()
        );
        assert_eq!(
            balances::balance(&after, ADAPTER, "uosmo")?.to_string(),
            "83"
        );
        assert_eq!(
            balances::balance(&after, &events::module("distribution")?, "uosmo")?.to_string(),
            "17"
        );
        assert_eq!(
            hex::encode(read(&after, "distribution", &[0])?),
            "0a1d0a05756f736d6f12143137303030303030303030303030303030303030"
        );
    }

    let events = dispatch.events.finish();
    assert_eq!(
        events
            .iter()
            .map(|event| event.ty.as_str())
            .collect::<Vec<_>>(),
        ["coin_spent", "coin_received", "transfer", "create_denom",]
    );
    assert_eq!(events[0].attributes[0].value, "17uosmo");
    assert_eq!(events[3].attributes[0].value, ADAPTER);
    assert_eq!(events[3].attributes[1].value, denom);

    let error = dispatch
        .dispatch_child(ADAPTER, sub(ADAPTER, "vault/share", ReplyOn::Never), 0)
        .err()
        .context("duplicate creation succeeded")?;
    assert_eq!(crate::replay::contracts::rejection_code(&error), Some(2));
    let after = dispatch.changes.overlay(&state);
    assert_eq!(
        balances::balance(&after, ADAPTER, "uosmo")?.to_string(),
        "83"
    );
    Ok(())
}

#[test]
fn wasm_factory_create_without_a_fee_and_failed_creation_rolls_back() -> Result<()> {
    let header = header();
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let initial = fixture(b"null", b"16")?;
    let state = initial.overlay(&Empty);
    let mut writes = Changes::default();
    let mut touched = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut touched);
    dispatch.events.start()?;
    for (sender, subdenom, reason) in [
        (
            "osmo1p64w6kc8f3le84x4jqytugpqxyrcxfquwufz3g",
            "share",
            "factory signer mismatch",
        ),
        (ADAPTER, "bad denom", "invalid token factory denomination"),
    ] {
        let error = dispatch
            .dispatch_child(ADAPTER, sub(sender, subdenom, ReplyOn::Never), 0)
            .err()
            .context("invalid creation succeeded")?;
        assert!(error.to_string().contains(reason), "{error:#}");
        assert_eq!(dispatch.changes.iter().count(), 0);
    }
    assert!(
        dispatch
            .dispatch_child(ADAPTER, sub(ADAPTER, "share", ReplyOn::Never), 0)?
            .is_none()
    );
    assert_eq!(dispatch.events.finish()[0].ty, "create_denom");

    for (balance, limit) in [(&b"16"[..], None), (&b"100"[..], Some(100_000))] {
        let initial = fixture(FEE, balance)?;
        let state = initial.overlay(&Empty);
        let mut writes = Changes::default();
        let mut touched = swaps::Activity::default();
        let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut touched);
        dispatch.pool_meter = limit.map(Meter::new);
        let error = dispatch
            .dispatch_child(ADAPTER, sub(ADAPTER, "share", ReplyOn::Never), 0)
            .err()
            .context("creation should fail")?;
        if limit.is_some() {
            let gas = error
                .downcast_ref::<PoolOutOfGas>()
                .context("missing creation gas error")?;
            assert!(gas.0 >= 1_000_000);
        } else {
            assert_eq!(crate::replay::contracts::rejection_code(&error), Some(5));
        }
        assert_eq!(dispatch.changes.iter().count(), 0);
    }
    Ok(())
}
