//! Verify signed stake changes against recorded requests and post-state proofs.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, begin, run_messages, staking::power};
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

const HEIGHT: i64 = 79_255_752;

#[test]
fn unbonding_duration_bounds() -> Result<()> {
    let now = Time::from_unix(1, 999_999_999);
    let end = |seconds, nanos| {
        let mut params = Params::default();
        let delay = params.unbonding_time.get_or_insert_with(Default::default);
        delay.seconds = seconds;
        delay.nanos = nanos;
        unbond::completion(now, &params)
    };
    assert_eq!(end(0, 1)?, Time::from_unix(2, 0));
    assert_eq!(
        end(9_223_372_036, 854_775_807)?.unix_nanos(),
        now.unix_nanos() + i128::from(i64::MAX)
    );
    for (seconds, nanos) in [
        (0, 0),
        (-1, 0),
        (1, -1),
        (1, 1_000_000_000),
        (9_223_372_036, 854_775_808),
    ] {
        assert!(end(seconds, nanos).is_err());
    }
    Ok(())
}

fn validator_proofs(rpc: &mut Recording) -> Result<()> {
    let proofs: serde_json::Map<String, serde_json::Value> = serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/validators-begin.json"
    ))?;
    rpc.0.extend(proofs);
    Ok(())
}

fn check_writes(after: &State<'_>, changes: &Changes, sender: &[u8]) -> Result<()> {
    check_balances(after, changes, 3)?;
    let mut primary = None;
    let mut index = None;
    for (name, key, value) in changes.iter() {
        match (name, key[0]) {
            ("bank", _) => continue,
            (STORE, keys::DELEGATION_BY_VAL_INDEX) => {
                assert_eq!(value, Some([].as_slice()));
                index = Some(key.to_vec());
                continue;
            }
            (STORE, keys::DELEGATION) => {
                let record: Delegation = decode(value.context("removed delegation")?)?;
                let op = operator(&record.validator_address)?;
                primary = Some(keys::delegation_by_validator(
                    &length_prefixed(&op)?,
                    sender,
                ));
                assert_eq!(record.shares, "15100000000000000000000000000");
            }
            _ => {}
        }
        let actual = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{name}/{}", hex::encode(key));
    }
    assert!(primary.is_some());
    assert_eq!(index, primary);
    assert_eq!(changes.iter().count(), 21);
    Ok(())
}

#[test]
fn settles_old_shares_and_updates_the_next_validator_set() -> Result<()> {
    let mut rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/delegate-79255752.json"
    ))?);
    validator_proofs(&mut rpc)?;
    let anchor = hex::decode("25FC1457A5FA640CFF7F2ED15A6600E14B1322DE4C33F47EF45FAC833C3178A9")?;
    let mut follower = Follower::new(&rpc, HEIGHT, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_380_800, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let effective = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let header = &block.block().header;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, header, &block.block().data.txs[2].0, 3, &mut ante)?;
    let delivery = run_messages(
        &ante.overlay(&parent),
        header,
        &tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        2,
    )?;
    let mut transition = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(&next.previous_results()[2..3])?;
    power::finish(&parent, &mut transition.changes)?;
    check_writes(&after, &transition.changes, &tx.address)?;

    // H uses the old staking records. H+1 records the new values, although
    // consensus still uses the old set for that height's commit.
    let following = State::new(&rpc, &effective);
    assert_eq!(
        header.next_validators_hash,
        next.block().header.validators_hash
    );
    assert_ne!(
        header.validators_hash,
        next.block().header.next_validators_hash
    );
    assert_eq!(
        next.block().header.next_validators_hash,
        effective.block().header.validators_hash
    );
    for (before, header, after) in [
        (&parent, header, &after),
        (&after, &next.block().header, &following),
    ] {
        let mut changes = Changes::default();
        begin::history(before, header, &mut changes)?;
        assert_eq!(changes.iter().count(), 2);
        for (store, key, value) in changes.iter() {
            assert_eq!(value, after.get(store, key)?.as_deref());
        }
    }
    let mut invalid = next.block().header.clone();
    invalid.next_validators_hash[0] ^= 1;
    let mut changes = Changes::default();
    assert!(begin::history(&after, &invalid, &mut changes).is_err());
    assert_eq!(changes.iter().count(), 0);
    Ok(())
}

