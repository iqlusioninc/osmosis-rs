//! Concentrated tick crossing charges in v33 keeper order.

use super::{CL, KV, Meter, pools, read};
use crate::concentrated::{Charge, tick_key};
use crate::replay::liquidity::{UPTIMES, uptime_key};
use anyhow::{Context as _, Result};
use cosmos_sdk_gas::MeteredCursor;
use osmosis_state::{Changes, Store};
use prost::Message;

impl Meter {
    pub(in crate::replay::meter::pool) fn tick_seek(&mut self, value_bytes: usize) -> Result<()> {
        // The iterator sees the entire key including the pool prefix.
        KV.seek(Some((18, value_bytes)), |cost| self.charge(cost))
    }

    pub(in crate::replay::meter::pool) fn concentrated_ticks(
        &mut self,
        store: &impl Store,
        delta: &Changes,
        pool: &pools::Concentrated,
        steps: &[Charge],
    ) -> Result<Option<Vec<u8>>> {
        let first = steps.first().context("missing concentrated step")?;
        self.tick_seek(first.tick_bytes)?;
        let after = delta.overlay(store);
        let mut intermediate = None;
        for (i, step) in steps.iter().enumerate() {
            let Some(index) = step.crossed else {
                break;
            };
            // swapCrossTickLogic rebinds its local accumulator pointer.
            // Each new crossing reloads all six records, but only the
            // first can advance the pool's last liquidity update.
            for slot in 0..UPTIMES {
                let key = uptime_key(pool.id, slot);
                if i == 0 {
                    self.read(store, CL, &key)?;
                } else {
                    self.read(&after, CL, &key)?;
                }
            }
            if i == 0 {
                intermediate = self.advance_uptimes(store, delta, pool)?;
            }
            let key = tick_key(pool.id, index);
            self.set(&key, &read(&after, CL, &key)?)?;
            // Next charges the leaf we just crossed, even on the final step.
            self.tick_seek(step.tick_bytes)?;
        }
        Ok(intermediate)
    }

    fn advance_uptimes(
        &mut self,
        store: &impl Store,
        delta: &Changes,
        pool: &pools::Concentrated,
    ) -> Result<Option<Vec<u8>>> {
        let key = pools::concentrated_key(pool.id);
        let after = delta.overlay(store);
        let updated = pools::Concentrated::decode(read(&after, CL, &key)?.as_slice())?;
        if updated.last_liquidity_update == pool.last_liquidity_update {
            return Ok(None);
        }

        // accrue stages every record in this pool, including deletions.
        // Iterate those keys in order, pricing the original bytes on read.
        let start = format!("\x04|{}|", pool.id);
        let end =
            cosmos_sdk_store::prefix_end(start.as_bytes()).context("invalid incentive prefix")?;
        let records = || delta.pending_range(CL, start.as_bytes(), &end);
        let mut rows = records().map(|(k, _)| read(store, CL, k).map(|v| (k, v)));
        let first = rows.next().transpose()?;
        let mut cursor = MeteredCursor::open(KV, first, |cost| self.charge(cost))?;
        while cursor.current().is_some() {
            cursor.advance(|cost| self.charge(cost), |_| rows.next().transpose())?;
        }

        self.read(store, CL, &[0x15])?;
        // A pool with less than one unit of liquidity skips this loop.
        let lower = uptime_key(pool.id, 0);
        let upper = uptime_key(pool.id, UPTIMES);
        for (key, value) in delta.pending_range(CL, &lower, &upper) {
            self.set(key, value.context("deleted uptime accumulator")?)?;
        }
        for (k, value) in records() {
            self.charge(KV.has())?;
            match value {
                Some(bytes) => self.set(k, bytes)?,
                None => self.charge(KV.delete())?,
            }
        }
        // setPool occurs before applying the swap's final price, tick and
        // active liquidity. Only the timestamp changes here.
        let mut intermediate = pool.clone();
        intermediate.last_liquidity_update = updated.last_liquidity_update;
        let record = intermediate.encode_to_vec();
        self.set(&key, &record)?;
        Ok(Some(record))
    }
}
