//! Balancer deposits and proportional exits from Balancer and Stableswap pools.

use super::{
    Any, BALANCER, Balancer, Gamm, Int, LegacyDec, MAX_ASSETS, STABLESWAP, Stableswap, positive,
};
use crate::codec::{Coin, amount, decode};
use crate::fees::validate_next;
use anyhow::{Context as _, Result, ensure};
use osmosis_state::{Changes, Store};
use prost::Message;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiquidityChange {
    Join,
    JoinExactIn,
    Exit,
}

pub(crate) struct Settlement {
    pub(crate) pool: Gamm,
    pub(crate) shares: Int,
    pub(crate) coins: Vec<Coin>,
}

pub(crate) fn settle_liquidity(
    store: &impl Store,
    changes: &mut Changes,
    id: u64,
    action: LiquidityChange,
    wanted: &Int,
    limits: &[Coin],
) -> Result<Settlement> {
    ensure!(
        id != 0 && wanted.is_positive(),
        "invalid GAMM share amount or ID"
    );
    let key = [&[2][..], &id.to_be_bytes()].concat();
    let raw = store.get("gamm", &key)?.context("missing GAMM pool")?;
    let mut envelope: Any = decode(&raw)?;
    let result = match envelope.type_url.as_str() {
        BALANCER => settle_balancer(decode(&envelope.value)?, id, action, wanted, limits)?,
        STABLESWAP if action == LiquidityChange::Exit => {
            exit_stableswap(decode(&envelope.value)?, id, wanted, limits)?
        }
        _ => anyhow::bail!("unsupported pool model"),
    };
    envelope.value = match &result.pool {
        Gamm::Balancer(pool) => pool.encode_to_vec(),
        Gamm::Stableswap(pool) => pool.encode_to_vec(),
    };
    changes.set("gamm", key, envelope.encode_to_vec());
    Ok(result)
}

fn exit_stableswap(
    mut pool: Stableswap,
    id: u64,
    wanted: &Int,
    limits: &[Coin],
) -> Result<Settlement> {
    ensure!(
        pool.id == id && pool.total_shares.denom == format!("gamm/pool/{id}"),
        "GAMM pool mismatch"
    );
    ensure!(
        pool.pool_params.smooth_weight_change.is_none()
            && (2..=MAX_ASSETS).contains(&pool.pool_liquidity.len()),
        "unsupported Stableswap pool"
    );
    let mut previous = "";
    for coin in &pool.pool_liquidity {
        validate_next(previous, &coin.denom)?;
        previous = &coin.denom;
    }
    let coins = withdraw(
        &mut pool.total_shares,
        &pool.pool_params.exit_fee,
        pool.pool_liquidity.iter_mut(),
        wanted,
        limits,
    )?;
    pool.validate_liquidity(None)?;
    Ok(Settlement {
        pool: Gamm::Stableswap(pool),
        shares: wanted.clone(),
        coins,
    })
}

fn settle_balancer(
    mut pool: Balancer,
    id: u64,
    action: LiquidityChange,
    wanted: &Int,
    limits: &[Coin],
) -> Result<Settlement> {
    ensure!(
        pool.id == id && pool.total_shares.denom == format!("gamm/pool/{id}"),
        "GAMM pool mismatch"
    );
    ensure!(
        pool.pool_params.smooth_weight_change.is_none()
            && (2..=MAX_ASSETS).contains(&pool.pool_assets.len()),
        "unsupported Balancer pool"
    );
    let mut previous = "";
    for asset in &pool.pool_assets {
        validate_next(previous, &asset.token.denom)?;
        previous = &asset.token.denom;
        positive(&asset.weight)?;
    }
    let (shares, coins) = match action {
        LiquidityChange::Join => deposit(&mut pool, wanted, limits)?,
        LiquidityChange::JoinExactIn => deposit_single(&mut pool, wanted, limits)?,
        LiquidityChange::Exit => (
            wanted.clone(),
            withdraw(
                &mut pool.total_shares,
                &pool.pool_params.exit_fee,
                pool.pool_assets.iter_mut().map(|asset| &mut asset.token),
                wanted,
                limits,
            )?,
        ),
    };
    Ok(Settlement {
        pool: Gamm::Balancer(pool),
        shares,
        coins,
    })
}

fn deposit_single(pool: &mut Balancer, minimum: &Int, inputs: &[Coin]) -> Result<(Int, Vec<Coin>)> {
    let [coin] = inputs else {
        anyhow::bail!("expected one GAMM deposit");
    };
    let input = amount(&coin.amount)?;
    ensure!(input.is_positive(), "nonpositive GAMM deposit");
    let total = positive(&pool.total_shares.amount)?;
    let issued = pool.single_join_shares(&coin.denom, &input, &total)?;
    ensure!(issued >= *minimum, "GAMM shares below minimum");
    let asset = pool
        .pool_assets
        .iter_mut()
        .find(|item| item.token.denom == coin.denom)
        .context("unknown GAMM deposit denomination")?;
    asset.token.amount = positive(&asset.token.amount)?
        .checked_add(&input)?
        .to_string();
    pool.total_shares.amount = total.checked_add(&issued)?.to_string();
    Ok((issued, vec![coin.clone()]))
}

