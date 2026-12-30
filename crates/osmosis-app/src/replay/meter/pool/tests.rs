//! Local tests for keeper accounting. Use a dummy pinned contract and
//! derive charge boundaries from the configured SDK schedule.

use super::*;
use crate::replay::{Any, Delivery, tx};
use anyhow::Context as _;
use bech32::{ToBase32 as _, Variant};
use cosmos_sdk_store::{auth, wasmd};

const CONTRACT: [u8; 32] = [9; 32];

struct Parent;

impl Store for Parent {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(match name {
            "wasm" if key == wasmd::contract_key(&CONTRACT) => Some(vec![8, 1]),
            "wasm" if key == wasmd::code_key(1) => Some(vec![1]),
            "wasm" if key == wasmd::pin_key(1) => Some(vec![1]),
            "acc" if key == auth::account_key(&CONTRACT) => Some(Vec::new()),
            "tokenfactory" => None,
            _ => anyhow::bail!("unexpected {name} record"),
        })
    }
}

fn child_charge(gas: &mut SudoGas, units: u64) -> Result<()> {
    gas.meter
        .consume(units, "fixture")
        .map_err(|e| anyhow::anyhow!("child charge: {e:?}"))
}

#[test]
fn pool_meter_distinguishes_the_child_cap_and_parent_overrun() -> Result<()> {
    let contract = bech32::encode("osmo", CONTRACT.to_base32(), Variant::Bech32)?;
    for limit in [CALL_LIMIT + 1, CALL_LIMIT, CALL_LIMIT - 1] {
        let mut meter = Meter::new(limit);
        let error = meter
            .pool_step(|m| {
                m.pool_call(&Parent, &contract, Call::Sudo, |gas| {
                    let cap = limit.min(CALL_LIMIT);
                    assert_eq!(gas.meter.limit(), Some(cap));
                    let remaining = cap - gas.meter.consumed();
                    child_charge(gas, remaining + 1)
                })
            })
            .err()
            .context("child exceeded its own allowance")?;
        assert_eq!(meter.0.consumed(), limit.min(CALL_LIMIT) + 1);
        assert_eq!(error.is::<PoolOutOfGas>(), limit <= CALL_LIMIT);
    }
    Ok(())
}

#[test]
fn pool_meter_preserves_the_account_read_after_tracking() -> Result<()> {
    let denom = "utest";
    let key = tokenfactory::before_send_hook_key(denom);
    let flat = KV.read_cost_flat;
    let first = flat + KV.read_cost_per_byte * u64::try_from(key.len())?;
    let mut meter = Meter::new(first);
    let error = meter
        .pool_step(|m| m.pool_hooks(&Parent, &CONTRACT, denom))
        .err()
        .context("expected the account read to exhaust the parent")?;
    let total = error
        .downcast_ref::<PoolOutOfGas>()
        .context("pool failure")?
        .0;
    assert_eq!(total, first + flat + flat);

    let tx = tx::Authenticated {
        sender: String::new(),
        address: Vec::new(),
        messages: vec![Any {
            type_url: swaps::EXACT_IN.to_owned(),
            value: Vec::new(),
        }],
        gas_wanted: i64::try_from(first)?,
    };
    let mut writes = Changes::default();
    writes.set("bank", vec![1], vec![2]);
    let result = Delivery::failed_direct_swap(&tx, writes, error)?;
    assert_eq!(result.receipt.code, 11);
    assert_eq!(result.receipt.gas_used, Some(i64::try_from(total)?));
    assert!(result.receipt.data.is_empty());
    assert!(result.changes.iter().next().is_none());
    Ok(())
}

