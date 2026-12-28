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

use super::transfer::{HOOKS, PORT, active_client, endpoint};
use super::{Consensus, STORE, packet_commitment, read, wire_height};

pub(in crate::replay) const RECV: &str = "/ibc.core.channel.v1.MsgRecvPacket";
pub(in crate::replay) const ACK: &str = "/ibc.core.channel.v1.MsgAcknowledgement";
pub(in crate::replay) use cosmos_sdk_ibc::acknowledgement::SUCCESS;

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
            |_| Ok(super::WireHeight::new(1, u64::try_from(header.height)?)),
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
    ensure!(
        packet.sequence != 0 && !packet.data.is_empty(),
        "invalid packet"
    );
    let timeout = packet.timeout_height.unwrap_or_default();
    ensure!(
        timeout.revision_height > 0 || packet.timeout_timestamp > 0,
        "missing packet timeout"
    );
    let seq = packet.sequence;
    let (remote, connection, _) = endpoint(store, local)?;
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
            let current = Height {
                revision_number: 1,
                revision_height: u64::try_from(header.height)?,
            };
            ensure!(
                !packet::timeout_elapsed(
                    wire_height(&timeout),
                    packet.timeout_timestamp,
                    wire_height(&current),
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
    if let Some(value) = store.get(STORE, &receipt)? {
        ensure!(value == [1], "invalid packet receipt");
        return Ok(None);
    }
    ensure!(
        store.get(STORE, &ack)?.is_none(),
        "packet already acknowledged"
    );
    changes.set(STORE, receipt, vec![1]);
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
