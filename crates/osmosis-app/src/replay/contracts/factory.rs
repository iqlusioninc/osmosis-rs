//! Token factory mints and burns from Wasm contracts. The sender is the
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

pub(super) const BURN: &str = "/osmosis.tokenfactory.v1beta1.MsgBurn";

// MsgMint and MsgBurn have the same wire layout. Field 3 names the
// beneficiary or source, defaulting to the admin when empty.
#[derive(Clone, Message)]
struct SupplyChange {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(message, required, tag = "2")]
    amount: Coin,
    #[prost(string, tag = "3")]
    account: String,
}

#[derive(Clone, Message)]
struct Authority {
    #[prost(string, tag = "1")]
    admin: String,
}

fn module(store: &impl Store, permission: &str) -> Result<[u8; 20]> {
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
            && account.permissions.iter().any(|p| p == permission),
        "invalid token factory module or permission"
    );
    Ok(address)
}

// v33 excludes the configured module accounts, derived from their
// module names as 20-byte addresses. Only support 32-byte Wasm contracts.
// A transmuter has a self-named module account. A vault has a BaseAccount.
fn burner(store: &impl Store, sender: &str, address: &[u8]) -> Result<()> {
    ensure!(address.len() == 32, "expected Wasm contract burner");
    let base = super::contract_account(store, sender, address)?;
    ensure!(
        base.pub_key.is_none() && base.sequence == 0,
        "invalid contract base account"
    );
    Ok(())
}

pub(super) struct Movement {
    pub(super) changes: Changes,
    pub(super) account: String,
    pub(super) coins: String,
}

pub(super) enum Action {
    Mint,
    Burn,
}

pub(super) fn apply(
    store: &impl Store,
    sender: &str,
    bytes: &[u8],
    action: Action,
) -> Result<Movement> {
    movement(store, sender, &decode(bytes)?, action)
}

// Validate and stage a self-burn in a private overlay. Only regular
// submessage dispatch publishes the writes and events.
pub(super) fn price_burn(
    gas: &mut crate::wasm::SudoGas,
    store: &impl Store,
    sender: &str,
    bytes: &[u8],
    requested: Option<u64>,
) -> Result<Changes> {
    use crate::replay::meter::Meter;
    let msg: SupplyChange = decode(bytes)?;
    let staged = movement(store, sender, &msg, Action::Burn)?.changes;
    Meter::pool_submessage(gas, requested, |meter| {
        meter.factory_burn(
            store,
            &staged.overlay(store),
            sender,
            &msg.amount.denom,
            &amount(&msg.amount.amount)?,
        )
    })?;
    Ok(staged)
}

fn movement(
    store: &impl Store,
    sender: &str,
    msg: &SupplyChange,
    action: Action,
) -> Result<Movement> {
    ensure!(msg.sender == sender, "factory signer mismatch");
    balances::address(sender)?;
    let denom = &msg.amount.denom;
    fees::validate_denom(denom)?;
    let value = amount(&msg.amount.amount)?;
    ensure!(value.is_positive(), "zero token factory amount");
    if matches!(action, Action::Mint) {
        let metadata_key = bank::denom_key(bank::DENOM_METADATA, denom.as_bytes());
        let metadata: Metadata = decode(&read(store, "bank", &metadata_key)?)?;
        ensure!(metadata.base == *denom, "factory metadata mismatch");
    }
    let authority: Authority = decode(&read(store, keys::STORE, &keys::authority_key(denom))?)?;
    ensure!(
        authority.admin == sender,
        "unauthorized token factory operation"
    );
    let (creator, _) = cosmos_sdk_types::tokenfactory::parts(denom)
        .context("invalid token factory denomination")?;
    balances::address(creator)?;
    ensure!(
        store
            .get(keys::STORE, &keys::before_send_hook_key(denom))?
            .is_none(),
        "token factory bank hook unsupported"
    );
    let owner = if msg.account.is_empty() {
        sender
    } else {
        &msg.account
    };
    let account = balances::address(owner)?;
    let mut changes = Changes::default();
    match action {
        Action::Mint => {
            tx::existing_recipient(store, &account)?;
            let factory = module(store, "minter")?;
            balances::mint(store, &mut changes, &factory, denom, &value)?;
            balances::transfer(store, &mut changes, &factory, &account, denom, &value)?;
        }
        Action::Burn => {
            ensure!(owner == sender, "third-party factory burn unsupported");
            burner(store, sender, &account)?;
            let factory = module(store, "burner")?;
            balances::transfer(store, &mut changes, &account, &factory, denom, &value)?;
            balances::burn(store, &mut changes, &factory, denom, &value)?;
        }
    }
    Ok(Movement {
        changes,
        account: owner.to_owned(),
        coins: format!("{value}{denom}"),
    })
}

#[cfg(test)]
mod tests;