#[test]
fn pool_meter_never_certifies_an_incomplete_overrun() -> Result<()> {
    let contract = bech32::encode("osmo", CONTRACT.to_base32(), Variant::Bech32)?;
    let mut meter = Meter::new(CALL_LIMIT);
    let error = meter
        .pool_step(|m| {
            m.pool_call(&Parent, &contract, Call::Query, |gas| {
                gas.complete = false;
                child_charge(gas, CALL_LIMIT)
            })
        })
        .err()
        .context("expected an incomplete meter")?;
    assert!(!error.is::<PoolOutOfGas>());
    Ok(())
}

#[test]
fn pool_meter_partial_calls_keep_the_result_and_original_errors() -> Result<()> {
    let contract = bech32::encode("osmo", CONTRACT.to_base32(), Variant::Bech32)?;
    for call in [Call::Query, Call::Sudo] {
        let mut meter = Meter::new(CALL_LIMIT);
        let result = meter.pool_step(|m| {
            m.pool_call(&Parent, &contract, call, |gas| {
                gas.complete = false;
                Ok("contract result")
            })
        })?;
        assert_eq!(result, ("contract result", false));
        assert_eq!(meter.0.consumed(), 0);

        let failure = meter
            .pool_step(|m| {
                m.pool_call(&Parent, &contract, call, |gas| -> Result<()> {
                    gas.complete = false;
                    anyhow::bail!("host failure")
                })
            })
            .err()
            .context("host error must propagate")?;
        assert_eq!(failure.to_string(), "host failure");
        assert_eq!(meter.0.consumed(), 0);
    }
    Ok(())
}

#[test]
fn pool_meter_exact_vm_failure_runs_the_post_handler_only_for_the_parent_limit() -> Result<()> {
    let contract = bech32::encode("osmo", CONTRACT.to_base32(), Variant::Bech32)?;
    for op in [Call::Query, Call::Sudo] {
        for limit in [CALL_LIMIT + 1, CALL_LIMIT, CALL_LIMIT - 1] {
            let mut meter = Meter::new(limit);
            let error = meter
                .pool_step(|m| {
                    m.pool_call(&Parent, &contract, op, |gas| -> Result<()> {
                        let cap = limit.min(CALL_LIMIT);
                        child_charge(gas, cap - gas.meter.consumed())?;
                        Err(crate::wasm::TransferOutOfGas(Some(cap)).into())
                    })
                })
                .err()
                .context("expected the VM failure")?;
            if limit > CALL_LIMIT {
                assert_eq!(meter.0.consumed(), CALL_LIMIT);
                assert!(error.downcast_ref::<PoolOutOfGas>().is_none());
                assert!(crate::replay::contracts::rejection_code(&error).is_none());
            } else {
                let exhausted = error
                    .downcast_ref::<PoolOutOfGas>()
                    .context("missing parent gas charge")?;
                assert_eq!(exhausted.0, limit + KV.read_cost_flat);
                assert_eq!(meter.0.consumed(), exhausted.0);
            }
        }
    }
    Ok(())
}

#[test]
fn pool_meter_exact_success_and_ordinary_rejection_have_no_implicit_post_charge() -> Result<()> {
    let contract = bech32::encode("osmo", CONTRACT.to_base32(), Variant::Bech32)?;
    for reject in [false, true] {
        let mut meter = Meter::new(CALL_LIMIT);
        let result = meter.pool_step(|m| {
            m.pool_call(&Parent, &contract, Call::Sudo, |gas| {
                child_charge(gas, CALL_LIMIT - gas.meter.consumed())?;
                ensure!(!reject, "ordinary rejection");
                Ok(())
            })
        });
        assert_eq!(result.is_err(), reject);
        assert_eq!(meter.0.consumed(), CALL_LIMIT);
        assert!(!meter.out_of_gas());
    }
    Ok(())
}

