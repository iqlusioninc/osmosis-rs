//! Per-height writes for ordinary v33 blocks with a stable validator set.

use anyhow::{Context as _, Result, ensure};
use ctypes::{BLOCK_ID_FLAG_ABSENT, Block, Header, Time};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{decode, read};

// app/distrmodule.BeginBlocker in v33.
const REWARD_INTERVAL: i64 = 50;

pub(super) fn timestamp(time: Time) -> Result<String> {
    ensure!(
        (0..1_000_000_000).contains(&time.nanos),
        "invalid block nanoseconds"
    );
    let whole = Time::from_unix(time.seconds, 0).canonical_string();
    Ok(format!(
        "{}.{:09}",
        whole.strip_suffix('Z').context("invalid block time")?,
        time.nanos
    ))
}

pub(super) fn apply(store: &impl Store, block: &Block, changes: &mut Changes) -> Result<()> {
    let header = &block.header;
    ensure!(
        header.height % REWARD_INTERVAL != 0,
        "reward allocation block unsupported"
    );
    ensure!(
        header.validators_hash == header.next_validators_hash,
        "validator transition unsupported"
    );
    ensure!(
        block
            .last_commit
            .as_ref()
            .context("missing commit")?
            .signatures
            .iter()
            .all(|sig| sig.block_id_flag != BLOCK_ID_FLAG_ABSENT),
        "missed votes require slashing updates"
    );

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
    [&[0x50][..], &height.to_be_bytes()].concat()
}

fn history(store: &impl Store, header: &Header, changes: &mut Changes) -> Result<()> {
    let params = Params::decode(read(store, "staking", &[0x51])?.as_slice())?;
    ensure!(params.historical_entries > 0, "staking history disabled");
    let height = header.height;
    let prior = read(store, "staking", &history_key(height - 1))?;
    let mut info: HistoricalInfo = decode(&prior)?;
    let previous = ctypes::proto::types::Header::decode(info.header.as_slice())?;
    ensure!(
        previous.height == height - 1 && previous.chain_id == header.chain_id,
        "incorrect prior staking header"
    );
    ensure!(
        previous.next_validators_hash == header.next_validators_hash,
        "staking validator change unsupported"
    );
    ensure!(
        !info.validators.is_empty(),
        "missing prior staking validator set"
    );

    // The SDK's FinalizeBlock context supplies only this subset of the
    // Tendermint header. Keep the previous ordered validator records for
    // blocks without changes. The signed app hash checks this assumption.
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
    let prune = height - i64::from(params.historical_entries);
    if prune >= 0 {
        let key = history_key(prune);
        if store.get("staking", &key)?.is_some() {
            changes.remove("staking", key);
        }
    }
    changes.set("staking", history_key(height), info.encode_to_vec());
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
