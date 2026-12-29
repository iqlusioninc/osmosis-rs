//! Small daily transition with no eligible swap route. It exercises both
//! split passes, skipped conversions, fee smoothing and the cutoff clock.

use super::*;
use crate::bank;
use crate::fees::Int;
use crate::replay::{fee_shares::Agreement, swaps::Activity};
use celestia_proto::cosmos::base::v1beta1::IntProto;
use osmosis_state::Store;
use serde_json::json;

const COLLECTOR: &str = "taker_fee_collector";
const BUFFER: &str = "taker_fee_staking_rewards_buffer";
const RECIPIENT: &str = "osmo17ssgu73cdglg23fwr90r4hv5usvtk2mmy7tw50";

fn day() -> Time {
    Time::from_unix(1_798_391_770, 365_922_222)
}

fn fixture() -> Result<Changes> {
    let mut store = parent()?;
    for (name, value) in [
        ("mint/EpochIdentifier", json!("day")),
        (
            "mint/MintingRewardsDistributionStartEpoch",
            json!("100000000"),
        ),
        ("txfees/FeeSwapIntermediaryDenomList", json!(["uatom"])),
        (
            "poolmanager/OsmoTakerFeeDistribution",
            json!({"staking_rewards":"0.3","community_pool":"0","burn":"0.7"}),
        ),
        (
            "poolmanager/NonOsmoTakerFeeDistribution",
            json!({"staking_rewards":"0.475","community_pool":"0","burn":"0.525"}),
        ),
        ("poolmanager/CommunityPoolDenomWhitelist", json!([])),
        (
            "poolmanager/CommunityPoolDenomToSwapNonWhitelistedAssetsTo",
            json!("uatom"),
        ),
        (
            "poolmanager/DailyStakingRewardsSmoothingFactor",
            json!("28"),
        ),
        ("twap/PruneEpochIdentifier", json!("day")),
        ("twap/RecordHistoryKeepPeriod", json!("172800000000000")),
        ("incentives/DistrEpochIdentifier", json!("day")),
        (
            "incentives/MinValueForDistr",
            json!({"denom":"uosmo","amount":"10000"}),
        ),
        ("protorev/EnableProtoRevModule", json!(false)),
    ] {
        store.set(
            "params",
            name.as_bytes().to_vec(),
            serde_json::to_vec(&value)?,
        );
    }
    store.set("poolmanager", vec![1], 3749u64.encode_to_vec());
    store.set("txfees", b"base_denom".to_vec(), b"uosmo".to_vec());
    store.set(
        "poolmanager",
        b"\x0b|uatom".to_vec(),
        Agreement {
            denom: "uatom".into(),
            address: RECIPIENT.into(),
            skim: b"10000000000000000".to_vec(),
        }
        .encode_to_vec(),
    );
    for token in ["uatom", "urevoked"] {
        store.set(
            "poolmanager",
            format!("\x0a|{token}|uosmo").into_bytes(),
            IntProto { int: "10".into() }.encode_to_vec(),
        );
    }
    for (name, denom, value) in [
        (COLLECTOR, "uosmo", 1011),
        (COLLECTOR, "uion", 5),
        ("non_native_fee_collector", "uosmo", 8),
    ] {
        let key = [&bank::prefix(&bank::module(name))?[..], denom.as_bytes()].concat();
        store.set("bank", key, Int::from_u64(value).marshal());
    }
    Ok(store)
}

#[test]
fn payouts_precede_smoothing_and_only_paid_accumulators_clear() -> Result<()> {
    let original = fixture()?;
    let mut writes = Changes::default();
    let mut hooks = Activity::default();
    run(
        &original.overlay(&Empty),
        day(),
        79_268_661,
        &mut writes,
        &mut hooks,
    )?;
    let prior = original.overlay(&Empty);
    let after = writes.overlay(&prior);
    assert!(hooks.swaps.is_empty());
    assert!(hooks.prices.is_empty());
    assert_eq!(after.get("epochs", b"\x01day")?, Some(hex::decode(NEXT)?));
    assert_eq!(
        after.get("twap", &[1])?,
        Some(hex::decode("0801120c08dac9bad90610ae8fbeae0120a41d")?)
    );
    assert!(after.get("poolmanager", b"\x0a|uatom|uosmo")?.is_none());
    assert!(after.get("poolmanager", b"\x0a|urevoked|uosmo")?.is_some());
    assert_eq!(
        bank::balance(&after, RECIPIENT, "uosmo")?,
        Int::from_u64(10)
    );
    assert_eq!(
        fees::balance(&after, &[0; 20], "uosmo")?,
        Int::from_u64(700)
    );
    for (name, denom, value) in [
        (COLLECTOR, "uosmo", 0),
        (BUFFER, "uosmo", 297),
        ("fee_collector", "uosmo", 11),
        // Neither pre-existing target balances nor dust count as swap output.
        ("non_native_fee_collector_stakers", "uosmo", 1),
        ("non_native_fee_collector_stakers", "uion", 3),
        ("non_native_fee_collector_burn", "uion", 2),
    ] {
        assert_eq!(
            fees::balance(&after, &bank::module(name), denom)?,
            Int::from_u64(value),
            "{name} {denom}"
        );
    }
    assert_eq!(
        after.get("poolmanager", b"\x08uosmo")?,
        Some(b"300".to_vec())
    );
    assert_eq!(
        after.get("poolmanager", b"\x0duosmo")?,
        Some(b"700".to_vec())
    );
    Ok(())
}

#[test]
fn missing_late_proof_cannot_publish_earlier_fee_writes_or_the_clock() -> Result<()> {
    let mut original = fixture()?;
    original.remove("params", b"protorev/EnableProtoRevModule".to_vec());
    let mut writes = Changes::default();
    let mut hooks = Activity::default();
    let error = run(
        &original.overlay(&Empty),
        day(),
        79_268_661,
        &mut writes,
        &mut hooks,
    )
    .err()
    .context("daily hooks succeeded without ProtoRev parameters")?;
    assert!(error.to_string().contains("missing params key"), "{error}");
    assert_eq!(writes.iter().count(), 0);
    assert!(hooks.swaps.is_empty());
    assert!(hooks.prices.is_empty());
    Ok(())
}