// The two neighbors in this reverse index have empty values. The
// ordinary ICS-23 verifier rejects that gap, so model this one lookup
// in the fixture. Full database replay reads the actual index instead.
struct ReceivingIndex<'a> {
    state: &'a State<'a>,
    prefix: Vec<u8>,
    pending: bool,
}

impl Store for ReceivingIndex<'_> {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.state.get(store, key)
    }
}

impl OrderedStore for ReceivingIndex<'_> {
    fn neighbors(&self, store: &str, key: &[u8]) -> Result<osmosis_state::Neighbors> {
        if store != STORE || key != self.prefix {
            return self.state.neighbors(store, key);
        }
        let right = self.pending.then(|| osmosis_state::Leaf {
            key: [key, &[20], &[1; 20]].concat(),
            value: Vec::new(),
        });
        Ok(osmosis_state::Neighbors { left: None, right })
    }
}

// The only transaction at 79,260,482 immediately moves all delegated
// shares from a jailed, unbonded validator to an active validator.
#[test]
fn redelegation_releases_the_old_period_and_moves_only_the_payout() -> Result<()> {
    check_redelegation_case(
        include_str!("../../../../../osmosis-verify/tests/fixtures/redelegate-79260481.json"),
        79_260_481,
        "05732E81D11E5190991F4126AA28354E2CA586A2BB340E36A213992225CB06A8",
        "c7c201d663b56d7458d2f1d3873afa6fe3c75721",
        false,
    )
}

#[test]
fn bonded_redelegation_schedules_completion_without_moving_pool_funds() -> Result<()> {
    check_redelegation_case(
        include_str!("../../../../../osmosis-verify/tests/fixtures/redelegate-79238155.json"),
        79_238_155,
        "0DDB4E1AE759758B0C24F25C06C39A7022ACE84B9526BAB125E4E59B90E83779",
        "404b4f604322504619d38ad33211497aca8506a1",
        true,
    )
}

