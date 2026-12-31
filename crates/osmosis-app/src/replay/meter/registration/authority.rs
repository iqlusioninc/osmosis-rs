//! v33 factory administration, including the order of reads on a handoff.

use cosmos_sdk_types::{
    metadata,
    tokenfactory::{authority, parts},
};
use osmosis_state::{Changes, TOKEN_FACTORY_VERSION};

use super::{
    Any, Metadata, Meter, Outcome, Registration, Store, balances, bank, decode, keys, register,
};
use anyhow::{Context as _, Result};
use cosmos_sdk_types::DenomRules;
use prost::Message;

pub(in crate::replay) const CHANGE: &str = "/osmosis.tokenfactory.v1beta1.MsgChangeAdmin";
pub(in crate::replay) const SET: &str = "/osmosis.tokenfactory.v1beta1.MsgSetDenomMetadata";

#[derive(Clone, Message)]
pub(in crate::replay) struct Change {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(string, tag = "2")]
    pub(in crate::replay) denom: String,
    #[prost(string, tag = "3")]
    pub(in crate::replay) new_admin: String,
}

#[derive(Clone, Message)]
pub(in crate::replay) struct Set {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, required, tag = "2")]
    pub(in crate::replay) metadata: Metadata,
}

fn bank_record(
    record: &Metadata,
) -> (
    metadata::Record<'_>,
    impl Iterator<Item = metadata::Unit<'_>>,
) {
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
    let fields = metadata::Record {
        metadata: fields,
        description: &record.description,
        uri: &record.uri,
        uri_hash: &record.uri_hash,
    };
    (fields, units)
}

fn validate_metadata(record: &Metadata) -> Result<&str> {
    let (fields, units) = bank_record(record);
    fields
        .metadata
        .validate(DenomRules::for_sdk(crate::SDK_VERSION), units)
        .map_err(|e| anyhow::Error::msg(e.to_string()))?;
    Ok(&record.base)
}

#[cfg(feature = "wasm-runtime")]
impl Set {
    pub(in crate::replay) fn metadata_text(&self) -> String {
        let (record, units) = bank_record(&self.metadata);
        record.compact_text(units)
    }
}

fn check_denom(denom: &str) -> Result<()> {
    crate::fees::validate_denom(denom)?;
    let (creator, _) = parts(denom).context("expected token factory denomination")?;
    balances::address(creator)?;
    Ok(())
}

pub(in crate::replay) enum Update {
    Change(Change),
    Set(Set),
}

impl Update {
    #[cfg(feature = "wasm-runtime")]
    pub(in crate::replay) fn change(sender: &str, denom: String, new_admin: String) -> Self {
        Self::Change(Change {
            sender: sender.to_owned(),
            denom,
            new_admin,
        })
    }

    pub(in crate::replay) fn decode(url: &str, bytes: &[u8]) -> Result<Self> {
        match url {
            CHANGE => Ok(Self::Change(decode(bytes)?)),
            SET => Ok(Self::Set(decode(bytes)?)),
            _ => anyhow::bail!("unexpected token authority message"),
        }
    }

    pub(in crate::replay) fn sender(&self) -> &str {
        match self {
            Self::Change(msg) => &msg.sender,
            Self::Set(msg) => &msg.sender,
        }
    }

    pub(in crate::replay) fn validate(&self) -> Result<()> {
        balances::address(self.sender())?;
        match self {
            Self::Change(msg) => {
                balances::address(&msg.new_admin)?;
                check_denom(&msg.denom)
            }
            Self::Set(msg) => check_denom(validate_metadata(&msg.metadata)?),
        }
    }

    pub(in crate::replay) fn run(
        &self,
        store: &impl Store,
        writes: &mut Changes,
        meter: Option<&mut Meter>,
    ) -> Result<Outcome> {
        let mut keeper = Registration {
            store,
            writes,
            locked: &[],
            meter,
        };
        let result = match self {
            Self::Change(msg) => authority::change_admin(
                TOKEN_FACTORY_VERSION,
                &msg.sender,
                &msg.denom,
                &msg.new_admin,
                &mut keeper,
            ),
            Self::Set(msg) => authority::set_metadata(
                TOKEN_FACTORY_VERSION,
                true,
                &msg.sender,
                &msg.metadata,
                &mut keeper,
            ),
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

pub(super) fn validate(message: &Any) -> Result<()> {
    Update::decode(&message.type_url, &message.value)?.validate()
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
