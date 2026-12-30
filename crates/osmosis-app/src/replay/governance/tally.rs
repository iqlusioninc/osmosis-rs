//! x/gov tallies before the staking end-block rotation. Iterate the
//! current power index but count only validators that are still bonded.

use super::deadlines::visit;
use super::{decode, deposit};
use crate::bank;
use crate::replay::{amount, staking};
use anyhow::{Context as _, Result, ensure};
use bech32::{ToBase32 as _, Variant};
use celestia_proto::cosmos::gov::v1;
use cosmos_sdk_coins::{
    governance::{Settlement, TallyParams, ValidatorPower, VoteCounter},
    staking::{BONDED_POOL, BondStatus, PowerReduction},
};
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_store::{bank as balances, governance as keys, length_prefixed, staking as ranks};
use osmosis_state::{Changes, OrderedStore};

const MAX_RANKS: usize = 4096;

fn bonded(store: &impl OrderedStore, limit: usize) -> Result<Vec<(String, ValidatorPower)>> {
    let prefix = ranks::VALIDATORS_BY_POWER_INDEX;
    let mut end = vec![prefix + 1];
    let mut voters = Vec::new();
    for _ in 0..MAX_RANKS {
        if voters.len() == limit {
            break;
        }
        let Some(row) = store.first_in_range("staking", &[prefix], &end, true)? else {
            return Ok(voters);
        };
        ensure!(
            row.key.starts_with(&[prefix]) && row.key < end,
            "invalid voting rank"
        );
        let (_, validator) = staking::ranked_validator(store, &row.value)?;
        let tokens = amount(validator.tokens.as_bytes())?;
        let power = PowerReduction::default()
            .potential(&tokens)
            .context("voting power overflow")?;
        ensure!(
            row.key == ranks::power_index(power, &length_prefixed(&row.value)?),
            "mismatched voting rank"
        );
        end = row.key;
        if validator.status == BondStatus::Bonded as i32 {
            let shares = LegacyDec::unmarshal(validator.delegator_shares.as_bytes())?;
            voters.push((
                validator.operator_address,
                ValidatorPower::new(tokens, shares),
            ));
        }
    }
    ensure!(voters.len() == limit, "too many ranked validators");
    Ok(voters)
}

fn parameters(params: &v1::Params) -> Result<TallyParams> {
    Ok(TallyParams {
        quorum: LegacyDec::from_str_go(&params.quorum)?,
        threshold: LegacyDec::from_str_go(&params.threshold)?,
        veto_threshold: LegacyDec::from_str_go(&params.veto_threshold)?,
        expedited_threshold: LegacyDec::from_str_go(&params.expedited_threshold)?,
        burn_vote_quorum: params.burn_vote_quorum,
        burn_vote_veto: params.burn_vote_veto,
    })
}

pub(super) fn tally(
    store: &impl OrderedStore,
    proposal: &mut v1::Proposal,
    delta: &mut Changes,
) -> Result<Settlement> {
    let (limit, staking_params) = staking::voting_params(store)?;
    let mut counter = VoteCounter::new(bonded(store, limit)?, |w: &v1::WeightedVoteOption| {
        (w.option, &w.weight)
    });
    let id = proposal.id;
    visit(store, &keys::votes(id), |row| {
        let v: v1::Vote = decode(&row.value)?;
        let addr = bank::address(&v.voter)?;
        ensure!(
            v.proposal_id == id && row.key == keys::vote(id, &length_prefixed(&addr)?),
            "mismatched governance vote"
        );
        let op = bech32::encode("osmovaloper", addr.to_base32(), Variant::Bech32)?;
        staking::delegate::visit_delegations(store, &v.voter, &addr, |d| {
            let shares = LegacyDec::unmarshal(d.shares.as_bytes())?;
            counter.record_delegation(&d.validator_address, &shares, &v.options)?;
            Ok(())
        })?;
        counter.record_validator(&op, v.options);
        delta.remove("gov", row.key);
        Ok(())
    })?;
    let counted = counter.finish()?;
    let [yes, abstain, no, veto] = counted.counts();
    proposal.final_tally_result = Some(v1::TallyResult {
        yes_count: yes.to_string(),
        abstain_count: abstain.to_string(),
        no_count: no.to_string(),
        no_with_veto_count: veto.to_string(),
    });
    let decision = counted.decide(
        &mut (),
        crate::SDK_VERSION,
        proposal.expedited,
        |()| parameters(&deposit::params(store)?),
        |()| {
            let module = bank::module(BONDED_POOL);
            let key = balances::balance_key(
                &length_prefixed(&module)?,
                staking_params.bond_denom.as_bytes(),
            );
            Ok(store
                .get("bank", &key)?
                .as_deref()
                .map(bank::stored_amount)
                .transpose()?
                .unwrap_or_default())
        },
        anyhow::Error::new,
    )?;
    Ok(decision.settle(crate::SDK_VERSION, proposal.expedited))
}
