//! Tendermint client updates (ibc-go v8). Verify against a stored trusted
//! height, then either advance the client or confirm an identical update
//! at its latest height. Misbehaviour handling is outside this subset.

#[cfg(feature = "wasm")]
pub(super) mod relay;
#[cfg(feature = "wasm")]
pub(super) mod transfer;

use anyhow::{Context as _, Result, anyhow, ensure};
use celestia_proto::ibc::core::client::v1::Height;
use cosmos_sdk_ibc::{Height as WireHeight, host, tendermint as tm_store};
use ctypes::{Fraction, Header, SignedHeader, Time, ValidatorSet, proto::types as tm};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use prost_types::{Duration, Timestamp};

use super::{Any, decode, read};

pub(super) const TRANSFER: &str = "/ibc.applications.transfer.v1.MsgTransfer";
pub(super) const UPDATE: &str = "/ibc.core.client.v1.MsgUpdateClient";
const HEADER: &str = "/ibc.lightclients.tendermint.v1.Header";
const CLIENT: &str = "/ibc.lightclients.tendermint.v1.ClientState";
const CONSENSUS: &str = "/ibc.lightclients.tendermint.v1.ConsensusState";
const STORE: &str = "ibc";

fn wire_height(h: &Height) -> WireHeight {
    WireHeight::new(h.revision_number, h.revision_height)
}

#[cfg(feature = "wasm")]
fn packet_commitment(p: &celestia_proto::ibc::core::channel::v1::Packet) -> [u8; 32] {
    cosmos_sdk_ibc::packet::commit_packet(
        p.timeout_timestamp,
        p.timeout_height
            .as_ref()
            .map(wire_height)
            .unwrap_or_default(),
        &p.data,
    )
}

#[derive(Clone, Message)]
struct Update {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(message, required, tag = "2")]
    message: Any,
    #[prost(string, tag = "3")]
    signer: String,
}

#[derive(Clone, Message)]
struct TrustLevel {
    #[prost(uint64, tag = "1")]
    numerator: u64,
    #[prost(uint64, tag = "2")]
    denominator: u64,
}

#[derive(Clone, Message)]
struct Client {
    #[prost(string, tag = "1")]
    chain_id: String,
    #[prost(message, required, tag = "2")]
    trust: TrustLevel,
    #[prost(message, required, tag = "3")]
    trusting_period: Duration,
    #[prost(message, required, tag = "4")]
    unbonding_period: Duration,
    #[prost(message, required, tag = "5")]
    max_clock_drift: Duration,
    #[prost(message, required, tag = "6")]
    frozen: Height,
    #[prost(message, required, tag = "7")]
    latest: Height,
    // Preserve the exact proof specs through updates for packet verification.
    #[prost(bytes, repeated, tag = "8")]
    specs: Vec<Vec<u8>>,
    #[prost(string, repeated, tag = "9")]
    upgrade_path: Vec<String>,
    #[prost(bool, tag = "10")]
    allow_update_after_expiry: bool,
    #[prost(bool, tag = "11")]
    allow_update_after_misbehaviour: bool,
}

#[derive(Clone, PartialEq, Message)]
struct Consensus {
    #[prost(message, required, tag = "1")]
    time: Timestamp,
    #[prost(message, required, tag = "2")]
    root: Vec<u8>,
    #[prost(bytes, tag = "3")]
    next_validators_hash: Vec<u8>,
}

#[derive(Clone, Message)]
struct ClientHeader {
    #[prost(message, required, tag = "1")]
    signed: tm::SignedHeader,
    #[prost(message, required, tag = "2")]
    validators: tm::ValidatorSet,
    #[prost(message, required, tag = "3")]
    trusted_height: Height,
    #[prost(message, required, tag = "4")]
    trusted_validators: tm::ValidatorSet,
}

fn nanos(duration: &Duration) -> Result<i64> {
    ensure!(
        duration.seconds >= 0 && (0..1_000_000_000).contains(&duration.nanos),
        "invalid client duration"
    );
    let value = duration
        .seconds
        .checked_mul(1_000_000_000)
        .and_then(|x| x.checked_add(i64::from(duration.nanos)))
        .context("duration overflow")?;
    ensure!(value > 0, "nonpositive client duration");
    Ok(value)
}

impl Consensus {
    fn block_time(&self) -> Result<Time> {
        ensure!(
            (0..1_000_000_000).contains(&self.time.nanos),
            "invalid consensus time"
        );
        Ok(Time::from_unix(self.time.seconds, self.time.nanos))
    }

