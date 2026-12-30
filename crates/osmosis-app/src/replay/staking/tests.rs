use std::collections::BTreeMap;

use bech32::{ToBase32 as _, Variant};
use celestia_proto::cosmos::staking::v1beta1::{BondStatus, ValAddresses, Validator};
use celestia_proto::cosmos::staking::v1beta1::{RedelegationEntry, UnbondingDelegationEntry};
use cosmos_sdk_store::address_key;
use osmosis_state::{Leaf, Neighbors};

use super::*;

const DELEGATOR: &str = "osmo1g32lq8few2695px392lfm2z76dux7t2ym0hj56";
const VALIDATOR: &str = "osmovaloper1e9ucjn5fjmetky5wezzcsccp7hqcwzrrdulz7n";

#[derive(Default)]
struct Records(BTreeMap<Vec<u8>, Vec<u8>>);

impl Store for Records {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        ensure!(name == STORE, "unexpected read outside staking");
        Ok(self.0.get(key).cloned())
    }
}

impl OrderedStore for Records {
    fn neighbors(&self, name: &str, seek: &[u8]) -> Result<Neighbors> {
        ensure!(name == STORE, "unexpected range outside staking");
        ensure!(!self.0.contains_key(seek), "expected a gap");
        let right = self
            .0
            .range(seek.to_vec()..)
            .next()
            .map(|(key, value)| Leaf {
                key: key.clone(),
                value: value.clone(),
            });
        Ok(Neighbors { left: None, right })
    }
}

fn records() -> Records {
    let params = Params {
        bond_denom: "uosmo".into(),
        ..Params::default()
    };
    Records(BTreeMap::from([(
        keys::PARAMS.to_vec(),
        params.encode_to_vec(),
    )]))
}

#[test]
fn held_and_future_unbondings_survive_duplicate_queue_pairs() -> Result<()> {
    let mut db = records();
    let ubd = |id, holds, seconds| {
        let mut entry = UnbondingDelegationEntry {
            balance: "0".into(),
            initial_balance: "1".into(),
            unbonding_id: id,
            unbonding_on_hold_ref_count: holds,
            ..UnbondingDelegationEntry::default()
        };
        entry.completion_time.get_or_insert_default().seconds = seconds;
        entry
    };
    let del = length_prefixed(&balances::address(DELEGATOR)?)?;
    let val = length_prefixed(&operator(VALIDATOR)?)?;
    let primary = keys::unbonding(&del, &val);
    let mut record = UnbondingDelegation {
        delegator_address: DELEGATOR.into(),
        validator_address: VALIDATOR.into(),
        entries: vec![ubd(1, 1, 0), ubd(2, 0, 1), ubd(3, 0, 2)],
    };
    db.0.insert(primary.clone(), record.encode_to_vec());
    let pair = DvPair {
        delegator_address: DELEGATOR.into(),
        validator_address: VALIDATOR.into(),
    };
    let batch = DvPairs {
        pairs: vec![pair.clone(), pair],
    };
    let key = keys::unbonding_queue(b"1970-01-01T00:00:01.000000000");
    db.0.insert(key.clone(), batch.encode_to_vec());
    db.0.insert(
        keys::unbonding_queue(b"1970-01-01T00:00:01.000000001"),
        vec![0xff],
    );
    let mut writes = Changes::default();
    complete(&db, Time::from_unix(1, 0), 20, &mut writes)?;
    record.entries.remove(1);
    assert_eq!(
        writes.get(&db, STORE, &primary)?,
        Some(record.encode_to_vec())
    );
    assert_eq!(
        writes.get(&db, STORE, &keys::unbonding_by_validator(&del, &val))?,
        Some(vec![])
    );
    let removed: Vec<_> = writes
        .iter()
        .filter(|(_, _, v)| v.is_none())
        .map(|(_, key, _)| key.to_vec())
        .collect();
    assert_eq!(removed, [keys::unbonding_index(2), key]);
    assert_eq!(writes.iter().count(), 4);
    Ok(())
}

