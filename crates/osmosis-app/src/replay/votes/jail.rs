//! Charge the missed vote penalty before jailing the updated validator.
use super::{MISSED, Params, STORE, SigningInfo};
use crate::replay::BlockContext;
use crate::replay::staking::{power, slash};
use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::Validator;
use cosmos_sdk_coins::staking::BondStatus;
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_slashing::{Downtime, DowntimeKeeper};
use cosmos_sdk_store::{address_key, length_prefixed, prefix_end, slashing};
use cosmos_sdk_types::time::{duration_from_proto, split_unix_nanos, validate_timestamp};
use osmosis_state::{Changes, OrderedStore};
use prost::Message;

// The 80,000-block window uses 79 chunks. Allow old chunks after a
// window change, and bound the number of ordered proofs per penalty.
const MAX_CHUNKS: usize = 1024;

pub(super) fn apply(
    store: &impl OrderedStore,
    changes: &mut Changes,
    params: &Params,
    context: &mut BlockContext<'_>,
    address: &[u8],
    mut info: SigningInfo,
    penalty: Downtime,
) -> Result<()> {
    let mut keeper = Keeper {
        store,
        changes,
        params,
        context,
        address,
    };
    penalty.execute(crate::SDK_VERSION, &mut keeper, &mut info)?;
    let signing = address_key(slashing::SIGNING_INFO, &length_prefixed(address)?);
    changes.set(STORE, signing, info.encode_to_vec());
    Ok(())
}

struct Keeper<'a, 'b, S> {
    store: &'a S,
    changes: &'a mut Changes,
    params: &'a Params,
    context: &'a mut BlockContext<'b>,
    address: &'a [u8],
}

impl<S: OrderedStore> DowntimeKeeper for Keeper<'_, '_, S> {
    type Error = anyhow::Error;
    type Timestamp = prost_types::Timestamp;
    type Validator = (Vec<u8>, Validator);

    fn slash(&mut self, height: i64, power: i64) -> Result<Self::Validator> {
        // The zero fraction cannot change stake. Keep the common case
        // independent of the stake and reward indexes.
        let raw = &self.params.slash_fraction_downtime;
        if raw != b"0" {
            let fraction = LegacyDec::unmarshal(raw)?;
            ensure!(fraction.marshal() == *raw, "noncanonical downtime fraction");
            let writes = slash::apply(
                &self.changes.overlay(self.store),
                self.context,
                self.address,
                power,
                height,
                &fraction,
            )?;
            self.changes.extend(writes);
        }
        // Jail the post-charge record. A cached pre-charge record would
        // overwrite the new token balance.
        let (key, validator) =
            power::by_consensus(&self.changes.overlay(self.store), self.address)?;
        let status = BondStatus::from_i32(validator.status);
        ensure!(
            !validator.jailed && matches!(status, BondStatus::Bonded | BondStatus::Unbonding),
            "unexpected validator for downtime"
        );
        Ok((key, validator))
    }

    fn jail(&mut self, (key, mut validator): Self::Validator) -> Result<()> {
        validator.jailed = true;
        // EndBlock stages the power index deletion before validator selection.
        self.changes.set("staking", key, validator.encode_to_vec());
        Ok(())
    }

    fn jailed_until(&mut self) -> Result<Self::Timestamp> {
        let duration = self
            .params
            .downtime_jail_duration
            .as_ref()
            .context("missing downtime jail duration")?;
        let delay = duration_from_proto(duration.seconds, duration.nanos)
            .context("invalid jail duration")?;
        ensure!(delay > 0, "nonpositive jail duration");
        let (seconds, nanos) =
            split_unix_nanos(self.context.header.time.unix_nanos() + i128::from(delay));
        let seconds = i64::try_from(seconds)?;
        validate_timestamp(seconds, nanos).context("invalid jail deadline")?;
        Ok(prost_types::Timestamp { seconds, nanos })
    }

    fn clear_misses(&mut self) -> Result<()> {
        clear_bitmap(self.store, self.changes, self.address)
    }
}

fn clear_bitmap(store: &impl OrderedStore, changes: &mut Changes, address: &[u8]) -> Result<()> {
    let prefix = MISSED.validator_prefix(address)?;
    let end = prefix_end(&prefix).context("unbounded missed vote prefix")?;
    let mut start = prefix.clone();
    for count in 0..=MAX_CHUNKS {
        let Some(row) = store.first_in_range(STORE, &start, &end, false)? else {
            return Ok(());
        };
        ensure!(count < MAX_CHUNKS, "too many missed vote chunks");
        ensure!(
            row.key >= start && row.key.starts_with(&prefix) && row.key.len() == prefix.len() + 8,
            "invalid missed vote key"
        );
        changes.remove(STORE, row.key.clone());
        start = row.key;
        start.push(0);
    }
    anyhow::bail!("too many missed vote chunks")
}