fn check_redelegation_case(
    fixture: &str,
    height: i64,
    anchor: &str,
    source: &str,
    scheduled: bool,
) -> Result<()> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let mut follower = Follower::new(&rpc, height, &hex::decode(anchor)?, Config::default())?;
    let now = Time::from_unix(1_798_385_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let effective = follower.advance(&rpc, now)?;
    assert_eq!(
        next.block().header.next_validators_hash,
        effective.block().header.validators_hash
    );
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let header = &block.block().header;
    let [bytes] = block.block().data.txs.as_slice() else {
        anyhow::bail!("expected one transaction")
    };
    let mut changes = Changes::default();
    let tx = tx::authenticate(&parent, header, &bytes.0, 1, &mut changes)?;
    let src = hex::decode(source)?;
    let mut index = ReceivingIndex {
        state: &parent,
        prefix: keys::receiving_redelegations(
            &length_prefixed(&tx.address)?,
            &length_prefixed(&src)?,
        ),
        pending: true,
    };
    let execute = |base: &ReceivingIndex<'_>| {
        run_messages(
            &changes.overlay(base),
            header,
            &tx,
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )
    };
    assert!(execute(&index).is_err_and(|e| e.to_string().contains("transitive redelegation")));
    index.pending = false;
    let mut message: MsgBeginRedelegate = decode(&tx.messages[0].value)?;
    if scheduled {
        // Use the original amount so that the proof of the new destination
        // power-index key covers the exact rank that EndBlock will read.
        check_departing_source(&changes.overlay(&index), header, &tx, &message)?;
    }
    // A partial removal keeps a delegation and initializes the remaining
    // stake before changing the validator's rate. This is a synthetic amount.
    let mut partial = Changes::default();
    message.amount.as_mut().context("amount")?.amount = "1000000".into();
    redelegate(
        &changes.overlay(&index),
        &mut crate::replay::BlockContext::new(header),
        &tx,
        &message.encode_to_vec(),
        &mut partial,
    )?;
    let owner = length_prefixed(&tx.address)?;
    let source = length_prefixed(&src)?;
    let key = keys::delegation(&owner, &source);
    let record: Delegation = decode(&read(&partial.overlay(&parent), STORE, &key)?)?;
    let remaining = LegacyDec::unmarshal(record.shares.as_bytes())?;
    assert!(remaining.is_positive());
    let start = cosmos_sdk_store::distribution::starting_info(&source, &owner);
    let info: celestia_proto::cosmos::distribution::v1beta1::DelegatorStartingInfo =
        decode(&read(&partial.overlay(&parent), "distribution", &start)?)?;
    let old = Position::load(&parent, (&tx).into(), &message.validator_src_address)?;
    assert_eq!(info.height, u64::try_from(header.height)?);
    assert_eq!(
        LegacyDec::unmarshal(info.stake.as_bytes())?,
        old.rate().tokens_from_shares_truncated(&remaining)?
    );

    if scheduled {
        check_repeated_move(&changes.overlay(&index), header, &tx, &message, &partial)?;
    }

    let delivery = execute(&index)?;
    changes.extend(delivery.changes);
    let mut transition = Transition {
        changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(next.previous_results())?;
    power::finish(&parent, &mut transition.changes)?;
    let changes = &transition.changes;
    check_balances(&after, changes, if scheduled { 3 } else { 5 })?;
    let target = Position::load(&parent, (&tx).into(), &message.validator_dst_address)?;
    let dst = length_prefixed(&target.operator)?;
    let mut empty = std::collections::BTreeSet::new();
    if scheduled {
        empty.insert(keys::redelegation_by_source(&owner, &source, &dst));
        empty.insert(keys::redelegation_by_destination(&owner, &source, &dst));
    }
    let mut owners = std::collections::BTreeMap::new();
    let mut indexes = std::collections::BTreeMap::new();
    for (name, key, value) in changes.iter() {
        match (name, key[0]) {
            ("bank", _) => continue,
            (STORE, keys::REDELEGATION_BY_VAL_SRC_INDEX | keys::REDELEGATION_BY_VAL_DST_INDEX) => {
                // These indexes have no value to prove with the ordinary verifier.
                assert!(empty.remove(key));
                assert_eq!(value, Some([].as_slice()));
                continue;
            }
            (STORE, keys::DELEGATION_BY_VAL_INDEX) => {
                indexes.insert(key.to_vec(), value);
                continue;
            }
            (STORE, keys::DELEGATION) => {
                let op = &key[2 + tx.address.len()..];
                let owner = keys::delegation_by_validator(op, &tx.address);
                owners.insert(owner, value.map(|_| [].as_slice()));
            }
            _ => {}
        }
        let actual = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{name}/{}", hex::encode(key));
    }
    assert!(empty.is_empty());
    assert_eq!(owners.len(), 2);
    assert_eq!(owners, indexes);
    assert_ne!(
        header.validators_hash,
        next.block().header.next_validators_hash
    );
    Ok(())
}

