//! Staking end-block selection when the previously bonded set can change.
//! Rank changes are already visible. Stage the keeper writes separately so
//! a failed queue update, signing hook or bank transfer discards them all.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::base::v1beta1::IntProto;
use celestia_proto::cosmos::staking::v1beta1::{Params, ValAddresses, Validator, ValidatorUpdates};
use cosmos_sdk_coins::staking::{
    BONDED_POOL, BondStatus, LastPower, NOT_BONDED_POOL, PoolTransfer, PowerReduction,
    RankDecision, ValidatorQueue, ValidatorSelection,
};
use cosmos_sdk_store::{address_key, length_prefixed, staking as keys};
use ctypes::{Header, Time, proto::abci::ValidatorUpdate};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{
    MAX_BYTES, MAX_RECORDS, STORE, amount, balances, begin, decode, delegate, operator,
    power::consensus_key, read,
};
use crate::replay::votes;

fn previous(store: &impl OrderedStore) -> Result<ValidatorSelection> {
    let mut last = BTreeMap::new();
    let mut start = vec![keys::LAST_VALIDATOR_POWER];
    let end = [keys::LAST_VALIDATOR_POWER + 1];
    for _ in 0..=MAX_RECORDS {
        let Some(row) = store.first_in_range(STORE, &start, &end, false)? else {
            return Ok(ValidatorSelection::new(last));
        };
        ensure!(
            row.key >= start && row.key.as_slice() < end.as_slice(),
            "last power outside range"
        );
        ensure!(
            row.key.len() == 22 && row.key[1] == 20,
            "invalid last-power key"
        );
        let op = row.key[2..].to_vec();
        let value = LastPower::from_store(crate::SDK_VERSION, row.value)?;
        last.insert(op, value);
        start = row.key;
        start.push(0);
    }
    anyhow::bail!("too many previous validators")
}

pub(in crate::replay) fn voting_params(store: &impl Store) -> Result<(usize, Params)> {
    let params: Params = decode(&read(store, STORE, keys::PARAMS)?)?;
    ensure!(params.bond_denom == "uosmo", "unexpected staking token");
    let limit = usize::try_from(params.max_validators)?;
    ensure!(
        (1..=MAX_RECORDS).contains(&limit),
        "unsupported validator count"
    );
    Ok((limit, params))
}

pub(in crate::replay) fn load(store: &impl Store, op: &[u8]) -> Result<(Vec<u8>, Validator)> {
    ensure!(op.len() == 20, "invalid ranked operator");
    let key = address_key(keys::VALIDATORS, &length_prefixed(op)?);
    let raw = read(store, STORE, &key)?;
    ensure!(raw.len() <= MAX_BYTES, "oversized validator record");
    let v: Validator = decode(&raw)?;
    ensure!(
        operator(&v.operator_address)? == op,
        "validator key mismatch"
    );
    Ok((key, v))
}

fn batch(store: &impl Store, key: &[u8]) -> Result<ValAddresses> {
    let Some(raw) = store.get(STORE, key)? else {
        return Ok(ValAddresses::default());
    };
    ensure!(raw.len() <= MAX_BYTES, "oversized validator queue");
    let row: ValAddresses = decode(&raw)?;
    ensure!(
        row.addresses.len() <= MAX_RECORDS,
        "too many queued validators"
    );
    Ok(row)
}

fn bond(store: &impl Store, height: i64, key: Vec<u8>, v: &mut Validator) -> Result<Changes> {
    let mut writes = Changes::default();
    // UpdateStatus retains the old time, height and unbonding IDs.
    v.status = BondStatus::Bonded as i32;
    writes.set(STORE, key, v.encode_to_vec());
    let old = v
        .unbonding_time
        .as_ref()
        .context("missing unbonding time")?;
    let time = begin::timestamp(Time::from_unix(old.seconds, old.nanos))?;
    let queue = keys::validator_queue(time.as_bytes(), v.unbonding_height);
    let addresses = ValidatorQueue::for_sdk(crate::SDK_VERSION).remove_operator(
        batch(store, &queue)?.addresses,
        &v.operator_address,
        operator,
    )?;
    if addresses.is_empty() {
        writes.remove(STORE, queue);
    } else {
        writes.set(STORE, queue, ValAddresses { addresses }.encode_to_vec());
    }
    votes::after_bond(store, &mut writes, &consensus_key(v)?.address(), height)?;
    Ok(writes)
}

