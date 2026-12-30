//! Read block time from the same committed snapshot as the caller's state.

use anyhow::{Context as _, Result};
use cosmos_sdk_types::time::parse_time_bytes;
use osmosis_state::Store;

pub(crate) const STORE: &str = "downtimedetector";
pub(crate) const LAST: &[u8] = b"last_block_timestamp";

pub(crate) fn last_block_time(store: &(impl Store + ?Sized)) -> Result<(i64, i32)> {
    let value = store.get(STORE, LAST)?.context("missing last block time")?;
    parse_time_bytes(&value).context("invalid last block time")
}
