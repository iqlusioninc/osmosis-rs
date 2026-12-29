//! Exercise grants over the signed direct delegation recording, with a
//! different grantee. Compare all staking, bank and reward writes.

use super::*;
use crate::replay::{recorded::Recording, staking::delegate, tx};
use celestia_proto::cosmos::{
    base::v1beta1::Coin,
    staking::v1beta1::{
        MsgDelegate, StakeAuthorization,
        stake_authorization::{Policy, Validators},
    },
};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const GRANTEE: &str = "osmo16yg0jkkf6w5kgxkkz70kfyd8zdy986e8p2gfj2";

fn grant(address: &str, max_tokens: Option<Coin>) -> Grant {
    let stake = StakeAuthorization {
        max_tokens,
        policy: Some(Policy::AllowList(Validators {
            address: vec![address.into()],
        })),
        authorization_type: celestia_proto::cosmos::staking::v1beta1::AuthorizationType::Delegate
            as i32,
    };
    Grant {
        authorization: Some(celestia_proto::Any {
            type_url: StakeAuthorization::type_url(),
            value: stake.encode_to_vec(),
        }),
        expiration: None,
    }
}

#[test]
fn staking_grant_debits_the_owner_and_rewrites_an_unlimited_approval() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/delegate-79255752.json"
    ))?);
    let anchor = hex::decode("25FC1457A5FA640CFF7F2ED15A6600E14B1322DE4C33F47EF45FAC833C3178A9")?;
    let mut follower = Follower::new(&rpc, 79_255_752, &anchor, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_380_800, 0))?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, header, &block.block().data.txs[2].0, 3, &mut ante)?;
    let message = &tx.messages[0];
    let action: MsgDelegate = decode(&message.value)?;
    let key = grants::authorization(
        &length_prefixed(&tx.address)?,
        &length_prefixed(&balances::address(GRANTEE)?)?,
        delegate::DELEGATE.as_bytes(),
    );
    let approval = grant(&action.validator_address, None).encode_to_vec();
    ante.set("authz", key.clone(), approval.clone());
    let staged = ante.overlay(&parent);
    let request = MsgExec {
        grantee: GRANTEE.into(),
        msgs: vec![decode(&message.encode_to_vec())?],
    };
    let mut direct = Changes::default();
    delegate::apply(&staged, header.height, &tx, &message.value, &mut direct)?;
    direct.set("authz", key, approval);
    let mut changes = Changes::default();
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), header)?;
    let mut touched = swaps::Activity::default();
    let mut dispatch = Dispatch::new(&staged, &mut changes, &mut vm, 2, header, &mut touched);
    let result = dispatch.exec(GRANTEE, &request.encode_to_vec(), 1)?;
    let response: MsgExecResponse = decode(&result)?;
    assert_eq!(response.results, vec![Vec::<u8>::new()]);
    assert!(changes.iter().eq(direct.iter()));
    Ok(())
}

const OWNER: &str = "osmo1ych3kkm5cw57w5kml5vvrmzueezvyrlpcfsrhc";
const OPERATOR: &str = "osmovaloper1czsuul2n7252wcrvk9dvjcjg2qn2qcdd9ue74s";

fn coin(n: u64) -> Coin {
    Coin {
        denom: "uosmo".into(),
        amount: n.to_string(),
    }
}

fn request(validator: &str, amounts: &[u64]) -> Vec<u8> {
    let msgs = amounts
        .iter()
        .map(|n| celestia_proto::Any {
            type_url: delegate::DELEGATE.into(),
            value: MsgDelegate {
                delegator_address: OWNER.into(),
                validator_address: validator.into(),
                amount: Some(coin(*n)),
            }
            .encode_to_vec(),
        })
        .collect();
    MsgExec {
        grantee: GRANTEE.into(),
        msgs,
    }
    .encode_to_vec()
}

