//! Signed payments run in order against Osmosis v33 SimDeliver.
use anyhow::{Context as _, Result};
use osmosis_state::Changes;
use serde::Deserialize;

use crate::replay::{
    BlockContext, balances,
    recorded::{Empty, Rows, records, store_delta},
    run_admitted, tx,
};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Reference {
    chain: String,
    height: i64,
    time: i64,
    parent: Rows,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Case {
    name: String,
    tx: String,
    code: u32,
    gas: i64,
    gas_wanted: Option<i64>,
    data: Option<String>,
    #[serde(rename = "Final")]
    final_: Rows,
}

#[test]
fn signed_vesting_bank_payments_match_osmosis_v33() -> Result<()> {
    check(include_str!("signed-vesting.json"), 32, 20)
}

#[test]
fn signed_factory_creation_matches_osmosis_v33() -> Result<()> {
    check(include_str!("signed-factory.json"), 8, 8)
}

#[test]
fn signed_factory_fees_match_osmosis_v33() -> Result<()> {
    check(include_str!("signed-factory-fee.json"), 20, 16)
}

#[test]
fn signed_factory_authority_matches_osmosis_v33() -> Result<()> {
    check(include_str!("signed-factory-authority.json"), 18, 16)
}

#[test]
fn signed_factory_supply_matches_osmosis_v33() -> Result<()> {
    check(include_str!("signed-factory-supply.json"), 42, 38)
}

#[test]
fn signed_factory_force_matches_osmosis_v33() -> Result<()> {
    check(include_str!("signed-factory-force.json"), 30, 22)
}

#[test]
fn signed_vesting_delegations_match_osmosis_v33() -> Result<()> {
    check(include_str!("signed-delegations.json"), 24, 24)
}

fn check(raw: &str, cases: usize, priced: usize) -> Result<()> {
    let reference: Reference = serde_json::from_str(raw)?;
    assert_eq!(reference.cases.len(), cases);
    let mut block = ctypes::Block::default();
    block.header.chain_id = reference.chain;
    block.header.height = reference.height;
    block.header.time = ctypes::Time::from_unix(reference.time, 123_456_789);
    let mut current = records(&reference.parent)?;
    let mut measured = 0;
    for case in reference.cases {
        let before = current.overlay(&Empty);
        let index = block.data.txs.len();
        block.data.txs.push(ctypes::Tx(hex::decode(&case.tx)?));
        let mut writes = Changes::default();
        let signed = tx::authenticate_at(
            &before,
            &block,
            index,
            &mut writes,
            #[cfg(feature = "wasm")]
            None,
        );
        let force_rejection = match case.name.split_once('/') {
            Some((owner, "bad-source" | "bad-destination")) if owner.starts_with("force-") => {
                Some((7, "invalid force transfer address"))
            }
            Some((owner, "invalid-amount")) if owner.starts_with("force-") => {
                Some((10, "invalid denom"))
            }
            Some((owner, "negative-amount")) if owner.starts_with("force-") => {
                Some((10, "invalid token amount"))
            }
            _ => None,
        };
        if let Some((code, message)) = force_rejection {
            let error = signed.err().context("accepted invalid force transfer")?;
            assert_eq!(error.to_string(), message, "{}", case.name);
            assert_eq!(case.code, code, "{}", case.name);
            assert!(case.final_.is_empty());
            assert_eq!(writes.iter().count(), 0);
            block.data.txs.pop();
            continue;
        }
        if case.name.ends_with("/mint-zero") || case.name.ends_with("/burn-zero") {
            let error = signed
                .err()
                .context("accepted nonpositive factory amount")?;
            assert_eq!(error.to_string(), "nonpositive token factory amount");
            assert_eq!(case.code, 10);
            assert!(case.final_.is_empty());
            assert_eq!(writes.iter().count(), 0);
            block.data.txs.pop();
            continue;
        }
        if case.name.ends_with("/bad-metadata") {
            let error = signed.err().context("accepted invalid metadata")?;
            assert_eq!(
                error.to_string(),
                "denom units should be sorted asc by exponent"
            );
            assert_eq!(case.code, 1);
            assert!(case.final_.is_empty());
            assert_eq!(writes.iter().count(), 0);
            block.data.txs.pop();
            continue;
        }
        if case.name.contains("/invalid") {
            let error = signed.err().context("accepted invalid denomination")?;
            assert_eq!(error.to_string(), "invalid token factory denomination");
            assert_eq!(case.code, 4);
            assert!(case.final_.is_empty());
            assert_eq!(writes.iter().count(), 0);
            block.data.txs.pop();
            continue;
        }
        if case.name.ends_with("/fee") {
            // A failed ante handler leaves even the tx counter untouched.
            let error = signed.err().context("spent locked fees")?;
            assert!(
                error.is::<balances::InsufficientBalance>(),
                "{} {error:#}",
                case.name
            );
            assert_eq!(case.code, 5);
            assert!(case.final_.is_empty());
            assert_eq!(writes.iter().count(), 0);
            block.data.txs.pop();
            continue;
        }
        let signed = signed.with_context(|| case.name.clone())?;
        let delivered = run_admitted(
            &writes.overlay(&before),
            &mut BlockContext::new(&block.header),
            &signed,
            &[],
            #[cfg(feature = "wasm")]
            None,
            #[cfg(feature = "wasm")]
            u32::try_from(index)?,
        )
        .with_context(|| case.name.clone())?;
        assert_eq!(delivered.receipt.code, case.code, "{}", case.name);
        if let Some(wanted) = case.gas_wanted {
            assert_eq!(delivered.receipt.gas_wanted, wanted, "{}", case.name);
        }
        if let Some(data) = case.data {
            assert_eq!(delivered.receipt.data, hex::decode(data)?, "{}", case.name);
        }
        if let Some(gas) = delivered.receipt.gas_used {
            assert_eq!(gas, case.gas, "{}", case.name);
            measured += 1;
        }
        writes.extend(delivered.changes);
        assert_eq!(
            store_delta(&before, &writes, true)?,
            case.final_,
            "{}",
            case.name
        );
        current.extend(writes);
    }
    assert_eq!(measured, priced);
    Ok(())
}

#[test]
fn invalid_vesting_signature_leaves_fees_and_account_untouched() -> Result<()> {
    let reference: Reference = serde_json::from_str(include_str!("signed-vesting.json"))?;
    let initial = records(&reference.parent)?;
    let mut bytes = hex::decode(&reference.cases.first().context("missing first case")?.tx)?;
    *bytes.last_mut().context("missing signature")? ^= 1;
    let mut block = ctypes::Block::default();
    block.header.chain_id = reference.chain;
    block.header.height = reference.height;
    block.header.time = ctypes::Time::from_unix(reference.time, 123_456_789);
    block.data.txs.push(ctypes::Tx(bytes));
    let mut writes = Changes::default();
    let error = tx::authenticate_at(
        &initial.overlay(&Empty),
        &block,
        0,
        &mut writes,
        #[cfg(feature = "wasm")]
        None,
    )
    .err()
    .context("accepted invalid signature")?;
    assert_eq!(error.to_string(), "invalid direct signature");
    assert_eq!(writes.iter().count(), 0);
    Ok(())
}