// Keep the signed case's delegator and target, but place the source in
// its own unbonding period. The destination stays in the bonded set.
fn check_departing_source(
    base: &impl OrderedStore,
    header: &ctypes::Header,
    tx: &tx::Authenticated,
    msg: &MsgBeginRedelegate,
) -> Result<()> {
    use celestia_proto::cosmos::staking::v1beta1::{
        DvvTriplets, MsgBeginRedelegateResponse, Redelegation,
    };
    use cosmos_sdk_coins::staking::PowerReduction;
    let old = Position::load(base, tx.into(), &msg.validator_src_address)?;
    let mut source = old.validator;
    let height = header.height - 31;
    let end = Time::from_unix(header.time.seconds + 60, header.time.nanos);
    source.status = BondStatus::Unbonding as i32;
    source.jailed = true;
    source.unbonding_height = height;
    source.unbonding_time = Some(end.to_proto());
    let mut input = Changes::default();
    input.set(STORE, old.validator_key, source.encode_to_vec());
    let field = length_prefixed(&old.operator)?;
    input.remove(STORE, keys::last_validator_power(&field));
    let rank = keys::power_index(PowerReduction::default().potential(&old.tokens)?, &field);
    input.remove(STORE, rank.clone());
    let queue = keys::redelegation_queue(begin::timestamp(end)?.as_bytes());
    input.remove(STORE, queue.clone());
    let key = |name: &str| -> Result<Vec<u8>> {
        let mut key = balances::prefix(&balances::module(name))?;
        key.extend_from_slice(b"uosmo");
        Ok(key)
    };
    let from = key("not_bonded_tokens_pool")?;
    let to = key("bonded_tokens_pool")?;
    let initial = Int::from_u64(100_000_000);
    input.set("bank", from.clone(), initial.marshal());
    input.set("bank", to.clone(), initial.marshal());
    let state = input.overlay(base);
    let mut writes = Changes::default();
    let response: MsgBeginRedelegateResponse = decode(&redelegate(
        &state,
        &mut crate::replay::BlockContext::new(header),
        tx,
        &msg.encode_to_vec(),
        &mut writes,
    )?)?;
    assert_eq!(response.completion_time, Some(end.to_proto()));
    let primary = keys::redelegation(
        &length_prefixed(&tx.address)?,
        &field,
        &length_prefixed(&operator(&msg.validator_dst_address)?)?,
    );
    let after = writes.overlay(&state);
    let record: Redelegation = decode(&read(&after, STORE, &primary)?)?;
    assert_eq!(record.entries.len(), 1);
    let entry = &record.entries[0];
    assert_eq!(entry.creation_height, height);
    assert_eq!(entry.completion_time, response.completion_time);
    let moved = amount(entry.initial_balance.as_bytes())?;
    assert!(moved.is_positive());
    assert_eq!(
        balances::stored_amount(&read(&after, "bank", &from)?)?,
        initial.checked_sub(&moved)?
    );
    assert_eq!(
        balances::stored_amount(&read(&after, "bank", &to)?)?,
        initial.checked_add(&moved)?
    );
    let pending: DvvTriplets = decode(&read(&after, STORE, &queue)?)?;
    assert_eq!(pending.triplets.len(), 1);
    power::finish(&state, &mut writes)?;
    assert!(writes.overlay(&state).get(STORE, &rank)?.is_none());
    Ok(())
}

// Keep the original positions and seed just the scheduler with one prior
// move at the same height. Redelegations have distinct entries even when
// the completion times match. A queue error must leave both positions alone.
fn check_repeated_move(
    base: &impl OrderedStore,
    header: &ctypes::Header,
    tx: &tx::Authenticated,
    msg: &MsgBeginRedelegate,
    partial: &Changes,
) -> Result<()> {
    use celestia_proto::cosmos::staking::v1beta1::{DvvTriplets, Redelegation};

    let mut staged = Changes::default();
    let mut primary = None;
    let mut queue = None;
    for (name, key, value) in partial.iter() {
        if name != STORE {
            continue;
        }
        match key[0] {
            keys::REDELEGATION => primary = Some(key.to_vec()),
            keys::REDELEGATION_QUEUE => queue = Some(key.to_vec()),
            _ if key == keys::UNBONDING_ID => {}
            _ => continue,
        }
        staged.set(
            STORE,
            key.to_vec(),
            value.context("missing scheduler value")?.to_vec(),
        );
    }
    let primary = primary.context("missing scheduled entry")?;
    let queue = queue.context("missing scheduled batch")?;
    let apply = |staged: &Changes, writes: &mut Changes| {
        redelegate(
            &staged.overlay(base),
            &mut crate::replay::BlockContext::new(header),
            tx,
            &msg.encode_to_vec(),
            writes,
        )
    };
    let mut writes = Changes::default();
    apply(&staged, &mut writes)?;
    let updated = writes.overlay(base);
    let record: Redelegation = decode(&read(&updated, STORE, &primary)?)?;
    let [first, second] = record.entries.as_slice() else {
        anyhow::bail!("expected two entries")
    };
    assert_eq!(first.unbonding_id + 1, second.unbonding_id);
    assert_eq!(first.completion_time, second.completion_time);
    let mut batch: DvvTriplets = decode(&read(&updated, STORE, &queue)?)?;
    assert_eq!(batch.triplets.len(), 2);
    assert_eq!(batch.triplets[0], batch.triplets[1]);

    batch
        .triplets
        .resize(super::super::MAX_RECORDS, batch.triplets[0].clone());
    staged.set(STORE, queue, batch.encode_to_vec());
    let mut writes = Changes::default();
    assert!(
        apply(&staged, &mut writes)
            .is_err_and(|e| e.to_string().contains("too many queued redelegations"))
    );
    assert_eq!(writes.iter().count(), 0);
    Ok(())
}