fn depart(
    store: &impl Store,
    header: &Header,
    params: &Params,
    key: Vec<u8>,
    v: &mut Validator,
) -> Result<Changes> {
    ensure!(
        v.status == BondStatus::Bonded as i32,
        "expected bonded departure"
    );
    let mut writes = Changes::default();
    let id = delegate::allocate_id(store, &mut writes)?;
    let keys::UnbondingId::Indexed(index) = id else {
        anyhow::bail!("expected indexed unbondings")
    };
    let end = delegate::completion(header.time, params)?;
    v.status = BondStatus::Unbonding as i32;
    v.unbonding_time = Some(end.to_proto());
    v.unbonding_height = header.height;
    v.unbonding_ids.push(index);
    writes.set(STORE, key.clone(), v.encode_to_vec());

    let queue = keys::validator_queue(begin::timestamp(end)?.as_bytes(), header.height);
    let mut row = batch(store, &queue)?;
    ensure!(row.addresses.len() < MAX_RECORDS, "validator queue is full");
    row.addresses.push(v.operator_address.clone());
    writes.set(STORE, queue, row.encode_to_vec());
    id.write_indexes(
        keys::UnbondingKind::Validator,
        key,
        |key, value| -> Result<()> {
            writes.set(STORE, key, value);
            Ok(())
        },
    )?;
    Ok(writes)
}

fn select(
    store: &impl OrderedStore,
    header: &Header,
    limit: usize,
    selection: &mut ValidatorSelection,
    updates: &mut Vec<ValidatorUpdate>,
    writes: &mut Changes,
) -> Result<()> {
    let prefix = keys::VALIDATORS_BY_POWER_INDEX;
    let mut end = vec![prefix + 1];
    let reduction = PowerReduction::default();
    for _ in 0..limit {
        let Some(row) = store.first_in_range(STORE, &[prefix], &end, true)? else {
            break;
        };
        ensure!(row.key < end, "nondecreasing power index");
        let op = row.value;
        let (key, mut v) = load(store, &op)?;
        let tokens = amount(v.tokens.as_bytes())?;
        let field = length_prefixed(&op)?;
        let decision = reduction.ranked(
            crate::SDK_VERSION,
            &tokens,
            BondStatus::from_i32(v.status),
            v.jailed,
        )?;
        let power = match decision {
            RankDecision::Stop => 0,
            RankDecision::Retain(n) | RankDecision::Bond(n) => n,
        };
        ensure!(
            row.key == keys::power_index(power, &field),
            "incorrect power index"
        );
        end = row.key;
        let entering = match decision {
            RankDecision::Stop => break,
            RankDecision::Retain(_) => None,
            RankDecision::Bond(_) => {
                let changes = bond(&writes.overlay(store), header.height, key, &mut v)?;
                writes.extend(changes);
                Some(&tokens)
            }
        };
        if let Some(bytes) = selection.select(&op, power, entering)? {
            updates.push(ValidatorUpdate {
                pub_key: Some(consensus_key(&v)?.to_proto()),
                power,
            });
            writes.set(STORE, keys::last_validator_power(&field), bytes);
        }
    }
    Ok(())
}

pub(super) fn apply(store: &impl OrderedStore, header: &Header) -> Result<Changes> {
    let (limit, params) = voting_params(store)?;
    let mut selection = previous(store)?;
    let mut updates = Vec::new();
    let mut writes = Changes::default();
    select(
        store,
        header,
        limit,
        &mut selection,
        &mut updates,
        &mut writes,
    )?;
    let (removed, mut changes) = selection.removals();
    for op in removed {
        let state = writes.overlay(store);
        let (key, mut v) = load(&state, &op)?;
        let staged = depart(&state, header, &params, key, &mut v)?;
        writes.extend(staged);
        changes.unbond(&amount(v.tokens.as_bytes())?)?;
        writes.remove(STORE, keys::last_validator_power(&length_prefixed(&op)?));
        updates.push(ValidatorUpdate {
            pub_key: Some(consensus_key(&v)?.to_proto()),
            power: 0,
        });
    }
    if let Some(transfer) = changes.transfer()? {
        let (from, to, value) = match transfer {
            PoolTransfer::Bond(n) => (NOT_BONDED_POOL, BONDED_POOL, n),
            PoolTransfer::Unbond(n) => (BONDED_POOL, NOT_BONDED_POOL, n),
        };
        balances::transfer(
            store,
            &mut writes,
            &balances::module(from),
            &balances::module(to),
            &params.bond_denom,
            &value,
        )?;
    }
    if let Some(total) = changes.total_power {
        let amount = IntProto {
            int: total.to_string(),
        };
        writes.set(
            STORE,
            keys::LAST_TOTAL_POWER.to_vec(),
            amount.encode_to_vec(),
        );
    }
    writes.set(
        STORE,
        keys::VALIDATOR_UPDATES.to_vec(),
        ValidatorUpdates { updates }.encode_to_vec(),
    );
    Ok(writes)
}
