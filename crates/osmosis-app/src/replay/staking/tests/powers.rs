//! EndBlock power writes and next-height staking history.

use super::*;
use celestia_proto::cosmos::base::v1beta1::IntProto;
use celestia_proto::cosmos::staking::v1beta1::ValidatorUpdates;

fn stake(
    db: &mut Records,
    writes: &mut Changes,
    id: u8,
    before: i64,
    after: i64,
) -> Result<Vec<u8>> {
    let op = [id; 20];
    let field = length_prefixed(&op)?;
    let mut v = Validator {
        operator_address: bech32::encode("osmovaloper", op.to_base32(), Variant::Bech32)?,
        status: BondStatus::Bonded as i32,
        tokens: (before * 1_000_000).to_string(),
        ..Default::default()
    };
    let key = v.consensus_pubkey.get_or_insert_default();
    key.type_url = "/cosmos.crypto.ed25519.PubKey".into();
    key.value = vec![id; 32].encode_to_vec();
    let row = address_key(keys::VALIDATORS, &field);
    db.0.insert(row.clone(), v.encode_to_vec());
    db.0.insert(keys::power_index(before, &field), op.to_vec());
    let last = keys::last_validator_power(&field);
    db.0.insert(last.clone(), before.encode_to_vec());
    v.tokens = (after * 1_000_000).to_string();
    writes.set(STORE, row, v.encode_to_vec());
    Ok(last)
}

fn check_writes(mut db: Records, mut writes: Changes, expected: &[i64]) -> Result<Changes> {
    // Include the stake of operators outside the replayed subset.
    let total = IntProto { int: "101".into() }.encode_to_vec();
    db.0.insert(keys::LAST_TOTAL_POWER.to_vec(), total.clone());
    power::finish(&db, &mut writes)?;
    let updates: ValidatorUpdates =
        decode(&read(&writes.overlay(&db), STORE, keys::VALIDATOR_UPDATES)?)?;
    let powers: Vec<_> = updates.updates.iter().map(|u| u.power).collect();
    assert_eq!(powers, expected);
    let written = writes.iter().any(|(name, key, value)| {
        name == STORE && key == keys::LAST_TOTAL_POWER && value == Some(total.as_slice())
    });
    assert!(written);
    Ok(writes)
}

#[test]
fn offsetting_updates_still_write_last_total_power() -> Result<()> {
    let mut db = Records::default();
    let mut writes = Changes::default();
    stake(&mut db, &mut writes, 1, 7, 6)?;
    stake(&mut db, &mut writes, 2, 9, 10)?;
    check_writes(db, writes, &[10, 6])?;
    Ok(())
}

#[test]
fn same_index_rewrites_a_byte_distinct_previous_power() -> Result<()> {
    let mut db = Records::default();
    let mut writes = Changes::default();
    let last = stake(&mut db, &mut writes, 2, 9, 9)?;
    db.0.get_mut(&last).context("last power")?.extend([0x10, 1]);
    let writes = check_writes(db, writes, &[9])?;
    let field = length_prefixed(&[2; 20])?;
    let rank = keys::power_index(9, &field);
    let changed = writes
        .iter()
        .filter(|(name, _, _)| *name == STORE)
        .map(|(_, k, v)| (k, v))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(changed.get(last.as_slice()), Some(&Some([8, 9].as_slice())));
    assert_eq!(
        changed.get(rank.as_slice()),
        Some(&Some([2; 20].as_slice()))
    );
    Ok(())
}

fn history_row(db: &Records, id: u8) -> Result<Vec<u8>> {
    let op = length_prefixed(&[id; 20])?;
    read(db, STORE, &address_key(keys::VALIDATORS, &op))
}

fn history_hash(members: &[(u8, i64)]) -> Result<Vec<u8>> {
    let validators: Vec<_> = members
        .iter()
        .map(|&(id, power)| ctypes::Validator::new(ctypes::PubKey::Ed25519([id; 32]), power))
        .collect();
    Ok(ctypes::ValidatorSet::new(&validators)?.hash())
}

fn history_update(id: u8, power: i64) -> ctypes::proto::abci::ValidatorUpdate {
    ctypes::proto::abci::ValidatorUpdate {
        pub_key: Some(ctypes::PubKey::Ed25519([id; 32]).to_proto()),
        power,
    }
}