// The message settles rewards, removes the delegation, and starts the full
// payout in the unbonding queue. Its reduced voting power takes effect at H+2.
#[test]
fn undelegating_the_last_share_moves_the_payout_into_the_queue() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/undelegate-79260989.json"
    ))?);
    let anchor = hex::decode("F50CB9A5E0843BB8CDEFDEDF1E69D2C9233CD6580F1B582BB9D59B42133D910B")?;
    let mut follower = Follower::new(&rpc, 79_260_989, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_386_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let effective = follower.advance(&rpc, now)?;
    let header = &block.block().header;
    assert_ne!(
        header.validators_hash,
        next.block().header.next_validators_hash
    );
    assert_eq!(
        next.block().header.next_validators_hash,
        effective.block().header.validators_hash
    );
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let [bytes] = block.block().data.txs.as_slice() else {
        anyhow::bail!("expected one transaction")
    };
    let mut changes = Changes::default();
    let tx = tx::authenticate(&parent, header, &bytes.0, 1, &mut changes)?;
    let delivery = run_messages(
        &changes.overlay(&parent),
        header,
        &tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    changes.extend(delivery.changes);
    let mut transition = Transition {
        changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(next.previous_results())?;
    power::finish(&parent, &mut transition.changes)?;
    let changes = &transition.changes;
    check_balances(&after, changes, 5)?;
    let message: MsgUndelegate = decode(&tx.messages[0].value)?;
    let op = length_prefixed(&operator(&message.validator_address)?)?;
    let owner = length_prefixed(&tx.address)?;
    let delegation = keys::delegation_by_validator(&op, &tx.address);
    let unbonding = keys::unbonding_by_validator(&owner, &op);
    let mut indexes = std::collections::BTreeMap::new();
    for (name, key, value) in changes.iter() {
        match (name, key[0]) {
            ("bank", _) => continue,
            (STORE, keys::DELEGATION_BY_VAL_INDEX | keys::UNBONDING_DELEGATION_BY_VAL_INDEX) => {
                indexes.insert(key.to_vec(), value);
                continue;
            }
            _ => {}
        }
        let actual = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(value, actual.as_deref(), "{name}/{}", hex::encode(key));
    }
    assert_eq!(
        indexes,
        std::collections::BTreeMap::from([(delegation, None), (unbonding, Some([].as_slice()))])
    );
    let key = keys::unbonding(&owner, &op);
    let staged = changes.overlay(&parent);
    let u: celestia_proto::cosmos::staking::v1beta1::UnbondingDelegation =
        decode(&read(&staged, STORE, &key)?)?;
    assert_eq!(u.entries.len(), 1);
    let entry = &u.entries[0];
    assert_eq!(entry.unbonding_id, 586_694);
    assert_eq!(entry.balance, "179796874");
    assert_eq!(entry.initial_balance, entry.balance);
    assert_eq!(
        entry.completion_time,
        Some(Time::from_unix(1_799_594_748, 554_729_818).to_proto())
    );
    Ok(())
}

struct Slashed {
    rpc: Recording,
    block: osmosis_verify::chain::Verified,
    tx: tx::Authenticated,
    ante: Changes,
    msg: MsgUndelegate,
}

fn slashed_withdrawal() -> Result<Slashed> {
    use celestia_proto::cosmos::staking::v1beta1::UnbondingDelegation;
    let mut rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/undelegate-79260989.json"
    ))?);
    validator_proofs(&mut rpc)?;
    let anchor = hex::decode("F50CB9A5E0843BB8CDEFDEDF1E69D2C9233CD6580F1B582BB9D59B42133D910B")?;
    let mut follower = Follower::new(&rpc, 79_260_989, &anchor, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_386_000, 0))?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, header, &block.block().data.txs[0].0, 1, &mut ante)?;
    let mut msg: MsgUndelegate = decode(&tx.messages[0].value)?;
    let op = length_prefixed(&operator(&msg.validator_address)?)?;
    let key = keys::unbonding(&length_prefixed(&tx.address)?, &op);
    msg.amount.as_mut().context("amount")?.amount = "1000".into();
    let mut first = Changes::default();
    undelegate(
        &ante.overlay(&parent),
        &mut crate::replay::BlockContext::new(header),
        &tx,
        &msg.encode_to_vec(),
        &mut first,
    )?;
    let mut ubd: UnbondingDelegation = decode(&read(&first.overlay(&parent), STORE, &key)?)?;
    assert_eq!(ubd.entries.len(), 1);
    ubd.entries[0].balance = "901".into();
    ubd.entries[0].unbonding_on_hold_ref_count = 1;
    first.set(STORE, key.clone(), ubd.encode_to_vec());
    ante.extend(first);

    Ok(Slashed {
        rpc,
        block,
        tx,
        ante,
        msg,
    })
}