fn deposit(pool: &mut Balancer, wanted: &Int, limits: &[Coin]) -> Result<(Int, Vec<Coin>)> {
    ensure!(
        limits.is_empty() || limits.len() == pool.pool_assets.len(),
        "join denomination count"
    );
    let total = positive(&pool.total_shares.amount)?;
    let ratio = wanted.to_legacy_dec().checked_quo_int(&total)?;
    ensure!(ratio.is_positive(), "join ratio rounds to zero");
    let mut inputs = Vec::with_capacity(pool.pool_assets.len());
    // MaximalExactRatioJoin initializes its minimum to LegacyMaxSortableDec.
    let sentinel = LegacyDec::new(1_000_000_000_000_000_000);
    let mut minimum = sentinel.clone();
    for (index, asset) in pool.pool_assets.iter_mut().enumerate() {
        let denom = &asset.token.denom;
        let reserve = positive(&asset.token.amount)?;
        let needed = ratio.checked_mul_int(&reserve)?.ceil()?.truncate_int();
        if let Some(limit) = limits.get(index) {
            ensure!(limit.denom == *denom, "join denomination mismatch");
            ensure!(
                amount(&limit.amount)? >= needed,
                "join deposit exceeds maximum"
            );
        }
        // The keeper first rounds each input up, then the pool recomputes
        // the funded ratios from those coins at SDK decimal precision.
        let funded = needed.to_legacy_dec().checked_quo_int(&reserve)?;
        minimum = std::cmp::min(minimum, funded);
        asset.token.amount = reserve.checked_add(&needed)?.to_string();
        inputs.push(Coin {
            denom: denom.clone(),
            amount: needed.marshal(),
        });
    }
    ensure!(minimum < sentinel, "join ratio exceeds sortable range");
    // There is no remainder for keeper-generated deposits. The minimum
    // funded ratio is at least the requested decimal ratio and at most
    // each rounded deposit divided by its reserve. Both ceilings coincide.
    let issued = minimum.checked_mul_int(&total)?.truncate_int();
    ensure!(issued.is_positive(), "join issues no shares");
    pool.total_shares.amount = total.checked_add(&issued)?.to_string();
    Ok((issued, inputs))
}

// cfmm_common.CalcExitPool. Refund the fraction left after the exit
// fee, then truncate each reserve independently. Burn the full input.
fn withdraw<'a>(
    supply: &mut super::Coin,
    fee: &str,
    reserves: impl ExactSizeIterator<Item = &'a mut super::Coin>,
    shares: &Int,
    minimums: &[Coin],
) -> Result<Vec<Coin>> {
    let total = positive(&supply.amount)?;
    ensure!(shares < &total, "cannot exit all shares");
    let raw = fee.as_bytes();
    let fee = LegacyDec::unmarshal(raw)?;
    ensure!(
        fee.marshal() == raw && !fee.is_negative() && fee < LegacyDec::one(),
        "invalid exit fee"
    );
    let ratio = LegacyDec::one()
        .checked_sub(&fee)?
        .checked_mul_int(shares)?
        .checked_quo_int(&total)?;
    let mut outputs = Vec::with_capacity(reserves.len());
    for asset in reserves {
        let balance = positive(&asset.amount)?;
        let payout = ratio.checked_mul_int(&balance)?.truncate_int();
        if payout.is_zero() {
            continue;
        }
        ensure!(payout < balance, "exit would empty a reserve");
        asset.amount = balance.checked_sub(&payout)?.to_string();
        outputs.push(Coin {
            denom: asset.denom.clone(),
            amount: payout.marshal(),
        });
    }
    // Go accepts a subset of output denominations. Each specified coin
    // must be positive, present and covered by the rounded payout.
    ensure!(minimums.len() <= outputs.len(), "too many exit limits");
    let mut previous = "";
    let mut available = outputs.iter();
    for minimum in minimums {
        validate_next(previous, &minimum.denom)?;
        previous = &minimum.denom;
        let required = amount(&minimum.amount)?;
        let output = available
            .find(|c| c.denom == minimum.denom)
            .context("missing exit denomination")?;
        ensure!(
            required.is_positive() && amount(&output.amount)? >= required,
            "exit below minimum"
        );
    }
    supply.amount = total.checked_sub(shares)?.to_string();
    Ok(outputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_fee_scales_the_refund_but_burns_all_requested_shares() -> Result<()> {
        let mut pool = Balancer::default();
        pool.total_shares.amount = "100".into();
        pool.pool_params.exit_fee = "250000000000000000".into();
        for (denom, reserve) in [("uaaa", "3"), ("ubar", "100")] {
            let mut asset = crate::pools::Asset::default();
            asset.token.denom = denom.into();
            asset.token.amount = reserve.into();
            pool.pool_assets.push(asset);
        }
        let outputs = withdraw(
            &mut pool.total_shares,
            &pool.pool_params.exit_fee,
            pool.pool_assets.iter_mut().map(|asset| &mut asset.token),
            &Int::from_u64(10),
            &[],
        )?;
        assert_eq!(pool.total_shares.amount, "90");
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].denom, "ubar");
        assert_eq!(outputs[0].amount, b"7");
        assert_eq!(pool.pool_assets[0].token.amount, "3");
        assert_eq!(pool.pool_assets[1].token.amount, "93");
        Ok(())
    }
}

