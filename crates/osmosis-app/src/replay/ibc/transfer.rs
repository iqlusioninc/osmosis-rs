//! Outgoing ICS-20 transfers from accounts and contracts. The rate limiter
//! sees the original packet after escrow or burn, before the local hook
//! rewrites the memo. Keep the sender and limiter tied to verified state.

#[cfg(test)]
mod escrow_tests;

use super::limiter::Limit;
use anyhow::{Context as _, Result, bail, ensure};
use celestia_proto::{
    capability::v1::CapabilityOwners,
    ibc::{
        applications::transfer::v1::{DenomTrace, MsgTransfer, Params},
        core::{
            channel::v1::{Channel, Counterparty, Order, Packet, State},
            connection::v1::{ConnectionEnd, State as ConnectionState},
        },
    },
};
use cosmos_sdk_capability as capability;
use cosmos_sdk_coins::escrow;
use cosmos_sdk_ibc::transfer::{SendAction, debit::Operation as DebitOperation};
use cosmos_sdk_ibc::{host, packet, transfer};
use cosmos_sdk_json::decode::{Kind, Value};
use cosmos_sdk_math::Int;
use cosmos_sdk_store::wasmd;
use ctypes::Time;
use osmosis_state::{Changes, Store};
use serde::Serialize;

use super::{STORE, active_client, decode, packet_commitment, read, wire_height};
use crate::{bank, codec::amount, fees::validate_denom};

pub(super) const PORT: &str = transfer::PORT_ID;
pub(super) const HOOKS: &str = "hooks-for-ibc";
const MAX_CAPABILITIES: u64 = 1_024;

struct Callback {
    ibc_callback: String,
    remote: Value,
}

impl Callback {
    fn remote_memo(self) -> Result<String> {
        if matches!(&self.remote.kind, Kind::Object(fields) if fields.is_empty()) {
            return Ok(String::new());
        }
        cosmos_sdk_json::marshal_sorted(&self.remote).map_err(anyhow::Error::msg)
    }
}

fn field<'a>(fields: &'a [(String, Value)], name: &str) -> Option<&'a Kind> {
    fields
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| &value.kind)
}

// The sender does not execute the destination's contract. Recognize the
// two fields consumed by the remote Wasm hook and keep its message opaque.
fn remote_wasm(receiver: &str, envelope: &Value) -> bool {
    let Kind::Object(fields) = &envelope.kind else {
        return false;
    };
    fields.len() == 2
        && matches!(field(fields, "contract"), Some(Kind::String(dest)) if dest == receiver)
        && matches!(field(fields, "msg"), Some(Kind::Object(_)))
}

// Require the five typed Axelar fields and the two fee fields. The
// payload stays a JSON array in the map that Go sends to the next hop.
fn axelar(fields: &[(String, Value)]) -> bool {
    if fields.len() != 5 {
        return false;
    }
    let Some(Kind::Object(fee)) = field(fields, "fee") else {
        return false;
    };
    let Some(Kind::Array(payload)) = field(fields, "payload") else {
        return false;
    };
    fee.len() == 2
        && matches!(field(fee, "amount"), Some(Kind::String(_)))
        && matches!(field(fee, "recipient"), Some(Kind::String(_)))
        && matches!(field(fields, "destination_chain"), Some(Kind::String(_)))
        && matches!(field(fields, "destination_address"), Some(Kind::String(_)))
        && matches!(field(fields, "type"), Some(Kind::Number(n)) if n == "2")
        && payload
            .iter()
            .all(|byte| matches!(&byte.kind, Kind::Number(n) if n.parse::<u8>().is_ok()))
}

// The rate limiter sees the original memo. Only the packet written by
// the transfer hook carries the remote instructions in its place.
#[derive(Serialize)]
struct Data<'a> {
    denom: String,
    amount: &'a str,
    sender: &'a str,
    receiver: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    memo: &'a str,
}

impl Data<'_> {
    fn commitment_bytes(&self, forwarded: Option<&str>) -> Vec<u8> {
        let data = transfer::PacketData {
            denom: self.denom.as_bytes(),
            amount: self.amount.as_bytes(),
            sender: self.sender.as_bytes(),
            receiver: self.receiver.as_bytes(),
            memo: forwarded.unwrap_or(self.memo).as_bytes(),
        };
        if forwarded.is_some() {
            data.marshal_json()
        } else {
            crate::IBC_HOST.packet_bytes(&data)
        }
    }
}

