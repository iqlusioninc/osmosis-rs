//! Osmosis v33's outer transfer middleware and innermost send wrapper.
//! These are application denominations, independent of the ibc-go release.

use anyhow::{Result, ensure};
use celestia_proto::ibc::core::channel::v1::Packet;
use cosmos_sdk_ibc::forward::forward_field;
use osmosis_state::Store;

const MAINNET: &str = "osmosis-1";
const WBTC: &str = "factory/osmo1z0qrq605sjgcqpylfl4aa6s90x738j7m58wyatt0tdzflg2ha26q67k743/wbtc";
const ALL_BTC: &str =
    "factory/osmo1z6r6qdknhgsc0zeracktgpcxf43j6sekq07nw8sxduc9lg0qjjlqfu25e3/alloyed/allBTC";

fn active(store: &impl Store, chain: &str) -> Result<bool> {
    Ok(chain == MAINNET && super::transfer::total_escrow(store, WBTC)?.is_zero())
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::replay) enum Receive {
    Deliver,
    Rewritten,
    ForwardDisabled,
}

// The channel keeper has verified the original packet. Only the transfer
// stack sees the rewritten path. Preserve a remaining trace verbatim.
pub(in crate::replay) fn receive(
    store: &impl Store,
    chain: &str,
    packet: &Packet,
    denom: &mut String,
    memo: &str,
) -> Result<Receive> {
    let prefix = format!("{}/{}/", packet.source_port, packet.source_channel);
    if denom.strip_prefix(&prefix) != Some(WBTC) || !active(store, chain)? {
        return Ok(Receive::Deliver);
    }
    // hasForwardMemo checks presence of a non-null JSON field, before
    // the forwarding middleware decodes or validates the route.
    if let Ok(root) = cosmos_sdk_json::decode::parse(memo.as_bytes())
        && forward_field(&root).is_some()
    {
        return Ok(Receive::ForwardDisabled);
    }
    *denom = prefix + ALL_BTC;
    Ok(Receive::Rewritten)
}

// An error acknowledgement for a pre-conversion send refunds from the
// converted escrow. Other denominations do not require an escrow proof.
pub(in crate::replay) fn rewrite_refund(
    store: &impl Store,
    chain: &str,
    denom: &mut String,
) -> Result<()> {
    if denom == WBTC && active(store, chain)? {
        *denom = ALL_BTC.to_owned();
    }
    Ok(())
}

#[derive(Debug)]
pub(in crate::replay) struct OutboundDisabled;

impl std::fmt::Display for OutboundDisabled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("outbound IBC transfer disabled")
    }
}

impl std::error::Error for OutboundDisabled {}

// SendPacket blocks the native denomination independently of conversion.
pub(super) fn check_send(chain: &str, path: &str) -> Result<()> {
    ensure!(chain != MAINNET || path != WBTC, OutboundDisabled);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context as _, bail};
    use celestia_proto::cosmos::base::v1beta1::IntProto;
    use cosmos_sdk_ibc::transfer;
    use prost::Message as _;

    struct Escrow(Option<u64>);
    impl Store for Escrow {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            let Some(held) = self.0 else {
                bail!("missing WBTC escrow proof")
            };
            assert_eq!(store, transfer::PORT_ID);
            assert_eq!(key, transfer::total_escrow_for_denom_key(WBTC));
            Ok((held != 0).then(|| {
                IntProto {
                    int: held.to_string(),
                }
                .encode_to_vec()
            }))
        }
    }

    fn returning() -> Packet {
        Packet {
            source_port: "transfer".into(),
            source_channel: "channel-1".into(),
            ..Packet::default()
        }
    }

    #[test]
    fn alias_decision_matches_the_forwarding_map() -> Result<()> {
        let deep = format!(r#"{{"forward":{}1{}}}"#, "[".repeat(180), "]".repeat(180));
        for (memo, disabled) in [
            (r#"{"Forward":{}}"#, false),
            (r#"{"forward":true,"forward":null}"#, false),
            (r#"{"forward":null,"\u0066orward":false}"#, true),
            (r#"{"forward":{},"other":1e400,"other":0}"#, false),
            (r#"{"forward":{"next":[null]}}"#, true),
            (r#"{"forward":1} null"#, false),
            (deep.as_str(), true),
        ] {
            let original = format!("transfer/channel-1/{WBTC}");
            let mut denom = original.clone();
            let decision = receive(&Escrow(Some(0)), MAINNET, &returning(), &mut denom, memo)?;
            if disabled {
                assert_eq!(decision, Receive::ForwardDisabled, "{memo}");
                assert_eq!(denom, original);
            } else {
                assert_eq!(decision, Receive::Rewritten, "{memo}");
                assert_eq!(denom, format!("transfer/channel-1/{ALL_BTC}"));
            }
        }
        Ok(())
    }

    #[test]
    fn only_the_exact_return_path_requires_converted_escrow() -> Result<()> {
        let packet = returning();
        let prefix = "transfer/channel-1/";
        let original = format!("{prefix}{WBTC}");
        let expected = format!("{prefix}{ALL_BTC}");
        for memo in ["", "plain", r#"{"forward":null}"#, r#"{"other":1}"#] {
            let mut denom = original.clone();
            assert_eq!(
                receive(&Escrow(Some(0)), MAINNET, &packet, &mut denom, memo)?,
                Receive::Rewritten
            );
            assert_eq!(denom, expected);
        }
        let forward = r#"{"forward":false}"#;
        let mut denom = original.clone();
        assert!(receive(&Escrow(None), MAINNET, &packet, &mut denom, forward).is_err());
        for (chain, balance) in [("other", None), (MAINNET, Some(1))] {
            assert_eq!(
                receive(&Escrow(balance), chain, &packet, &mut denom, forward)?,
                Receive::Deliver
            );
            assert_eq!(denom, original);
        }
        assert_eq!(
            receive(&Escrow(Some(0)), MAINNET, &packet, &mut denom, forward)?,
            Receive::ForwardDisabled
        );
        assert_eq!(denom, original);
        for mut path in [
            format!("{prefix}{original}"),
            format!("{prefix}{WBTC}1"),
            WBTC.to_owned(),
            expected,
        ] {
            let before = path.clone();
            assert_eq!(
                receive(&Escrow(None), MAINNET, &packet, &mut path, forward)?,
                Receive::Deliver
            );
            assert_eq!(path, before);
        }
        Ok(())
    }

    #[test]
    fn outbound_guard_and_old_packet_refunds_have_different_activation_rules() -> Result<()> {
        let failure = check_send(MAINNET, WBTC)
            .err()
            .context("native WBTC must be blocked")?;
        assert_eq!(crate::replay::contracts::rejection_code(&failure), Some(1));
        check_send(MAINNET, ALL_BTC)?;
        check_send(MAINNET, &format!("transfer/channel-1/{WBTC}"))?;
        check_send("other", WBTC)?;
        for (chain, balance, expected) in [
            ("other", None, WBTC),
            (MAINNET, Some(1), WBTC),
            (MAINNET, Some(0), ALL_BTC),
        ] {
            let mut denom = WBTC.to_owned();
            rewrite_refund(&Escrow(balance), chain, &mut denom)?;
            assert_eq!(denom, expected);
        }
        Ok(())
    }
}
