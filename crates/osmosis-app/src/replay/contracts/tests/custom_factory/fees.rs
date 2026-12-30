use super::super::*;
use crate::replay::{
    meter::Meter,
    recorded::Empty,
    registration::{Create, FeeBlockingHookOutOfGas, Outcome},
};
use celestia_proto::cosmos::distribution::v1beta1::FeePool;
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_store::{bank as bank_keys, tokenfactory};
use std::collections::BTreeMap;

const CREATOR: &str = "osmo1zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zygspphldl";
const OTHER: &str = "osmo1yg3zyg3zyg3zyg3zyg3zyg3zyg3zyg3zxmp5v2";
const FIRST: &str = "aaa";
const SECOND: &str = "longerfee";

#[test]
fn factory_creation_fee_matches_go_multi_denom_hook_order() -> Result<()> {
    for row in include_str!("go-fee-receipts.tsv").lines().skip(1) {
        let columns = row.splitn(6, '\t').collect::<Vec<_>>();
        let [name, gas_limit, status, code, gas, state] = columns.as_slice() else {
            bail!("invalid Go configured fee row");
        };
        let expected: BTreeMap<String, String> = serde_json::from_str(state)?;
        let mut initial = super::receipt::prep(CREATOR, OTHER, None)?;
        initial.set("distribution", vec![0], Vec::new());
        initial.set(
            "params",
            b"tokenfactory/DenomCreationFee".to_vec(),
            br#"[{"denom":"aaa","amount":"4"},{"denom":"longerfee","amount":"7"}]"#.to_vec(),
        );
        let creator = balances::address(CREATOR)?;
        balances::adjust(&Empty, &mut initial, &creator, FIRST, &Int::from(4u64))?;
        let second = if *name == "insufficient-second-denom" {
            6u64
        } else {
            13
        };
        balances::adjust(&Empty, &mut initial, &creator, SECOND, &Int::from(second))?;
        let state = initial.overlay(&Empty);
        let mut writes = Changes::default();
        let mut meter = Meter::new(gas_limit.parse()?);
        let result =
            Create::new(CREATOR, "paid".into()).run(&state, &[], &mut writes, Some(&mut meter));
        assert_eq!(meter.test_consumed(), gas.parse::<u64>()?, "{name}");
        match (*status, *code) {
            ("ok", "0") => assert!(matches!(result?, Outcome::Applied(_)), "{name}"),
            ("error", "5") => assert!(matches!(result?, Outcome::Rejected(5)), "{name}"),
            ("error", "12") => {
                let error = result
                    .err()
                    .context("accepted an exhausted blocking hook")?;
                assert!(error.is::<FeeBlockingHookOutOfGas>(), "{name}: {error:#}");
                assert!(meter.out_of_gas(), "{name}");
            }
            ("panic", "11") => {
                let error = result
                    .err()
                    .context("accepted an exhausted tracking hook")?;
                assert!(!error.is::<FeeBlockingHookOutOfGas>(), "{name}: {error:#}");
                assert!(meter.out_of_gas(), "{name}");
            }
            _ => bail!("invalid Go configured fee outcome {status}/{code}"),
        }
        if *status != "ok" {
            // The transaction discards fee and registration writes together.
            writes = Changes::default();
        }
        let after = writes.overlay(&state);
        let distribution = events::module("distribution")?;
        let pool: FeePool = decode(&read(&after, "distribution", &[0])?)?;
        let community = pool
            .community_pool
            .into_iter()
            .map(|coin| {
                Ok(format!(
                    "{}{}",
                    LegacyDec::unmarshal(coin.amount.as_bytes())?,
                    coin.denom
                ))
            })
            .collect::<Result<Vec<_>>>()?
            .join(",");
        let denom = format!("factory/{CREATOR}/paid");
        let registered = after
            .get(
                "bank",
                &bank_keys::denom_key(bank_keys::DENOM_METADATA, denom.as_bytes()),
            )?
            .is_some();
        let creator_index = tokenfactory::creator_key(CREATOR, &denom);
        assert_eq!(
            after.get(tokenfactory::STORE, &creator_index)?.is_some(),
            registered,
            "{name}"
        );
        for (field, value) in [
            (
                "creator_first",
                balances::balance(&after, CREATOR, FIRST)?.to_string(),
            ),
            (
                "creator_second",
                balances::balance(&after, CREATOR, SECOND)?.to_string(),
            ),
            (
                "pool_first",
                balances::balance(&after, &distribution, FIRST)?.to_string(),
            ),
            (
                "pool_second",
                balances::balance(&after, &distribution, SECOND)?.to_string(),
            ),
            ("registered", registered.to_string()),
            ("community", community),
        ] {
            assert_eq!(Some(&value), expected.get(field), "{name} {field}");
        }
    }
    Ok(())
}
