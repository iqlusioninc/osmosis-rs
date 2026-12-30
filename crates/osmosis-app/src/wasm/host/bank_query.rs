//! Meter keeper queries in the wasmd child context, including bank scans.

use super::{Host, storage_result};
use crate::bank;
use anyhow::{Context as _, Result, bail, ensure};
use cosmos_sdk_gas::{GasConfig, MeteredCursor, StoreCharge, TransactionGas};
use cosmos_sdk_wasmd::bank::{AllBalances, single_coin};

type BankRead<'a> = dyn FnMut(&[u8]) -> Result<Option<Vec<u8>>> + 'a;
type Bill<'a> = dyn FnMut(StoreCharge) -> Result<()> + 'a;

impl Host<'_> {
    pub(super) fn metered_query<T>(
        &mut self,
        vm_limit: u64,
        query: impl FnOnce(&mut Self, &mut Bill<'_>) -> Result<T>,
    ) -> Result<T> {
        if self.storage_meter.is_none() {
            return query(self, &mut |_| Ok(()));
        }
        cosmos_sdk_wasmd::runtime::subquery(
            self,
            vm_limit,
            |host, limit| {
                // The VM allowance is a local safeguard. Only the parent
                // tracks the SDK transaction's consumed gas.
                let mut child = TransactionGas::new(limit);
                let result = query(host, &mut |op| {
                    child
                        .consume_store(op)
                        .map_err(|_| anyhow::anyhow!("local VM query budget exhausted"))
                });
                (result, child.consumed())
            },
            |host, amount, label| {
                let gas = host
                    .storage_meter
                    .as_mut()
                    .context("missing parent gas meter")?;
                storage_result(gas.consume(amount, label))
            },
        )?
    }

    pub(super) fn bank_coin(
        &mut self,
        denom: &str,
        vm_limit: u64,
        lookup: impl FnOnce(&mut BankRead<'_>) -> Result<crate::fees::Int>,
    ) -> Result<Vec<u8>> {
        self.metered_query(vm_limit, |host, bill| {
            let value = lookup(&mut |key| {
                GasConfig::kv().read(key.len(), || host.base.get("bank", key), &mut *bill)
            })?;
            Ok(single_coin(denom.as_bytes(), &value.to_string()))
        })
    }

    pub(super) fn all_balances(&mut self, owner: &str, vm_limit: u64) -> Result<Vec<u8>> {
        let prefix = bank::prefix(&bank::address(owner)?)?;
        self.metered_query(vm_limit, |host, bill| host.scan_balances(&prefix, bill))
    }

    // The host budgets charge one operation and the full stored bytes per
    // row, independently of the SDK's iterator charges. Reserve the final
    // operation for the serialized response, including an empty result.
    fn scan_balances(&mut self, prefix: &[u8], bill: &mut Bill<'_>) -> Result<Vec<u8>> {
        let end = cosmos_sdk_store::prefix_end(prefix).context("unbounded bank prefix")?;
        let budget = self
            .shared_bytes
            .as_ref()
            .map_or(self.remaining_bytes, |shared| {
                shared.get().min(self.remaining_bytes)
            });
        let mut balances = AllBalances::new(budget)?;
        let base = self.base;
        let read = |start: &[u8]| -> Result<_> {
            let Some(row) = base.first_in_range("bank", start, &end, false)? else {
                return Ok(None);
            };
            ensure!(
                row.key.starts_with(prefix) && row.key.as_slice() >= start && row.key < end,
                "invalid bank iterator"
            );
            Ok(Some((row.key, row.value)))
        };
        ensure!(
            self.remaining_calls > 0,
            "bank query exceeds host operation budget"
        );
        let mut rows = MeteredCursor::open(GasConfig::kv(), read(prefix)?, &mut *bill)?;
        for _ in 0..self.remaining_calls {
            let Some((key, value)) = rows.current() else {
                return Ok(balances.finish());
            };
            self.charge(key.len() + value.len())?;
            let denom = &key[prefix.len()..];
            ensure!(!denom.is_empty(), "empty bank denomination");
            let amount = bank::stored_amount(value)?;
            balances.push(denom, &amount.to_string())?;
            ensure!(
                self.remaining_calls > 0,
                "bank query exceeds host operation budget"
            );
            rows.advance(&mut *bill, |(key, _)| {
                let mut start = key.clone();
                start.push(0);
                read(&start)
            })?;
        }
        bail!("bank query exceeds host operation budget")
    }
}
