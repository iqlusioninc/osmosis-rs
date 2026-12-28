//! Verify the forwarding memo with the signed input and committed packet.
//! The rate limiter sees the original memo, including the local callback.

use super::*;
use crate::replay::{recorded::Recording, tx};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State as VerifiedState;

#[test]
fn axelar_callback_keeps_the_remote_packet_commitment() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/axelar-79256180.json"
    ))?);
    let anchor = hex::decode("5A7A0F61185723C9A965323E734C26BC36BD225AC3009DE62263E12980F9ED6F")?;
    let mut follower = Follower::new(&rpc, 79_256_180, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_388_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = VerifiedState::new(&rpc, &block);
    let [raw] = block.block().data.txs.as_slice() else {
        bail!("expected a single contract call")
    };
    let tx = tx::authenticate(
        &parent,
        &block.block().header,
        &raw.0,
        1,
        &mut Changes::default(),
    )?;
    let call: tx::amino::Execute = decode(&tx.messages[0].value)?;
    let request: Value = serde_json::from_slice(&call.msg)?;
    let send = &request["multicall"]["calls"][1]["msg"]["stargate"]["value"];
    let text = |v: &Value| {
        v.as_str()
            .map(str::to_owned)
            .context("missing packet field")
    };
    let memo = text(&send["memo"])?;
    let hook = local_callback(&memo)?.context("expected a local callback")?;
    assert_eq!(hook.ibc_callback, call.contract);
    let remote = hook.remote_memo()?;
    let data = Data {
        denom: "transfer/channel-208/uusdc".into(),
        amount: &text(&send["token"]["amount"])?,
        sender: &call.contract,
        receiver: &text(&send["receiver"])?,
        memo: &remote,
    };
    let packet = Packet {
        sequence: 1_744_668,
        source_port: PORT.to_owned(),
        source_channel: text(&send["source_channel"])?,
        destination_port: PORT.to_owned(),
        destination_channel: "channel-3".to_owned(),
        data: serde_json::to_vec(&data)?,
        timeout_height: None,
        timeout_timestamp: send["timeout_timestamp"]
            .as_u64()
            .context("missing timeout")?,
    };
    let after = VerifiedState::new(&rpc, &next);
    let key = host::packet_commitment_key(PORT, &packet.source_channel, packet.sequence);
    assert_eq!(read(&after, STORE, &key)?, packet::commit_packet(&packet));
    let callback = read(&after, HOOKS, b"channel-208::1744668")?;
    assert_eq!(callback, call.contract.as_bytes());
    Ok(())
}
