//! Verify the forwarding memo with the signed input and committed packet.
//! The rate limiter sees the original memo, including the local callback.

use super::*;
use crate::replay::{recorded::Recording, tx};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State as VerifiedState;
use serde_json::Value;

#[test]
fn axelar_callback_keeps_the_remote_packet_commitment() -> Result<()> {
    check_packet(
        include_str!("../../../../../osmosis-verify/tests/fixtures/axelar-79256180.json"),
        79_256_180,
        "5A7A0F61185723C9A965323E734C26BC36BD225AC3009DE62263E12980F9ED6F",
        1_744_668,
    )
}

#[test]
fn axelar_callback_after_three_swaps_preserves_large_forwarding_memo() -> Result<()> {
    check_packet(
        include_str!("../../../../../osmosis-verify/tests/fixtures/axelar-79257820.json"),
        79_257_820,
        "761C5D62CB167FC98AE681655CD5FBD188E56025C928581DBD2520431BD1953A",
        1_744_669,
    )
}

fn check_packet(fixture: &str, height: i64, hash: &str, sequence: u64) -> Result<()> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let anchor = hex::decode(hash)?;
    let mut follower = Follower::new(&rpc, height, &anchor, Config::default())?;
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
    let transfer = request["multicall"]["calls"]
        .as_array()
        .and_then(|calls| calls.last())
        .context("expected a transfer call")?;
    let send = &transfer["msg"]["stargate"]["value"];
    let text = |v: &Value| {
        v.as_str()
            .map(str::to_owned)
            .context("missing packet field")
    };
    let memo = text(&send["memo"])?;
    let receiver = text(&send["receiver"])?;
    let hook = local_callback(&receiver, &memo)?.context("expected a local callback")?;
    assert_eq!(hook.ibc_callback, call.contract);
    let remote = hook.remote_memo()?;
    let data = Data {
        denom: "transfer/channel-208/uusdc".into(),
        amount: &text(&send["token"]["amount"])?,
        sender: &call.contract,
        receiver: &receiver,
        memo: &memo,
    };
    let packet = Packet {
        sequence,
        source_port: PORT.to_owned(),
        source_channel: text(&send["source_channel"])?,
        destination_port: PORT.to_owned(),
        destination_channel: "channel-3".to_owned(),
        data: data.commitment_bytes(Some(&remote)),
        timeout_height: None,
        timeout_timestamp: send["timeout_timestamp"]
            .as_u64()
            .context("missing timeout")?,
    };
    let after = VerifiedState::new(&rpc, &next);
    let key = host::packet_commitment_key(PORT, &packet.source_channel, packet.sequence);
    assert_eq!(read(&after, STORE, &key)?, packet_commitment(&packet));
    let callback = read(&after, HOOKS, format!("channel-208::{sequence}").as_bytes())?;
    assert_eq!(callback, call.contract.as_bytes());
    Ok(())
}
