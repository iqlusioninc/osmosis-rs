//! End-block validator completions precede delegation and redelegation payouts.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{ValAddresses, Validator};
use cosmos_sdk_coins::staking::{BondStatus, ValidatorQueue, ValidatorStep};
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_store::{address_key, length_prefixed, staking as keys};
use ctypes::Time;
use osmosis_state::{Changes, OrderedStore};
use prost::Message as _;

use super::{MAX_BYTES, MAX_RECORDS, STORE, begin, decode, operator, visit};
use crate::replay::rewards::removal::Removals;

const MAX_IDS: usize = 4096;

pub(super) fn complete(
    store: &impl OrderedStore,
    now: &[u8],
    seconds: i64,
    height: i64,
    writes: &mut Changes,
) -> Result<()> {
    let range = keys::MaturityQueue::Validators { height }.range(now);
    let mut remaining = MAX_RECORDS;
    let mut ids = MAX_IDS;
    let mut removals = Removals::new(height, seconds);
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
            if !unbond(store, writes, entry, &address, &mut ids, &mut removals)? {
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
    removals: &mut Removals,
) -> Result<bool> {
    let owner = operator(address)?;
    let field = length_prefixed(&owner)?;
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
    let queue = ValidatorQueue::for_sdk(crate::SDK_VERSION);
    let Some(completion) = queue.completion(
        validator.unbonding_on_hold_ref_count,
        &validator.unbonding_ids,
    ) else {
        return Ok(false);
    };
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
    ensure!(!shares.is_negative(), "negative validator shares");
    *ids = ids
        .checked_sub(validator.unbonding_ids.len())
        .context("too many validator unbonding IDs")?;
    let mut staged = Changes::default();
    let mut dequeue = false;
    for step in completion.steps(shares.is_zero()) {
        match step {
            ValidatorStep::DeleteIndex(id) => staged.remove(STORE, keys::unbonding_index(id)),
            ValidatorStep::StoreUnbonded => {
                validator.status = BondStatus::Unbonded as i32;
                staged.set(STORE, key.clone(), validator.encode_to_vec());
            }
            ValidatorStep::RemoveValidator => {
                remove(
                    &writes.overlay(store),
                    &mut staged,
                    &validator,
                    &owner,
                    removals,
                )?;
            }
            ValidatorStep::Dequeue => dequeue = true,
        }
    }
    writes.extend(staged);
    Ok(dequeue)
}

// Only commit an address once all its hooks have succeeded. Missing
// history or an unsupported payout must leave its queue entry intact.
fn remove(
    store: &impl OrderedStore,
    changes: &mut Changes,
    validator: &Validator,
    owner: &[u8],
    removals: &mut Removals,
) -> Result<()> {
    use cosmos_sdk_coins::staking::{PowerReduction, check_removal};
    use cosmos_sdk_store::slashing;
    let tokens = super::amount(validator.tokens.as_bytes())?;
    let status = BondStatus::from_i32(validator.status);
    check_removal(status, &tokens)
        .map_err(|e| anyhow::anyhow!("invalid validator removal: {e:?}"))?;
    let address = super::power::consensus_key(validator)?.address();
    let consensus = length_prefixed(&address)?;
    keys::delete_validator(
        &length_prefixed(owner)?,
        &consensus,
        || {
            PowerReduction::default()
                .potential(&tokens)
                .context("validator power overflow")
        },
        |key| {
            changes.remove(STORE, key);
            Ok(())
        },
    )?;
    removals.settle(store, owner, changes)?;
    changes.remove("slashing", address_key(slashing::ADDR_PUBKEY, &consensus));
    Ok(())
}
