//! An SDK cache iterator sees writes made before it opens. The committed
//! state is immutable during a call, so only pending entries in the scan
//! interval need a snapshot. Each cursor holds at most one database row.

use super::{Host, charge_storage};
use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_gas::{GasConfig, TransactionGas};
use cosmos_sdk_store::wasmd::{self, StorageRange};
use cosmwasm_std::{Order, Record};
use osmosis_state::{Changes, Leaf, OrderedStore};

const MAX_CURSORS: usize = 1024;

pub(super) struct Cursor {
    range: StorageRange,
    reverse: bool,
    pending: Changes,
    current: Option<Leaf>,
}

impl Cursor {
    fn prefetch(&mut self, base: &dyn OrderedStore) -> Result<Option<usize>> {
        let start = self.range.start();
        let end = self.range.end().context("unbounded store prefix")?;
        if start >= end {
            return Ok(None);
        }
        let Some(row) =
            self.pending
                .overlay(base)
                .first_in_range(wasmd::STORE, start, end, self.reverse)?
        else {
            return Ok(None);
        };
        self.range
            .advance(&row.key, self.reverse)
            .context("contract iterator escaped its bounds")?;
        let bytes = row.key.len() + row.value.len();
        self.current = Some(row);
        Ok(Some(bytes))
    }

    // GasKV charges the first row on open and the current row before
    // advancing. An invalid iterator costs the flat seek only at open.
    fn seek(&self, meter: &mut Option<TransactionGas>) -> Result<()> {
        if let Some(gas) = meter {
            let sizes = self.current.as_ref().map(|r| (r.key.len(), r.value.len()));
            GasConfig::kv().seek(sizes, |op| charge_storage(gas, op))?;
        }
        Ok(())
    }
}

impl Host<'_> {
    fn snapshot(&mut self, range: &StorageRange) -> Result<Changes> {
        let start = range.start();
        let end = range.end().context("unbounded store prefix")?;
        // Bound both passes by the remaining operation allowance and
        // reserve the memory before cloning any keys or values.
        let mut bytes = 0_usize;
        let mut calls = 0;
        for (key, value) in self.changes.pending_range(wasmd::STORE, start, end) {
            ensure!(calls < self.remaining_calls, "too many contract calls");
            calls += 1;
            bytes = bytes
                .checked_add(key.len() + value.map_or(0, <[u8]>::len))
                .context("iterator snapshot size overflow")?;
        }
        self.reserve(calls, bytes)?;
        let mut pending = Changes::default();
        for (key, value) in self.changes.pending_range(wasmd::STORE, start, end) {
            if let Some(v) = value {
                pending.set(wasmd::STORE, key.to_vec(), v.to_vec());
            } else {
                pending.remove(wasmd::STORE, key.to_vec());
            }
        }
        Ok(pending)
    }

    pub(in crate::wasm) fn scan(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
    ) -> Result<u32> {
        ensure!(
            self.cursors.len() < MAX_CURSORS,
            "too many contract iterators"
        );
        let range = StorageRange::new(&self.prefix, start, end);
        let mut cursor = Cursor {
            pending: self.snapshot(&range)?,
            range,
            reverse: order == Order::Descending,
            current: None,
        };
        if let Some(bytes) = cursor.prefetch(self.base)? {
            self.charge(bytes)?;
        }
        cursor.seek(&mut self.storage_meter)?;
        self.cursors.push(cursor);
        Ok(u32::try_from(self.cursors.len())?)
    }

    pub(in crate::wasm) fn next(&mut self, id: u32) -> Result<Option<Record>> {
        let index = usize::try_from(id.checked_sub(1).context("bad iterator ID")?)?;
        let cursor = self
            .cursors
            .get_mut(index)
            .context("unknown contract iterator")?;
        if cursor.current.is_none() {
            return Ok(None);
        }
        cursor.seek(&mut self.storage_meter)?;
        let row = cursor.current.take().context("missing current row")?;
        if let Some(bytes) = cursor.prefetch(self.base)? {
            self.charge(bytes)?;
        }
        Ok(Some((row.key[self.prefix.len()..].to_vec(), row.value)))
    }
}
