//! EndBlock writes from a subset of an unchanged bonded set.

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