fn full_denom(store: &impl Store, denom: &str) -> Result<String> {
    let Some(hash) =
        transfer::voucher_hash(denom).map_err(|err| anyhow::Error::msg(err.to_string()))?
    else {
        validate_denom(denom)?;
        return Ok(denom.to_owned());
    };
    let key = crate::IBC_HOST.denom_key(&hash);
    let trace: DenomTrace = decode(&read(store, PORT, &key)?)?;
    ensure!(
        transfer::ibc_denom(&trace.path, &trace.base_denom) == denom,
        "denom trace mismatch"
    );
    validate_denom(&trace.base_denom)?;
    let full = transfer::full_denom_path(&trace.path, &trace.base_denom);
    let parsed = crate::IBC_HOST.parse_denom(&full);
    ensure!(
        !parsed.path.is_empty() && parsed.path == trace.path && parsed.base == trace.base_denom,
        "unsupported denomination trace"
    );
    Ok(full)
}

/// Resolve the packet path once. Bank writes and contract reply events must
/// use the same action, even for a voucher leaving via a different channel.
pub(in crate::replay) struct Outgoing<'a> {
    msg: &'a MsgTransfer,
    path: String,
    pub(in crate::replay) action: SendAction,
    pub(in crate::replay) value: Int,
}

impl<'a> Outgoing<'a> {
    pub(in crate::replay) fn resolve(store: &impl Store, msg: &'a MsgTransfer) -> Result<Self> {
        let coin = msg.token.as_ref().context("missing transfer token")?;
        let mut value = amount(coin.amount.as_bytes())?;
        if crate::IBC_HOST.send_amount(&coin.amount) == transfer::SendAmount::TotalBalance {
            value = bank::balance(store, &msg.sender, &coin.denom)?;
        }
        ensure!(value.is_positive(), "empty transfer");
        let path = full_denom(store, &coin.denom)?;
        let action = SendAction::from_v8_path(PORT, &msg.source_channel, &path);
        Ok(Self {
            msg,
            path,
            action,
            value,
        })
    }
}

/// The transfer keeper tracks the sum across all channels by local bank
/// denomination. An exhausted total has no leaf in ibc-go.
pub(super) fn total_escrow(store: &impl Store, denom: &str) -> Result<Int> {
    let key = transfer::total_escrow_for_denom_key(denom);
    let raw = store.get(PORT, &key)?;
    Ok(escrow::canonical_total(raw.as_deref())?)
}

pub(in crate::replay) fn adjust_escrow(
    store: &impl Store,
    changes: &mut Changes,
    denom: &str,
    delta: &Int,
) -> Result<()> {
    let key = transfer::total_escrow_for_denom_key(denom);
    let total = total_escrow(&changes.overlay(store), denom)?;
    let next = total.checked_add(delta)?;
    ensure!(!next.is_negative(), "insufficient total escrow");
    match escrow::record(&next.to_string())? {
        Some(record) => changes.set(PORT, key, record),
        None => changes.remove(PORT, key),
    }
    Ok(())
}

fn debit(
    store: &impl Store,
    owner: &[u8],
    denom: &str,
    value: &Int,
    action: SendAction,
    before: impl FnOnce() -> Result<Changes>,
) -> Result<Changes> {
    // v8 applies both bank policies before the token factory hook.
    crate::IBC_HOST.check_send(
        &mut (),
        |_| {
            ensure!(
                crate::replay::send::enabled_for(store, [denom])?,
                "bank sends disabled"
            );
            Ok(())
        },
        |_| {
            ensure!(
                !crate::replay::send::blocked(owner),
                "blocked IBC transfer sender"
            );
            Ok(())
        },
    )?;
    let mut delta = before()?;
    action
        .debit(|operation| -> Result<()> {
            match operation {
                DebitOperation::Escrow(address) => {
                    bank::transfer(store, &mut delta, owner, &address, denom, value)?;
                    crate::replay::tx::ensure_recipient(store, &mut delta, &address)?;
                }
                DebitOperation::IncreaseEscrow => {
                    adjust_escrow(store, &mut delta, denom, value)?;
                }
                DebitOperation::SendToModule => {
                    let module = bank::module(PORT);
                    bank::transfer(store, &mut delta, owner, &module, denom, value)?;
                }
                DebitOperation::Burn => {
                    let module = bank::module(PORT);
                    bank::burn(store, &mut delta, &module, denom, value)?;
                }
            }
            Ok(())
        })
        .map_err(transfer::debit::Error::into_inner)?;
    Ok(delta)
}

