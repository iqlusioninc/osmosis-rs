//! Compare v33 stored weights and ordered staking calls with the Go keeper.
use super::*;
use bech32::ToBase32 as _;

struct Validators<'a>(&'a [u8]);

impl Store for Validators<'_> {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        ensure!(
            name == STORE && key.starts_with(&[keys::VALIDATORS, 20]),
            "unexpected validator lookup"
        );
        let status = self.0[usize::from(key[2]) - 1];
        let operator = bech32::encode(
            "osmovaloper",
            (&key[2..]).to_base32(),
            bech32::Variant::Bech32,
        )?;
        Ok(Some(
            Validator {
                operator_address: operator,
                tokens: "3".into(),
                delegator_shares: LegacyDec::new(4).as_scaled().to_string(),
                status: if status == b'u' {
                    BondStatus::Unbonding as i32
                } else {
                    BondStatus::Bonded as i32
                },
                jailed: status == b'j',
                ..Default::default()
            }
            .encode_to_vec(),
        ))
    }
}

#[test]
fn valsetpref_matches_go_weight_rounding_order_and_remainders() -> Result<()> {
    let mut count = 0;
    for row in include_str!("../../../../../tests/fixtures/valsetpref.tsv").lines() {
        let fields = row.split('\t').collect::<Vec<_>>();
        assert_eq!(fields.len(), 6);
        let before = hex::decode(fields[0])?;
        let request: SetPreferences = decode(&hex::decode(fields[1])?)?;
        let prior = (!before.is_empty())
            .then(|| decode::<Preferences>(&before))
            .transpose()?;
        let prefs = prepare(&Validators(b"bbb"), prior, request.preferences)?;
        assert_eq!(hex::encode(prefs.encode_to_vec()), fields[2]);
        let amount = Int::parse(fields[4])?;
        let calls = allocations(&Validators(fields[3].as_bytes()), prefs, &amount)?;
        let actual = calls
            .into_iter()
            .map(|(operator, value)| format!("{operator}={value}"))
            .collect::<Vec<_>>();
        if fields[5] == "none" {
            assert!(actual.is_empty());
        } else {
            assert_eq!(actual.join(","), fields[5]);
        }
        count += 1;
    }
    assert_eq!(count, 17);
    Ok(())
}

impl OrderedStore for Validators<'_> {
    fn neighbors(&self, name: &str, _: &[u8]) -> Result<osmosis_state::Neighbors> {
        assert_eq!(name, STORE);
        Ok(osmosis_state::Neighbors {
            left: None,
            right: None,
        })
    }
}

fn address(id: u8) -> Result<String> {
    Ok(bech32::encode(
        "osmovaloper",
        [id; 20].to_base32(),
        bech32::Variant::Bech32,
    )?)
}

#[test]
fn fallback_uses_fractional_stake_and_ignores_zero_shares() -> Result<()> {
    let owner = Owner {
        sender: "delegator",
        address: &[9; 20],
    };
    let mut inputs = Changes::default();
    // The zero-share entry has no corresponding validator.
    for (id, shares) in [(2, 3), (1, 1), (3, 0)] {
        let d = Delegation {
            delegator_address: owner.sender.into(),
            validator_address: address(id)?,
            shares: LegacyDec::new(shares).as_scaled().to_string(),
        };
        let key = keys::delegation(
            &length_prefixed(owner.address)?,
            &length_prefixed(&[id; 20])?,
        );
        inputs.set(STORE, key, d.encode_to_vec());
    }
    let store = inputs.overlay(&Validators(b"bb"));
    let set = existing(&store, owner)?;
    let calls = allocations(&store, set, &Int::from_u64(101))?;
    assert_eq!(
        calls,
        [
            (address(1)?, Int::from_u64(25)),
            (address(2)?, Int::from_u64(76))
        ]
    );
    Ok(())
}

#[test]
fn preference_rejects_duplicates_invalid_totals_jail_and_equal_replacements() -> Result<()> {
    let first = Preference {
        val_oper_address: address(1)?,
        weight: LegacyDec::new_with_prec(5, 1)?.marshal(),
    };
    let second = Preference {
        val_oper_address: address(2)?,
        ..first.clone()
    };
    let valid = Validators(b"bb");
    assert!(prepare(&valid, None, vec![first.clone(), first.clone()]).is_err());
    assert!(prepare(&valid, None, vec![first.clone()]).is_err());
    assert!(
        prepare(
            &Validators(b"bj"),
            None,
            vec![first.clone(), second.clone()]
        )
        .is_err()
    );
    let previous = prepare(&valid, None, vec![second.clone(), first.clone()])?;
    assert!(prepare(&valid, Some(previous), vec![first, second]).is_err());
    Ok(())
}