#[cfg(test)]
mod stable_tests {
    use super::*;

    fn pool() -> Stableswap {
        Stableswap {
            id: 7,
            pool_params: crate::pools::Params {
                swap_fee: "0".into(),
                exit_fee: "0".into(),
                smooth_weight_change: None,
            },
            total_shares: crate::pools::Coin {
                denom: "gamm/pool/7".into(),
                amount: "100".into(),
            },
            pool_liquidity: [("uaaa", "20"), ("ubar", "21")]
                .into_iter()
                .map(|(denom, amount)| crate::pools::Coin {
                    denom: denom.into(),
                    amount: amount.into(),
                })
                .collect(),
            scaling_factors: vec![10, 11],
            ..Default::default()
        }
    }

    struct Stored(Stableswap);
    impl Store for Stored {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            assert_eq!(store, "gamm");
            assert_eq!(key, [2, 0, 0, 0, 0, 0, 0, 0, 7]);
            Ok(Some(
                Any {
                    type_url: STABLESWAP.into(),
                    value: self.0.encode_to_vec(),
                }
                .encode_to_vec(),
            ))
        }
    }

    #[test]
    fn stable_exit_truncates_each_payout_before_checking_scaled_reserves() -> Result<()> {
        let mut changes = Changes::default();
        let result = settle_liquidity(
            &Stored(pool()),
            &mut changes,
            7,
            LiquidityChange::Exit,
            &Int::from_u64(50),
            &[],
        )?;
        assert_eq!(result.coins.len(), 2);
        assert_eq!(result.coins[0].amount, b"10");
        assert_eq!(result.coins[1].amount, b"10");
        assert_eq!(result.shares, Int::from_u64(50));
        let Gamm::Stableswap(updated) = result.pool else {
            anyhow::bail!("lost Stableswap model")
        };
        assert_eq!(updated.pool_liquidity[0].amount, "10");
        assert_eq!(updated.pool_liquidity[1].amount, "11");
        assert_eq!(updated.total_shares.amount, "50");
        let key = [2, 0, 0, 0, 0, 0, 0, 0, 7];
        assert_eq!(changes.iter().count(), 1);
        let (store, actual_key, value) = changes.iter().next().context("missing pool change")?;
        assert_eq!(store, "gamm");
        assert_eq!(actual_key, key);
        let stored: Any = decode(value.context("unexpected pool deletion")?)?;
        assert_eq!(stored.type_url, STABLESWAP);
        assert_eq!(stored.value, updated.encode_to_vec());
        Ok(())
    }

    #[test]
    fn stable_exit_validates_identity_and_post_exit_bounds_before_staging() {
        let mut cases = Vec::new();
        let mut wrong_pool = pool();
        wrong_pool.id = 8;
        cases.push(wrong_pool);
        let mut wrong_denom = pool();
        wrong_denom.total_shares.denom = "gamm/pool/8".into();
        cases.push(wrong_denom);
        let mut unsorted = pool();
        unsorted.pool_liquidity.swap(0, 1);
        unsorted.scaling_factors.reverse();
        cases.push(unsorted);
        for factors in [vec![0, 11], vec![10, 12], vec![10]] {
            let mut malformed = pool();
            malformed.scaling_factors = factors;
            cases.push(malformed);
        }
        let mut too_large = pool();
        too_large.pool_liquidity[1].amount = format!("3{}", "0".repeat(35));
        cases.push(too_large);
        for bad in cases {
            let mut changes = Changes::default();
            let result = settle_liquidity(
                &Stored(bad),
                &mut changes,
                7,
                LiquidityChange::Exit,
                &Int::from_u64(50),
                &[],
            );
            assert!(result.is_err());
            assert_eq!(changes.iter().count(), 0);
        }
    }
}