// Exercise the same signed parent with small synthetic requests. Two
// withdrawals can share a time slot and leave consensus power unchanged.
#[test]
fn undelegations_merge_without_replacing_the_index_or_the_hold() -> Result<()> {
    use celestia_proto::cosmos::staking::v1beta1::{DvPairs, UnbondingDelegation};
    let Slashed {
        rpc,
        block,
        tx,
        mut ante,
        mut msg,
    } = slashed_withdrawal()?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let op = length_prefixed(&operator(&msg.validator_address)?)?;
    let key = keys::unbonding(&length_prefixed(&tx.address)?, &op);
    let queue = keys::unbonding_queue(b"2027-01-10T15:25:48.554729818");
    msg.amount.as_mut().context("amount")?.amount = "2000".into();
    let encoded = msg.encode_to_vec();
    let mut limited = Changes::default();
    let mut params: Params = decode(&read(&parent, STORE, keys::PARAMS)?)?;
    params.max_entries = 1;
    limited.set(STORE, keys::PARAMS.to_vec(), params.encode_to_vec());
    let mut rejected = Changes::default();
    let inputs = ante.overlay(&parent);
    assert!(
        undelegate(
            &limited.overlay(&inputs),
            &mut crate::replay::BlockContext::new(header),
            &tx,
            &encoded,
            &mut rejected
        )
        .is_err_and(|e| e.to_string().contains("too many unbondings"))
    );
    assert_eq!(rejected.iter().count(), 0);

    let mut second = Changes::default();
    undelegate(
        &inputs,
        &mut crate::replay::BlockContext::new(header),
        &tx,
        &encoded,
        &mut second,
    )?;
    assert!(!second.iter().any(|(name, key, _)| name == STORE
        && matches!(key[0], keys::UNBONDING_INDEX | keys::UNBONDING_TYPE)));
    ante.extend(second);
    let staged = ante.overlay(&parent);
    let ubd: UnbondingDelegation = decode(&read(&staged, STORE, &key)?)?;
    assert_eq!(ubd.entries.len(), 1);
    assert_eq!(ubd.entries[0].unbonding_id, 586_694);
    assert_eq!(ubd.entries[0].unbonding_on_hold_ref_count, 1);
    assert_eq!(ubd.entries[0].initial_balance, "3000");
    assert_eq!(ubd.entries[0].balance, "2901");
    assert_eq!(
        read(&staged, STORE, keys::UNBONDING_ID)?,
        586_695u64.to_be_bytes()
    );
    let batch: DvPairs = decode(&read(&staged, STORE, &queue)?)?;
    assert_eq!(batch.pairs.len(), 2);
    assert_eq!(batch.pairs[0], batch.pairs[1]);
    power::finish(&parent, &mut ante)?;
    assert_eq!(
        read(&ante.overlay(&parent), STORE, keys::VALIDATOR_UPDATES)?,
        Vec::<u8>::new()
    );
    assert!(!ante.iter().any(|(name, k, _)| name == STORE
        && (k == keys::LAST_TOTAL_POWER || k == keys::last_validator_power(&op))));

    // These synthetic withdrawals leave the consensus set unchanged.
    // BeginBlock at H records the parent. H+1 must see the new staking
    // balances even though EndBlock produced no validator updates.
    let mut before = Changes::default();
    begin::history(&parent, header, &mut before)?;
    ante.extend(before);
    let staged = ante.overlay(&parent);
    let mut following = header.clone();
    following.height += 1;
    following
        .validators_hash
        .clone_from(&header.next_validators_hash);
    let mut next = Changes::default();
    begin::history(&staged, &following, &mut next)?;
    let validator = address_key(keys::VALIDATORS, &op);
    let old: Validator = decode(&read(&parent, STORE, &validator)?)?;
    let current: Validator = decode(&read(&staged, STORE, &validator)?)?;
    assert_ne!(old.tokens, current.tokens);
    assert_ne!(old.delegator_shares, current.delegator_shares);
    let history = keys::historical_info(crate::SDK_VERSION.store_layout(), following.height);
    let record = read(&next.overlay(&staged), STORE, &history)?;
    let info = celestia_proto::cosmos::staking::v1beta1::HistoricalInfo::decode(record.as_slice())?;
    let stored = info
        .valset
        .iter()
        .find(|v| v.operator_address == msg.validator_address)
        .context("missing validator in history")?;
    assert_eq!(stored.tokens, current.tokens);
    assert_eq!(stored.delegator_shares, current.delegator_shares);
    Ok(())
}