#[test]
fn redelegation_completion_removes_both_indexes_without_moving_tokens() -> Result<()> {
    let mut db = records();
    let destination = bech32::encode("osmovaloper", [7_u8; 20].to_base32(), Variant::Bech32)?;
    let triplet = DvvTriplet {
        delegator_address: DELEGATOR.into(),
        validator_src_address: VALIDATOR.into(),
        validator_dst_address: destination.clone(),
    };
    let del = length_prefixed(&balances::address(DELEGATOR)?)?;
    let src = length_prefixed(&operator(VALIDATOR)?)?;
    let dst = length_prefixed(&operator(&destination)?)?;
    let entry = RedelegationEntry {
        initial_balance: "25".into(),
        unbonding_id: 7,
        completion_time: Some(Default::default()),
        ..RedelegationEntry::default()
    };
    let record = Redelegation {
        delegator_address: DELEGATOR.into(),
        validator_src_address: VALIDATOR.into(),
        validator_dst_address: destination,
        entries: vec![entry],
    };
    let primary = keys::redelegation(&del, &src, &dst);
    db.0.insert(primary.clone(), record.encode_to_vec());
    let key = keys::redelegation_queue(b"1970-01-01T00:00:00.000000000");
    db.0.insert(
        key.clone(),
        DvvTriplets {
            triplets: vec![triplet.clone(), triplet],
        }
        .encode_to_vec(),
    );
    let mut writes = Changes::default();
    complete(&db, Time::from_unix(0, 0), 20, &mut writes)?;
    let mut removed = vec![];
    for (store, key, value) in writes.iter() {
        assert_eq!(store, STORE);
        assert!(value.is_none());
        removed.push(key.to_vec());
    }
    assert_eq!(
        removed,
        [
            primary,
            keys::redelegation_by_source(&del, &src, &dst),
            keys::redelegation_by_destination(&del, &src, &dst),
            keys::unbonding_index(7),
            key
        ]
    );
    Ok(())
}

#[test]
fn queue_limits_stop_replay_before_decoding_unbounded_batches() {
    let mut db = records();
    let key = keys::unbonding_queue(b"1970-01-01T00:00:00.000000000");
    let mut check = |value| {
        db.0.insert(key.clone(), value);
        complete(&db, Time::from_unix(0, 0), 20, &mut Changes::default())
    };
    assert!(check(vec![0; MAX_BYTES + 1]).is_err());
    assert!(
        check(
            DvPairs {
                pairs: vec![DvPair::default(); MAX_RECORDS + 1]
            }
            .encode_to_vec()
        )
        .is_err()
    );
}

// Complete two due entries and then see the same pair again. Use Go's
// full periodic account before and after a five-unit refund.
#[test]
fn vesting_refunds_flow_through_the_maturity_queue_once() -> Result<()> {
    use cosmos_sdk_store::auth;
    let line = include_str!("../../../tests/fixtures/vesting-refunds.tsv")
        .lines()
        .find(|s| s.starts_with("periodic\t5\t"))
        .context("periodic fixture")?;
    let [_, _, before, after] = line.split('\t').collect::<Vec<_>>()[..] else {
        anyhow::bail!("invalid refund fixture")
    };
    let mut db = records();
    let address = [0x35u8; 20];
    let owner = bech32::encode("osmo", address.to_base32(), Variant::Bech32)?;
    let primary = keys::unbonding(
        &length_prefixed(&address)?,
        &length_prefixed(&operator(VALIDATOR)?)?,
    );
    let end = Time::from_unix(1, 0);
    let entries = [(8, "2"), (9, "3")]
        .into_iter()
        .map(|(id, amount)| UnbondingDelegationEntry {
            completion_time: Some(end.to_proto()),
            initial_balance: amount.into(),
            balance: amount.into(),
            unbonding_id: id,
            ..Default::default()
        })
        .collect();
    let record = UnbondingDelegation {
        delegator_address: owner.clone(),
        validator_address: VALIDATOR.into(),
        entries,
    };
    db.0.insert(primary.clone(), record.encode_to_vec());
    let pair = DvPair {
        delegator_address: owner,
        validator_address: VALIDATOR.into(),
    };
    let queue = keys::unbonding_queue(begin::timestamp(end)?.as_bytes());
    db.0.insert(
        queue.clone(),
        DvPairs {
            pairs: vec![pair.clone(), pair],
        }
        .encode_to_vec(),
    );

    let mut changes = Changes::default();
    let account = auth::account_key(&address);
    changes.set("acc", account.clone(), hex::decode(before)?);
    let balance = |addr: &[u8]| -> Result<Vec<u8>> {
        let mut key = balances::prefix(addr)?;
        key.extend_from_slice(b"uosmo");
        Ok(key)
    };
    let user = balance(&address)?;
    let pool = balance(&balances::module("not_bonded_tokens_pool"))?;
    let pool_key = auth::account_key(&balances::module("not_bonded_tokens_pool"));
    changes.set("acc", pool_key, b"module".to_vec());
    changes.remove(
        "tokenfactory",
        cosmos_sdk_store::tokenfactory::before_send_hook_key("uosmo"),
    );
    changes.set("bank", pool.clone(), b"12".to_vec());
    changes.set("bank", user.clone(), b"8".to_vec());
    complete(&db, end, 20, &mut changes)?;
    assert_eq!(
        changes.get(&db, "acc", &account)?,
        Some(hex::decode(after)?)
    );
    assert_eq!(
        changes.get(&db, "acc", &auth::number_key(88))?,
        Some(address.to_vec())
    );
    assert_eq!(changes.get(&db, "bank", &user)?, Some(b"13".to_vec()));
    assert_eq!(changes.get(&db, "bank", &pool)?, Some(b"7".to_vec()));
    for key in [
        queue,
        primary,
        keys::unbonding_index(8),
        keys::unbonding_index(9),
    ] {
        assert!(
            changes
                .iter()
                .any(|(s, k, v)| s == STORE && k == key && v.is_none())
        );
    }
    Ok(())
}

