use std::collections::BTreeMap;

use bech32::{ToBase32 as _, Variant};
use celestia_proto::cosmos::staking::v1beta1::{RedelegationEntry, UnbondingDelegationEntry};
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
    complete(&db, Time::from_unix(1, 0), &mut writes)?;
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
    complete(&db, Time::from_unix(0, 0), &mut writes)?;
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
        complete(&db, Time::from_unix(0, 0), &mut Changes::default())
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
    changes.set("bank", pool.clone(), b"12".to_vec());
    changes.set("bank", user.clone(), b"8".to_vec());
    complete(&db, end, &mut changes)?;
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
