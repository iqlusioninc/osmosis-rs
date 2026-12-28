//! A returning voucher with one hop still present in its local trace.
use super::*;
use crate::replay::recorded::Recording;
use celestia_proto::cosmos::base::v1beta1::IntProto;
use cosmos_sdk_store::{bank as keys, length_prefixed};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn unescrow_retains_the_local_trace_and_preserves_supply() -> Result<()> {
    verify(
        include_str!("../../../../../../osmosis-verify/tests/fixtures/unescrow-79258156.json"),
        79_258_156,
        "0A3DD7F725F9E3F88762436BF8D3E774EF10356213F8CCA14DBDDA0A2A6227B4",
        0,
        "ibc/41999DF04D9441DAC0DF5D8291DF4333FBCBA810FFD63FDCE34FDF41EF37B6F7",
        "14772498753213198",
    )
}

#[test]
fn unescrow_restores_the_native_factory_token_without_minting() -> Result<()> {
    verify(
        include_str!("../../../../../../osmosis-verify/tests/fixtures/unescrow-79258667.json"),
        79_258_667,
        "FEEEAB716DAB2F23D20BC9D904CBF6560CBE234B0D702E4AA42FE99FB54933D8",
        1,
        "factory/osmo1f5vfcph2dvfeqcqkhetwv75fda69z7e5c2dldm3kvgj23crkv6wqcn47a0/umilkTIA",
        "1403646401601",
    )
}

fn verify(
    fixture: &str,
    height: i64,
    hash: &str,
    index: usize,
    expected: &str,
    supply: &str,
) -> Result<()> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let anchor = hex::decode(hash)?;
    let mut follower = Follower::new(&rpc, height, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_383_660, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let state = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let raw = block.block().data.txs.get(index).context("missing relay")?;
    let tx = TxRaw::decode(raw.0.as_slice())?;
    let body = TxBody::decode(tx.body_bytes.as_slice())?;
    let entry = body.messages.get(1).context("missing receipt")?;
    assert_eq!(entry.type_url, relay::RECV);
    let packet = decode::<MsgRecvPacket>(&entry.value)?
        .packet
        .context("packet")?;
    let data: Transfer = serde_json::from_slice(&packet.data)?;
    let (denom, mut writes) = data.receive_tokens(&state, &packet)?;
    assert_eq!(denom, expected);
    // Use the same proven escrow and recipient for a simulated refund.
    // A refund's packet keeps the local path and names our channel as
    // the source. Its credit must equal the returning packet's credit.
    let source = (
        packet.destination_port.as_str(),
        packet.destination_channel.as_str(),
    );
    let local = cosmos_sdk_ibc::IbcGo::V8.receive_denom(
        (&packet.source_port, &packet.source_channel),
        source,
        &data.denom,
    );
    let sent = Transfer {
        sender: data.receiver.clone(),
        receiver: data.sender.clone(),
        denom: transfer::full_denom_path(&local.path, &local.base),
        amount: data.amount.clone(),
        memo: String::new(),
    };
    let (restored, refund) = sent.refund_tokens(&state, source)?;
    assert_eq!(restored, denom);
    assert!(writes.iter().eq(refund.iter()));
    relay::write_ack(&mut writes, &packet, relay::SUCCESS);
    let owner = bank::address(&data.receiver)?;
    let escrow = transfer::escrow_address("transfer", &packet.destination_channel);
    let indexes = [
        keys::reverse_key(&length_prefixed(&owner)?, denom.as_bytes()),
        keys::reverse_key(&length_prefixed(&escrow)?, denom.as_bytes()),
    ];
    assert_eq!(writes.iter().count(), 6);
    for (store, key, value) in writes.iter() {
        // IAVL proofs do not authenticate empty reverse index values.
        if store == "bank" && indexes.iter().any(|k| k.as_slice() == key) {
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
    assert_eq!(
        bank::balance(&after, &data.receiver, &denom)?.to_string(),
        data.amount
    );
    assert_eq!(bank::supply(&state, &denom)?, bank::supply(&after, &denom)?);
    assert_eq!(bank::supply(&after, &denom)?.to_string(), supply);

    if denom.starts_with("factory/") {
        let mut hook = Changes::default();
        hook.set(
            "tokenfactory",
            cosmos_sdk_store::tokenfactory::before_send_hook_key(&denom),
            vec![1],
        );
        let err = data
            .receive_tokens(&hook.overlay(&state), &packet)
            .err()
            .context("ignored hook")?;
        assert!(err.to_string().contains("hook"), "{err:#}");
    }

    let key = transfer::total_escrow_for_denom_key(&denom);
    let mut total = Changes::default();
    total.set(
        "transfer",
        key.clone(),
        IntProto { int: "1".into() }.encode_to_vec(),
    );
    assert!(
        data.receive_tokens(&total.overlay(&state), &packet)
            .is_err()
    );
    total.set(
        "transfer",
        key.clone(),
        IntProto {
            int: data.amount.clone(),
        }
        .encode_to_vec(),
    );
    let (_, final_return) = data.receive_tokens(&total.overlay(&state), &packet)?;
    assert!(final_return.get(&state, "transfer", &key)?.is_none());
    Ok(())
}
