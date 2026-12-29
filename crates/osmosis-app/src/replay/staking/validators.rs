//! End-block validator completions precede delegation and redelegation payouts.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{ValAddresses, Validator};
use cosmos_sdk_coins::staking::BondStatus;
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_store::{address_key, length_prefixed, staking as keys};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore};
use prost::Message as _;

use super::{MAX_BYTES, MAX_RECORDS, STORE, begin, decode, operator, visit};

const MAX_IDS: usize = 4096;

pub(super) fn complete(
    store: &impl OrderedStore,
    now: &[u8],
    height: i64,
    writes: &mut Changes,
) -> Result<()> {
    let range = keys::MaturityQueue::Validators { height }.range(now);
    let mut remaining = MAX_RECORDS;
    let mut ids = MAX_IDS;
    visit(store, range, writes, |key, raw, writes| {
        let entry = keys::ValidatorQueueKey::parse(&key).context("invalid validator queue key")?;
        if !entry.is_mature(now, height) {
            // An earlier timestamp can sort before the end despite a
            // later height. Leave this entire batch queued.
            return Ok(());
        }
        let batch: ValAddresses = decode(raw)?;
        let count = batch.addresses.len();
        remaining = remaining
            .checked_sub(count)
            .context("too many validator completions")?;
        let mut held = ValAddresses::default();
        for address in batch.addresses {
            if !unbond(store, writes, entry, &address, &mut ids)? {
                held.addresses.push(address);
            }
        }
        // Go removes each completed address in turn. Persist the final
        // list in its original order and avoid rewriting an all-held row.
        if held.addresses.len() != count {
            if held.addresses.is_empty() {
                writes.remove(STORE, key);
            } else {
                writes.set(STORE, key, held.encode_to_vec());
            }
        }
        Ok(())
    })
}

fn unbond(
    store: &impl OrderedStore,
    writes: &mut Changes,
    entry: keys::ValidatorQueueKey<'_>,
    address: &str,
    ids: &mut usize,
) -> Result<bool> {
    let field = length_prefixed(&operator(address)?)?;
    let key = address_key(keys::VALIDATORS, &field);
    let raw = writes
        .get(store, STORE, &key)?
        .context("missing queued validator")?;
    ensure!(raw.len() <= MAX_BYTES, "oversized queued validator");
    let mut validator: Validator = decode(&raw)?;
    ensure!(
        validator.operator_address == address,
        "queued validator address mismatch"
    );
    ensure!(
        validator.status == BondStatus::Unbonding as i32,
        "queued validator is not unbonding"
    );
    if validator.unbonding_on_hold_ref_count != 0 {
        return Ok(false);
    }
    let time = validator
        .unbonding_time
        .as_ref()
        .context("missing validator completion time")?;
    let scheduled = begin::timestamp(Time::from_unix(time.seconds, time.nanos))?;
    ensure!(
        entry.height == validator.unbonding_height && entry.time == scheduled.as_bytes(),
        "validator queue does not match the validator record"
    );
    let shares = LegacyDec::unmarshal(validator.delegator_shares.as_bytes())?;
    ensure!(
        shares.is_positive(),
        "validator removal hooks are unsupported"
    );
    *ids = ids
        .checked_sub(validator.unbonding_ids.len())
        .context("too many validator unbonding IDs")?;
    for &id in &validator.unbonding_ids {
        writes.remove(STORE, keys::unbonding_index(id));
    }
    // The SDK sets the validator before clearing its in-memory IDs.
    // Neither the stored IDs nor the per-ID type records are cleared.
    validator.status = BondStatus::Unbonded as i32;
    writes.set(STORE, key, validator.encode_to_vec());
    Ok(true)
}
