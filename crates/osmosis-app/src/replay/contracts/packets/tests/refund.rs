//! Channel 216 returned an error without requesting a local callback.
//! The rate limiter releases the reservation and ICS-20 pays the sender.

use super::*;
use crate::replay::recorded::Recording;
use cosmwasm_std::ContractResult;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn ordinary_refund_restores_the_sender_and_releases_the_channel_quota() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../../osmosis-verify/tests/fixtures/packet-refund-79267176.json"
    ))?);
    let checkpoint =
        hex::decode("6EB5FF6C3DEBC4BB0B0E38C8F3A9ADF7E6787D4D787D4D82F51B21B4A9B96744")?;
    let mut follower = Follower::for_replay(&rpc, 79_267_176, &checkpoint, Config::default())?;
    let now = Time::from_unix(1_798_400_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let state = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let tx: TxRaw = decode(&block.block().data.txs[1].0)?;
    let body: TxBody = decode(&tx.body_bytes)?;
    assert_eq!(body.messages[1].type_url, relay::ACK);
    let ack: MsgAcknowledgement = decode(&body.messages[1].value)?;
    assert!(success_ack(&ack.acknowledgement)?.is_none());
    let packet = ack.packet.context("packet")?;
    let data: Transfer = serde_json::from_slice(&packet.data)?;
    let undo: Value = serde_json::from_slice(&Limit::UndoSend.message(&packet, &data)?)?;
    let sent = &undo["undo_send"]["packet"];
    assert_eq!(sent["sequence"], 112264);
    assert_eq!(sent["source_channel"], "channel-216");
    assert_eq!(sent["destination_channel"], "channel-13");
    assert_eq!(sent["data"], serde_json::from_slice::<Value>(&packet.data)?);
    assert_eq!(sent["timeout_timestamp"], packet.timeout_timestamp);

    let contract: String =
        serde_json::from_slice(&read(&state, "params", b"rate-limited-ibc/contract")?)?;
    let key = [
        vec![3],
        bank::address(&contract)?,
        b"\x00\x04flow\x00\x03anyuosmo".to_vec(),
    ]
    .concat();
    let outflows = |store: &dyn Store| -> Result<Vec<u64>> {
        let entries: Vec<Value> =
            serde_json::from_slice(&store.get("wasm", &key)?.context("rate limits")?)?;
        entries
            .iter()
            .map(|e| Ok(e["flow"]["outflow"].as_str().context("quota")?.parse()?))
            .collect()
    };
    let mut released = outflows(&state)?;
    assert_eq!(released.len(), 4);
    for amount in &mut released {
        *amount -= 1_000_000;
    }
    assert_eq!(outflows(&after)?, released);

    let (denom, refund) =
        data.refund_tokens(&state, (&packet.source_port, &packet.source_channel))?;
    assert_eq!(denom, "uosmo");
    assert_eq!(refund.iter().count(), 5);
    for (store, key, value) in refund.iter() {
        if store == "bank" && key.starts_with(&[3]) {
            // The reverse index is present and empty for each nonzero balance.
            assert_eq!(value, Some([].as_slice()));
        } else {
            assert_eq!(
                value,
                after.get(store, key)?.as_deref(),
                "{store}/{}",
                hex::encode(key)
            );
        }
    }
    Ok(())
}

#[test]
fn only_undo_ignores_an_explicit_limiter_rejection() {
    let rejected = || ContractResult::Err("unknown reservation".into());
    assert!(Limit::UndoSend.check(rejected()).is_ok());
    assert!(Limit::Receive.check(rejected()).is_err());
    assert!(
        Limit::UndoSend
            .check(ContractResult::Err(String::new()))
            .is_err()
    );
}
