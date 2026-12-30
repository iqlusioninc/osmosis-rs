//! A local callback and a second swap on Terra, from height 79,292,834.

use super::*;
use crate::replay::{recorded::Recording, tx};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn wasm_callback_matches_the_remote_packet_commitment() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/wasm-callback-79292833.json"
    ))?);
    let hash = hex::decode("DC5D1D567E8B1B6CB2D454758B5A3E7DD50C8AB368B9FE547BA1792CF4EE25DE")?;
    let mut follower = Follower::new(&rpc, 79_292_833, &hash, Config::default())?;
    let now = Time::from_unix(1_798_413_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let admitted = tx::authenticate_at(&parent, block.block(), 1, &mut Changes::default(), None)?;
    let call: tx::amino::Execute = decode(&admitted.tx.messages[0].value)?;
    let request: serde_json::Value = serde_json::from_slice(&call.msg)?;
    let swap = &request["swap_and_action"];
    let info = &swap["post_swap_action"]["ibc_transfer"]["ibc_info"];
    let receiver = info["receiver"].as_str().context("receiver")?;
    let channel = info["source_channel"].as_str().context("source channel")?;
    let remote = info["memo"].as_str().context("remote memo")?;

    // The IBC adapter inserts its address before calling x/transfer.
    // Reconstruct its input from the signed swap and stored callback.
    let after = State::new(&rpc, &next);
    let callback = read(&after, HOOKS, format!("{channel}::140318").as_bytes())?;
    let sender = std::str::from_utf8(&callback)?;
    bank::address(sender)?;
    let memo = format!(
        r#"{{"ibc_callback":"{sender}",{}"#,
        remote.strip_prefix('{').context("expected object")?
    );
    let hook = local_callback(receiver, &memo)?.context("missing local callback")?;
    assert_eq!(hook.ibc_callback, sender);
    let forwarded = hook.remote_memo()?;
    assert_ne!(forwarded, remote);
    let data = Data {
        denom: "transfer/channel-251/uluna".into(),
        amount: "282489614",
        sender,
        receiver,
        memo: &memo,
    };
    let packet = Packet {
        sequence: 140_318,
        source_port: PORT.into(),
        source_channel: channel.into(),
        destination_port: PORT.into(),
        destination_channel: "channel-1".into(),
        data: data.commitment_bytes(Some(&forwarded)),
        timeout_height: None,
        timeout_timestamp: swap["timeout_timestamp"].as_u64().context("timeout")?,
    };
    let key = host::packet_commitment_key(PORT, channel, packet.sequence);
    assert_eq!(read(&after, STORE, &key)?, packet_commitment(&packet));
    Ok(())
}

#[test]
fn wasm_callback_preserves_nested_keys_and_requires_the_destination() -> Result<()> {
    let memo = r#"{"wasm":{"msg":{"execute":{"ibc_callback":"remote","timeout":1798412785819000000}},"contract":"there"},"ibc_callback":"local"}"#;
    let hook = local_callback("there", memo)?.context("missing hook")?;
    assert_eq!(hook.ibc_callback, "local");
    assert_eq!(
        hook.remote_memo()?,
        r#"{"wasm":{"contract":"there","msg":{"execute":{"ibc_callback":"remote","timeout":1798412785819000000}}}}"#
    );
    assert!(local_callback("elsewhere", memo).is_err());
    for route in [
        r#"{"contract":"there","msg":null}"#,
        r#"{"contract":"there","msg":{},"extra":{}}"#,
        r#"{"contract":"there","contract":"there"}"#,
        r#"{"contract":"there","msg":{}},"forward":{}"#,
    ] {
        let memo = format!(r#"{{"ibc_callback":"local","wasm":{route}}}"#);
        assert!(local_callback("there", &memo).is_err());
    }
    Ok(())
}
