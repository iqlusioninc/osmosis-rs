use super::*;
use crate::replay::{
    meter::{Meter, pool::PoolOutOfGas},
    recorded::Empty,
};
use celestia_proto::cosmos::bank::v1beta1::{DenomUnit, Metadata};
use cosmos_sdk_gas::GasConfig;
use cosmos_sdk_store::{bank, tokenfactory};
use cosmwasm_std::{ReplyOn, SubMsg, SubMsgResult};

const CHANGE: &str = "/osmosis.tokenfactory.v1beta1.MsgChangeAdmin";
const SET: &str = "/osmosis.tokenfactory.v1beta1.MsgSetDenomMetadata";
const NEXT: &str = "osmo1q77cw0mmlluxu0wr29fcdd0tdnh78gzhkvhe4n6ulal9qvrtu43qtd0nh8";

#[derive(Clone, Message)]
struct Change {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(string, tag = "2")]
    denom: String,
    #[prost(string, tag = "3")]
    new_admin: String,
}

#[derive(Clone, Message)]
struct Set {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, required, tag = "2")]
    metadata: Metadata,
}

fn sdk(url: &str, message: impl Message, reply: ReplyOn) -> SubMsg {
    let value = message.encode_to_vec().into();
    let type_url = url.into();
    // Hand off with the legacy envelope, then update via Any in the same cache.
    #[expect(deprecated, reason = "wasmvm v2.2.11 accepts the Stargate alias")]
    let msg = if url == CHANGE {
        CosmosMsg::Stargate { type_url, value }
    } else {
        CosmosMsg::Any(AnyMsg { type_url, value })
    };
    SubMsg {
        id: 6,
        msg,
        reply_on: reply,
        payload: Default::default(),
        gas_limit: None,
    }
}

fn header() -> Header {
    Header {
        height: 1,
        time: ctypes::Time::from_unix(1_750_000_005, 0),
        ..Header::default()
    }
}

fn metadata(denom: &str) -> Metadata {
    Metadata {
        description: "é\n\"".into(),
        denom_units: vec![
            DenomUnit {
                denom: denom.into(),
                exponent: 0,
                aliases: vec!["old".into(), "new".into()],
            },
            DenomUnit {
                denom: "token".into(),
                exponent: 6,
                aliases: vec![],
            },
        ],
        base: denom.into(),
        display: "token".into(),
        name: "Token".into(),
        symbol: "TKN".into(),
        uri: "urn:fixture".into(),
        uri_hash: "hash".into(),
    }
}

#[test]
fn wasm_factory_authority_handoff_and_metadata_reply() -> Result<()> {
    let header = header();
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let denom = format!("factory/{ADAPTER}/test");
    let admin_key = tokenfactory::authority_key(&denom);
    let metadata_key = bank::denom_key(bank::DENOM_METADATA, denom.as_bytes());
    let mut initial = Changes::default();
    initial.set(
        tokenfactory::STORE,
        admin_key.clone(),
        ADAPTER.to_owned().encode_to_vec(),
    );
    let state = initial.overlay(&Empty);
    let mut writes = Changes::default();
    let mut activity = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut activity);
    dispatch.events.start()?;

    let transfer = sdk(
        CHANGE,
        Change {
            sender: ADAPTER.into(),
            denom: denom.clone(),
            new_admin: NEXT.into(),
        },
        ReplyOn::Success,
    );
    let reply = dispatch
        .dispatch_child(ADAPTER, transfer, 0)?
        .context("missing handoff reply")?;
    let SubMsgResult::Ok(response) = reply.result else {
        bail!("handoff rejected")
    };
    assert!(response.events.is_empty());
    assert_eq!(
        response.msg_responses[0].type_url,
        format!("{CHANGE}Response")
    );
    assert!(response.msg_responses[0].value.is_empty());
    let record = metadata(&denom);
    let mut old_admin = sdk(
        SET,
        Set {
            sender: ADAPTER.into(),
            metadata: record.clone(),
        },
        ReplyOn::Never,
    );
    let error = dispatch
        .dispatch_child(ADAPTER, old_admin.clone(), 0)
        .err()
        .context("stale admin succeeded")?;
    assert_eq!(crate::replay::contracts::rejection_code(&error), Some(3));
    old_admin.reply_on = ReplyOn::Always;
    let error = dispatch
        .dispatch_child(ADAPTER, old_admin, 0)
        .err()
        .context("replied to a stale admin rejection")?;
    assert!(
        error
            .to_string()
            .contains("contract error replies unsupported")
    );
    assert!(
        dispatch
            .changes
            .get(&state, "bank", &metadata_key)?
            .is_none()
    );

    let update = sdk(
        SET,
        Set {
            sender: NEXT.into(),
            metadata: record.clone(),
        },
        ReplyOn::Success,
    );
    let reply = dispatch
        .dispatch_child(NEXT, update, 0)?
        .context("missing metadata reply")?;
    let SubMsgResult::Ok(response) = reply.result else {
        bail!("metadata rejected")
    };
    assert!(response.events.is_empty());
    assert_eq!(response.msg_responses[0].type_url, format!("{SET}Response"));
    assert!(response.msg_responses[0].value.is_empty());
    let after = dispatch.changes.overlay(&state);
    assert_eq!(
        read(&after, tokenfactory::STORE, &admin_key)?,
        NEXT.to_owned().encode_to_vec()
    );
    assert_eq!(read(&after, "bank", &metadata_key)?, record.encode_to_vec());

    let events = dispatch.events.finish();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].ty, "change_admin");
    assert_eq!(events[0].attributes[1].value, NEXT);
    assert_eq!(events[1].ty, "set_denom_metadata");
    let expected = format!(
        r#"description:"\303\251\n\"" denom_units:<denom:"{denom}" aliases:"old" aliases:"new" > denom_units:<denom:"token" exponent:6 > base:"{denom}" display:"token" name:"Token" symbol:"TKN" uri:"urn:fixture" uri_hash:"hash" "#,
    );
    assert_eq!(events[1].attributes[1].value, expected);
    Ok(())
}

