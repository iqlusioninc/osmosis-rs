//! Authenticate unordered ICS-20 packets against a local Tendermint
//! client. Check the connection delay before verifying the proof.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::ibc::core::{
    channel::v1::{MsgAcknowledgement, MsgRecvPacket, Packet},
    client::v1::Height,
};
use cosmos_sdk_ibc::{host, packet};
use cosmos_sdk_proofs::verify_ibc_membership;
use ctypes::Header;
use osmosis_state::{Changes, Store};

use super::active_client;
use super::transfer::{HOOKS, PORT, endpoint};
use super::{Consensus, STORE, packet_commitment, read, wire_height};

pub(in crate::replay) const RECV: &str = "/ibc.core.channel.v1.MsgRecvPacket";
pub(in crate::replay) const ACK: &str = "/ibc.core.channel.v1.MsgAcknowledgement";
pub(in crate::replay) use cosmos_sdk_ibc::acknowledgement::SUCCESS;

/// Borrow a wire packet for keeper events and packet-forward records.
/// Channel ordering and connection are supplied only for events.
pub(in crate::replay) fn packet_fields(packet: &Packet) -> cosmos_sdk_ibc::events::Packet<'_> {
    cosmos_sdk_ibc::events::Packet {
        sequence: packet.sequence,
        source_port: &packet.source_port,
        source_channel: &packet.source_channel,
        destination_port: &packet.destination_port,
        destination_channel: &packet.destination_channel,
        data: &packet.data,
        timeout_height: wire_height(&packet.timeout_height.unwrap_or_default()),
        timeout_timestamp: packet.timeout_timestamp,
        ordering: "",
        connection: "",
    }
}

enum Evidence<'a> {
    Packet(&'a [u8]),
    Acknowledgement { proof: &'a [u8], data: &'a [u8] },
}

/// Read processing metadata at the same client height as the packet proof.
/// The local revision comes from osmosis-1, independently of that height.
fn verify_delay(
    store: &impl Store,
    header: &Header,
    id: &str,
    proof: &Height,
    nanos: u64,
) -> Result<()> {
    use celestia_proto::ibc::core::connection::v1::Params;
    use cosmos_sdk_ibc::tendermint::{ConsensusKeys, Delay, DelayError};

    if nanos == 0 {
        return Ok(());
    }
    ensure!(header.chain_id == "osmosis-1", "wrong delay host chain");
    let params: Params = super::decode(&read(store, STORE, host::CONNECTION_PARAMS_KEY)?)?;
    let delay = Delay::from_connection(nanos, params.max_expected_time_per_block);
    let keys = ConsensusKeys::new(id, wire_height(proof));
    let now = u64::try_from(header.time.unix_nanos())?;
    delay
        .verify(
            &mut (),
            now,
            |()| {
                let Some(raw) = store.get(STORE, &keys.processed_time())? else {
                    return Ok(None);
                };
                let bytes = raw
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("invalid processed time"))?;
                Ok(Some(u64::from_be_bytes(bytes)))
            },
            |()| {
                let Some(raw) = store.get(STORE, &keys.processed_height())? else {
                    return Ok(None);
                };
                Ok(Some(
                    std::str::from_utf8(&raw)?
                        .parse()
                        .context("invalid processed height")?,
                ))
            },
            |_| super::block_height(header),
        )
        .map_err(|error: DelayError<anyhow::Error>| match error {
            DelayError::Source(error) => error,
            DelayError::MissingTime => anyhow::anyhow!("missing processed time"),
            DelayError::MissingHeight => anyhow::anyhow!("missing processed height"),
            DelayError::Time { current, required } => {
                anyhow::anyhow!("IBC time delay requires {required}, current time {current}")
            }
            DelayError::Height { current, required } => {
                anyhow::anyhow!("IBC block delay requires {required}, current height {current}")
            }
        })
}

