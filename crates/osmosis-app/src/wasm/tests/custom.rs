//! Synthetic v33 custom queries recorded through wasmvm's RustQuery.

use super::*;
use cosmos_sdk_gas::TransactionGas;
use cosmos_sdk_store::tokenfactory;
use cosmos_sdk_wasmd::GAS_MULTIPLIER;

const DENOM: &str =
    "factory/osmo1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygspphldl/querycoin";

#[test]
fn custom_queries_match_the_v33_vm_result_and_parent_gas() -> Result<()> {
    let mut checked = 0;
    for line in include_str!("go-factory-queries.tsv").lines().skip(1) {
        let fields: Vec<_> = line.split('\t').collect();
        let [name, authority, gas, request, expected] = fields.as_slice() else {
            bail!("bad factory query fixture")
        };
        let mut state = State::default();
        if !authority.is_empty() {
            state.0.insert(
                (
                    tokenfactory::STORE.into(),
                    tokenfactory::authority_key(DENOM),
                ),
                hex::decode(authority)?,
            );
        }
        let mut host = Host::new(&state, &[0x11; 32], false);
        host.storage_meter = Some(TransactionGas::new(10_000));
        let reply = host.query_with_limit(request.as_bytes(), 1_000_000_000)?;
        assert_eq!(serde_json::to_string(&reply)?, *expected, "{name}");
        assert_eq!(
            host.storage_meter.context("meter")?.consumed(),
            gas.parse::<u64>()?,
            "{name}"
        );
        assert!(!host.unmetered_query, "{name}");
        checked += 1;
    }
    assert_eq!(checked, 25);
    Ok(())
}

#[test]
fn admin_query_gas_errors_stay_outside_contract_replies() -> Result<()> {
    let state = State::default();
    let request = br#"{"custom":{"denom_admin":{}}}"#;
    for (limit, vm_limit, parent, charged) in [
        (10_000, 1_000 * GAS_MULTIPLIER - 1, false, 1_000),
        (1_074, 10_000 * GAS_MULTIPLIER, true, 1_075),
    ] {
        let mut host = Host::new(&state, &[0x11; 32], true);
        host.storage_meter = Some(TransactionGas::new(limit));
        let error = host
            .query_with_limit(request, vm_limit)
            .err()
            .context("expected gas exhaustion")?;
        assert_eq!(error.is::<TransferOutOfGas>(), parent);
        if !parent {
            assert!(error.to_string().contains("local VM query budget"));
        }
        assert_eq!(host.storage_meter.context("meter")?.consumed(), charged);
    }
    Ok(())
}