    fn load(store: &impl Store, key: &[u8]) -> Result<Self> {
        let value: Any = decode(&read(store, STORE, key)?)?;
        ensure!(value.type_url == CONSENSUS, "wrong consensus state type");
        decode(&value.value)
    }
}

fn verify(client: &Client, prior: &Consensus, update: &ClientHeader, now: Time) -> Result<Header> {
    ensure!(wire_height(&client.frozen).is_zero(), "frozen IBC client");
    ensure!(
        update.trusted_height.revision_number == client.latest.revision_number
            && update.trusted_height.revision_height > 0
            && wire_height(&update.trusted_height) <= wire_height(&client.latest),
        "unsupported trusted height"
    );
    let validators = ValidatorSet::from_proto(&update.trusted_validators)
        .map_err(|e| anyhow!("trusted validators: {e}"))?;
    ensure!(
        validators.hash() == prior.next_validators_hash,
        "trusted validator set does not match consensus state"
    );
    let trusted = SignedHeader {
        header: Some(Header {
            height: i64::try_from(update.trusted_height.revision_height)?,
            chain_id: client.chain_id.clone(),
            time: prior.block_time()?,
            next_validators_hash: prior.next_validators_hash.clone(),
            ..Header::default()
        }),
        commit: None,
    };

    let signed = SignedHeader::from_proto(&update.signed)
        .map_err(|e| anyhow!("counterparty header: {e}"))?;
    let next = ValidatorSet::from_proto(&update.validators)
        .map_err(|e| anyhow!("counterparty validators: {e}"))?;
    let trust = Fraction {
        numerator: client.trust.numerator,
        denominator: client.trust.denominator,
    };
    light::verifier::validate_trust_level(trust).map_err(|e| anyhow!("client trust level: {e}"))?;
    let period = nanos(&client.trusting_period)?;
    ensure!(
        period < nanos(&client.unbonding_period)?,
        "trust period reaches unbonding period"
    );
    light::verifier::verify(
        &trusted,
        &validators,
        &signed,
        &next,
        period,
        now,
        nanos(&client.max_clock_drift)?,
        trust,
    )
    .map_err(|e| anyhow!("counterparty commit: {e}"))?;
    let header = signed.header.context("missing counterparty header")?;
    ensure!(
        header.app_hash.len() == 32 && header.next_validators_hash.len() == 32,
        "invalid counterparty hashes"
    );
    Ok(header)
}

struct Keys {
    state: Vec<u8>,
    time: Vec<u8>,
    height: Vec<u8>,
    index: Vec<u8>,
}

fn keys(client_id: &str, height: &Height) -> Keys {
    let height = wire_height(height);
    let key = |suffix: Vec<u8>| tm_store::client_key(client_id, &suffix);
    Keys {
        state: host::full_consensus_state_key(client_id, height),
        time: key(tm_store::processed_time_key(height)),
        height: key(tm_store::processed_height_key(height)),
        index: key(tm_store::iteration_key(height)),
    }
}

fn prune(
    store: &impl OrderedStore,
    changes: &mut Changes,
    client_id: &str,
    now: Time,
    period: i64,
) -> Result<()> {
    // ibc-go prunes at most the oldest entry on a successful update.
    // The bare prefix is not a stored key. Its immediate right neighbor
    // proves which entry is first, including when reading over RPC.
    let start = tm_store::client_key(
        client_id,
        tm_store::KEY_ITERATE_CONSENSUS_STATE_PREFIX.as_bytes(),
    );
    // The first transaction may already have deleted the right
    // neighbor. Use the overlay to advance past all pruned entries.
    let end = cosmos_sdk_store::prefix_end(&start).context("unbounded consensus prefix")?;
    let first = store
        .first_in_range(STORE, &start, &end, false)?
        .context("missing consensus state index")?;
    let raw = first
        .key
        .strip_prefix(start.as_slice())
        .context("empty consensus state index")?;
    ensure!(raw.len() == 16, "invalid consensus state index");
    let oldest = Height {
        revision_number: u64::from_be_bytes(raw[..8].try_into()?),
        revision_height: u64::from_be_bytes(raw[8..].try_into()?),
    };
    ensure!(
        first.value == tm_store::consensus_state_key(wire_height(&oldest)),
        "consensus index value mismatch"
    );
    let keys = keys(client_id, &oldest);
    let prior = Consensus::load(store, &keys.state)?;
    if prior.block_time()?.unix_nanos() + i128::from(period) <= now.unix_nanos() {
        for key in [keys.state, keys.time, keys.height, keys.index] {
            changes.remove(STORE, key);
        }
    }
    Ok(())
}

