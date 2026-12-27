//! The token factory mint used by transmuter pools. The sender is the
//! executing contract. The currently stored admin can differ from the
//! creator in the denomination.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::{auth::v1beta1::ModuleAccount, bank::v1beta1::Metadata};
use cosmos_sdk_store::{auth, bank, tokenfactory as keys};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::super::{Any, Coin, amount, balances, decode, read, tx};
use crate::fees;

pub(super) const MINT: &str = "/osmosis.tokenfactory.v1beta1.MsgMint";

#[derive(Clone, Message)]
struct Mint {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, required, tag = "2")]
    amount: Coin,
    #[prost(string, tag = "3")]
    mint_to_address: String,
}

#[derive(Clone, Message)]
struct Authority {
    #[prost(string, tag = "1")]
    admin: String,
}

fn minter(store: &impl Store) -> Result<[u8; 20]> {
    let address = balances::module(keys::STORE);
    let wrapper: Any = decode(&read(store, "acc", &auth::account_key(&address))?)?;
    ensure!(
        wrapper.type_url == "/cosmos.auth.v1beta1.ModuleAccount",
        "expected token factory module account"
    );
    let account: ModuleAccount = decode(&wrapper.value)?;
    let base = account
        .base_account
        .context("missing factory base account")?;
    ensure!(
        account.name == keys::STORE
            && balances::address(&base.address)? == address
            && account.permissions.iter().any(|p| p == "minter"),
        "invalid token factory minter"
    );
    Ok(address)
}

pub(super) struct Issued {
    pub(super) changes: Changes,
    pub(super) recipient: String,
    pub(super) coins: String,
}

pub(super) fn mint(store: &impl Store, sender: &str, bytes: &[u8]) -> Result<Issued> {
    let msg: Mint = decode(bytes)?;
    ensure!(msg.sender == sender, "factory signer mismatch");
    balances::address(sender)?;
    let denom = &msg.amount.denom;
    fees::validate_denom(denom)?;
    let value = amount(&msg.amount.amount)?;
    ensure!(value.is_positive(), "zero token factory mint");
    let metadata_key = bank::denom_key(bank::DENOM_METADATA, denom.as_bytes());
    let metadata: Metadata = decode(&read(store, "bank", &metadata_key)?)?;
    ensure!(metadata.base == *denom, "factory metadata mismatch");
    let authority: Authority = decode(&read(store, keys::STORE, &keys::authority_key(denom))?)?;
    ensure!(authority.admin == sender, "unauthorized token factory mint");
    let (creator, _) = cosmos_sdk_types::tokenfactory::parts(denom)
        .context("invalid token factory denomination")?;
    balances::address(creator)?;
    ensure!(
        store
            .get(keys::STORE, &keys::before_send_hook_key(denom))?
            .is_none(),
        "token factory bank hook unsupported"
    );
    let to = if msg.mint_to_address.is_empty() {
        sender
    } else {
        &msg.mint_to_address
    };
    let recipient = balances::address(to)?;
    // Existing base accounts exclude module accounts and do not require
    // allocating a new account number.
    tx::existing_recipient(store, &recipient)?;
    let factory = minter(store)?;
    let mut issued = Changes::default();
    balances::mint(store, &mut issued, &factory, denom, &value)?;
    balances::transfer(store, &mut issued, &factory, &recipient, denom, &value)?;
    Ok(Issued {
        changes: issued,
        recipient: to.to_owned(),
        coins: format!("{value}{denom}"),
    })
}

#[cfg(test)]
mod tests;