// The history at H+1 contains the H end-block membership, while the
// consensus transition first takes effect at H+2.
#[test]
fn history_rotates_operators_and_binds_both_sets() -> Result<()> {
    let mut db = Records::default();
    let mut writes = Changes::default();
    for (id, n) in [(1, 8), (2, 6), (3, 7)] {
        stake(&mut db, &mut writes, id, n, n)?;
    }
    let original = vec![history_row(&db, 1)?, history_row(&db, 2)?];
    let expected = vec![history_row(&db, 1)?, history_row(&db, 3)?];
    let mut header = ctypes::Header {
        validators_hash: history_hash(&[(1, 8), (2, 6)])?,
        next_validators_hash: history_hash(&[(1, 8), (3, 7)])?,
        ..Default::default()
    };
    let joining = ctypes::PubKey::Ed25519([3; 32]);
    let index = address_key(
        keys::VALIDATORS_BY_CONS_ADDR,
        &length_prefixed(&joining.address())?,
    );
    db.0.insert(index, vec![3; 20]);
    let mut leaving: Validator = decode(&original[1])?;
    leaving.status = BondStatus::Unbonding as i32;
    let exiting = address_key(keys::VALIDATORS, &length_prefixed(&[2; 20])?);
    db.0.insert(exiting, leaving.encode_to_vec());
    let last = keys::last_validator_power(&length_prefixed(&[2; 20])?);
    db.0.remove(&last);
    let mut updates = ValidatorUpdates {
        updates: vec![history_update(3, 7), history_update(2, 0)],
    };
    db.0.insert(keys::VALIDATOR_UPDATES.to_vec(), updates.encode_to_vec());
    let mut history = original.clone();
    power::refresh(&db, &header, &mut history, None)?;
    assert_eq!(history, expected);

    history.clone_from(&original);
    db.0.insert(last.clone(), 6i64.encode_to_vec());
    assert!(power::refresh(&db, &header, &mut history, None).is_err());
    assert_eq!(history, original);
    db.0.remove(&last);

    let joined = keys::last_validator_power(&length_prefixed(&[3; 20])?);
    db.0.insert(joined.clone(), 9i64.encode_to_vec());
    assert!(power::refresh(&db, &header, &mut history, None).is_err());
    assert_eq!(history, original);
    db.0.insert(joined, 7i64.encode_to_vec());

    header.next_validators_hash = history_hash(&[(1, 8), (3, 9)])?;
    assert!(power::refresh(&db, &header, &mut history, None).is_err());
    assert_eq!(history, original);
    header.next_validators_hash = history_hash(&[(1, 8), (3, 7)])?;
    updates.updates.push(history_update(4, 0));
    db.0.insert(keys::VALIDATOR_UPDATES.to_vec(), updates.encode_to_vec());
    assert!(power::refresh(&db, &header, &mut history, None).is_err());
    assert_eq!(history, original);
    Ok(())
}

// A prior slash can change stored tokens before the committed power
// changes. The signed set supplies the old power only for a jailed row.
#[test]
fn history_binds_slashed_members_to_the_signed_power_and_key() -> Result<()> {
    let mut db = Records::default();
    let mut writes = Changes::default();
    for (id, n) in [(1, 8), (2, 6)] {
        stake(&mut db, &mut writes, id, n, n)?;
    }
    let mut leaving: Validator = decode(&history_row(&db, 1)?)?;
    leaving.jailed = true;
    leaving.tokens = "5000000".into();
    let row = leaving.encode_to_vec();
    let initial = vec![history_row(&db, 2)?, row.clone()];
    let first = ctypes::Validator::new(ctypes::PubKey::Ed25519([1; 32]), 8);
    let second = ctypes::Validator::new(ctypes::PubKey::Ed25519([2; 32]), 6);
    let current = ctypes::ValidatorSet::new(&[first, second])?;
    let header = ctypes::Header {
        validators_hash: current.hash(),
        next_validators_hash: history_hash(&[(2, 6)])?,
        ..Default::default()
    };
    let op = length_prefixed(&[1; 20])?;
    db.0.remove(&keys::last_validator_power(&op));
    db.0.insert(
        keys::VALIDATOR_UPDATES.to_vec(),
        ValidatorUpdates {
            updates: vec![history_update(1, 0)],
        }
        .encode_to_vec(),
    );
    let mut history = initial.clone();
    assert!(power::refresh(&db, &header, &mut history, None).is_err());
    assert_eq!(history, initial);
    let wrong =
        ctypes::ValidatorSet::new(&[ctypes::Validator::new(ctypes::PubKey::Ed25519([1; 32]), 5)])?;
    assert!(power::refresh(&db, &header, &mut history, Some(&wrong)).is_err());
    assert_eq!(history, initial);
    for (status, tokens) in [
        (BondStatus::Unbonded, "5000000"),
        (BondStatus::Bonded, "9000000"),
    ] {
        let mut invalid = leaving.clone();
        invalid.status = status as i32;
        invalid.tokens = tokens.into();
        let mut bad = vec![history_row(&db, 2)?, invalid.encode_to_vec()];
        assert!(power::refresh(&db, &header, &mut bad, Some(&current)).is_err());
    }
    power::refresh(&db, &header, &mut history, Some(&current))?;
    assert_eq!(history, vec![history_row(&db, 2)?]);
    Ok(())
}