fn queued_validator(
    db: &mut Records,
    addr: &str,
    held: i64,
    ids: Vec<u64>,
) -> Result<(Vec<u8>, Validator)> {
    let key = address_key(keys::VALIDATORS, &length_prefixed(&operator(addr)?)?);
    let mut validator = Validator {
        operator_address: addr.to_owned(),
        status: BondStatus::Unbonding as i32,
        unbonding_height: 17,
        unbonding_on_hold_ref_count: held,
        unbonding_ids: ids,
        delegator_shares: "1000000000000000000".into(),
        ..Default::default()
    };
    validator.unbonding_time.get_or_insert_default().seconds = 1;
    for &id in &validator.unbonding_ids {
        db.0.insert(keys::unbonding_index(id), key.clone());
        db.0.insert(keys::unbonding_type(id), vec![3]);
    }
    db.0.insert(key.clone(), validator.encode_to_vec());
    Ok((key, validator))
}

#[test]
fn validator_queue_preserves_held_addresses_and_the_stored_unbonding_ids() -> Result<()> {
    let mut db = records();
    let held = bech32::encode("osmovaloper", [7_u8; 20].to_base32(), Variant::Bech32)?;
    let (key, mut validator) = queued_validator(&mut db, VALIDATOR, 0, vec![8, 9])?;
    let (held_key, held_record) = queued_validator(&mut db, &held, 1, vec![10])?;
    let now = Time::from_unix(1, 0);
    let queue = keys::validator_queue(begin::timestamp(now)?.as_bytes(), 17);
    db.0.insert(
        queue.clone(),
        ValAddresses {
            addresses: vec![held.clone(), VALIDATOR.into()],
        }
        .encode_to_vec(),
    );

    let mut writes = Changes::default();
    complete(&db, now, 17, &mut writes)?;
    validator.status = BondStatus::Unbonded as i32;
    assert_eq!(
        writes.get(&db, STORE, &key)?,
        Some(validator.encode_to_vec())
    );
    assert_eq!(
        writes.get(&db, STORE, &held_key)?,
        Some(held_record.encode_to_vec())
    );
    assert_eq!(
        writes.get(&db, STORE, &queue)?,
        Some(
            ValAddresses {
                addresses: vec![held]
            }
            .encode_to_vec()
        )
    );
    for id in [8, 9] {
        assert_eq!(writes.get(&db, STORE, &keys::unbonding_index(id))?, None);
        assert_eq!(
            writes.get(&db, STORE, &keys::unbonding_type(id))?,
            Some(vec![3])
        );
    }
    assert_eq!(
        writes.get(&db, STORE, &keys::unbonding_index(10))?,
        Some(held_key)
    );
    assert_eq!(writes.iter().count(), 4);
    Ok(())
}

#[test]
fn validator_queue_requires_both_time_and_height_and_removes_the_last_address() -> Result<()> {
    let mut db = records();
    queued_validator(&mut db, VALIDATOR, 0, vec![])?;
    let queue = keys::validator_queue(b"1970-01-01T00:00:01.000000000", 17);
    db.0.insert(
        queue.clone(),
        ValAddresses {
            addresses: vec![VALIDATOR.into()],
        }
        .encode_to_vec(),
    );
    for (now, height) in [
        (Time::from_unix(0, 999_999_999), 18),
        (Time::from_unix(2, 0), 16),
    ] {
        let mut writes = Changes::default();
        complete(&db, now, height, &mut writes)?;
        assert_eq!(writes.iter().count(), 0);
    }
    let mut writes = Changes::default();
    complete(&db, Time::from_unix(2, 0), 18, &mut writes)?;
    assert_eq!(writes.get(&db, STORE, &queue)?, None);
    assert_eq!(writes.iter().count(), 2);

    db.0.remove(&address_key(
        keys::VALIDATORS,
        &length_prefixed(&operator(VALIDATOR)?)?,
    ));
    assert!(complete(&db, Time::from_unix(2, 0), 17, &mut Changes::default()).is_err());
    Ok(())
}

