//! Authenticate unordered ICS-20 packets against a local Tendermint
//! client. Only open channels with zero connection delay are supported.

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
pub(in crate::replay) const SUCCESS: &[u8] = br#"{"result":"AQ=="}"#;

enum Evidence<'a> {
    Packet(&'a [u8]),
    Acknowledgement { proof: &'a [u8], data: &'a [u8] },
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
    ensure!(
        connection.delay_period == 0,
        "delayed IBC connection unsupported"
    );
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
