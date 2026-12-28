//! Per-height writes for ordinary v33 blocks with the same bonded operators.

use anyhow::{Context as _, Result, ensure};
use ctypes::{Block, Header, Time};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{decode, read};

pub(super) fn timestamp(time: Time) -> Result<String> {
    ensure!(
        (0..1_000_000_000).contains(&time.nanos),
        "invalid block nanoseconds"
    );
    Ok(cosmos_sdk_types::time::sortable(time.seconds, time.nanos))
}

pub(super) fn apply(store: &impl OrderedStore, block: &Block, changes: &mut Changes) -> Result<()> {
    let header = &block.header;
    // Distribution records the proposer on every block. The address uses
    // the BytesValue wire encoding.
    changes.set(
        "distribution",
        vec![1],
        header.proposer_address.encode_to_vec(),
    );
    let key = b"last_block_timestamp";
    let last = read(store, "downtimedetector", key)?;
    let current = timestamp(header.time)?;
    let cutoff = timestamp(Time::from_unix(
        header
            .time
            .seconds
            .checked_sub(30)
            .context("invalid block time")?,
        header.time.nanos,
    ))?;
    ensure!(
        last.as_slice() > cutoff.as_bytes() && last.as_slice() < current.as_bytes(),
        "downtime update or nonincreasing block time"
    );
    super::authz::prune(store, current.as_bytes(), changes)?;
    changes.set("downtimedetector", key.to_vec(), current.into_bytes());

    history(store, header, changes)
}

#[derive(Clone, Message)]
struct Params {
    #[prost(uint32, tag = "4")]
    historical_entries: u32,
}

#[derive(Clone, Message)]
struct HistoricalInfo {
    #[prost(bytes, tag = "1")]
    header: Vec<u8>,
    #[prost(bytes, repeated, tag = "2")]
    validators: Vec<Vec<u8>>,
}

fn history_key(height: i64) -> Vec<u8> {
    cosmos_sdk_store::staking::historical_info(crate::SDK_VERSION.store_layout(), height)
}

pub(super) fn history(store: &impl Store, header: &Header, changes: &mut Changes) -> Result<()> {
    let params =
        Params::decode(read(store, "staking", cosmos_sdk_store::staking::PARAMS)?.as_slice())?;
    let height = header.height;
    let layout = crate::SDK_VERSION.store_layout();
    let mut staged = Changes::default();
    let key = cosmos_sdk_store::staking::prune_history(
        layout,
        height,
        params.historical_entries,
        |_, key| -> Result<bool> {
            let Some(raw) = store.get("staking", key)? else {
                return Ok(false);
            };
            let _: HistoricalInfo = decode(&raw)?;
            staged.remove("staking", key.to_vec());
            Ok(true)
        },
    )?;
    let Some(key) = key else {
        changes.extend(staged);
        return Ok(());
    };
    let prior = read(store, "staking", &history_key(height - 1))?;
    let mut info: HistoricalInfo = decode(&prior)?;
    let previous = ctypes::proto::types::Header::decode(info.header.as_slice())?;
    ensure!(
        previous.height == height - 1 && previous.chain_id == header.chain_id,
        "incorrect prior staking header"
    );
    ensure!(
        previous.next_validators_hash == header.validators_hash,
        "staking history does not match current validators"
    );
    ensure!(
        !info.validators.is_empty(),
        "missing prior staking validator set"
    );

    // History at H+1 includes the staking records after H. Consensus
    // applies power changes at H+2, and a small stake change may never
    // change power at all.
    super::staking::power::refresh(store, header, &mut info.validators)?;
    // The SDK's FinalizeBlock context supplies just these header fields.
    let summary = Header {
        chain_id: header.chain_id.clone(),
        height,
        time: header.time,
        next_validators_hash: header.next_validators_hash.clone(),
        app_hash: header.app_hash.clone(),
        proposer_address: header.proposer_address.clone(),
        ..Header::default()
    };
    info.header = summary.to_proto().encode_to_vec();
    staged.set("staking", key, info.encode_to_vec());
    changes.extend(staged);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_time_preserves_all_nine_fractional_digits() -> Result<()> {
        assert_eq!(
            timestamp(Time::from_unix(1_798_380_001, 739_967_360))?,
            "2026-12-27T14:00:01.739967360"
        );
        assert_eq!(
            timestamp(Time::from_unix(0, 0))?,
            "1970-01-01T00:00:00.000000000"
        );
        Ok(())
    }
}