#[test]
fn inherited_deadline_includes_new_and_appended_redelegations_this_block() -> Result<()> {
    let due = keys::redelegation_queue(b"1970-01-01T00:00:00.000000000");
    let future = keys::redelegation_queue(b"1970-01-01T00:00:00.000000001");
    let del = length_prefixed(&balances::address(DELEGATOR)?)?;
    let src = length_prefixed(&operator(VALIDATOR)?)?;
    // A queued redelegation can be the first at this timestamp, or it
    // can follow one already present when the block began.
    for existing in [false, true] {
        let mut db = records();
        let mut writes = Changes::default();
        let mut batch = DvvTriplets::default();
        let mut removed = vec![due.clone()];
        for id in (if existing { 1 } else { 2 })..=2_u64 {
            let dst = [u8::try_from(id)?; 20];
            let destination = bech32::encode("osmovaloper", dst.to_base32(), Variant::Bech32)?;
            batch.triplets.push(DvvTriplet {
                delegator_address: DELEGATOR.into(),
                validator_src_address: VALIDATOR.into(),
                validator_dst_address: destination.clone(),
            });
            let record = Redelegation {
                delegator_address: DELEGATOR.into(),
                validator_src_address: VALIDATOR.into(),
                validator_dst_address: destination,
                entries: vec![RedelegationEntry {
                    initial_balance: "25".into(),
                    unbonding_id: id,
                    completion_time: Some(Default::default()),
                    ..Default::default()
                }],
            };
            let keys = keys::redelegation_keys(&del, &src, &length_prefixed(&dst)?);
            let index = keys::unbonding_index(id);
            let reference = keys.primary.clone();
            let rows = keys
                .into_writes(record.encode_to_vec())
                .chain([(index, reference), (due.clone(), batch.encode_to_vec())]);
            for (key, value) in rows {
                if key != due {
                    removed.push(key.clone());
                }
                if id == 1 {
                    db.0.insert(key, value);
                } else {
                    writes.set(STORE, key, value);
                }
            }
        }
        writes.set(STORE, future.clone(), batch.encode_to_vec());
        complete(&db, Time::from_unix(0, 0), 20, &mut writes)?;
        for key in removed {
            assert!(
                writes.get(&db, STORE, &key)?.is_none(),
                "remaining key {} (appended {existing})",
                hex::encode(key)
            );
        }
        assert_eq!(
            writes.get(&db, STORE, &future)?,
            Some(batch.encode_to_vec())
        );
    }
    Ok(())
}

mod powers;
mod removal;

fn complete(
    store: &impl OrderedStore,
    time: Time,
    height: i64,
    writes: &mut Changes,
) -> Result<()> {
    let mut budget = crate::replay::rewards::removal::Removals::new(height, time.seconds);
    super::complete(store, time, height, writes, &mut budget)
}

mod rotation;

#[test]
fn refund_requires_pool_and_hook_state_before_debit() -> Result<()> {
    use cosmos_sdk_store::{auth, tokenfactory};
    let db = records();
    let mut changes = Changes::default();
    let owner = [0x35; 20];
    let pool = balances::module("not_bonded_tokens_pool");
    let module = auth::account_key(&pool);
    let hook = tokenfactory::before_send_hook_key("uosmo");
    let mut key = balances::prefix(&pool)?;
    key.extend_from_slice(b"uosmo");
    changes.set("bank", key.clone(), b"12".to_vec());
    changes.remove("acc", module.clone());
    changes.set(tokenfactory::STORE, hook.clone(), b"configured".to_vec());
    let payout = amount(b"5")?;
    let rejected = |changes: &mut Changes| -> Result<String> {
        let err = refund_stake(&db, changes, &owner, "uosmo", &payout)
            .err()
            .context("expected a refund rejection")?;
        assert_eq!(changes.get(&db, "bank", &key)?, Some(b"12".to_vec()));
        Ok(err.to_string())
    };
    assert_eq!(rejected(&mut changes)?, "unknown staking pool account");
    changes.set("acc", module, b"module".to_vec());
    assert_eq!(rejected(&mut changes)?, "bank before-send hook unsupported");
    changes.remove(tokenfactory::STORE, hook);
    changes.remove("acc", auth::account_key(&owner));
    assert_eq!(rejected(&mut changes)?, "unknown staking refund recipient");
    Ok(())
}