#[test]
fn repeated_delegations_share_the_limit_and_expiry_queue() -> Result<()> {
    use crate::replay::contracts::tests::Parent;
    use celestia_proto::cosmos::auth::v1beta1::BaseAccount;

    let empty: Parent = serde_json::from_str("[]")?;
    let mut initial = Changes::default();
    let account = BaseAccount {
        address: OWNER.into(),
        ..Default::default()
    };
    let owner = balances::address(OWNER)?;
    initial.set(
        "acc",
        cosmos_sdk_store::auth::account_key(&owner),
        celestia_proto::Any {
            type_url: BaseAccount::type_url(),
            value: account.encode_to_vec(),
        }
        .encode_to_vec(),
    );
    let expires = Time::from_unix(100, 0);
    let mut stored = grant(OPERATOR, Some(coin(9)));
    stored.expiration = Some(expires.to_proto());
    let a = length_prefixed(&owner)?;
    let b = length_prefixed(&balances::address(GRANTEE)?)?;
    let key = grants::authorization(&a, &b, delegate::DELEGATE.as_bytes());
    initial.set("authz", key.clone(), stored.encode_to_vec());
    let queue = grants::authorization_expiry(sortable(100, 0).as_bytes(), &a, &b);
    let item = GrantQueueItem {
        msg_type_urls: vec![delegate::DELEGATE.into(), send::MSG_SEND.into()],
    };
    initial.set("authz", queue.clone(), item.encode_to_vec());
    let state = initial.overlay(&empty);

    let partial = authorize(&state, expires, GRANTEE, &request(OPERATOR, &[3, 4]))?;
    let left: Grant = decode(&read(&partial.grants.overlay(&state), "authz", &key)?)?;
    let mut expected = grant(OPERATOR, Some(coin(2)));
    expected.expiration = Some(expires.to_proto());
    assert_eq!(left, expected);
    let exhausted = authorize(&state, expires, GRANTEE, &request(OPERATOR, &[7, 2]))?;
    let result = exhausted.grants.overlay(&state);
    assert!(result.get("authz", &key)?.is_none());
    let rest: GrantQueueItem = decode(&read(&result, "authz", &queue)?)?;
    assert_eq!(rest.msg_type_urls, [send::MSG_SEND]);
    for amounts in [&[5, 5][..], &[9, 1], &[0]] {
        assert!(authorize(&state, expires, GRANTEE, &request(OPERATOR, amounts)).is_err());
    }
    assert!(authorize(&state, expires, GRANTEE, &request("other", &[1])).is_err());
    assert!(
        authorize(
            &state,
            Time::from_unix(100, 1),
            GRANTEE,
            &request(OPERATOR, &[1])
        )
        .is_err()
    );
    assert_eq!(read(&state, "authz", &key)?, stored.encode_to_vec());
    Ok(())
}

#[test]
fn bounded_delegation_batches_check_each_owner_and_preserve_order() -> Result<()> {
    use crate::replay::contracts::tests::Parent;
    use bech32::{ToBase32 as _, Variant};
    use celestia_proto::cosmos::auth::v1beta1::BaseAccount;

    let empty: Parent = serde_json::from_str("[]")?;
    let mut initial = Changes::default();
    let grantee = length_prefixed(&balances::address(GRANTEE)?)?;
    let now = Time::from_unix(100, 0);
    let mut batch = MsgExec {
        grantee: GRANTEE.into(),
        msgs: Vec::new(),
    };
    let mut owners = Vec::new();
    for i in 1u8..=65 {
        let raw = [i; 20];
        let owner = bech32::encode("osmo", raw.to_base32(), Variant::Bech32)?;
        let account = BaseAccount {
            address: owner.clone(),
            ..Default::default()
        };
        initial.set(
            "acc",
            cosmos_sdk_store::auth::account_key(&raw),
            celestia_proto::Any {
                type_url: BaseAccount::type_url(),
                value: account.encode_to_vec(),
            }
            .encode_to_vec(),
        );
        let key = grants::authorization(
            &length_prefixed(&raw)?,
            &grantee,
            delegate::DELEGATE.as_bytes(),
        );
        let action = MsgDelegate {
            delegator_address: owner.clone(),
            validator_address: OPERATOR.into(),
            amount: Some(coin(u64::from(i))),
        };
        batch.msgs.push(celestia_proto::Any {
            type_url: delegate::DELEGATE.into(),
            value: action.encode_to_vec(),
        });
        owners.push(owner);
        if i == 22 {
            // The last sender may not use a preceding owner's permission.
            assert!(
                authorize(
                    &initial.overlay(&empty),
                    now,
                    GRANTEE,
                    &batch.encode_to_vec()
                )
                .is_err()
            );
        }
        initial.set("authz", key, grant(OPERATOR, None).encode_to_vec());
        if matches!(i, 22 | 37 | 64) {
            assert!(
                authorize_batch(
                    &initial.overlay(&empty),
                    now,
                    GRANTEE,
                    &batch.encode_to_vec(),
                    2
                )
                .is_err_and(|err| err.to_string().contains("message count"))
            );
            let accepted = authorize(
                &initial.overlay(&empty),
                now,
                GRANTEE,
                &batch.encode_to_vec(),
            )?;
            assert_eq!(accepted.grants.iter().count(), usize::from(i));
            let actual: Vec<_> = accepted
                .actions
                .iter()
                .map(|action| match action {
                    Authorized::Delegate(msg) => msg.delegator_address.as_str(),
                    _ => unreachable!("delegation changed type"),
                })
                .collect();
            assert_eq!(actual, owners);
        }
    }
    let state = initial.overlay(&empty);
    assert!(
        authorize(&state, now, GRANTEE, &batch.encode_to_vec())
            .is_err_and(|e| e.to_string().contains("message count"))
    );
    batch.msgs.truncate(MAX_ACTIONS + 1);
    batch.msgs[MAX_ACTIONS].type_url = send::MSG_SEND.into();
    assert!(
        authorize(&state, now, GRANTEE, &batch.encode_to_vec())
            .is_err_and(|e| e.to_string().contains("message count"))
    );
    Ok(())
}