// A penalty may reorder the history at the current height, but it cannot
// replace the owner of a validator slot or add stake.
#[test]
fn history_resorts_after_penalties_and_rejects_identity_changes() -> Result<()> {
    let mut db = Records::default();
    let mut writes = Changes::default();
    for (id, n) in [(1, 8), (2, 6)] {
        stake(&mut db, &mut writes, id, n, n)?;
    }
    let initial = vec![history_row(&db, 1)?, history_row(&db, 2)?];
    let key = address_key(keys::VALIDATORS, &length_prefixed(&[1; 20])?);
    let mut penalty: Validator = decode(&initial[0])?;
    penalty.jailed = true;
    penalty.tokens = "5000000".into();
    let mut changes = Changes::default();
    let mut rows = initial.clone();
    changes.remove(STORE, key.clone());
    assert!(power::apply_penalties(&mut rows, &changes).is_err());
    assert_eq!(rows, initial);
    let other: Validator = decode(&initial[1])?;
    for invalid in [
        Validator {
            status: BondStatus::Unbonding as i32,
            ..penalty.clone()
        },
        Validator {
            jailed: false,
            ..penalty.clone()
        },
        Validator {
            tokens: "8000001".into(),
            ..penalty.clone()
        },
        Validator {
            operator_address: other.operator_address,
            ..penalty.clone()
        },
        Validator {
            consensus_pubkey: other.consensus_pubkey,
            ..penalty.clone()
        },
    ] {
        changes.set(STORE, key.clone(), invalid.encode_to_vec());
        assert!(power::apply_penalties(&mut rows, &changes).is_err());
        assert_eq!(rows, initial);
    }
    changes.set(STORE, key, penalty.encode_to_vec());
    power::apply_penalties(&mut rows, &changes)?;
    assert_eq!(rows, vec![initial[1].clone(), penalty.encode_to_vec()]);
    Ok(())
}

// The destination of slashed redelegated stake can lose power without
// being jailed. Its old power remains signed for one more height.
#[test]
fn history_keeps_a_destination_active_after_a_redelegation_slash() -> Result<()> {
    let mut db = Records::default();
    let mut writes = Changes::default();
    for (id, n) in [(1, 8), (2, 6)] {
        stake(&mut db, &mut writes, id, n, n)?;
    }
    let mut rows = vec![history_row(&db, 1)?, history_row(&db, 2)?];
    let mut old: Validator = decode(&rows[0])?;
    old.delegator_shares = "8000000000000000000000000".into();
    rows[0] = old.encode_to_vec();
    let mut updated = old;
    updated.tokens = "5900000".into();
    updated.delegator_shares = "5900000000000000000000000".into();
    let field = length_prefixed(&[1; 20])?;
    let key = address_key(keys::VALIDATORS, &field);
    let mut changes = Changes::default();
    changes.set(STORE, key.clone(), updated.encode_to_vec());
    power::apply_penalties(&mut rows, &changes)?;
    assert_eq!(rows, vec![history_row(&db, 2)?, updated.encode_to_vec()]);
    db.0.insert(key, updated.encode_to_vec());
    let index = address_key(
        keys::VALIDATORS_BY_CONS_ADDR,
        &length_prefixed(&power::consensus_key(&updated)?.address())?,
    );
    db.0.insert(index, vec![1; 20]);
    db.0.insert(keys::last_validator_power(&field), 5i64.encode_to_vec());
    db.0.insert(
        keys::VALIDATOR_UPDATES.to_vec(),
        ValidatorUpdates {
            updates: vec![history_update(1, 5)],
        }
        .encode_to_vec(),
    );
    let first = ctypes::Validator::new(ctypes::PubKey::Ed25519([1; 32]), 8);
    let second = ctypes::Validator::new(ctypes::PubKey::Ed25519([2; 32]), 6);
    let current = ctypes::ValidatorSet::new(&[first, second])?;
    let header = ctypes::Header {
        validators_hash: current.hash(),
        next_validators_hash: history_hash(&[(1, 5), (2, 6)])?,
        ..Default::default()
    };
    assert!(power::refresh(&db, &header, &mut rows, None).is_err());
    // Another key with the same power cannot stand in for the signed operator.
    let before = rows.clone();
    let wrong = ctypes::ValidatorSet::new(&[
        ctypes::Validator::new(ctypes::PubKey::Ed25519([3; 32]), 8),
        ctypes::Validator::new(ctypes::PubKey::Ed25519([2; 32]), 6),
    ])?;
    assert!(power::refresh(&db, &header, &mut rows, Some(&wrong)).is_err());
    assert_eq!(rows, before);
    let active = power::refresh(&db, &header, &mut rows, Some(&current))?;
    assert_eq!(
        active.iter().map(|v| v.voting_power).collect::<Vec<_>>(),
        [6, 5]
    );
    Ok(())
}
