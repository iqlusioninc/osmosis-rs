//! Events passed to a successful Wasm submessage reply. These are inputs
//! to an executing contract, even though CometBFT omits events from its
//! result hash. Keep the order of sends and stable-sort attributes as
//! wasmd v0.54.12 does in DispatchSubmessages.

use anyhow::{Context as _, Result, bail, ensure};
use bech32::{ToBase32 as _, Variant};
use celestia_proto::ibc::{applications::transfer::v1::MsgTransfer, core::channel::v1::Packet};
use cosmos_sdk_ibc::events::{self, Operation};
use cosmos_sdk_wasmd::{events as keeper, submessage::ChildEvents};
use cosmwasm_std::{Attribute, Event, Response};
use osmosis_state::Store;

use super::super::twap::Prices;
use crate::{
    bank,
    fees::Int,
    pools::{self, Estimate, Hop},
};

// Replay limits, independent of the Go gas meter. Reject a candidate
// instead of passing an abbreviated event list to a contract.
const MAX_EVENTS: usize = 1024;
const MAX_ATTRIBUTES: usize = 8192;
const MAX_BYTES: usize = 1 << 20;

// Only a keeper validation error can be suppressed by a tracking
// listener. Replay limits and malformed host responses remain fatal.
#[derive(Debug)]
pub(super) struct InvalidEvent(String);

impl std::fmt::Display for InvalidEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidEvent {}

#[derive(Default)]
pub(super) struct Events {
    active: bool,
    items: Vec<Event>,
    count: usize,
    attributes: usize,
    bytes: usize,
}

pub(super) fn module(name: &str) -> Result<String> {
    Ok(bech32::encode(
        "osmo",
        bank::module(name).to_base32(),
        Variant::Bech32,
    )?)
}

impl Events {
    #[cfg(test)]
    pub(super) fn start(&mut self) -> Result<()> {
        ensure!(!self.active, "reply event capture already started");
        self.active = true;
        Ok(())
    }

    /// A child starts a fresh event list, sharing the space remaining
    /// in any outer capture. A failed child drops all three counters.
    pub(super) fn child(&self, reply: bool) -> Self {
        Self {
            active: reply || self.active,
            count: self.count,
            attributes: self.attributes,
            bytes: self.bytes,
            items: Vec::new(),
        }
    }

    fn prepare(self) -> ChildEvents<Event> {
        ChildEvents::new(
            self.items,
            true,
            |event| (&event.ty, &mut event.attributes),
            |attr| &attr.key,
        )
    }

    /// Publish successful child events before the parent's reply.
    /// Only nested replies need a second copy of the event list.
    pub(super) fn commit(&mut self, child: Self, reply: bool) -> Vec<Event> {
        if !self.active {
            return child.prepare().into_reply();
        }
        self.count = child.count;
        self.attributes = child.attributes;
        self.bytes = child.bytes;
        let events = child.prepare();
        let result = if reply {
            events.reply().to_vec()
        } else {
            Vec::new()
        };
        self.items.extend(events.into_committed());
        result
    }

    #[cfg(test)]
    pub(super) fn finish(&mut self) -> Vec<Event> {
        std::mem::take(self).prepare().into_reply()
    }