fn u64_at(store: &impl Store, name: &str, key: &[u8]) -> Result<u64> {
    let raw = read(store, name, key)?;
    Ok(u64::from_be_bytes(raw.as_slice().try_into()?))
}

// A hint only selects a point read. Check both owners on that same
// capability, under the current state root and any pending writes.
fn channel_owned(store: &impl Store, path: &str, index: u64) -> Result<bool> {
    let Some(raw) = store.get(capability::STORE_KEY, &capability::owners_key(index))? else {
        return Ok(false);
    };
    ensure!(
        raw.len() <= osmosis_state::MAX_OWNER_BYTES,
        "oversized capability record"
    );
    let owners: CapabilityOwners = decode(&raw)?;
    let owns = |module: &str| {
        owners
            .owners
            .iter()
            .any(|o| o.module == module && o.name == path)
    };
    Ok(owns(PORT) && owns(STORE))
}

/// Acknowledging an earlier receipt requires the original channel and its
/// capability. No new packet is sent or proved against its counterparty.
pub(in crate::replay) fn verify_ack_channel(store: &impl Store, channel: &str) -> Result<()> {
    check_owners(store, channel)?;
    let ch: Channel = decode(&read(store, STORE, &host::channel_key(PORT, channel))?)?;
    ensure!(
        matches!(
            State::try_from(ch.state),
            Ok(State::Open | State::Flushing | State::Flushcomplete)
        ),
        "original channel cannot accept acknowledgements"
    );
    Ok(())
}

fn check_owners(store: &impl Store, channel: &str) -> Result<u64> {
    let path = host::channel_capability_path(PORT, channel);
    let end = u64_at(store, capability::STORE_KEY, capability::KEY_INDEX)?;
    if let Some(index) = store.transfer_capability_hint(&path)? {
        ensure!(
            index > 0 && index < end,
            "invalid transfer capability index"
        );
        ensure!(
            channel_owned(store, &path, index)?,
            "channel ownership mismatch"
        );
        return Ok(index);
    }
    // Point-proof readers cannot iterate the whole tree.
    for index in 1..end.min(MAX_CAPABILITIES + 1) {
        if channel_owned(store, &path, index)? {
            return Ok(index);
        }
    }
    bail!("transfer and IBC channel capability missing or outside replay limit")
}

/// Already verified keeper identifiers used to account for the SDK's
/// channel lookups after the rate limiter returns.
pub(in crate::replay) struct SendRoute {
    pub connection_id: String,
    pub client_id: String,
    pub latest: cosmos_sdk_ibc::Height,
    pub capability: u64,
    pub callback: bool,
}

fn counterparty(
    store: &impl Store,
    now: Time,
    msg: &MsgTransfer,
    callback: bool,
) -> Result<(Counterparty, SendRoute)> {
    ensure!(msg.source_port == PORT, "wrong transfer port");
    let id = &msg.source_channel;
    let params: Params = decode(&read(store, PORT, transfer::PARAMS_KEY)?)?;
    ensure!(params.send_enabled, "IBC sends disabled");
    let (cp, connection, connection_id, capability) = endpoint(store, id)?;
    let (client, trusted) = active_client(store, now, &connection.client_id)?;
    ensure!(
        !packet::timeout_elapsed(
            msg.timeout_height
                .as_ref()
                .map(wire_height)
                .unwrap_or_default(),
            msg.timeout_timestamp,
            wire_height(&client.latest),
            u64::try_from(trusted.block_time()?.unix_nanos())?
        ),
        "IBC timeout elapsed"
    );
    Ok((
        cp,
        SendRoute {
            connection_id,
            client_id: connection.client_id,
            latest: wire_height(&client.latest),
            capability,
            callback,
        },
    ))
}

