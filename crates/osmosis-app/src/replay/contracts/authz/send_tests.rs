use super::*;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, send, tx};
use celestia_proto::cosmos::bank::v1beta1::SendAuthorization;
use osmosis_state::Changes;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const OWNER: &str = "osmo1ych3kkm5cw57w5kml5vvrmzueezvyrlpcfsrhc";
const DELEGATE: &str = "osmo16yg0jkkf6w5kgxkkz70kfyd8zdy986e8p2gfj2";

fn key() -> Result<Vec<u8>> {
    Ok(grants::authorization(
        &length_prefixed(&balances::address(OWNER)?)?,
        &length_prefixed(&balances::address(DELEGATE)?)?,
        send::MSG_SEND.as_bytes(),
    ))
}

fn permission(store: &impl Store) -> Result<SendAuthorization> {
    let grant: Grant = decode(&read(store, "authz", &key()?)?)?;
    let wrapped = grant.authorization.context("missing permission")?;
    assert_eq!(wrapped.type_url, SendAuthorization::type_url());
    decode(&wrapped.value)
}

#[test]
fn delegated_send_matches_the_signed_grant_and_both_balances() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/authz-send-79257817.json"
    ))?);
    let hash = hex::decode("48C716BB792E72F57CBB132C4234E0582D820B6610B959FCEE52843A70276953")?;
    let mut follower = Follower::for_replay(&rpc, 79_257_817, &hash, Config::default())?;
    let now = Time::from_unix(1_798_383_660, 0);
    let verified = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), &block.header)?;
    let mut ante = Changes::default();
    let admission = tx::authenticate_at(&before, block, 0, &mut ante, Some(&mut vm))?;
    let tx = admission.tx;
    assert_eq!(tx.sender, DELEGATE);
    assert_eq!(tx.messages[0].type_url, EXEC);
    // ICS-23 cannot prove absence adjacent to the empty reverse index.
    // Supply only this default for the offline test. Full replay reads IAVL.
    assert!(before.get("bank", b"\x04uosmo").is_err());
    let mut policy = Changes::default();
    policy.remove("bank", b"\x04uosmo".to_vec());
    let parent = policy.overlay(&before);
    let staged = ante.overlay(&parent);
    let mut expected = permission(&before)?;
    assert_eq!(expected.allow_list.len(), 7);
    assert_eq!(expected.spend_limit.len(), 2);
    let native = expected
        .spend_limit
        .iter_mut()
        .find(|coin| coin.denom == "uosmo")
        .context("missing uosmo")?;
    assert_eq!(native.amount, "10845596555");
    native.amount = "10819337140".into();
    assert_eq!(permission(&after)?, expected);
    let delivery = run_messages(&staged, &block.header, &tx, Some(&mut vm), 0)?;
    let transition = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(next.previous_results())?;
    check_balances(&after, &transition.changes, 2)?;
    assert_eq!(transition.changes.iter().count(), 5);
    let updated = transition.changes.overlay(&staged);
    assert_eq!(
        read(&updated, "authz", &key()?)?,
        read(&after, "authz", &key()?)?
    );
    Ok(())
}

use crate::replay::contracts::tests::Parent;
use celestia_proto::Any;
use celestia_proto::cosmos::{
    auth::v1beta1::BaseAccount, authz::v1beta1::GrantQueueItem, base::v1beta1::Coin,
};

const EXPIRES: Time = Time::from_unix(1_859_232_864, 499_456_999);

fn setup(limit: &str, allowed: &[&str], expires: Option<Time>) -> Result<Changes> {
    let mut changes = Changes::default();
    let owner = BaseAccount {
        address: OWNER.into(),
        ..Default::default()
    };
    let wrapped = Any {
        type_url: BaseAccount::type_url(),
        value: owner.encode_to_vec(),
    };
    changes.set(
        "acc",
        cosmos_sdk_store::auth::account_key(&balances::address(OWNER)?),
        wrapped.encode_to_vec(),
    );
    let permission = SendAuthorization {
        spend_limit: vec![Coin {
            denom: "uosmo".into(),
            amount: limit.into(),
        }],
        allow_list: allowed.iter().map(|addr| (*addr).into()).collect(),
    };
    let grant = Grant {
        expiration: expires.map(|time| time.to_proto()),
        authorization: Some(Any {
            type_url: SendAuthorization::type_url(),
            value: permission.encode_to_vec(),
        }),
    };
    changes.set("authz", key()?, grant.encode_to_vec());
    Ok(changes)
}

fn request(amounts: &[u64]) -> Vec<u8> {
    let msgs = amounts
        .iter()
        .map(|quantity| {
            let msg = send::Send {
                from: OWNER.into(),
                to: DELEGATE.into(),
                coins: vec![crate::replay::Coin {
                    denom: "uosmo".into(),
                    amount: quantity.to_string().into_bytes(),
                }],
            };
            Any {
                type_url: send::MSG_SEND.into(),
                value: msg.encode_to_vec(),
            }
        })
        .collect();
    MsgExec {
        grantee: DELEGATE.into(),
        msgs,
    }
    .encode_to_vec()
}

