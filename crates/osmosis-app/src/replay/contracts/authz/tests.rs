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

// The first transaction is a delegated swap. Authenticate the signed
// request and check the exact point at which the keeper returns code 5.
#[test]
fn recorded_pool_payment_rejects_only_the_authorized_swap() -> Result<()> {
    use crate::fees::{self, Int};
    use crate::pools::CosmWasmPool;
    use crate::replay::{Delivery, contracts, recorded::Recording, tx};
    use osmosis_verify::chain::{Config, Follower};
    use osmosis_verify::state::State;
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/authz-pool-79301860.json"
    ))?);
    let anchor = hex::decode("10DE2581749235E84983334396FAF29B3B1676527895F8D0D205613A38F5E1AD")?;
    let mut follower = Follower::new(&rpc, 79_301_860, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_420_269, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let before = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let header = &block.block().header;
    let raw = &block.block().data.txs[0].0;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&before, header, raw, 1, &mut ante)?;
    assert_eq!(tx.sender, DELEGATE);
    let [message] = tx.messages.as_slice() else {
        anyhow::bail!("expected one message")
    };
    assert_eq!(message.type_url, EXEC);
    let store = ante.overlay(&before);
    let batch = authorize(&store, header.time, &tx.sender, &message.value)?;
    let [Authorized::Swap(trade)] = batch.actions.as_slice() else {
        anyhow::bail!("expected one swap")
    };
    assert_eq!(trade.sender(), OWNER);
    let path = trade
        .contract_input(&store)?
        .context("expected contract pool")?;
    let error = path
        .settle(|denom, leg, value, _, last| {
            assert!(last);
            assert!(leg.contract);
            assert_eq!(leg.hop.pool_id, 3497);
            let pool = CosmWasmPool::load(&store, leg.hop.pool_id)?;
            let owner = balances::address(OWNER)?;
            let address = balances::address(&pool.address)?;
            let fee = fees::trading_pair_fee(&store, denom, &leg.hop.token_out)?;
            let quote = fees::exact_in(value, &fee)?;
            assert_eq!(quote.net, Int::from_u64(32_810_382));
            for view in [&before, &after] {
                let funds = balances::spendable_balance(view, OWNER, denom)?;
                assert_eq!(funds.spendable, Int::from_u64(10_000_000));
            }
            contracts::exact_in::pay_input(&store, &owner, &address, denom, &quote, 0)?;
            anyhow::bail!("expected bank rejection")
        })
        .err()
        .context("expected failed payment")?;
    assert!(error.is::<contracts::UnpaidPoolInput>(), "{error:#}");
    let failed = Delivery::failed_execution(&tx, error)?;
    let result = &next.previous_results()[0];
    assert_eq!(result.code, 5);
    assert_eq!(failed.receipt.code, result.code);
    assert_eq!(failed.receipt.gas_wanted, result.gas_wanted);
    assert!(failed.changes.iter().next().is_none());
    assert_eq!(before.get("authz", &key()?)?, after.get("authz", &key()?)?);
    // Only the grantee's fee and incremented sequence survive.
    let account = cosmos_sdk_store::auth::account_key(&tx.address);
    assert_eq!(store.get("acc", &account)?, after.get("acc", &account)?);
    assert_eq!(
        balances::balance(&store, DELEGATE, "uosmo")?,
        balances::balance(&after, DELEGATE, "uosmo")?
    );
    Ok(())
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

const SPLIT_TIME: Time = Time::from_unix(1_798_383_396, 51_673_745);
const SPLIT_OWNER: &str = "osmo172hmzpf0c59tz5sfvmwu9gwsyh8vqdpemnur5c";

fn split_fixture() -> Result<(Fixture, MsgExec)> {
    parse(include_str!(
        "../../../../tests/fixtures/authz-split-v33.json"
    ))
}

#[test]
fn split_route_grant_is_distinct_from_single_route_permission() -> Result<()> {
    let (fx, request) = split_fixture()?;
    let signer = &request.grantee;
    let bytes = request.encode_to_vec();
    let owner = length_prefixed(&balances::address(SPLIT_OWNER)?)?;
    let delegate = length_prefixed(&balances::address(signer)?)?;
    let key = grants::authorization(&owner, &delegate, swaps::SPLIT_IN.as_bytes());
    let mut grant: Grant = decode(&read(&fx.before, "authz", &key)?)?;
    let mut edits = Changes::default();
    edits.remove("authz", key.clone());
    grant
        .authorization
        .as_mut()
        .context("missing permission")?
        .value = GenericAuthorization {
        msg: swaps::EXACT_IN.into(),
    }
    .encode_to_vec();
    let other = grants::authorization(&owner, &delegate, swaps::EXACT_IN.as_bytes());
    edits.set("authz", other, grant.encode_to_vec());
    assert!(authorize(&edits.overlay(&fx.before), SPLIT_TIME, signer, &bytes).is_err());
    edits.set("authz", key, grant.encode_to_vec());
    assert!(authorize(&edits.overlay(&fx.before), SPLIT_TIME, signer, &bytes).is_err());
    Ok(())
}

#[test]
fn delegated_split_keeps_both_contract_visits_and_combines_the_output() -> Result<()> {
    use crate::fees::Int;
    let (fx, request) = split_fixture()?;
    let batch = authorize(
        &fx.before,
        SPLIT_TIME,
        &request.grantee,
        &request.encode_to_vec(),
    )?;
    let [Authorized::Swap(trade)] = batch.actions.as_slice() else {
        anyhow::bail!("expected a delegated swap")
    };
    assert!(batch.grants.iter().next().is_none());
    assert_eq!(trade.sender(), SPLIT_OWNER);
    // The recorded grant and tx are real. Model the dispatch table and
    // return each pool's observed output to isolate path and response order.
    let mut routes = Changes::default();
    routes.set(
        "params",
        b"poolmanager/ReducedTakerFeeByWhitelist".to_vec(),
        b"[]".to_vec(),
    );
    for id in [3497_u64, 2926, 1464, 2928] {
        routes.remove("gamm", [&[2][..], &id.to_be_bytes()].concat());
        routes.set(
            "poolmanager",
            format!("\x02{id}").into_bytes(),
            vec![8, if id == 3497 { 3 } else { 2 }],
        );
    }
    let paths = trade
        .contract_input(&routes.overlay(&fx.before))?
        .context("expected mixed route")?;
    let mut legs = [
        (3497, 4_012_488, 1, 4_012_488),
        (2926, 4_012_488, 0, 20_164_449),
        (3497, 1_003_122, 1, 1_003_122),
        (1464, 1_003_122, 1, 42_965_404),
        (2928, 42_965_404, 0, 5_084_489),
    ]
    .into_iter();
    let combined = paths.settle(|_, leg, input, limit, _| {
        let (id, amount, bound, out) = legs.next().context("unexpected hop")?;
        assert_eq!(leg.hop.pool_id, id);
        assert_eq!(leg.contract, id == 3497);
        assert_eq!(input, &Int::from_u64(amount));
        assert_eq!(limit, &Int::from_u64(bound));
        Ok(Int::from_u64(out))
    })?;
    assert!(legs.next().is_none());
    let result = execute(&batch.actions, |_| Ok(combined.clone()))?;
    let expected: Responses = decode(&hex::decode(fx.data)?)?;
    assert_eq!(expected.responses.len(), 1);
    assert_eq!(expected.responses[0].value, result);
    Ok(())
}