// Use the signed parent with a synthetic withdrawal and a partial slash.
// The queue, ID indexes and hold are unchanged by both cancellations.
#[test]
fn cancel_unbonding_rebonds_only_the_remaining_balance() -> Result<()> {
    use celestia_proto::cosmos::staking::v1beta1::{
        MsgCancelUnbondingDelegation, UnbondingDelegation,
    };
    let Slashed {
        rpc,
        block,
        mut tx,
        mut ante,
        msg,
    } = slashed_withdrawal()?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let op = length_prefixed(&operator(&msg.validator_address)?)?;
    let key = keys::unbonding(&length_prefixed(&tx.address)?, &op);
    let queue = keys::unbonding_queue(b"2027-01-10T15:25:48.554729818");
    let mut ubd: UnbondingDelegation = decode(&read(&ante.overlay(&parent), STORE, &key)?)?;

    let mut params: Params = decode(&read(&parent, STORE, keys::PARAMS)?)?;
    params.max_entries = 1;
    ante.set(STORE, keys::PARAMS.to_vec(), params.encode_to_vec());
    let mut cancel = MsgCancelUnbondingDelegation {
        delegator_address: msg.delegator_address,
        validator_address: msg.validator_address,
        amount: msg.amount,
        creation_height: header.height,
    };
    tx.messages[0].type_url = "/cosmos.staking.v1beta1.MsgCancelUnbondingDelegation".to_owned();
    let execute = |prior: &Changes, tx: &tx::Authenticated| {
        run_messages(
            &prior.overlay(&parent),
            header,
            tx,
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )
    };
    cancel.amount.as_mut().context("amount")?.amount = "902".into();
    tx.messages[0].value = cancel.encode_to_vec();
    assert!(execute(&ante, &tx).is_err());
    cancel.amount.as_mut().context("amount")?.amount = "301".into();
    tx.messages[0].value = cancel.encode_to_vec();
    // MsgCancelUnbondingDelegation still rejects a jailed target even
    // though MsgDelegate can now fund it.
    let validator_key = address_key(keys::VALIDATORS, &op);
    let mut jailed: Validator = decode(&read(&parent, STORE, &validator_key)?)?;
    jailed.jailed = true;
    jailed.status = BondStatus::Unbonding as i32;
    let mut suspended = Changes::default();
    suspended.set(STORE, validator_key, jailed.encode_to_vec());
    let mut rejected = Changes::default();
    let result = super::cancel(
        &suspended.overlay(&ante.overlay(&parent)),
        header,
        &tx,
        &tx.messages[0].value,
        &mut rejected,
    );
    assert!(result.is_err_and(|e| e.to_string().contains("jailed validator")));
    assert_eq!(rejected.iter().count(), 0);
    let partial = execute(&ante, &tx)?;
    let legacy = legacy(&tx.messages[0])?;
    assert_eq!(legacy["type"], "cosmos-sdk/MsgCancelUnbondingDelegation");
    assert_eq!(
        legacy["value"]["creation_height"],
        header.height.to_string()
    );
    let check = |delta: &Changes| {
        assert!(!delta.iter().any(|(name, k, _)| name == STORE
            && (k == queue
                || k == keys::UNBONDING_ID
                || matches!(k[0], keys::UNBONDING_INDEX | keys::UNBONDING_TYPE))));
    };
    check(&partial.changes);
    let pool_balances = |overlay: &Changes| -> Result<(Int, Int)> {
        let from = |name: &str| -> Result<Int> {
            let mut key = balances::prefix(&balances::module(name))?;
            key.extend_from_slice(b"uosmo");
            balances::stored_amount(&read(&overlay.overlay(&parent), "bank", &key)?)
        };
        Ok((from("not_bonded_tokens_pool")?, from("bonded_tokens_pool")?))
    };
    let (unbonded, bonded) = pool_balances(&ante)?;
    let before = Position::load(
        &ante.overlay(&parent),
        (&tx).into(),
        &cancel.validator_address,
    )?;
    ante.extend(partial.changes);
    let staged = ante.overlay(&parent);
    let current: UnbondingDelegation = decode(&read(&staged, STORE, &key)?)?;
    ubd.entries[0].initial_balance = "699".into();
    ubd.entries[0].balance = "600".into();
    assert_eq!(current, ubd);
    let partial = Position::load(&staged, (&tx).into(), &cancel.validator_address)?;
    assert_eq!(
        partial.tokens,
        before.tokens.checked_add(&Int::from(301i64))?
    );
    cancel.amount.as_mut().context("amount")?.amount = "600".into();
    tx.messages[0].value = cancel.encode_to_vec();
    let last = execute(&ante, &tx)?;
    check(&last.changes);
    let reverse = keys::unbonding_by_validator(&length_prefixed(&tx.address)?, &op);
    for index in [&key, &reverse] {
        assert!(
            last.changes
                .iter()
                .any(|(name, k, v)| name == STORE && k == index && v.is_none())
        );
    }
    ante.extend(last.changes);
    let complete = Position::load(
        &ante.overlay(&parent),
        (&tx).into(),
        &cancel.validator_address,
    )?;
    assert_eq!(
        complete.tokens,
        before.tokens.checked_add(&Int::from(901i64))?
    );
    let restored = Int::from_i64(901);
    assert_eq!(
        pool_balances(&ante)?,
        (
            unbonded.checked_sub(&restored)?,
            bonded.checked_add(&restored)?
        )
    );
    Ok(())
}

