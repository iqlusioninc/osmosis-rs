//! Run the v33 SDK messages from scripts/record_bank.go against an
//! identical pre-state, including auth's account-number index.

use anyhow::{Context as _, Result};
use serde::Deserialize;

use crate::replay::{
    Any, balances,
    recorded::{Empty, Rows, records, store_delta},
    run_messages, tx,
};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Reference {
    time: i64,
    sender: String,
    parent: Rows,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Case {
    name: String,
    #[serde(rename = "Type")]
    url: String,
    request: String,
    code: u32,
    amino: Option<serde_json::Value>,
    #[serde(rename = "Final")]
    final_: Rows,
}

fn compare(raw: &str, n: usize) -> Result<()> {
    let fixture: Reference = serde_json::from_str(raw)?;
    let parent = records(&fixture.parent)?;
    let store = parent.overlay(&Empty);
    let header = ctypes::Header {
        height: 41,
        time: ctypes::Time::from_unix(fixture.time, 123_456_789),
        ..Default::default()
    };
    assert_eq!(fixture.cases.len(), n);
    for case in fixture.cases {
        let message = Any {
            type_url: case.url,
            value: hex::decode(&case.request)?,
        };
        if let Some(amino) = case.amino {
            let actual = match message.type_url.as_str() {
                super::multi::MULTI_SEND => super::multi::legacy(&message.value)?,
                _ => tx::grant::legacy(&message)?,
            };
            assert_eq!(actual, amino, "{}", case.name);
        }
        let signer = tx::Authenticated {
            sender: fixture.sender.clone(),
            address: balances::address(&fixture.sender)?,
            messages: vec![message],
            gas_wanted: 0,
        };
        let result = run_messages(
            &store,
            &header,
            &signer,
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )
        .with_context(|| case.name.clone())?;
        assert_eq!(result.receipt.code, case.code, "{}", case.name);
        assert_eq!(
            store_delta(&store, &result.changes, true)?,
            case.final_,
            "{}",
            case.name
        );
    }
    Ok(())
}

#[test]
fn sends_match_the_v33_bank_keeper() -> Result<()> {
    compare(include_str!("bank.json"), 10)
}

#[test]
fn grants_match_the_v33_vesting_keeper() -> Result<()> {
    compare(include_str!("vesting.json"), 16)
}

#[test]
fn schedules_match_the_v33_vesting_keeper() -> Result<()> {
    compare(include_str!("schedules.json"), 30)
}

#[test]
fn multi_denom_matches_the_v33_bank_keeper() -> Result<()> {
    compare(include_str!("multidenom.json"), 16)
}

#[test]
fn vesting_receivers_match_the_v33_keeper() -> Result<()> {
    compare(include_str!("receivers.json"), 9)
}
