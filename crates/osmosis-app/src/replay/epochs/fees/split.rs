//! Split native fees first. The second pass uses the original balance of
//! each remaining denomination for both percentages, then sweeps the dust.
use super::*;
use crate::fees::LegacyDec;
use crate::replay::rewards::community;
use serde::Deserialize;
use std::collections::BTreeSet;

const STAKERS: &str = "non_native_fee_collector_stakers";
const COMMUNITY: &str = "non_native_fee_collector_community_pool";
const BURN: &str = "non_native_fee_collector_burn";

#[derive(Deserialize)]
struct Rates {
    staking_rewards: String,
    community_pool: String,
    burn: String,
}

struct Split {
    stake: LegacyDec,
    community: LegacyDec,
    burn: LegacyDec,
}
impl Split {
    fn load(store: &impl Store, key: &[u8]) -> Result<Self> {
        let params: Rates = parameter(store, key)?;
        let split = Self {
            stake: params.staking_rewards.parse()?,
            community: params.community_pool.parse()?,
            burn: params.burn.parse()?,
        };
        ensure!(
            !split.stake.is_negative()
                && !split.community.is_negative()
                && !split.burn.is_negative(),
            "negative taker fee rate"
        );
        ensure!(
            split
                .stake
                .checked_add(&split.community)?
                .checked_add(&split.burn)?
                == LegacyDec::one(),
            "invalid taker fee distribution"
        );
        Ok(split)
    }
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum Target {
    Stake = 8,
    Community = 9,
    Burn = 13,
}

fn payout(
    store: &impl Store,
    changes: &mut Changes,
    from: &[u8],
    target: Target,
    denom: &str,
    value: &Int,
) -> Result<()> {
    if value.is_zero() {
        return Ok(());
    }
    match target {
        Target::Stake => pay(store, changes, from, &bank::module(BUFFER), denom, value)?,
        Target::Burn => pay(store, changes, from, &[0; 20], denom, value)?,
        Target::Community => community::fund(store, changes, from, &[(denom, value.clone())])?,
    }
    let key = [&[target as u8][..], denom.as_bytes()].concat();
    let prev = changes
        .get(store, MANAGER, &key)?
        .as_deref()
        .map(amount)
        .transpose()?
        .unwrap_or_else(Int::zero);
    changes.set(MANAGER, key, prev.checked_add(value)?.marshal());
    Ok(())
}

fn allocate(store: &impl OrderedStore, changes: &mut Changes) -> Result<()> {
    let collector = bank::module(COLLECTOR);
    let native = Split::load(store, b"poolmanager/OsmoTakerFeeDistribution")?;
    let starting = balance(&changes.overlay(store), &collector, BASE)?;
    for (target, rate) in [
        (Target::Community, native.community),
        (Target::Burn, native.burn),
        (Target::Stake, native.stake),
    ] {
        payout(
            store,
            changes,
            &collector,
            target,
            BASE,
            &rate.checked_mul_int(&starting)?.truncate_int(),
        )?;
    }
    let other = Split::load(store, b"poolmanager/NonOsmoTakerFeeDistribution")?;
    let allowed: BTreeSet<String> = parameter(store, b"poolmanager/CommunityPoolDenomWhitelist")?;
    let community = bank::module(COMMUNITY);
    let burn = bank::module(BURN);
    for (denom, total) in balances(&changes.overlay(store), &collector)? {
        let share = other.community.checked_mul_int(&total)?.truncate_int();
        if allowed.contains(&denom) {
            payout(
                store,
                changes,
                &collector,
                Target::Community,
                &denom,
                &share,
            )?;
        } else {
            pay(store, changes, &collector, &community, &denom, &share)?;
        }
        let portion = other.burn.checked_mul_int(&total)?.truncate_int();
        pay(store, changes, &collector, &burn, &denom, &portion)?;
    }
    Ok(())
}

pub(super) fn distribute(
    store: &impl OrderedStore,
    changes: &mut Changes,
    hooks: &mut swaps::Activity,
    router: &Router,
) -> Result<()> {
    allocate(store, changes)?;
    let denom: String = parameter(
        store,
        b"poolmanager/CommunityPoolDenomToSwapNonWhitelistedAssetsTo",
    )?;
    validate_denom(&denom)?;
    for (name, to, target) in [
        (COMMUNITY, denom.as_str(), Target::Community),
        (BURN, BASE, Target::Burn),
    ] {
        let owner = bank::module(name);
        let total = router.convert(store, changes, hooks, &owner, to)?;
        payout(store, changes, &owner, target, to, &total)?;
    }
    let collector = bank::module(COLLECTOR);
    let stakers = bank::module(STAKERS);
    for (denom, value) in balances(&changes.overlay(store), &collector)? {
        pay(store, changes, &collector, &stakers, &denom, &value)?;
    }
    let total = router.convert(store, changes, hooks, &stakers, BASE)?;
    payout(store, changes, &stakers, Target::Stake, BASE, &total)
}
