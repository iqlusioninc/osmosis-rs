//! A grantee signs while a separate withdrawal account receives commission.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, tx};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const DELEGATE: &str = "osmo10w2euctskhzkatulcwjkzfm57kwhsag8hnyzcx";
const VALIDATOR: &str = "osmovaloper1nna7k5lywn99cd63elcfqm6p8c5c4qcu6ex2gp";
const RECIPIENT: &str = "osmo1p7d8mnjttcszv34pk2a5yyug3474mhff4twwa6";

#[test]
fn authorized_commission_pays_the_configured_withdrawal_address() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/authz-commission-79271696.json"
    ))?);
    let hash = hex::decode("3AA8BBCD62484517822174A8B21EEC133F424F48DC6E8918EB0EF37495BD45DF")?;
    let mut follower = Follower::for_replay(&rpc, 79_271_696, &hash, Config::default())?;
    let now = Time::from_unix(1_798_394_460, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &block.header)?;
    let mut ante = Changes::default();
    let tx = tx::authenticate_at(&before, block, 1, &mut ante, Some(&mut vm))?.tx;
    assert_eq!(tx.sender, DELEGATE);
    assert_eq!(tx.messages[0].type_url, EXEC);
    let parent = ante.overlay(&before);
    let delivery = run_messages(&parent, &block.header, &tx, Some(&mut vm), 1)?;
    let transition = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(&next.previous_results()[1..2])?;
    check_balances(&after, &transition.changes, 2)?;
    let mut count = 0;
    for (name, key, value) in transition.changes.iter() {
        if name != "bank" {
            assert_eq!(name, "distribution");
            assert_eq!(value, after.get(name, key)?.as_deref());
            count += 1;
        }
    }
    assert_eq!(count, 2);
    let recipient = balances::address(RECIPIENT)?;
    let credit = [b"\x02\x14".as_slice(), &recipient, b"uosmo"].concat();
    let balance = |state: &State<'_>| crate::replay::amount(&read(state, "bank", &credit)?);
    assert_eq!(
        balance(&after)?.checked_sub(&balance(&before)?)?,
        crate::fees::Int::from_u64(6_421_722)
    );
    check_authorization(&before, &after, block.header.time, &tx.messages[0].value)
}

fn check_authorization(
    before: &impl OrderedStore,
    after: &impl Store,
    now: Time,
    bytes: &[u8],
) -> Result<()> {
    let key = grants::authorization(
        &length_prefixed(&crate::replay::staking::operator(VALIDATOR)?)?,
        &length_prefixed(&balances::address(DELEGATE)?)?,
        crate::replay::rewards::withdraw::COMMISSION.as_bytes(),
    );
    let raw = read(before, "authz", &key)?;
    assert_eq!(read(after, "authz", &key)?, raw);
    let mut shadow = Changes::default();
    shadow.remove("authz", key.clone());
    assert!(authorize(&shadow.overlay(before), now, DELEGATE, bytes).is_err());
    let mut grant: Grant = decode(&raw)?;
    grant.expiration = Some(Time::from_unix(now.seconds - 1, 0).to_proto());
    shadow.set("authz", key.clone(), grant.encode_to_vec());
    assert!(
        authorize(&shadow.overlay(before), now, DELEGATE, bytes)
            .is_err_and(|e| e.to_string().contains("authorization expired"))
    );
    grant.expiration = Some(now.to_proto());
    shadow.set("authz", key.clone(), grant.encode_to_vec());
    authorize(&shadow.overlay(before), now, DELEGATE, bytes)?;
    let auth = grant.authorization.as_mut().context("missing grant")?;
    auth.value = GenericAuthorization {
        msg: send::MSG_SEND.into(),
    }
    .encode_to_vec();
    shadow.set("authz", key, grant.encode_to_vec());
    assert!(
        authorize(&shadow.overlay(before), now, DELEGATE, bytes)
            .is_err_and(|e| e.to_string().contains("authorization message mismatch"))
    );
    Ok(())
}