fn verify(
    store: &impl Store,
    header: &Header,
    packet: &Packet,
    proof_height: &Height,
    evidence: Evidence<'_>,
) -> Result<()> {
    let timeout = packet.timeout_height.unwrap_or_default();
    super::validate_packet(packet)?;
    // The transfer module owns the local endpoint. The remote end can be
    // an ICS-20 contract, so bind both identifiers to the channel before
    // constructing the proof key from the authenticated counterparty.
    let src = (&packet.source_port, &packet.source_channel);
    let dst = (&packet.destination_port, &packet.destination_channel);
    let ((local_port, local), (remote_port, remote_channel)) = match evidence {
        Evidence::Packet(_) => (dst, src),
        Evidence::Acknowledgement { .. } => (src, dst),
    };
    ensure!(local_port == PORT, "wrong local transfer port");
    let seq = packet.sequence;
    let (remote, connection, _, _) = endpoint(store, local)?;
    ensure!(
        remote.port_id == *remote_port && remote.channel_id == *remote_channel,
        "packet counterparty mismatch"
    );
    let (key, commitment, proof) = match evidence {
        Evidence::Packet(proof) => {
            ensure!(
                header.chain_id == "osmosis-1",
                "wrong packet destination chain"
            );
            let current = super::block_height(header)?;
            ensure!(
                !packet::timeout_elapsed(
                    wire_height(&timeout),
                    packet.timeout_timestamp,
                    current,
                    u64::try_from(header.time.unix_nanos())?
                ),
                "packet timed out"
            );
            (
                host::packet_commitment_key(&remote.port_id, &remote.channel_id, seq),
                packet_commitment(packet),
                proof,
            )
        }
        Evidence::Acknowledgement { proof, data } => (
            host::packet_acknowledgement_key(&remote.port_id, &remote.channel_id, seq),
            packet::commit_acknowledgement(data),
            proof,
        ),
    };
    let prefix = connection
        .counterparty
        .and_then(|cp| cp.prefix)
        .context("missing commitment prefix")?;
    ensure!(
        prefix.key_prefix == STORE.as_bytes(),
        "unexpected IBC prefix"
    );
    let id = &connection.client_id;
    let (client, _) = active_client(store, header.time, id)?;
    ensure!(
        proof_height.revision_height != 0
            && proof_height.revision_number == client.latest.revision_number
            && wire_height(proof_height) <= wire_height(&client.latest),
        "invalid proof height"
    );
    verify_delay(store, header, id, proof_height, connection.delay_period)?;
    let state = Consensus::load(
        store,
        &host::full_consensus_state_key(id, wire_height(proof_height)),
    )?;
    // Consensus decodes the MerkleRoot message into the hash itself.
    ensure!(state.root.len() == 32, "wrong IBC consensus root length");
    verify_ibc_membership(
        &client.specs,
        &state.root,
        &prefix.key_prefix,
        &key,
        &commitment,
        proof,
    )?;
    Ok(())
}

/// Stage only a fresh packet with a verified counterparty commitment.
/// Verify the packet even for a duplicate. Only a fresh receipt lets the
/// caller execute the application and write its response.
pub(in crate::replay) fn receive(
    store: &impl Store,
    header: &Header,
    sender: &str,
    msg: MsgRecvPacket,
    changes: &mut Changes,
) -> Result<Option<Packet>> {
    ensure!(msg.signer == sender, "packet signer mismatch");
    let packet = msg.packet.context("missing received packet")?;
    let height = msg.proof_height.context("missing receipt proof height")?;
    let channel = &packet.destination_channel;
    let receipt = host::packet_receipt_key(PORT, channel, packet.sequence);
    let ack = host::packet_acknowledgement_key(PORT, channel, packet.sequence);
    verify(
        store,
        header,
        &packet,
        &height,
        Evidence::Packet(&msg.proof_commitment),
    )?;
    // v8 verifies the commitment before checking the receipt. A second
    // relayer gets NOOP and cannot trigger transfer or hooks again.
    use cosmos_sdk_ibc::replay::{self, Action, Order, ReceiveError};
    let action = replay::check_packet(PORT, channel, packet.sequence, Order::Unordered, |key| {
        let raw = store.get(STORE, key)?;
        if key == receipt
            && let Some(value) = &raw
        {
            ensure!(value.as_slice() == [1], "invalid packet receipt");
        }
        Ok(raw)
    })
    .map_err(|error| match error {
        ReceiveError::Read(e) => e,
        ReceiveError::PreviousUpgrade => anyhow::anyhow!("packet from previous channel upgrade"),
        ReceiveError::TruncatedSequence => anyhow::anyhow!("truncated receive start sequence"),
        ReceiveError::MissingSequence | ReceiveError::OutOfOrder { .. } => {
            anyhow::anyhow!("ordered receive on unordered channel")
        }
    })?;
    let (key, value) = match action {
        Action::Duplicate => return Ok(None),
        Action::Write { key, value } => (key, value),
        Action::Untracked => anyhow::bail!("missing channel order"),
    };
    ensure!(
        store.get(STORE, &ack)?.is_none(),
        "packet already acknowledged"
    );
    changes.set(STORE, key, value);
    Ok(Some(packet))
}