#[test]
fn pool_meter_carries_volume_cost_to_the_next_hop() -> Result<()> {
    let mut records = Changes::default();
    let price_id = 7u64;
    let volume = b"\x03|8|";
    let route = b"\x02\x02uosmo|utest";
    records.set("staking", vec![0x51], vec![0; 5]);
    records.set("protorev", route.to_vec(), price_id.to_be_bytes().to_vec());
    records.set("poolmanager", pools::route_key(price_id), vec![8, 2]);
    records.set(
        "concentratedliquidity",
        pools::concentrated_key(price_id),
        vec![0; 50],
    );
    records.set("poolmanager", volume.to_vec(), vec![0; 4]);
    let mut writes = Changes::default();
    writes.set("poolmanager", volume.to_vec(), vec![0; 11]);
    let mut meter = Meter::new(CALL_LIMIT);
    assert!(meter.pool_volume(&records.overlay(&Parent), &writes, 8, "utest")?);
    let mut expected = Meter::new(CALL_LIMIT);
    for (k, v) in [(1, 5), (route.len(), 8), (2, 2), (2, 50), (volume.len(), 4)] {
        expected.cached(&vec![0; k], &vec![0; v])?;
    }
    expected.set(volume, &[0; 11])?;
    assert_eq!(meter.0.consumed(), expected.0.consumed());
    records.set("poolmanager", pools::route_key(price_id), vec![]);
    records.set("gamm", pools::gamm_key(price_id).to_vec(), vec![0; 45]);
    let mut gamm = Meter::new(CALL_LIMIT);
    assert!(gamm.pool_volume(&records.overlay(&Parent), &writes, 8, "utest")?);
    // The route and pool together read the same number of bytes. Only
    // the check for existence differs on the Balancer path.
    assert_eq!(gamm.0.consumed(), expected.0.consumed() + KV.has_cost);
    records.set("poolmanager", pools::route_key(price_id), vec![8, 3]);
    assert!(!meter.pool_volume(&records.overlay(&Parent), &writes, 8, "utest")?);
    Ok(())
}

#[test]
fn pool_meter_appends_native_hops_to_the_same_transient_route() -> Result<()> {
    let mut meter = Meter::new(1_000_000);
    let mut route = TransientRoute::default();
    let mut total = 0;
    for (id, input, output) in [(1, "uosmo", "utest"), (129, "utest", "uother")] {
        let hop = Hop {
            pool_id: id,
            token_out: output.into(),
        };
        meter.transient_swap(&mut route, &hop, input)?;
        // TWAP marker, previous trade route lookup, full new route.
        // Each trade is length-delimited and the step size is the text "0".
        let bytes = if id == 1 {
            3 + 2 + 2 + 7 + 7
        } else {
            21 + 2 + 3 + 7 + 8
        };
        total += 200 + 3 * (8 + 1) + 100 + 200 + 3 * (2 + bytes);
        assert_eq!(meter.0.consumed(), total);
    }
    Ok(())
}

#[test]
fn pool_meter_charges_the_full_tick_leaf_before_advancing() -> Result<()> {
    let key_gas = 18 * KV.read_cost_per_byte;
    let leaf_gas = 53 * KV.read_cost_per_byte;
    for limit in [key_gas - 1, key_gas, key_gas + leaf_gas] {
        let mut meter = Meter::new(limit);
        let error = meter
            .pool_step(|m| m.tick_seek(53))
            .err()
            .context("expected tick iterator exhaustion")?;
        let expected = if limit < key_gas {
            key_gas
        } else if limit < key_gas + leaf_gas {
            key_gas + leaf_gas
        } else {
            key_gas + leaf_gas + KV.iter_next_cost_flat
        };
        assert_eq!(
            error.downcast_ref::<PoolOutOfGas>().context("tick gas")?.0,
            expected
        );
    }
    Ok(())
}