pub(super) fn endpoint(
    store: &impl Store,
    id: &str,
) -> Result<(Counterparty, ConnectionEnd, String, u64)> {
    let n = id.strip_prefix("channel-").context("invalid channel")?;
    ensure!(n.parse::<u64>()?.to_string() == n, "invalid channel number");
    ensure!(
        read(store, PORT, transfer::PORT_KEY)? == PORT.as_bytes(),
        "wrong port binding"
    );
    let ch: Channel = decode(&read(store, STORE, &host::channel_key(PORT, id))?)?;
    ensure!(ch.state == State::Open as i32, "IBC channel closed");
    ensure!(
        ch.version == transfer::VERSION && ch.ordering == Order::Unordered as i32,
        "unsupported channel"
    );
    let cp = ch.counterparty.context("missing counterparty")?;
    for (kind, id) in [
        (host::Identifier::Port, &cp.port_id),
        (host::Identifier::Channel, &cp.channel_id),
    ] {
        ensure!(
            crate::IBC_HOST
                .validate_identifier(kind, id.as_bytes())
                .is_ok(),
            "invalid counterparty {kind:?} identifier"
        );
    }
    let [hop] = ch.connection_hops.as_slice() else {
        bail!("expected a single connection")
    };
    let connection: ConnectionEnd = decode(&read(store, STORE, &host::connection_key(hop))?)?;
    ensure!(
        connection.state == ConnectionState::Open as i32,
        "connection closed"
    );
    let capability = check_owners(store, id)?;
    Ok((cp, connection, hop.clone(), capability))
}

// Without a local callback the original memo bytes pass through. The
// callback path removes only that field and marshals the remaining map.
fn local_callback(receiver: &str, memo: &str) -> Result<Option<Callback>> {
    transfer::validate_destination(receiver.as_bytes(), memo.as_bytes())?;
    if !memo.trim_start().starts_with('{') {
        return Ok(None);
    }
    let mut remote = cosmos_sdk_json::decode::parse(memo.as_bytes()).map_err(anyhow::Error::msg)?;
    let Kind::Object(fields) = &mut remote.kind else {
        return Ok(None);
    };
    let Some(local) = fields.iter().position(|(key, _)| key == "ibc_callback") else {
        return Ok(None);
    };
    let (_, mut callback) = fields.swap_remove(local);
    let Kind::String(owner) = &mut callback.kind else {
        bail!("expected callback contract address");
    };
    // Keep replay limited to one known remote protocol. An additional
    // callback or a mixed route cannot pass these shape checks.
    match fields.as_slice() {
        [] => {}
        [(name, value)]
            if matches!(name.as_str(), "forward" | "orbiter")
                && matches!(value.kind, Kind::Object(_)) => {}
        [(name, value)] if name == "wasm" && remote_wasm(receiver, value) => {}
        _ => ensure!(axelar(fields), "unsupported remote callback instructions"),
    }
    Ok(Some(Callback {
        ibc_callback: std::mem::take(owner),
        remote,
    }))
}

fn sender_and_memo(
    msg: &MsgTransfer,
    signer: &str,
    store: &impl Store,
) -> Result<(Vec<u8>, Option<String>)> {
    ensure!(msg.sender == signer, "IBC transfer signer mismatch");
    let owner = bank::address(signer)?;
    // The destination chain defines address syntax. local_callback
    // applies ICS-20's byte limits before inspecting any memo fields.
    let Some(hook) = local_callback(&msg.receiver, &msg.memo)? else {
        return Ok((owner, None));
    };
    ensure!(hook.ibc_callback == signer, "expected sender callback");
    let key = wasmd::contract_key(&owner);
    ensure!(
        !read(store, wasmd::STORE, &key)?.is_empty(),
        "missing callback contract"
    );
    Ok((owner, Some(hook.remote_memo()?)))
}

