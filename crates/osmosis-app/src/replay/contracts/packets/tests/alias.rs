//! The alias keeper runs before rate limiting, forwarding and transfer hooks.

use super::*;
use crate::replay::recorded::Recording;
use cosmos_sdk_ibc::host;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn returning_wbtc_with_forward_memo_writes_the_proven_error_ack() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../../osmosis-verify/tests/fixtures/denom-alias-79266736.json"
    ))?);
    let checkpoint =
        hex::decode("B1277EE6DD68ECFC9815A648E37118DE24C3EC9AC36B9B5B192205FB46B25817")?;
    let mut follower = Follower::for_replay(&rpc, 79_266_736, &checkpoint, Config::default())?;
    let now = Time::from_unix(1_798_400_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let state = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let [bytes] = block.block().data.txs.as_slice() else {
        bail!("expected one relay");
    };
    let tx: TxRaw = decode(&bytes.0)?;
    let body: TxBody = decode(&tx.body_bytes)?;
    let entry = body.messages.get(1).context("missing receipt")?;
    assert_eq!(entry.type_url, relay::RECV);
    let packet = decode::<MsgRecvPacket>(&entry.value)?
        .packet
        .context("packet")?;
    let channel = &packet.destination_channel;
    let receipt = host::packet_receipt_key("transfer", channel, packet.sequence);
    let key = host::packet_acknowledgement_key("transfer", channel, packet.sequence);
    assert!(state.get("ibc", &receipt)?.is_none());
    assert!(state.get("ibc", &key)?.is_none());
    assert_eq!(after.get("ibc", &receipt)?, Some(vec![1]));

    // Only the application cache is under test. The signed block already
    // contains the channel receipt and the PFM memo is in the packet.
    let header = &block.block().header;
    let dir = tempfile::tempdir()?;
    let mut vm = crate::wasm::Runtime::new(dir.path(), header)?;
    let mut cache = ReceiveCache::default();
    let mut dispatcher = Dispatch::new(
        &state,
        &mut cache.changes,
        &mut vm,
        0,
        header,
        &mut cache.touched,
    );
    let ack = dispatcher.receive_transfer(&packet)?;
    let mut writes = Changes::default();
    let mut touched = swaps::Activity::default();
    cache.finish(ack, &packet, &mut writes, &mut touched);
    assert_eq!(writes.iter().count(), 1);
    assert!(touched.prices.is_empty());
    assert!(touched.swaps.is_empty());
    let expected = after
        .get("ibc", &key)?
        .context("missing acknowledgement proof")?;
    assert_eq!(writes.get(&state, "ibc", &key)?, Some(expected));
    let data: Transfer = serde_json::from_slice(&packet.data)?;
    let denom = data
        .denom
        .strip_prefix("transfer/channel-1/")
        .context("returning voucher")?;
    let escrow = transfer::total_escrow_for_denom_key(denom);
    assert!(state.get("transfer", &escrow)?.is_none());
    assert!(after.get("transfer", &escrow)?.is_none());
    Ok(())
}