    fn push<'a>(
        &mut self,
        ty: &str,
        attrs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        ensure!(self.count < MAX_EVENTS, "too many reply events");
        self.charge(ty.len())?;
        let mut event = Event::new(ty);
        for (key, value) in attrs {
            ensure!(
                self.attributes < MAX_ATTRIBUTES,
                "too many reply attributes"
            );
            self.attributes += 1;
            self.charge(key.len())?;
            self.charge(value.len())?;
            // Attribute::new is the contract-side constructor. Only the
            // keeper is allowed to add _contract_address.
            event.attributes.push(Attribute {
                key: key.to_owned(),
                value: value.to_owned(),
            });
        }
        self.count += 1;
        self.items.push(event);
        Ok(())
    }

    fn charge(&mut self, n: usize) -> Result<()> {
        ensure!(
            n <= MAX_BYTES - self.bytes,
            "reply events exceed replay limit"
        );
        self.bytes += n;
        Ok(())
    }

    pub(super) fn call<T>(
        &mut self,
        kind: &str,
        contract: &str,
        response: &Response<T>,
    ) -> Result<()> {
        fn fields(attrs: &[Attribute]) -> impl Iterator<Item = (&str, &str)> {
            attrs.iter().map(|a| (a.key.as_str(), a.value.as_str()))
        }

        // Keep the input to the batch validator bounded, including private
        // managers. push also enforces the cumulative limit of a reply.
        self.push(kind, [("_contract_address", contract)])?;
        ensure!(response.events.len() <= MAX_EVENTS, "too many reply events");
        let mut remaining = MAX_ATTRIBUTES - self.attributes;
        for attrs in std::iter::once(&response.attributes)
            .chain(response.events.iter().map(|event| &event.attributes))
        {
            remaining = remaining
                .checked_sub(attrs.len())
                .context("too many reply attributes")?;
        }
        keeper::emit_response(
            contract,
            fields(&response.attributes),
            response
                .events
                .iter()
                .map(|event| (event.ty.as_str(), fields(&event.attributes))),
            |err| anyhow::Error::new(InvalidEvent(err.to_string())),
            |ty, attrs| self.push(ty, attrs),
        )
    }

    pub(super) fn transfer(&mut self, from: &str, to: &str, coins: &str) -> Result<()> {
        self.push("coin_spent", [("amount", coins), ("spender", from)])?;
        self.push("coin_received", [("amount", coins), ("receiver", to)])?;
        self.push(
            "transfer",
            [("amount", coins), ("recipient", to), ("sender", from)],
        )
    }

    pub(super) fn mint(&mut self, to: &str, amount: &str) -> Result<()> {
        let minter = module(cosmos_sdk_store::tokenfactory::STORE)?;
        self.push("coin_received", [("amount", amount), ("receiver", &minter)])?;
        self.push("coinbase", [("amount", amount), ("minter", &minter)])?;
        self.transfer(&minter, to, amount)?;
        self.push("tf_mint", [("amount", amount), ("mint_to_address", to)])
    }

    pub(super) fn outbound(
        &mut self,
        msg: &MsgTransfer,
        action: cosmos_sdk_ibc::transfer::SendAction,
        value: &Int,
    ) -> Result<()> {
        use cosmos_sdk_ibc::transfer::{PORT_ID, SendAction};

        let token = msg.token.as_ref().context("missing transfer token")?;
        let amount = format!("{value}{}", token.denom);
        match action {
            SendAction::Burn => self.burn_coins(&msg.sender, PORT_ID, &amount),
            SendAction::Escrow(address) => {
                let recipient = bech32::encode("osmo", address.to_base32(), Variant::Bech32)?;
                self.transfer(&msg.sender, &recipient, &amount)
            }
        }
    }

    pub(super) fn factory_create(
        &mut self,
        before: &impl Store,
        creator: &str,
        denom: &str,
    ) -> Result<()> {
        use crate::replay::{registration, send};

        if !self.active {
            return Ok(());
        }
        // The keeper already read these immutable params. Recover the
        // charged coins for the SDK bank events without billing a second read.
        if let Some(fee) = registration::creation_fee(before)? {
            let coins = send::payment(&fee)?
                .into_iter()
                .map(|(denom, value)| format!("{value}{denom}"))
                .collect::<Vec<_>>()
                .join(",");
            self.transfer(creator, &module("distribution")?, &coins)?;
        }
        self.push(
            "create_denom",
            [("creator", creator), ("new_token_denom", denom)],
        )
    }

    pub(super) fn factory_authority(
        &mut self,
        message: &crate::replay::registration::authority::Update,
    ) -> Result<()> {
        use crate::replay::registration::authority::Update;

        if !self.active {
            return Ok(());
        }
        match message {
            Update::Change(msg) => self.push(
                "change_admin",
                [
                    ("denom", msg.denom.as_str()),
                    ("new_admin", msg.new_admin.as_str()),
                ],
            ),
            Update::Set(msg) => {
                let text = msg.metadata_text();
                self.push(
                    "set_denom_metadata",
                    [
                        ("denom", msg.metadata.base.as_str()),
                        ("denom_metadata", text.as_str()),
                    ],
                )
            }
        }
    }

    pub(super) fn factory_force(
        &mut self,
        fields: cosmos_sdk_types::tokenfactory::force::Message<'_>,
        coin: &crate::codec::Coin,
    ) -> Result<()> {
        use cosmos_sdk_types::{address::bech32::Codec, tokenfactory::force::Message};

        if !self.active {
            return Ok(());
        }
        let codec = Codec::Sdk("osmo");
        let source = codec.encode(&codec.decode(fields.from.as_bytes())?)?;
        let recipient = codec.encode(&codec.decode(fields.to.as_bytes())?)?;
        let value = crate::codec::amount(&coin.amount)?;
        let amount = format!("{value}{}", coin.denom);
        let moved = if value.is_zero() { "" } else { &amount };
        self.transfer(&source, &recipient, moved)?;
        // ChildEvents applies wasmd's stable sort when preparing the reply.
        self.push(Message::EVENT_TYPE, fields.attributes(&amount))
    }

    pub(super) fn factory_burn(&mut self, from: &str, amount: &str) -> Result<()> {
        self.burn_coins(from, cosmos_sdk_store::tokenfactory::STORE, amount)?;
        self.push("tf_burn", [("amount", amount), ("burn_from_address", from)])
    }

    fn burn_coins(&mut self, from: &str, name: &str, amount: &str) -> Result<()> {
        let burner = module(name)?;
        self.transfer(from, &burner, amount)?;
        self.push("coin_spent", [("amount", amount), ("spender", &burner)])?;
        self.push("burn", [("amount", amount), ("burner", &burner)])
    }

    pub(super) fn packet(
        &mut self,
        msg: &MsgTransfer,
        packet: &Packet,
        connection: &str,
    ) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        let token = msg.token.as_ref().context("missing transfer token")?;
        let height = packet.timeout_height.unwrap_or_default();
        let attributes = crate::IBC_HOST.packet_attributes(
            Operation::Send,
            &events::Packet {
                sequence: packet.sequence,
                source_port: &packet.source_port,
                source_channel: &packet.source_channel,
                destination_port: &packet.destination_port,
                destination_channel: &packet.destination_channel,
                data: &packet.data,
                timeout_height: cosmos_sdk_ibc::Height::new(
                    height.revision_number,
                    height.revision_height,
                ),
                timeout_timestamp: packet.timeout_timestamp,
                ordering: "ORDER_UNORDERED",
                connection,
            },
        );
        // ChildEvents applies wasmd's stable sort when the reply is prepared.
        let attrs = attributes
            .iter()
            .map(|(key, value)| Ok((*key, std::str::from_utf8(value.as_bytes())?)))
            .collect::<Result<Vec<_>>>()?;
        self.push(Operation::Send.name(), attrs)?;
        // ibc-go v8 resolves the balance on a copy in sendTransfer. The
        // message server emits msg.Token.Amount, even for a full-balance
        // transfer. Bank and send_packet events use the resolved value.
        self.push(
            "ibc_transfer",
            [
                ("amount", token.amount.as_str()),
                ("denom", &token.denom),
                ("memo", &msg.memo),
                ("receiver", &msg.receiver),
                ("sender", &msg.sender),
            ],
        )
    }

    pub(super) fn taker_fee(&mut self, sender: &str, fee: &Int, denom: &str) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        // An empty SDK Coins still emits all three transfer events.
        let coins = if fee.is_zero() {
            String::new()
        } else {
            format!("{fee}{denom}")
        };
        self.transfer(sender, &module("taker_fee_collector")?, &coins)
    }

    pub(super) fn swap(&mut self, id: u64, sender: &str, input: &str, output: &str) -> Result<()> {
        self.push(
            "token_swapped",
            [
                ("module", "gamm"),
                ("pool_id", &id.to_string()),
                ("sender", sender),
                ("tokens_in", input),
                ("tokens_out", output),
            ],
        )
    }

    pub(super) fn native(
        &mut self,
        store: &impl Store,
        sender: &str,
        denom: &str,
        hop: &Hop,
        quote: &Estimate,
        prices: &Prices,
    ) -> Result<()> {
        if !self.active {
            return Ok(());
        }
        self.taker_fee(sender, &quote.input().fee, denom)?;
        let net = &quote.input().net;
        let output = format!("{}{}", quote.output(), hop.token_out);
        let input = match (quote, prices) {
            (Estimate::Balancer(_) | Estimate::Stableswap(_), Prices::Gamm(pool)) => {
                let input = format!("{net}{denom}");
                self.transfer(sender, pool.address(), &input)?;
                self.transfer(pool.address(), sender, &output)?;
                input
            }
            (Estimate::Concentrated(result), Prices::Concentrated(_)) => {
                // Keep swap traversal order, including zero-liquidity steps.
                // The observer receives this hop's writes before the next hop.
                for index in result.charges.iter().filter_map(|step| step.crossed) {
                    let (spread, uptime) =
                        crate::replay::liquidity::crossing_event(store, hop.pool_id, index)?;
                    self.push(
                        "cross_tick",
                        [
                            ("module", "concentratedliquidity"),
                            ("pool_id", &hop.pool_id.to_string()),
                            ("tick_idx", &index.to_string()),
                            ("spread_reward_growth", &spread),
                            ("uptime_growth", &uptime),
                        ],
                    )?;
                }
                let pool = pools::concentrated(store, hop.pool_id)?;
                let spread = result.spread.ceil()?.truncate_int();
                let input = format!("{}{denom}", net.checked_sub(&spread)?);
                self.transfer(sender, &pool.address, &input)?;
                if !spread.is_zero() {
                    self.transfer(
                        sender,
                        &pool.spread_rewards_address,
                        &format!("{spread}{denom}"),
                    )?;
                }
                self.transfer(&pool.address, sender, &output)?;
                input
            }
            _ => bail!("unsupported pool reply"),
        };
        self.swap(hop.pool_id, sender, &input, &output)
    }
}

#[cfg(test)]
mod capture_limits {
    use super::*;

    #[test]
    fn nested_calls_share_the_parent_budget_and_failures_release_it() -> Result<()> {
        let mut parent = Events {
            active: true,
            count: MAX_EVENTS - 1,
            attributes: MAX_ATTRIBUTES - 1,
            bytes: MAX_BYTES - 3,
            ..Events::default()
        };
        for reply in [false, true] {
            let mut child = parent.child(reply);
            assert!(child.push("x", [("a", "bc")]).is_err());
            let mut child = parent.child(reply);
            assert!(child.push("x", [("a", "b"), ("", "")]).is_err());
        }
        let mut child = parent.child(true);
        child.push("x", [("a", "b")])?;
        let reply = parent.commit(child, true);
        assert_eq!(reply.len(), 1);
        assert!(parent.child(false).push("", []).is_err());
        assert_eq!(parent.finish(), reply);
        Ok(())
    }
}