#[test]
fn pool_meter_bills_each_accrual_against_the_previous_value() -> Result<()> {
    let mut meter = Meter::new(u64::MAX);
    let key = b"\x0a|ufoo|ubar";
    let first = b"\x0a\x019";
    let second = b"\x0a\x0210";
    meter.fee_accrual(key, None, first)?;
    meter.fee_accrual(key, Some(first), second)?;
    let reads =
        2 * KV.read_cost_flat + KV.read_cost_per_byte * u64::try_from(2 * key.len() + first.len())?;
    let writes = 2 * KV.write_cost_flat
        + KV.write_cost_per_byte * u64::try_from(2 * key.len() + first.len() + second.len())?;
    assert_eq!(meter.0.consumed(), reads + writes);
    Ok(())
}

#[test]
fn pool_meter_only_finishes_a_direct_input_after_the_last_read() -> Result<()> {
    let key = crate::replay::meter::SMART_ACTIVE;
    let mut state = Changes::default();
    state.set("params", key.to_vec(), b"true".to_vec());
    let post = KV.read_cost_flat + KV.read_cost_per_byte * u64::try_from(key.len() + 4)?;
    let view = state.overlay(&Parent);
    let mut exact = Meter::new(post);
    assert_eq!(exact.finish_direct_input(&view)?, i64::try_from(post)?);
    let mut short = Meter::new(post - 1);
    let failure = short
        .finish_direct_input(&view)
        .err()
        .context("expected a post-handler overrun")?;
    assert_eq!(
        failure.downcast_ref::<PoolOutOfGas>().map(|e| e.0),
        Some(post)
    );
    Ok(())
}

#[test]
fn pool_meter_prices_crossings_before_advancing_the_tick_cursor() -> Result<()> {
    use crate::concentrated::{Charge, tick_key};
    use crate::fees::LegacyDec;
    const CL: &str = "concentratedliquidity";
    let pool = pools::Concentrated {
        id: 7,
        last_liquidity_update: vec![8, 1],
        ..Default::default()
    };
    let step = |crossed, tick_bytes| Charge {
        liquidity: LegacyDec::one(),
        spread: LegacyDec::one(),
        crossed,
        tick_bytes,
    };
    let steps = [step(Some(12), 41), step(Some(9), 52), step(None, 63)];
    let mut original = Changes::default();
    let mut delta = Changes::default();
    let key = pools::concentrated_key(pool.id);
    let mut changed = pool.clone();
    changed.last_liquidity_update = vec![8, 128, 1];
    let intermediate = changed.encoded_len() as u64;
    changed.current_tick = -77;
    delta.set(CL, key, changed.encode_to_vec());
    original.set(CL, vec![0x15], vec![0; 8]);
    for slot in 0..6 {
        let key = format!("accum||acc||\x0c/7/{slot}").into_bytes();
        original.set(CL, key.clone(), vec![1; 11]);
        delta.set(CL, key, vec![2; 22]);
    }
    delta.set(CL, tick_key(7, 12).to_vec(), vec![0; 18]);
    delta.set(CL, tick_key(7, 9).to_vec(), vec![0; 29]);

    let seek = |size: u64| KV.iter_next_cost_flat + (18 + size) * KV.read_cost_per_byte;
    let get = |size| KV.read_cost_flat + size * KV.read_cost_per_byte;
    let set = |size| KV.write_cost_flat + size * KV.write_cost_per_byte;
    // The second crossing sees the updated accumulators. The pool written
    // before the first crossing has the new time but still the old tick.
    let before_first_tick = seek(41)
        + 6 * get(17 + 11)
        + KV.iter_next_cost_flat
        + get(1 + 8)
        + 6 * set(17 + 22)
        + set(2 + intermediate);
    let expected =
        before_first_tick + set(18 + 18) + seek(41) + 6 * get(17 + 22) + set(18 + 29) + seek(52);
    let store = original.overlay(&Parent);
    let reload = get(2 + intermediate);
    let mut meter = Meter::new(expected + reload);
    let interim = meter
        .concentrated_ticks(&store, &delta, &pool, &steps)?
        .context("the first crossing advances the timestamp")?;
    assert_eq!(meter.0.consumed(), expected);
    let reloaded = pools::Concentrated::decode(interim.as_slice())?;
    assert_eq!(reloaded.current_tick, pool.current_tick);
    assert_eq!(
        reloaded.last_liquidity_update,
        changed.last_liquidity_update
    );
    assert_ne!(reloaded.encoded_len(), pool.encoded_len());
    meter.cached(&pools::concentrated_key(pool.id), &interim)?;
    assert_eq!(meter.0.consumed(), expected + reload);

    let mut meter = Meter::new(before_first_tick);
    let err = meter
        .pool_step(|m| m.concentrated_ticks(&store, &delta, &pool, &steps))
        .err()
        .context("expected first tick write to exhaust gas")?;
    assert_eq!(
        err.downcast_ref::<PoolOutOfGas>().context("tick charge")?.0,
        before_first_tick + KV.write_cost_flat
    );

    let mut same_block = Meter::new(1_000_000);
    assert!(
        same_block
            .concentrated_ticks(&store, &delta, &changed, &steps[..1])?
            .is_none()
    );
    assert_eq!(
        same_block.0.consumed(),
        2 * seek(41) + 6 * get(17 + 11) + set(18 + 18)
    );
    Ok(())
}

