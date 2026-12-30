//! Synthetic first and repeat receipts against the same transfer cache.

use super::*;
use crate::replay::recorded::Empty;
use celestia_proto::cosmos::bank::v1beta1::Metadata;
use celestia_proto::ibc::applications::transfer::v1::DenomTrace;
use cosmos_sdk_store::bank as keys;

fn receipt() -> Result<(Transfer, Packet)> {
    let data = Transfer {
        denom: "factory/alice/vault/share".into(),
        amount: "7".into(),
        sender: "sender".into(),
        receiver: bech32::encode("osmo", [7u8; 20].to_base32(), Variant::Bech32)?,
        memo: String::new(),
    };
    let packet = Packet {
        source_port: transfer::PORT_ID.into(),
        source_channel: "channel-2".into(),
        destination_port: transfer::PORT_ID.into(),
        destination_channel: "channel-4".into(),
        ..Packet::default()
    };
    Ok((data, packet))
}

#[test]
fn first_receipt_registers_missing_records_and_preserves_overrides() -> Result<()> {
    let (data, packet) = receipt()?;
    let path = "transfer/channel-4";
    let hash = transfer::denom_trace_hash(path, &data.denom);
    let key = crate::IBC_HOST.denom_key(&hash);
    let denom = transfer::ibc_denom(path, &data.denom);
    let meta = keys::denom_key(keys::DENOM_METADATA, denom.as_bytes());
    let trace = DenomTrace {
        path: path.into(),
        base_denom: data.denom.clone(),
    };
    let custom = Metadata {
        base: denom.clone(),
        name: "Keep this name".into(),
        ..Metadata::default()
    };
    for seen in [false, true] {
        for named in [false, true] {
            let mut previous = Changes::default();
            if seen {
                previous.set(transfer::PORT_ID, key.clone(), trace.encode_to_vec());
            }
            if named {
                previous.set("bank", meta.clone(), custom.encode_to_vec());
            }
            let before = previous.overlay(&Empty);
            let (minted, delta) = data.receive_tokens(&before, &packet)?;
            assert_eq!(minted, denom);
            assert_eq!(
                delta
                    .iter()
                    .any(|(s, k, _)| s == transfer::PORT_ID && k == key),
                !seen
            );
            assert_eq!(
                delta.iter().any(|(s, k, _)| s == "bank" && k == meta),
                !named
            );
            let after = delta.overlay(&before);
            assert_eq!(
                after.get(transfer::PORT_ID, &key)?,
                Some(trace.encode_to_vec())
            );
            let entry: Metadata = decode(&after.get("bank", &meta)?.context("missing metadata")?)?;
            if named {
                assert_eq!(entry, custom);
            } else {
                assert_eq!(entry.base, denom);
                assert_eq!(entry.display, format!("{path}/{}", data.denom));
                assert_eq!(entry.denom_units.len(), 1);
                assert_eq!(entry.denom_units[0].denom, data.denom);
                assert_eq!(entry.symbol, "FACTORY/ALICE/VAULT/SHARE");
            }
            let (_, again) = data.receive_tokens(&after, &packet)?;
            assert!(
                !again
                    .iter()
                    .any(|(s, k, _)| s == transfer::PORT_ID || (s == "bank" && k == meta))
            );
            let final_state = again.overlay(&after);
            assert_eq!(
                bank::balance(&final_state, &data.receiver, &denom)?.to_string(),
                "14"
            );
            assert_eq!(bank::supply(&final_state, &denom)?.to_string(), "14");
        }
    }
    Ok(())
}

#[test]
fn existing_conflicting_trace_still_stops_replay() -> Result<()> {
    let (data, packet) = receipt()?;
    let hash = transfer::denom_trace_hash("transfer/channel-4", &data.denom);
    let mut previous = Changes::default();
    previous.set(
        transfer::PORT_ID,
        crate::IBC_HOST.denom_key(&hash),
        DenomTrace::default().encode_to_vec(),
    );
    assert!(
        data.receive_tokens(&previous.overlay(&Empty), &packet)
            .is_err()
    );
    Ok(())
}

// The bank checks the registered address even when there is no account
// record. A missing module account must not cause a normal user allocation.
#[test]
fn credit_honors_module_policy_before_recipient_creation() -> Result<()> {
    let (mut data, packet) = receipt()?;
    let module = |name| bech32::encode("osmo", bank::module(name).to_base32(), Variant::Bech32);
    data.receiver = module("transfer")?;
    let blocked = data.receive_tokens(&Empty, &packet);
    assert!(blocked.is_err_and(|e| e.to_string().contains("blocked transfer recipient")));

    // This module is explicitly allowed by the v33 bank. The transfer
    // keeper must not use the stricter token factory module list here.
    data.receiver = module("protorev")?;
    let (denom, changes) = data.receive_tokens(&Empty, &packet)?;
    let updated = changes.overlay(&Empty);
    assert_eq!(
        bank::balance(&updated, &data.receiver, &denom)?.to_string(),
        "7"
    );

    data.receiver = module("mint")?;
    data.denom = "transfer/channel-2/uosmo".into();
    let returning = data.receive_tokens(&Empty, &packet);
    assert!(returning.is_err_and(|e| e.to_string().contains("blocked transfer recipient")));
    Ok(())
}
