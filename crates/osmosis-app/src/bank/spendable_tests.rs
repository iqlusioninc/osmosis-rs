//! Query the same account and bank records supplied to the v33 bank keeper.
use super::*;
use crate::replay::recorded::{Empty, Rows, records};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Fixture {
    parent: Rows,
    times: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Case {
    address: String,
    denom: String,
    results: Vec<Expected>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Expected {
    balance: String,
    spendable: String,
}

fn fixture() -> Result<Fixture> {
    Ok(serde_json::from_str(include_str!("spendable.json"))?)
}

#[test]
fn spendable_amounts_match_osmosis_bank_at_each_committed_time() -> Result<()> {
    let f = fixture()?;
    let mut state = records(&f.parent)?;
    assert_eq!(f.times.len(), 9);
    assert_eq!(f.cases.len(), 28);
    for c in f.cases {
        assert_eq!(c.results.len(), f.times.len());
        for (block_time, expected) in f.times.iter().zip(c.results) {
            state.set(
                "downtimedetector",
                b"last_block_timestamp".to_vec(),
                block_time.as_bytes().to_vec(),
            );
            let view = state.overlay(&Empty);
            let result = spendable_balance(&view, &c.address, &c.denom)?;
            assert_eq!(result.total.to_string(), expected.balance);
            assert_eq!(
                result.spendable.to_string(),
                expected.spendable,
                "{} {} {block_time}",
                c.address,
                c.denom
            );
        }
    }
    Ok(())
}

#[test]
fn time_is_required_only_when_vesting_needs_it() -> Result<()> {
    let f = fixture()?;
    let mut state = records(&f.parent)?;
    // Each account has one row per denomination. Use the recorded Osmosis addresses.
    let base = &f.cases[0].address;
    let missing = &f.cases[8].address;
    let vesting = &f.cases[12].address;
    let view = state.overlay(&Empty);
    let all = spendable_balance(&view, base, "uosmo")?;
    assert_eq!(all.total, all.spendable);
    assert!(
        spendable_balance(&view, missing, "uosmo")?
            .spendable
            .is_zero()
    );
    assert!(spendable_balance(&view, vesting, "uosmo").is_err());
    state.set(
        "downtimedetector",
        b"last_block_timestamp".to_vec(),
        b"bad time".to_vec(),
    );
    assert!(spendable_balance(&state.overlay(&Empty), vesting, "uosmo").is_err());
    Ok(())
}

#[test]
fn a_bad_account_never_turns_into_a_spendable_balance() -> Result<()> {
    use anyhow::Context as _;
    use cosmos_sdk_store::auth::account_key;
    use prost::Message;
    let f = fixture()?;
    let mut state = records(&f.parent)?;
    let owner = &f.cases[0].address;
    let key = account_key(&address(owner)?);
    let other = account_key(&address(&f.cases[12].address)?);
    let mut account: celestia_proto::Any = crate::codec::decode(
        &state
            .get(&Empty, "acc", &other)?
            .context("vesting fixture")?,
    )?;
    state.set(
        "downtimedetector",
        b"last_block_timestamp".to_vec(),
        f.times[0].as_bytes().to_vec(),
    );
    state.set("acc", key.clone(), account.encode_to_vec());
    assert!(spendable_balance(&state.overlay(&Empty), owner, "uosmo").is_err());
    account.type_url = "/example.OtherAccount".into();
    state.set("acc", key, account.encode_to_vec());
    assert!(spendable_balance(&state.overlay(&Empty), owner, "uosmo").is_err());
    assert_eq!(
        balance(&state.overlay(&Empty), owner, "uosmo")?,
        Int::from_u64(20)
    );
    Ok(())
}
