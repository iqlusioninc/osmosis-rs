//! Tendermint client updates that advance the latest height (ibc-go v8).
//! The counterparty header is checked against the on-chain client and
//! consensus state. Only the normal forward update path is supported.

use anyhow::{Context as _, Result, anyhow, ensure};
use ctypes::{Fraction, Header, SignedHeader, Time, ValidatorSet, proto::types as tm};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use prost_types::{Duration, Timestamp};

use super::{Any, decode, read};

pub(super) const UPDATE: &str = "/ibc.core.client.v1.MsgUpdateClient";
const HEADER: &str = "/ibc.lightclients.tendermint.v1.Header";
const CLIENT: &str = "/ibc.lightclients.tendermint.v1.ClientState";
const CONSENSUS: &str = "/ibc.lightclients.tendermint.v1.ConsensusState";
const INDEX: &[u8] = b"iterateConsensusStates";
const STORE: &str = "ibc";

#[derive(Clone, Message)]
struct Update {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(message, required, tag = "2")]
    message: Any,
    #[prost(string, tag = "3")]
    signer: String,
}

#[derive(Clone, Copy, PartialEq, Message)]
struct Height {
    #[prost(uint64, tag = "1")]
    revision: u64,
    #[prost(uint64, tag = "2")]
    number: u64,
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
    // Retain proof specs verbatim. This path verifies no packet proofs.
    #[prost(bytes, repeated, tag = "8")]
    specs: Vec<Vec<u8>>,
    #[prost(string, repeated, tag = "9")]
    upgrade_path: Vec<String>,
    #[prost(bool, tag = "10")]
    allow_update_after_expiry: bool,
    #[prost(bool, tag = "11")]
    allow_update_after_misbehaviour: bool,
}

#[derive(Clone, Message)]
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
    ensure!(client.frozen == Height::default(), "frozen IBC client");
    ensure!(
        update.trusted_height == client.latest && client.latest.number > 0,
        "only updates from the latest trusted height are supported"
    );
    let validators = ValidatorSet::from_proto(&update.trusted_validators)
        .map_err(|e| anyhow!("trusted validators: {e}"))?;
    ensure!(
        validators.hash() == prior.next_validators_hash,
        "trusted validator set does not match consensus state"
    );
    let trusted = SignedHeader {
        header: Some(Header {
            height: i64::try_from(client.latest.number)?,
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

impl Height {
    fn suffix(&self) -> Vec<u8> {
        format!("consensusStates/{}-{}", self.revision, self.number).into_bytes()
    }

    fn keys(&self, prefix: &[u8]) -> Keys {
        let state = [prefix, &self.suffix()].concat();
        Keys {
            time: [state.as_slice(), b"/processedTime"].concat(),
            height: [state.as_slice(), b"/processedHeight"].concat(),
            index: [
                prefix,
                INDEX,
                &self.revision.to_be_bytes(),
                &self.number.to_be_bytes(),
            ]
            .concat(),
            state,
        }
    }
}

fn prune(
    store: &impl OrderedStore,
    changes: &mut Changes,
    prefix: &[u8],
    now: Time,
    period: i64,
) -> Result<()> {
    // ibc-go prunes at most the oldest entry on a successful update.
    // The bare prefix is not a stored key. Its immediate right neighbor
    // proves which entry is first, including when reading over RPC.
    let start = [prefix, INDEX].concat();
    let first = store
        .neighbors(STORE, &start)?
        .right
        .context("missing consensus state index")?;
    let raw = first
        .key
        .strip_prefix(start.as_slice())
        .context("empty consensus state index")?;
    ensure!(raw.len() == 16, "invalid consensus state index");
    let oldest = Height {
        revision: u64::from_be_bytes(raw[..8].try_into()?),
        number: u64::from_be_bytes(raw[8..].try_into()?),
    };
    ensure!(
        first.value == oldest.suffix(),
        "consensus index value mismatch"
    );
    let keys = oldest.keys(prefix);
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
    let prefix = format!("clients/{}/", update.id).into_bytes();
    let client_key = [prefix.as_slice(), b"clientState"].concat();
    let mut wrapper: Any = decode(&read(store, STORE, &client_key)?)?;
    ensure!(wrapper.type_url == CLIENT, "wrong client state type");
    let mut client: Client = decode(&wrapper.value)?;
    let latest = Consensus::load(store, &client.latest.keys(&prefix).state)?;
    let packet = ClientHeader::decode(update.message.value.as_slice())?;
    let header = verify(&client, &latest, &packet, host.time)?;
    let height = Height {
        revision: client.latest.revision,
        number: u64::try_from(header.height)?,
    };
    ensure!(
        height.number > client.latest.number,
        "non-advancing IBC update"
    );
    let keys = height.keys(&prefix);
    ensure!(
        store.get(STORE, &keys.state)?.is_none(),
        "consensus state already present"
    );
    prune(
        store,
        changes,
        &prefix,
        host.time,
        nanos(&client.trusting_period)?,
    )?;

    client.latest = height;
    wrapper.value = client.encode_to_vec();
    changes.set(STORE, client_key, wrapper.encode_to_vec());
    let state = Consensus {
        time: Timestamp {
            seconds: header.time.seconds,
            nanos: header.time.nanos,
        },
        root: header.app_hash,
        next_validators_hash: header.next_validators_hash,
    };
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
    changes.set(STORE, keys.index, height.suffix());
    Ok(Vec::new())
}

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
            revision: 0,
            number: 1000,
        };
        let b = Height {
            revision: 1,
            number: 1,
        };
        assert!(a.keys(b"p").index < b.keys(b"p").index);
        assert_eq!(b.keys(b"p").state, b"pconsensusStates/1-1");
        Ok(())
    }
}
