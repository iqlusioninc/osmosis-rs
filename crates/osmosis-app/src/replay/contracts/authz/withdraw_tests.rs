//! The delegate signs and pays the transaction fee. The principal and
//! both spread rewards belong to the owner of the position.
use super::*;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, tx};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const OWNER: &str = "osmo1y2x6q7x762e2mpqhe26cr889mkl633mh3p9dg0";
const DELEGATE: &str = "osmo13zmr33tfjq2z2hjxj23pruj2es85tcy5tqm4uy";
const URL: &str = "/osmosis.concentratedliquidity.v1beta1.MsgWithdrawPosition";
const CL: &str = "concentratedliquidity";

fn grant_key() -> Result<Vec<u8>> {
    Ok(grants::authorization(
        &length_prefixed(&balances::address(OWNER)?)?,
        &length_prefixed(&balances::address(DELEGATE)?)?,
        URL.as_bytes(),
    ))
}

#[test]
fn delegated_withdrawal_pays_the_owner_and_closes_an_inactive_position() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/position-exit-79258473.json"
    ))?);
    let hash = hex::decode("2A5CB138C3E3CD0DA5803EA9072848E56146C92FA9509D152A39B53249C6979A")?;
    let mut follower = Follower::for_replay(&rpc, 79_258_473, &hash, Config::default())?;
    let now = Time::from_unix(1_798_383_660, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &block.header)?;
    let mut ante = Changes::default();
    let tx = tx::authenticate_at(&before, block, 0, &mut ante, Some(&mut vm))?.tx;
    assert_eq!(tx.sender, DELEGATE);
    assert_eq!(tx.messages[0].type_url, EXEC);
    let parent = ante.overlay(&before);
    let delivery = run_messages(&parent, &block.header, &tx, Some(&mut vm), 0)?;
    let transition = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(next.previous_results())?;
    check_balances(&after, &transition.changes, 5)?;
    let key = grant_key()?;
    assert_eq!(read(&before, "authz", &key)?, read(&after, "authz", &key)?);
    let mut records = 0;
    for (name, key, value) in transition.changes.iter() {
        if name == "bank" {
            continue;
        }
        assert_eq!(name, CL);
        let actual = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{name}/{}", hex::encode(key));
        records += 1;
    }
    // Two boundaries, the pool, three position keys, seven global
    // accumulators and their corresponding position records.
    assert_eq!(records, 20);
    assert!(
        transition
            .changes
            .overlay(&parent)
            .get(CL, b"\x0815545153")?
            .is_none()
    );
    Ok(())
}

#[test]
fn delegated_withdrawal_requires_a_live_grant_for_its_message_type() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/position-exit-79258473.json"
    ))?);
    let hash = hex::decode("2A5CB138C3E3CD0DA5803EA9072848E56146C92FA9509D152A39B53249C6979A")?;
    let mut follower = Follower::for_replay(&rpc, 79_258_473, &hash, Config::default())?;
    let verified = follower.advance(&rpc, Time::from_unix(1_798_383_660, 0))?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &block.header)?;
    let tx = tx::authenticate_at(&before, block, 0, &mut Changes::default(), Some(&mut vm))?.tx;
    let bytes = &tx.messages[0].value;
    let key = grant_key()?;
    let mut original: Grant = decode(&read(&before, "authz", &key)?)?;
    let now = block.header.time;
    let mut shadow = Changes::default();
    shadow.remove("authz", key.clone());
    assert!(authorize(&shadow.overlay(&before), now, DELEGATE, bytes).is_err());
    original.expiration = Some(Time::from_unix(now.seconds - 1, 0).to_proto());
    shadow.set("authz", key.clone(), original.encode_to_vec());
    assert!(
        authorize(&shadow.overlay(&before), now, DELEGATE, bytes)
            .is_err_and(|err| err.to_string().contains("authorization expired"))
    );
    original.expiration = Some(now.to_proto());
    shadow.set("authz", key.clone(), original.encode_to_vec());
    authorize(&shadow.overlay(&before), now, DELEGATE, bytes)?;
    let auth = original.authorization.as_mut().context("missing grant")?;
    auth.value = GenericAuthorization {
        msg: send::MSG_SEND.into(),
    }
    .encode_to_vec();
    shadow.set("authz", key, original.encode_to_vec());
    assert!(
        authorize(&shadow.overlay(&before), now, DELEGATE, bytes)
            .is_err_and(|err| err.to_string().contains("authorization message mismatch"))
    );
    Ok(())
}
