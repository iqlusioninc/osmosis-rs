//! v33 factory administration, including the order of reads on a handoff.

use cosmos_sdk_types::{
    metadata,
    tokenfactory::{authority, parts},
};
use osmosis_state::TOKEN_FACTORY_VERSION;

use super::{Any, Metadata, Outcome, Registration, Store, balances, bank, decode, keys, register};
use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_types::DenomRules;
use prost::Message;

pub(in crate::replay) const CHANGE: &str = "/osmosis.tokenfactory.v1beta1.MsgChangeAdmin";
pub(in crate::replay) const SET: &str = "/osmosis.tokenfactory.v1beta1.MsgSetDenomMetadata";

#[derive(Clone, Message)]
struct Change {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(string, tag = "2")]
    denom: String,
    #[prost(string, tag = "3")]
    new_admin: String,
}

#[derive(Clone, Message)]
struct Set {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, required, tag = "2")]
    metadata: Metadata,
}

fn validate_metadata(record: &Metadata) -> Result<&str> {
    let fields = metadata::Metadata {
        name: &record.name,
        symbol: &record.symbol,
        base: &record.base,
        display: &record.display,
    };
    let units = record.denom_units.iter().map(|unit| metadata::Unit {
        denom: &unit.denom,
        exponent: unit.exponent,
        aliases: &unit.aliases,
    });
    fields
        .validate(DenomRules::for_sdk(crate::SDK_VERSION), units)
        .map_err(|e| anyhow::Error::msg(e.to_string()))?;
    Ok(&record.base)
}

fn check_denom(denom: &str) -> Result<()> {
    crate::fees::validate_denom(denom)?;
    let (creator, _) = parts(denom).context("expected token factory denomination")?;
    balances::address(creator)?;
    Ok(())
}

pub(super) fn validate(message: &Any) -> Result<()> {
    match message.type_url.as_str() {
        CHANGE => {
            let msg: Change = decode(&message.value)?;
            balances::address(&msg.sender)?;
            balances::address(&msg.new_admin)?;
            check_denom(&msg.denom)
        }
        SET => {
            let msg: Set = decode(&message.value)?;
            balances::address(&msg.sender)?;
            check_denom(validate_metadata(&msg.metadata)?)
        }
        _ => anyhow::bail!("unexpected token authority message"),
    }
}

impl<S: Store> Registration<'_, S> {
    pub(super) fn update(&mut self, sender: &str, message: &Any) -> Result<Outcome> {
        let result = match message.type_url.as_str() {
            CHANGE => {
                let msg: Change = decode(&message.value)?;
                ensure!(msg.sender == sender, "factory signer mismatch");
                authority::change_admin(
                    TOKEN_FACTORY_VERSION,
                    sender,
                    &msg.denom,
                    &msg.new_admin,
                    self,
                )
            }
            SET => {
                let msg: Set = decode(&message.value)?;
                ensure!(msg.sender == sender, "factory signer mismatch");
                authority::set_metadata(TOKEN_FACTORY_VERSION, true, sender, &msg.metadata, self)
            }
            _ => anyhow::bail!("unexpected token authority message"),
        };
        match result {
            Ok(()) => Ok(Outcome::Applied(Vec::new())),
            Err(authority::Error::Unauthorized) => Ok(Outcome::Rejected(3)),
            Err(authority::Error::Keeper(error)) => Err(error),
            Err(authority::Error::Capability) => {
                anyhow::bail!("unexpected v33 metadata capability")
            }
        }
    }
}

impl<S: Store> authority::Keeper for Registration<'_, S> {
    type Error = anyhow::Error;

    fn read_admin(&mut self, denom: &str) -> Result<String> {
        let key = keys::authority_key(denom);
        let bytes = self.get(keys::STORE, &key)?.unwrap_or_default();
        decode(&bytes)
    }

    fn write_admin(&mut self, denom: &str, admin: &str) -> Result<()> {
        register::Keeper::set_admin(self, denom, admin)
    }
}

impl<S: Store> authority::MetadataKeeper for Registration<'_, S> {
    type Metadata = Metadata;

    fn validate<'a>(&mut self, record: &'a Metadata) -> Result<&'a str> {
        validate_metadata(record)
    }

    fn install(&mut self, record: &Metadata) -> Result<()> {
        self.put(
            "bank",
            bank::denom_key(bank::DENOM_METADATA, record.base.as_bytes()),
            record.encode_to_vec(),
        )
    }
}