#[test]
fn history_retention_stops_at_a_gap_and_disabled_history_writes_no_header() -> Result<()> {
    let Slashed { rpc, block, .. } = slashed_withdrawal()?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let history =
        |age: i64| keys::historical_info(crate::SDK_VERSION.store_layout(), header.height - age);
    let mut params: Params = decode(&read(&parent, STORE, keys::PARAMS)?)?;
    let previous = read(&parent, STORE, &history(1))?;
    let mut overlay = Changes::default();
    params.historical_entries = 2;
    overlay.set(STORE, keys::PARAMS.to_vec(), params.encode_to_vec());
    // A decrease in retention can expire more than one record in one block.
    for age in [2, 3, 5] {
        overlay.set(STORE, history(age), previous.clone());
    }
    overlay.remove(STORE, history(4));
    let prior = overlay.overlay(&parent);
    let mut writes = Changes::default();
    begin::history(&prior, header, &mut writes)?;
    assert_eq!(writes.iter().count(), 3);
    assert!(writes.get(&prior, STORE, &history(0))?.is_some());
    for age in [2, 3] {
        assert!(writes.get(&prior, STORE, &history(age))?.is_none());
    }
    assert_eq!(
        writes.get(&prior, STORE, &history(5))?,
        Some(previous.clone())
    );

    // A disabled window starts its scan at the current height and never
    // builds the validator set or creates an entry.
    params.historical_entries = 0;
    overlay.set(STORE, keys::PARAMS.to_vec(), params.encode_to_vec());
    overlay.remove(STORE, history(0));
    let mut disabled = Changes::default();
    begin::history(&overlay.overlay(&parent), header, &mut disabled)?;
    assert_eq!(disabled.iter().count(), 0);
    // An unsupported later record must not expose partial pruning.
    params.historical_entries = 2;
    overlay.set(STORE, keys::PARAMS.to_vec(), params.encode_to_vec());
    overlay.set(STORE, history(3), vec![255]);
    assert!(begin::history(&overlay.overlay(&parent), header, &mut disabled).is_err());
    assert_eq!(disabled.iter().count(), 0);
    Ok(())
}