#[test]
fn pool_meter_iterates_incentives_before_pricing_replacements_and_deletions() -> Result<()> {
    use crate::concentrated::{Charge, tick_key};
    use crate::fees::LegacyDec;
    const CL: &str = "concentratedliquidity";
    let pool = pools::Concentrated {
        id: 7,
        ..Default::default()
    };
    let mut updated = pool.clone();
    updated.last_liquidity_update = vec![8, 1];
    let mut original = Changes::default();
    let mut delta = Changes::default();
    original.set(CL, vec![0x15], vec![0; 8]);
    for slot in 0..6 {
        original.set(
            CL,
            format!("accum||acc||\x0c/7/{slot}").into_bytes(),
            vec![1; 11],
        );
    }
    // No active liquidity. The keeper still iterates all incentives and
    // sets their remaining values, but never credits the accumulators.
    let a = b"\x04|7|0|1|";
    let b = b"\x04|7|1|21|";
    original.set(CL, a.to_vec(), vec![4; 21]);
    original.set(CL, b.to_vec(), vec![5; 16]);
    delta.set(CL, a.to_vec(), vec![6; 14]);
    delta.remove(CL, b.to_vec());
    delta.set(CL, b"\x04|70|0|1|".to_vec(), vec![7; 100]);
    delta.set(
        CL,
        pools::concentrated_key(pool.id),
        updated.encode_to_vec(),
    );
    delta.set(CL, tick_key(7, 1).to_vec(), vec![2; 32]);
    let step = [Charge {
        liquidity: LegacyDec::zero(),
        spread: LegacyDec::zero(),
        crossed: Some(1),
        tick_bytes: 20,
    }];
    let seek = |size: u64| KV.iter_next_cost_flat + size * KV.read_cost_per_byte;
    let get = |size: u64| KV.read_cost_flat + size * KV.read_cost_per_byte;
    let set = |size: u64| KV.write_cost_flat + size * KV.write_cost_per_byte;
    // Seek bills the first row. Next bills each current row before
    // advancing, so the first row is charged twice.
    let expected = 2 * seek(18 + 20)
        + 6 * get(17 + 11)
        + 2 * seek(8 + 21)
        + seek(9 + 16)
        + get(1 + 8)
        + 2 * KV.has_cost
        + set(8 + 14)
        + KV.delete_cost
        + set(2 + updated.encoded_len() as u64)
        + set(18 + 32);
    let mut meter = Meter::new(expected);
    assert!(
        meter
            .concentrated_ticks(&original.overlay(&Parent), &delta, &pool, &step)?
            .is_some()
    );
    assert_eq!(meter.0.consumed(), expected);
    Ok(())
}