#[test]
fn wasm_factory_authority_rejects_metadata_and_signer_without_writes() -> Result<()> {
    let header = header();
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let denom = format!("factory/{ADAPTER}/test");
    let mut initial = Changes::default();
    initial.set(
        tokenfactory::STORE,
        tokenfactory::authority_key(&denom),
        ADAPTER.to_owned().encode_to_vec(),
    );
    let state = initial.overlay(&Empty);
    let mut writes = Changes::default();
    let mut activity = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut activity);

    let mut invalid = metadata(&denom);
    invalid.denom_units[1].exponent = 0;
    for (message, reason) in [
        (
            sdk(
                SET,
                Set {
                    sender: ADAPTER.into(),
                    metadata: invalid,
                },
                ReplyOn::Never,
            ),
            "denom units should be sorted",
        ),
        (
            sdk(
                SET,
                Set {
                    sender: NEXT.into(),
                    metadata: metadata(&denom),
                },
                ReplyOn::Never,
            ),
            "factory signer mismatch",
        ),
    ] {
        let error = dispatch
            .dispatch_child(ADAPTER, message, 0)
            .err()
            .context("invalid authority update succeeded")?;
        assert!(error.to_string().contains(reason), "{error:#}");
        assert_eq!(dispatch.changes.iter().count(), 0);
    }
    Ok(())
}

#[test]
fn wasm_factory_authority_rolls_back_when_the_handoff_write_runs_out_of_gas() -> Result<()> {
    let header = header();
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let denom = format!("factory/{ADAPTER}/test");
    let key = tokenfactory::authority_key(&denom);
    let admin = ADAPTER.to_owned().encode_to_vec();
    let gas = GasConfig::kv();
    let bytes = u64::try_from(key.len() + admin.len())?;
    let limit = 2 * (gas.read_cost_flat + gas.read_cost_per_byte * bytes);
    let mut initial = Changes::default();
    initial.set(tokenfactory::STORE, key.clone(), admin.clone());
    let state = initial.overlay(&Empty);
    let mut writes = Changes::default();
    let mut activity = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&state, &mut writes, &mut vm, 0, &header, &mut activity);
    dispatch.pool_meter = Some(Meter::new(limit));
    let sub = sdk(
        CHANGE,
        Change {
            sender: ADAPTER.into(),
            denom,
            new_admin: NEXT.into(),
        },
        ReplyOn::Never,
    );
    let error = dispatch
        .dispatch_child(ADAPTER, sub, 0)
        .err()
        .context("handoff exceeded its gas limit")?;
    assert_eq!(
        error.downcast_ref::<PoolOutOfGas>().map(|error| error.0),
        Some(limit + gas.write_cost_flat)
    );
    assert_eq!(dispatch.changes.iter().count(), 0);
    assert_eq!(
        dispatch.changes.get(&state, tokenfactory::STORE, &key)?,
        Some(admin)
    );
    Ok(())
}