#[test]
fn delegated_sends_spend_the_grant_once_across_the_entire_batch() -> Result<()> {
    let empty: Parent = serde_json::from_str("[]")?;
    let initial = setup("9", &[], None)?;
    let state = initial.overlay(&empty);
    let partial = authorize(&state, EXPIRES, DELEGATE, &request(&[4, 3]))?;
    let left = permission(&partial.grants.overlay(&state))?;
    assert_eq!(left.spend_limit[0].amount, "2");
    let exact = authorize(&state, EXPIRES, DELEGATE, &request(&[4, 5]))?;
    assert!(
        exact
            .grants
            .overlay(&state)
            .get("authz", &key()?)?
            .is_none()
    );
    assert_eq!(exact.grants.iter().count(), 1);
    for amounts in [&[5, 5][..], &[4, 5, 1], &[0], &[10]] {
        assert!(authorize(&state, EXPIRES, DELEGATE, &request(amounts)).is_err());
    }
    assert_eq!(permission(&state)?.spend_limit[0].amount, "9");
    Ok(())
}

#[test]
fn delegated_send_exhaustion_updates_only_the_matching_expiration_entry() -> Result<()> {
    let empty: Parent = serde_json::from_str("[]")?;
    let mut initial = setup("7", &[DELEGATE], Some(EXPIRES))?;
    let queue = grants::authorization_expiry(
        b"2028-11-30T21:34:24.499456999",
        &length_prefixed(&balances::address(OWNER)?)?,
        &length_prefixed(&balances::address(DELEGATE)?)?,
    );
    let bytes = request(&[7]);
    assert!(authorize(&initial.overlay(&empty), EXPIRES, DELEGATE, &bytes).is_err());
    for (before, after) in [
        (
            vec![send::MSG_SEND, "other", "last"],
            Some(vec!["last", "other"]),
        ),
        (vec![send::MSG_SEND], Some(vec![])),
        (vec!["other"], None),
    ] {
        let item = GrantQueueItem {
            msg_type_urls: before.into_iter().map(String::from).collect(),
        };
        initial.set("authz", queue.clone(), item.encode_to_vec());
        let state = initial.overlay(&empty);
        let batch = authorize(&state, EXPIRES, DELEGATE, &bytes)?;
        let result = batch.grants.overlay(&state);
        assert!(result.get("authz", &key()?)?.is_none());
        if let Some(expected) = after {
            let item: GrantQueueItem = decode(&read(&result, "authz", &queue)?)?;
            assert_eq!(item.msg_type_urls, expected);
            assert_eq!(batch.grants.iter().count(), 2);
        } else {
            assert_eq!(batch.grants.iter().count(), 1);
        }
    }
    Ok(())
}

#[test]
fn delegated_send_checks_recipient_expiration_and_identity() -> Result<()> {
    let empty: Parent = serde_json::from_str("[]")?;
    let bytes = request(&[1]);
    let denied = setup("7", &[OWNER], Some(EXPIRES))?;
    let result = authorize(&denied.overlay(&empty), EXPIRES, DELEGATE, &bytes);
    assert!(
        result
            .err()
            .context("allowed wrong recipient")?
            .to_string()
            .contains("recipient")
    );
    let mut initial = setup("7", &[DELEGATE], Some(EXPIRES))?;
    let state = initial.overlay(&empty);
    assert!(authorize(&state, EXPIRES, DELEGATE, &bytes).is_ok());
    let later = Time::from_unix(1_859_232_864, 499_457_000);
    assert!(authorize(&state, later, DELEGATE, &bytes).is_err());
    assert!(authorize(&state, EXPIRES, OWNER, &bytes).is_err());
    initial.remove("authz", key()?);
    assert!(authorize(&initial.overlay(&empty), EXPIRES, DELEGATE, &bytes).is_err());
    Ok(())
}

#[test]
fn delegated_multi_denom_send_spends_each_authorized_balance() -> Result<()> {
    let empty: Parent = serde_json::from_str("[]")?;
    let mut initial = setup("9", &[], None)?;
    let mut grant: Grant = decode(&read(&initial.overlay(&empty), "authz", &key()?)?)?;
    let auth = grant.authorization.as_mut().context("missing grant")?;
    let mut limit = SendAuthorization::decode(auth.value.as_slice())?;
    limit.spend_limit.insert(
        0,
        Coin {
            denom: "uatom".into(),
            amount: "3".into(),
        },
    );
    auth.value = limit.encode_to_vec();
    initial.set("authz", key()?, grant.encode_to_vec());
    let state = initial.overlay(&empty);
    let spend = |amount: u64| -> Result<Vec<u8>> {
        let mut exec = MsgExec::decode(request(&[7]).as_slice())?;
        let mut msg = send::Send::decode(exec.msgs[0].value.as_slice())?;
        msg.coins.insert(
            0,
            crate::replay::Coin {
                denom: "uatom".into(),
                amount: amount.to_string().into_bytes(),
            },
        );
        exec.msgs[0].value = msg.encode_to_vec();
        Ok(exec.encode_to_vec())
    };
    let partial = authorize(&state, EXPIRES, DELEGATE, &spend(3)?)?;
    let remaining = permission(&partial.grants.overlay(&state))?;
    assert_eq!(remaining.spend_limit.len(), 1);
    assert_eq!(remaining.spend_limit[0].denom, "uosmo");
    assert_eq!(remaining.spend_limit[0].amount, "2");
    assert!(authorize(&state, EXPIRES, DELEGATE, &spend(4)?).is_err());
    Ok(())
}
