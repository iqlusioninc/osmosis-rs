//! GAMM JoinPoolNoSwap for fixed-weight Balancer pools.

use super::{Any, BALANCER, Balancer, Gamm, Int, LegacyDec, MAX_ASSETS, positive};
use crate::codec::{Coin, amount, decode};
use crate::fees::validate_next;
use anyhow::{Context as _, Result, ensure};
use osmosis_state::{Changes, Store};
use prost::Message;

pub(crate) struct Join {
    pub(crate) pool: Gamm,
    pub(crate) shares: Int,
    pub(crate) inputs: Vec<Coin>,
}

pub(crate) fn join_gamm(
    store: &impl Store,
    changes: &mut Changes,
    id: u64,
    wanted: &Int,
    limits: &[Coin],
) -> Result<Join> {
    ensure!(id != 0 && wanted.is_positive(), "invalid GAMM join");
    let key = [&[2][..], &id.to_be_bytes()].concat();
    let raw = store.get("gamm", &key)?.context("missing GAMM pool")?;
    let mut envelope: Any = decode(&raw)?;
    ensure!(envelope.type_url == BALANCER, "unsupported pool join");
    let mut pool: Balancer = decode(&envelope.value)?;
    ensure!(
        pool.id == id && pool.total_shares.denom == format!("gamm/pool/{id}"),
        "GAMM join pool mismatch"
    );
    ensure!(
        pool.pool_params.smooth_weight_change.is_none()
            && (2..=MAX_ASSETS).contains(&pool.pool_assets.len()),
        "unsupported Balancer join"
    );
    let (shares, inputs) = deposit(&mut pool, wanted, limits)?;
    envelope.value = pool.encode_to_vec();
    changes.set("gamm", key, envelope.encode_to_vec());
    Ok(Join {
        pool: Gamm::Balancer(pool),
        shares,
        inputs,
    })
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
    let mut previous = "";
    for (index, asset) in pool.pool_assets.iter_mut().enumerate() {
        let denom = &asset.token.denom;
        validate_next(previous, denom)?;
        previous = denom;
        positive(&asset.weight)?;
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
