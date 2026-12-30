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
