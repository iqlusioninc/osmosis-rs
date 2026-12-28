use super::*;
use crate::replay::{Responses, contracts::tests::Parent};
use celestia_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
use osmosis_state::Changes;

const DELEGATE: &str = "osmo1zzzzzzzztw7y68w322tgy5r7rjyr3ewv645tsh";
const OWNER: &str = "osmo12afx74mey05dpllkxsaqexhyeljstnuvsaug5y";
const TIME: Time = Time::from_unix(1_798_380_158, 871_806_841);

#[derive(serde::Deserialize)]
struct Fixture {
    tx: String,
    data: String,
    before: Parent,
}

fn fixture() -> Result<(Fixture, MsgExec)> {
    parse(include_str!("../../../../tests/fixtures/authz-v33.json"))
}

fn parse(raw: &str) -> Result<(Fixture, MsgExec)> {
    let fx: Fixture = serde_json::from_str(raw)?;
    let tx: TxRaw = decode(&hex::decode(&fx.tx)?)?;
    let body: TxBody = decode(&tx.body_bytes)?;
    let [m] = body.messages.as_slice() else {
        anyhow::bail!("expected one transaction message")
    };
    assert_eq!(m.type_url, EXEC);
    Ok((fx, decode(&m.value)?))
}

fn key() -> Result<Vec<u8>> {
    Ok(grants::authorization(
        &length_prefixed(&balances::address(OWNER)?)?,
        &length_prefixed(&balances::address(DELEGATE)?)?,
        swaps::EXACT_IN.as_bytes(),
    ))
}

#[test]
fn recorded_delegated_swap_preserves_sender_and_result() -> Result<()> {
    let (fx, request) = fixture()?;
    let Batch {
        actions: trades,
        grants,
    } = authorize(&fx.before, TIME, DELEGATE, &request.encode_to_vec())?;
    assert!(grants.iter().next().is_none());
    assert_eq!(trades.len(), 1);
    assert!(matches!(&trades[0], Authorized::Swap(trade) if trade.sender() == OWNER));
    let data = execute(&trades, |_| Ok(b"29825957".to_vec().encode_to_vec()))?;
    let results: Responses = decode(&hex::decode(fx.data)?)?;
    assert_eq!(results.responses.len(), 1);
    assert_eq!(results.responses[0].type_url, MsgExecResponse::type_url());
    assert_eq!(results.responses[0].value, data);
    Ok(())
}

#[test]
fn check_grantee_granter_and_every_message() -> Result<()> {
    let (fx, mut request) = fixture()?;
    let before = &fx.before;
    assert!(authorize(before, TIME, OWNER, &request.encode_to_vec()).is_err());
    let mut removed = Changes::default();
    removed.remove("authz", key()?);
    let absent = removed.overlay(before);
    assert!(authorize(&absent, TIME, DELEGATE, &request.encode_to_vec()).is_err());

    // Dispatching one's own messages needs no grant.
    request.grantee = OWNER.into();
    let Batch {
        actions: self_call,
        grants,
    } = authorize(&absent, TIME, OWNER, &request.encode_to_vec())?;
    assert!(grants.iter().next().is_none());
    assert!(matches!(&self_call[0], Authorized::Swap(trade) if trade.sender() == OWNER));
    request.grantee = DELEGATE.into();
    let mut second = request.msgs[0].clone();
    let mut swap: swaps::ExactIn = decode(&second.value)?;
    swap.sender = super::super::tests::ADAPTER.into();
    second.value = swap.encode_to_vec();
    request.msgs.push(second);
    assert!(authorize(before, TIME, DELEGATE, &request.encode_to_vec()).is_err());
    request.msgs[1].type_url = EXEC.into();
    assert!(authorize(before, TIME, DELEGATE, &request.encode_to_vec()).is_err());

    request.msgs = vec![request.msgs[0].clone(); MAX_ACTIONS + 1];
    assert!(authorize(before, TIME, DELEGATE, &request.encode_to_vec()).is_err());
    request.msgs.clear();
    assert!(authorize(before, TIME, DELEGATE, &request.encode_to_vec()).is_err());
    Ok(())
}

#[test]
fn expiration_and_grant_type_are_checked_before_dispatch() -> Result<()> {
    let (fx, request) = fixture()?;
    let bytes = request.encode_to_vec();
    let key = key()?;
    let mut grant: Grant = decode(&read(&fx.before, "authz", &key)?)?;
    let allowed = |g: &Grant| {
        let mut writes = Changes::default();
        writes.set("authz", key.clone(), g.encode_to_vec());
        authorize(&writes.overlay(&fx.before), TIME, DELEGATE, &bytes).is_ok()
    };
    grant.expiration = Some(TIME.to_proto());
    assert!(allowed(&grant));
    grant.expiration = Some(Time::from_unix(TIME.seconds, TIME.nanos - 1).to_proto());
    assert!(!allowed(&grant));
    grant.expiration = Some(Time::from_unix(TIME.seconds, 1_000_000_000).to_proto());
    assert!(!allowed(&grant));
    grant.expiration = None;
    assert!(allowed(&grant));
    grant.authorization.as_mut().context("missing grant")?.value = GenericAuthorization {
        msg: swaps::GAMM_EXACT_IN.into(),
    }
    .encode_to_vec();
    assert!(!allowed(&grant));
    grant
        .authorization
        .as_mut()
        .context("missing grant")?
        .type_url = EXEC.into();
    assert!(!allowed(&grant));
    grant.authorization = None;
    assert!(!allowed(&grant));
    Ok(())
}

#[test]
fn contract_call_spends_the_granters_funds_under_a_distinct_grant() -> Result<()> {
    let (fx, request) = parse(include_str!(
        "../../../../tests/fixtures/authz-contract-v33.json"
    ))?;
    let time = Time::from_unix(1_798_380_648, 879_672_287);
    let signer = &request.grantee;
    let bytes = request.encode_to_vec();
    let Batch { actions, grants } = authorize(&fx.before, time, signer, &bytes)?;
    assert!(grants.iter().next().is_none());
    let [Authorized::Contract(exec)] = actions.as_slice() else {
        anyhow::bail!("expected an authorized contract call")
    };
    assert_eq!(exec.sender, "osmo1zzzzzzzzzr6n4jzs7c2gfzwpr8qnms5m4hjgtf");
    assert_ne!(&exec.sender, signer);
    assert_eq!(exec.funds.len(), 1);
    assert_eq!(exec.funds[0].amount, b"1395671");
    let key = grants::authorization(
        &length_prefixed(&balances::address(&exec.sender)?)?,
        &length_prefixed(&balances::address(signer)?)?,
        amino::EXECUTE.as_bytes(),
    );
    let mut changes = Changes::default();
    changes.remove("authz", key.clone());
    assert!(authorize(&changes.overlay(&fx.before), time, signer, &bytes).is_err());
    let mut grant: Grant = decode(&read(&fx.before, "authz", &key)?)?;
    grant.authorization.as_mut().context("missing grant")?.value = GenericAuthorization {
        msg: swaps::EXACT_IN.into(),
    }
    .encode_to_vec();
    changes.set("authz", key, grant.encode_to_vec());
    assert!(authorize(&changes.overlay(&fx.before), time, signer, &bytes).is_err());
    assert!(authorize(&fx.before, time, &exec.sender, &bytes).is_err());
    Ok(())
}