pub(in crate::replay) fn write_ack(changes: &mut Changes, packet: &Packet, data: &[u8]) {
    let key = host::packet_acknowledgement_key(PORT, &packet.destination_channel, packet.sequence);
    changes.set(STORE, key, packet::commit_acknowledgement(data).to_vec());
}

/// Authenticate both ends before the transfer application interprets the acknowledgement.
/// Refunds and duplicate acknowledgements require separate execution paths.
pub(in crate::replay) fn acknowledge(
    store: &impl Store,
    header: &Header,
    sender: &str,
    msg: MsgAcknowledgement,
    changes: &mut Changes,
) -> Result<(Packet, Option<String>)> {
    ensure!(msg.signer == sender, "acknowledgement signer mismatch");
    ensure!(!msg.acknowledgement.is_empty(), "empty acknowledgement");
    let packet = msg.packet.context("missing acknowledged packet")?;
    let height = msg
        .proof_height
        .context("missing acknowledgement proof height")?;
    let channel = &packet.source_channel;
    let key = host::packet_commitment_key(PORT, channel, packet.sequence);
    ensure!(
        read(store, STORE, &key)? == packet_commitment(&packet),
        "packet commitment mismatch"
    );
    verify(
        store,
        header,
        &packet,
        &height,
        Evidence::Acknowledgement {
            proof: &msg.proof_acked,
            data: &msg.acknowledgement,
        },
    )?;
    let hook = format!("{channel}::{}", packet.sequence).into_bytes();
    let callback = store
        .get(HOOKS, &hook)?
        .map(String::from_utf8)
        .transpose()?;
    changes.remove(STORE, key);
    if callback.is_some() {
        changes.remove(HOOKS, hook);
    }
    Ok((packet, callback))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Endpoint;

    impl Store for Endpoint {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            anyhow::bail!("entered endpoint lookup")
        }
    }

    fn receive_error(packet: &Packet) -> Result<String> {
        Ok(verify(
            &Endpoint,
            &Header::default(),
            packet,
            &Height::default(),
            Evidence::Packet(&[1]),
        )
        .err()
        .context("expected validation or endpoint error")?
        .to_string())
    }

    #[test]
    fn v8_packet_validation_runs_before_the_channel_lookup() -> Result<()> {
        let mut packet = Packet {
            source_port: "transfer".into(),
            source_channel: "channel-7".into(),
            destination_port: "transfer".into(),
            destination_channel: "channel-1".into(),
            sequence: 1,
            data: vec![0; 262_145],
            timeout_height: Some(Height {
                revision_number: 2,
                revision_height: 0,
            }),
            ..Default::default()
        };
        // Both a revision-only timeout and data over 256 KiB are valid in v8.
        assert_eq!(receive_error(&packet)?, "entered endpoint lookup");
        packet.sequence = 0;
        packet.source_port = "bad/port".into();
        assert_eq!(receive_error(&packet)?, "invalid source port ID");
        packet.source_port = "transfer".into();
        assert_eq!(receive_error(&packet)?, "packet sequence cannot be 0");
        packet.sequence = 1;
        packet.timeout_height = None;
        assert!(receive_error(&packet)?.contains("cannot both be 0"));
        Ok(())
    }
}