/// No writes escape until the configured rate limiter has accepted this
/// exact transfer. It sees the updated balances and supply.
// Both stages can enter the same Wasm runtime. Pass only the writes
// visible to each stage, in the order the keepers execute them.
pub(in crate::replay) enum SendHook<'a> {
    BeforeSend,
    RateLimit {
        debits: &'a Changes,
        limiter: &'a str,
        body: &'a [u8],
    },
}

pub(in crate::replay) fn send(
    store: &impl Store,
    header: &ctypes::Header,
    signer: &str,
    outgoing: Outgoing<'_>,
    mut run: impl FnMut(SendHook<'_>) -> Result<Changes>,
) -> Result<(Changes, Packet, SendRoute)> {
    let Outgoing {
        msg,
        path,
        action,
        value,
    } = outgoing;
    let (owner, forwarded) = sender_and_memo(msg, signer, store)?;
    let (cp, route) = counterparty(store, header.time, msg, forwarded.is_some())?;
    let channel = &msg.source_channel;
    let coin = msg.token.as_ref().context("missing transfer token")?;
    let quantity = value.to_string();
    let data = Data {
        denom: path,
        amount: &quantity,
        sender: signer,
        receiver: &msg.receiver,
        memo: &msg.memo,
    };

    let next = host::next_sequence_send_key(PORT, channel);
    let sequence = u64_at(store, STORE, &next)?;
    ensure!(sequence > 0, "missing send sequence");
    let following = sequence.checked_add(1).context("sequence overflow")?;
    let commitment = host::packet_commitment_key(PORT, channel, sequence);
    let hook = format!("{channel}::{sequence}").into_bytes();
    ensure!(store.get(STORE, &commitment)?.is_none(), "existing packet");
    if forwarded.is_some() {
        ensure!(store.get(HOOKS, &hook)?.is_none(), "existing callback");
    }

    // Reject malformed packets before debiting funds or calling the limiter.
    // Plain ICS-20 keeps ibc-go's sorted packet bytes. Only the hook
    // path rewrites the memo and marshals in protobuf field order.
    let bytes = data.commitment_bytes(forwarded.as_deref());
    let packet = Packet {
        sequence,
        source_port: PORT.to_owned(),
        source_channel: channel.clone(),
        destination_port: cp.port_id,
        destination_channel: cp.channel_id,
        data: bytes,
        timeout_height: msg.timeout_height,
        timeout_timestamp: msg.timeout_timestamp,
    };
    super::validate_packet(&packet)?;

    let mut delta = debit(store, &owner, &coin.denom, &value, action, || {
        run(SendHook::BeforeSend)
    })?;

    let limiter: String =
        serde_json::from_slice(&read(store, "params", b"rate-limited-ibc/contract")?)?;
    if !limiter.is_empty() {
        bank::address(&limiter)?;
        // x/ibc-rate-limit authorizes the packet before the channel keeper
        // assigns a sequence or supplies the counterparty.
        let body = Limit::Send.message(&packet, &data)?;
        let writes = run(SendHook::RateLimit {
            debits: &delta,
            limiter: &limiter,
            body: &body,
        })?;
        delta.extend(writes);
    }

    super::alias::check_send(&header.chain_id, &data.denom)?;
    if forwarded.is_some() {
        delta.set(HOOKS, hook, signer.as_bytes().to_vec());
    }
    delta.set(STORE, next, following.to_be_bytes().to_vec());
    delta.set(STORE, commitment, packet_commitment(&packet).to_vec());
    Ok((delta, packet, route))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Key order changes the instructions executed by the rate limiter.
    // Compare the bytes supplied by the Go middleware before the ICS-04
    // keeper has assigned the outgoing sequence or destination.
    #[test]
    fn send_limiter_uses_the_go_packet_bytes() -> Result<()> {
        let packet = Packet {
            sequence: 32,
            destination_port: "transfer".into(),
            destination_channel: "channel-9".into(),
            source_channel: "channel-0".into(),
            source_port: "transfer".into(),
            timeout_height: Some(super::super::Height {
                revision_number: 4,
                revision_height: 23,
            }),
            ..Packet::default()
        };
        let data = Data {
            denom: "transfer/channel-0/uatom".to_owned(),
            amount: "5",
            sender: "s",
            receiver: "r<&>",
            memo: "",
        };
        let expected = concat!(
            r#"{"send_packet":{"packet":{"sequence":0,"source_port":"transfer","#,
            r#""source_channel":"channel-0","destination_port":"omitted","#,
            r#""destination_channel":"omitted","data":{"denom":"transfer/channel-0/uatom","#,
            r#""amount":"5","sender":"s","receiver":"r\u003c\u0026\u003e"},"#,
            r#""timeout_height":{"revision_number":4,"revision_height":23}}}}"#,
        );
        assert_eq!(
            String::from_utf8(Limit::Send.message(&packet, &data)?)?,
            expected
        );
        Ok(())
    }

    #[test]
    fn the_remote_chain_defines_receiver_syntax() -> Result<()> {
        struct NoCallback;
        impl Store for NoCallback {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                bail!("unexpected local callback")
            }
        }

        let sender = "osmo1kraanvp2ayjv4axf5r6t7ek5k95g6yjyh5qhts";
        let owner = bank::address(sender)?;
        let mut msg = MsgTransfer {
            sender: sender.into(),
            timeout_timestamp: 1,
            ..Default::default()
        };
        for remote in [
            "lava@1kraanvp2ayjv4axf5r6t7ek5k95g6yjy8hyz60".to_owned(),
            "remote/address?key=☀".to_owned(),
            "é".repeat(transfer::MAX_RECEIVER_BYTES / 2),
        ] {
            msg.receiver = remote;
            assert_eq!(
                sender_and_memo(&msg, sender, &NoCallback)?,
                (owner.clone(), None)
            );
        }
        msg.receiver.push('x');
        assert!(sender_and_memo(&msg, sender, &NoCallback).is_err());
        msg.receiver = " \u{3000}\t".into();
        assert!(sender_and_memo(&msg, sender, &NoCallback).is_err());
        msg.receiver = "dest".into();
        msg.memo = "x".repeat(transfer::MAX_MEMO_BYTES + 1);
        assert!(sender_and_memo(&msg, sender, &NoCallback).is_err());
        msg.memo.clear();
        assert!(sender_and_memo(&msg, "wrong-signer", &NoCallback).is_err());
        // SendPacket validates the full timeout after the packet is built.
        msg.timeout_height = Some(super::super::Height {
            revision_number: 2,
            revision_height: 0,
        });
        msg.timeout_timestamp = 0;
        assert_eq!(sender_and_memo(&msg, sender, &NoCallback)?, (owner, None));
        Ok(())
    }

    #[test]
    fn callback_memo_follows_go_numbers_and_preserves_inner_keys() -> Result<()> {
        let memo = r#"{"forward":{"z":1,"\u007a":-0.0,"ibc_callback":"next","a":[1000000000000000.25,9007199254740993,1e-7,1e21,"<"]},"ibc_callback":"owner"}"#;
        let hook = local_callback("dest", memo)?.context("missing callback")?;
        assert_eq!(
            hook.remote_memo()?,
            r#"{"forward":{"a":[1000000000000000.2,9007199254740992,1e-7,1e+21,"\u003c"],"ibc_callback":"next","z":-0}}"#
        );
        Ok(())
    }

    #[test]
    fn callback_memo_handles_nested_remote_instructions() -> Result<()> {
        let body = format!("{}0{}", "[".repeat(180), "]".repeat(180));
        let memo = format!(r#"{{"ibc_callback":"owner","orbiter":{{"data":{body}}}}}"#);
        let hook = local_callback("dest", &memo)?.context("missing callback")?;
        assert_eq!(
            hook.remote_memo()?,
            format!(r#"{{"orbiter":{{"data":{body}}}}}"#)
        );
        Ok(())
    }

    #[test]
    fn remote_memo_removes_only_the_callback_and_orders_forward_fields() -> Result<()> {
        let local =
            local_callback("dest", r#"{"ibc_callback":"owner"}"#)?.context("local callback")?;
        assert_eq!(local.remote_memo()?, "");
        let combined = local_callback("dest",
            r#"{"ibc_callback":"owner","forward":{"timeout":86400000000000,"receiver":"r","channel":"channel-132","port":"transfer","retries":2}}"#,
        )?.context("combined callback")?;
        assert_eq!(
            combined.remote_memo()?,
            r#"{"forward":{"channel":"channel-132","port":"transfer","receiver":"r","retries":2,"timeout":86400000000000}}"#
        );
        assert!(local_callback("dest", r#"{"ibc_callback":"owner","forward":null}"#).is_err());
        assert!(local_callback("dest", r#"{"ibc_callback":"owner","other":1}"#).is_err());
        Ok(())
    }

    #[test]
    fn outgoing_packets_preserve_native_denoms_and_verified_voucher_paths() -> Result<()> {
        use prost::Message as _;

        struct Record {
            key: Vec<u8>,
            trace: DenomTrace,
        }

        impl Store for Record {
            fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                assert_eq!(name, "transfer");
                assert_eq!(key, self.key);
                Ok(Some(self.trace.encode_to_vec()))
            }
        }

        let denom = transfer::ibc_denom("transfer/channel-208", "uusdc");
        let mut store = Record {
            key: [vec![2], hex::decode(&denom[4..])?].concat(),
            trace: DenomTrace {
                path: "transfer/channel-208".into(),
                base_denom: "uusdc".into(),
            },
        };
        assert_eq!(full_denom(&store, &denom)?, "transfer/channel-208/uusdc");
        let mut msg = MsgTransfer {
            source_channel: "channel-3".into(),
            token: Some(celestia_proto::cosmos::base::v1beta1::Coin {
                denom: denom.clone(),
                amount: "7".into(),
            }),
            ..Default::default()
        };
        assert_eq!(
            Outgoing::resolve(&store, &msg)?.action,
            SendAction::Escrow(transfer::escrow_address(PORT, "channel-3"))
        );
        msg.source_channel = "channel-208".into();
        assert_eq!(Outgoing::resolve(&store, &msg)?.action, SendAction::Burn);
        assert!(
            full_denom(&store, "ibc/AAz")
                .is_err_and(|e| e.to_string().contains("invalid byte: U+007A"))
        );
        assert!(full_denom(&store, "ibc/").is_err());
        for native in ["uosmo", "factory/issuer/umilkTIA"] {
            assert_eq!(full_denom(&store, native)?, native);
        }
        store.trace.base_denom = "uatom".into();
        assert!(full_denom(&store, &denom).is_err());
        Ok(())
    }

    #[test]
    fn capability_hint_never_substitutes_for_both_owners() -> Result<()> {
        use celestia_proto::capability::v1::Owner;
        use prost::Message as _;

        struct Records {
            hint: u64,
            owners: CapabilityOwners,
        }

        impl Store for Records {
            fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                ensure!(store == capability::STORE_KEY, "unexpected store");
                if key == capability::KEY_INDEX {
                    return Ok(Some(111_190u64.to_be_bytes().to_vec()));
                }
                Ok((key == capability::owners_key(105_000)).then(|| self.owners.encode_to_vec()))
            }

            fn transfer_capability_hint(&self, _name: &str) -> Result<Option<u64>> {
                Ok(Some(self.hint))
            }
        }
        let channel = "channel-6994";
        let path = host::channel_capability_path(PORT, channel);
        let mut records = Records {
            hint: 105_000,
            owners: CapabilityOwners {
                owners: ["ibc", "transfer"]
                    .map(|module| Owner {
                        module: module.to_owned(),
                        name: path.clone(),
                    })
                    .into(),
            },
        };
        check_owners(&records, channel)?;
        for hint in [0, 104_999, 111_190, u64::MAX] {
            records.hint = hint;
            assert!(check_owners(&records, channel).is_err());
        }
        records.hint = 105_000;
        assert!(check_owners(&records, "channel-6995").is_err());
        records.owners.owners[0].name.push('0');
        assert!(check_owners(&records, channel).is_err());
        records.owners.owners[0].name = path;
        records.owners.owners.pop();
        assert!(check_owners(&records, channel).is_err());
        Ok(())
    }

    #[test]
    fn callback_leaves_orbiter_instructions_for_the_remote_chain() -> Result<()> {
        let memo = r#"{"orbiter":{"pre_actions":[],"forwarding":{"attributes":{"destination_domain":3}}},"ibc_callback":"sender"}"#;
        let callback = local_callback("dest", memo)?.context("missing callback")?;
        assert_eq!(callback.ibc_callback, "sender");
        assert_eq!(
            callback.remote_memo()?,
            r#"{"orbiter":{"forwarding":{"attributes":{"destination_domain":3}},"pre_actions":[]}}"#
        );
        assert!(local_callback("dest", r#"{"ibc_callback":"sender","orbiter":null}"#).is_err());
        Ok(())
    }

    #[test]
    fn callback_rejects_mixed_protocols_and_invalid_payloads() {
        for memo in [
            r#"{"ibc_callback":"a","forward":{},"orbiter":{}}"#,
            r#"{"ibc_callback":"a","forward":{"x":1e400,"x":1}}"#,
            r#"{"ibc_callback":"a","destination_chain":"base","destination_address":"b","payload":[3.5],"fee":{"amount":"1","recipient":"c"},"type":2}"#,
            r#"{"ibc_callback":"a","destination_chain":"base","destination_address":"b","payload":[3],"fee":{"amount":"1","amount":"c"},"type":2}"#,
            r#"{"ibc_callback":"a","destination_chain":"base","destination_address":"b","payload":[],"fee":{"amount":"1","recipient":"c","extra":null},"type":2}"#,
            r#"{"ibc_callback":"a","destination_chain":"base","forward":{}}"#,
            r#"{"ibc_callback":"a","destination_chain":"base","destination_address":"b","payload":[256],"fee":{"amount":"1","recipient":"c"},"type":2}"#,
            r#"{"ibc_callback":"a","destination_chain":"base","destination_address":"b","payload":[3],"fee":{"amount":"1","recipient":"c"},"type":1}"#,
        ] {
            let result = local_callback("dest", memo)
                .and_then(|hook| hook.context("expected callback")?.remote_memo());
            assert!(result.is_err(), "unexpectedly accepted {memo}");
        }
    }

    #[test]
    fn remote_instructions_cannot_hide_a_local_callback() -> Result<()> {
        assert!(local_callback("dest", "remote").is_ok_and(|v| v.is_none()));
        assert!(local_callback("dest", r#"{"wasm":{"msg":{"ibc_callback":"nested"}}}"#)?.is_none());
        assert!(local_callback("dest", r#"{"ibc_callback":null}"#).is_err());
        assert!(local_callback("dest", r#"{"ibc_callback":"local","wasm":{}}"#).is_err());
        assert!(local_callback("dest", r#"{"ibc_callback":"a","ibc_callback":"b"}"#).is_err());
        assert!(local_callback("dest", r#"{"ibc_callback":"local"}"#)?.is_some());
        Ok(())
    }

    #[test]
    fn transfer_hook_enforces_the_ics20_limit_in_bytes() -> Result<()> {
        let mut memo = "é".repeat(16_384);
        assert!(local_callback("dest", &memo)?.is_none());
        memo.push('x');
        assert!(local_callback("dest", &memo).is_err());
        Ok(())
    }
}

#[cfg(all(test, feature = "wasm"))]
mod axelar_tests;

#[cfg(all(test, feature = "wasm"))]
mod callback_tests;

#[cfg(test)]
mod wire_tests {
    use super::Data;

    #[test]
    fn callback_changes_only_the_wire_memo_and_encoding() {
        let data = Data {
            denom: "transfer/channel-0/uatom".to_owned(),
            amount: "5",
            sender: "alice",
            receiver: "bob",
            memo: "original",
        };
        assert_eq!(
            data.commitment_bytes(None),
            br#"{"amount":"5","denom":"transfer/channel-0/uatom","memo":"original","receiver":"bob","sender":"alice"}"#
        );
        assert_eq!(
            data.commitment_bytes(Some("x<&>")),
            br#"{"denom":"transfer/channel-0/uatom","amount":"5","sender":"alice","receiver":"bob","memo":"x\u003c\u0026\u003e"}"#
        );
        assert_eq!(
            data.commitment_bytes(Some("")),
            br#"{"denom":"transfer/channel-0/uatom","amount":"5","sender":"alice","receiver":"bob"}"#
        );
        assert_eq!(data.memo, "original");
    }
}
