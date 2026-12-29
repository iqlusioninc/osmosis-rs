//! GAMM deposits and proportional exits for fixed-weight Balancer pools.

use super::{Any, BALANCER, Balancer, Gamm, Int, LegacyDec, MAX_ASSETS, positive};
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
    ensure!(envelope.type_url == BALANCER, "unsupported pool model");
    let mut pool: Balancer = decode(&envelope.value)?;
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
        LiquidityChange::Exit => (wanted.clone(), withdraw(&mut pool, wanted, limits)?),
    };
    envelope.value = pool.encode_to_vec();
    changes.set("gamm", key, envelope.encode_to_vec());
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
fn withdraw(pool: &mut Balancer, shares: &Int, minimums: &[Coin]) -> Result<Vec<Coin>> {
    let total = positive(&pool.total_shares.amount)?;
    ensure!(shares < &total, "cannot exit all shares");
    let raw = pool.pool_params.exit_fee.as_bytes();
    let fee = LegacyDec::unmarshal(raw)?;
    ensure!(
        fee.marshal() == raw && !fee.is_negative() && fee < LegacyDec::one(),
        "invalid exit fee"
    );
    let ratio = LegacyDec::one()
        .checked_sub(&fee)?
        .checked_mul_int(shares)?
        .checked_quo_int(&total)?;
    let mut outputs = Vec::with_capacity(pool.pool_assets.len());
    for asset in &mut pool.pool_assets {
        let balance = positive(&asset.token.amount)?;
        let payout = ratio.checked_mul_int(&balance)?.truncate_int();
        if payout.is_zero() {
            continue;
        }
        ensure!(payout < balance, "exit would empty a reserve");
        asset.token.amount = balance.checked_sub(&payout)?.to_string();
        outputs.push(Coin {
            denom: asset.token.denom.clone(),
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
    pool.total_shares.amount = total.checked_sub(shares)?.to_string();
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
        let outputs = withdraw(&mut pool, &Int::from_u64(10), &[])?;
        assert_eq!(pool.total_shares.amount, "90");
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].denom, "ubar");
        assert_eq!(outputs[0].amount, b"7");
        assert_eq!(pool.pool_assets[0].token.amount, "3");
        assert_eq!(pool.pool_assets[1].token.amount, "93");
        Ok(())
    }
}
