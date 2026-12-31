//! Signed payments run in order against Osmosis v33 SimDeliver.
use anyhow::{Context as _, Result};
use osmosis_state::Changes;
use serde::Deserialize;

use crate::replay::{
    BlockContext, balances,
    recorded::{Empty, Rows, records, store_delta},
    registration, run_admitted, tx,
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
    fee_probe: Option<FeeProbe>,
    #[serde(rename = "Final")]
    final_: Rows,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct FeeProbe {
    ante_gas: u64,
    through_keeper: u64,
    keeper_code: u32,
    unwound: bool,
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
fn signed_factory_fee_hook_gas_matches_osmosis_v33() -> Result<()> {
    check(include_str!("signed-factory-fee-oog.json"), 6, 6)
}

const AMINO_CREATE: &str = include_str!("signed-factory-fee-oog-amino.json");

#[test]
fn signed_amino_factory_creation_matches_osmosis_v33() -> Result<()> {
    check(AMINO_CREATE, 7, 7)
}

#[test]
fn signed_amino_factory_create_binds_the_subdenom() -> Result<()> {
    let reference: Reference = serde_json::from_str(AMINO_CREATE)?;
    let case = reference
        .cases
        .iter()
        .find(|case| case.name == "fee-known-key/blocking-hook-post-oog")
        .context("missing signed Amino create")?;
    let mut raw = hex::decode(&case.tx)?;
    let original = b"blocked";
    let offsets = raw
        .windows(original.len())
        .enumerate()
        .filter_map(|(offset, field)| (field == original).then_some(offset))
        .collect::<Vec<_>>();
    let [offset] = offsets.as_slice() else {
        anyhow::bail!("expected one signed creation subdenom");
    };
    // Keep the wire length identical while replacing the signed field.
    raw[*offset..*offset + original.len()].copy_from_slice(b"changed");

    let mut block = ctypes::Block::default();
    block.header.chain_id = reference.chain;
    block.header.height = reference.height;
    block.header.time = ctypes::Time::from_unix(reference.time, 123_456_789);
    block.data.txs.push(ctypes::Tx(raw));
    let parent = records(&reference.parent)?;
    let mut writes = Changes::default();
    let result = tx::authenticate_at(
        &parent.overlay(&Empty),
        &block,
        0,
        &mut writes,
        #[cfg(feature = "wasm-runtime")]
        None,
    );
    let error = result
        .err()
        .context("accepted a modified signed denomination")?;
    assert_eq!(error.to_string(), "invalid legacy Amino signature");
    assert_eq!(writes.iter().count(), 0);
    Ok(())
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
            #[cfg(feature = "wasm-runtime")]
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
        if let Some(probe) = &case.fee_probe {
            check_fee_probe(&writes.overlay(&before), &block.header, &signed, probe)
                .with_context(|| case.name.clone())?;
        }
        let delivered = run_admitted(
            &writes.overlay(&before),
            &mut BlockContext::new(&block.header),
            &signed,
            &[],
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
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

fn check_fee_probe(
    parent: &impl osmosis_state::Store,
    header: &ctypes::Header,
    signed: &tx::Admission,
    probe: &FeeProbe,
) -> Result<()> {
    let mut meter = signed.gas.clone().context("missing metered signed ante")?;
    assert_eq!(meter.test_consumed(), probe.ante_gas);
    let [message] = signed.tx.messages.as_slice() else {
        anyhow::bail!("expected a single signed creation message");
    };
    let mut staged = Changes::default();
    let result = registration::apply(
        parent,
        header,
        &signed.tx,
        message,
        signed.locked.as_deref().unwrap_or_default(),
        &mut staged,
        Some(&mut meter),
    );
    assert_eq!(meter.test_consumed(), probe.through_keeper);
    match (probe.keeper_code, probe.unwound) {
        (0, false) => assert!(matches!(result?, registration::Outcome::Applied(_))),
        (12, false) => {
            let error = result
                .err()
                .context("expected recovered blocking hook failure")?;
            assert!(
                error.is::<registration::FeeBlockingHookOutOfGas>(),
                "{error:#}"
            );
            assert!(meter.out_of_gas());
        }
        (11, true) => {
            let error = result
                .err()
                .context("expected an unwinding tracking hook failure")?;
            assert!(
                !error.is::<registration::FeeBlockingHookOutOfGas>(),
                "{error:#}"
            );
            assert!(meter.out_of_gas());
        }
        _ => anyhow::bail!("unexpected signed fee probe result"),
    }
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
        #[cfg(feature = "wasm-runtime")]
        None,
    )
    .err()
    .context("accepted invalid signature")?;
    assert_eq!(error.to_string(), "invalid direct signature");
    assert_eq!(writes.iter().count(), 0);
    Ok(())
}
