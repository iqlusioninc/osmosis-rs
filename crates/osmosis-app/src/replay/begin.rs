//! Per-height writes and the authenticated staking set for v33 blocks.

mod downtime;

use anyhow::{Result, ensure};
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

pub(super) fn apply(
    store: &impl OrderedStore,
    block: &Block,
    changes: &mut Changes,
    current: Option<&ctypes::ValidatorSet>,
) -> Result<History> {
    let header = &block.header;
    // Distribution records the proposer on every block. The address uses
    // the BytesValue wire encoding.
    changes.set(
        "distribution",
        vec![1],
        header.proposer_address.encode_to_vec(),
    );
    let stamp = downtime::record(store, header.time, changes)?;
    super::authz::prune(store, stamp.as_bytes(), changes)?;

    prepare_history(store, header, changes, current)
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

// Signatures and rewards need the set before the current penalties.
// TrackHistoricalInfo stores the same members after the jail and slash
// hooks, while their EndBlock replacements are still pending.
pub(super) struct History {
    active: Vec<ctypes::Validator>,
    entry: Option<(Vec<u8>, HistoricalInfo)>,
}

impl History {
    pub(super) fn active(&self) -> &[ctypes::Validator] {
        &self.active
    }

    pub(super) fn persist(self, changes: &mut Changes) -> Result<()> {
        if let Some((key, mut info)) = self.entry {
            super::staking::power::apply_penalties(&mut info.validators, changes)?;
            changes.set("staking", key, info.encode_to_vec());
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn history(store: &impl Store, header: &Header, changes: &mut Changes) -> Result<()> {
    prepare_history(store, header, changes, None)?.persist(changes)
}

pub(super) fn prepare_history(
    store: &impl Store,
    header: &Header,
    changes: &mut Changes,
    current: Option<&ctypes::ValidatorSet>,
) -> Result<History> {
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
        return Ok(History {
            active: Vec::new(),
            entry: None,
        });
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
    let active = super::staking::power::refresh(store, header, &mut info.validators, current)?;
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
    changes.extend(staged);
    Ok(History {
        active,
        entry: Some((key, info)),
    })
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