pub(super) fn apply(
    store: &impl OrderedStore,
    host: &Header,
    signer: &str,
    message: &[u8],
    changes: &mut Changes,
) -> Result<Vec<u8>> {
    let update: Update = decode(message)?;
    ensure!(update.signer == signer, "IBC update signer mismatch");
    ensure!(
        update.message.type_url == HEADER,
        "expected a Tendermint header"
    );
    let id = update
        .id
        .strip_prefix("07-tendermint-")
        .context("unsupported IBC client")?;
    ensure!(
        id.parse::<u64>()?.to_string() == id,
        "noncanonical IBC client ID"
    );
    let client_key = host::full_client_state_key(&update.id);
    let mut wrapper: Any = decode(&read(store, STORE, &client_key)?)?;
    ensure!(wrapper.type_url == CLIENT, "wrong client state type");
    let mut client: Client = decode(&wrapper.value)?;
    let packet = ClientHeader::decode(update.message.value.as_slice())?;
    let prior = Consensus::load(
        store,
        &host::full_consensus_state_key(&update.id, wire_height(&packet.trusted_height)),
    )?;
    let header = verify(&client, &prior, &packet, host.time)?;
    let height = Height {
        revision_number: client.latest.revision_number,
        revision_height: u64::try_from(header.height)?,
    };
    let state = Consensus {
        time: Timestamp {
            seconds: header.time.seconds,
            nanos: header.time.nanos,
        },
        root: header.app_hash,
        next_validators_hash: header.next_validators_hash,
    };
    let keys = keys(&update.id, &height);
    let duplicate = height == client.latest;
    if duplicate {
        let existing = Consensus::load(store, &keys.state)?;
        ensure!(existing == state, "conflicting IBC consensus state");
    } else {
        ensure!(
            wire_height(&height) > wire_height(&client.latest),
            "older IBC update"
        );
        // For an advance, the immediate predecessor in ibc-go's
        // CheckForMisbehaviour is the client tip. Light verification
        // checks time against the chosen trusted height, which can be
        // earlier. In that case authenticate the tip separately.
        if packet.trusted_height != client.latest {
            let latest = Consensus::load(
                store,
                &host::full_consensus_state_key(&update.id, wire_height(&client.latest)),
            )?;
            let time = latest.block_time()?.unix_nanos();
            ensure!(
                prior.block_time()?.unix_nanos() < time && time < header.time.unix_nanos(),
                "non-monotonic IBC consensus time"
            );
        }
        ensure!(
            store.get(STORE, &keys.state)?.is_none(),
            "consensus state already present"
        );
    }
    // ibc-go v8 UpdateState prunes before returning for a duplicate.
    prune(
        store,
        changes,
        &update.id,
        host.time,
        nanos(&client.trusting_period)?,
    )?;

    if duplicate {
        return Ok(Vec::new());
    }
    client.latest = height;
    wrapper.value = client.encode_to_vec();
    changes.set(STORE, client_key, wrapper.encode_to_vec());
    let wrapped = Any {
        type_url: CONSENSUS.to_owned(),
        value: state.encode_to_vec(),
    };
    changes.set(STORE, keys.state, wrapped.encode_to_vec());
    let processed = u64::try_from(host.time.unix_nanos())?;
    changes.set(STORE, keys.time, processed.to_be_bytes().to_vec());
    changes.set(
        STORE,
        keys.height,
        format!("1-{}", host.height).into_bytes(),
    );
    changes.set(
        STORE,
        keys.index,
        tm_store::consensus_state_key(wire_height(&height)),
    );
    Ok(Vec::new())
}

#[cfg(test)]
mod advance;

#[cfg(test)]
mod repeated;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_invalid_durations_and_preserve_revision_order() -> Result<()> {
        assert!(nanos(&Duration::default()).is_err());
        assert!(
            nanos(&Duration {
                seconds: 1,
                nanos: -1
            })
            .is_err()
        );
        assert!(
            nanos(&Duration {
                seconds: i64::MAX,
                nanos: 0
            })
            .is_err()
        );
        let a = Height {
            revision_number: 0,
            revision_height: 1000,
        };
        let b = Height {
            revision_number: 1,
            revision_height: 1,
        };
        assert!(keys("test", &a).index < keys("test", &b).index);
        assert_eq!(keys("test", &b).state, b"clients/test/consensusStates/1-1");
        Ok(())
    }
}
