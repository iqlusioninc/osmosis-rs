//! SDK account, bank balance and module address encodings.

use anyhow::{Result, ensure};
use cosmos_sdk_coins::bank::{SupplyChange, supply_write};
use cosmos_sdk_store::{bank as layout, length_prefixed};
use osmosis_state::{Changes, Store};

use crate::codec::amount;
use crate::fees::{Int, validate_denom};

pub(crate) fn address(s: &str) -> Result<Vec<u8>> {
    ensure!(
        s.len() <= 90 && !s.bytes().any(|b| b.is_ascii_uppercase()),
        "expected lowercase Osmosis address"
    );
    let addr = cosmos_sdk_types::address::bech32::Codec::Sdk("osmo").decode(s.as_bytes())?;
    ensure!(
        matches!(addr.len(), 20 | 32),
        "invalid Osmosis address length"
    );
    Ok(addr)
}

pub(crate) use cosmos_sdk_types::address::module;

pub(crate) fn prefix(owner: &[u8]) -> Result<Vec<u8>> {
    Ok(layout::balance_prefix(&length_prefixed(owner)?))
}

fn key(owner: &[u8], denom: &str) -> Result<Vec<u8>> {
    validate_denom(denom)?;
    Ok(layout::balance_key(
        &length_prefixed(owner)?,
        denom.as_bytes(),
    ))
}

/// Read an account or contract balance in base units at the store's height.
/// Only an absent key yields a default zero. Propagate proof or storage errors.
pub fn balance(store: &(impl Store + ?Sized), owner: &str, denom: &str) -> Result<Int> {
    balance_for(store, &address(owner)?, denom)
}

fn balance_for(store: &(impl Store + ?Sized), owner: &[u8], denom: &str) -> Result<Int> {
    balance_of(owner, denom, |key| store.get("bank", key))
}

pub(crate) fn balance_of(
    owner: &[u8],
    denom: &str,
    read: impl FnOnce(&[u8]) -> Result<Option<Vec<u8>>>,
) -> Result<Int> {
    validate_denom(denom)?;
    cosmos_sdk_coins::bank::get_balance(
        &length_prefixed(owner)?,
        denom.as_bytes(),
        read,
        stored_amount,
    )
}

/// Total and spendable amounts in the same denomination at the same height.
#[derive(Debug, PartialEq, Eq)]
pub struct SpendableBalance {
    /// Bank balance, including any locked coins.
    pub total: Int,
    /// Amount available after subtracting unvested, undelegated coins.
    pub spendable: Int,
}

/// Reproduce the v33 bank keeper's single-denomination spendable query.
/// Only vesting accounts require the downtime detector's last block time.
/// An unrecognized account or unavailable proof stops the query.
pub fn spendable_balance(
    store: &(impl Store + ?Sized),
    owner: &str,
    denom: &str,
) -> Result<SpendableBalance> {
    let owner = address(owner)?;
    let total = balance_for(store, &owner, denom)?;
    let locked = locked_balance(store, &owner, denom)?;
    let spendable = cosmos_sdk_coins::bank::spendable_coin(&total, &locked)?;
    Ok(SpendableBalance { total, spendable })
}

fn locked_balance(store: &(impl Store + ?Sized), owner: &[u8], denom: &str) -> Result<Int> {
    use crate::codec::decode;
    use anyhow::Context as _;
    use celestia_proto::cosmos::auth::v1beta1::{BaseAccount, ModuleAccount};

    let Some(raw) = store.get("acc", &cosmos_sdk_store::auth::account_key(owner))? else {
        return Ok(Int::zero());
    };
    let wrapper: celestia_proto::Any = decode(&raw)?;
    let base: BaseAccount = match wrapper.type_url.as_str() {
        "/cosmos.auth.v1beta1.BaseAccount" => decode(&wrapper.value)?,
        "/cosmos.auth.v1beta1.ModuleAccount" => {
            let module: ModuleAccount = decode(&wrapper.value)?;
            module.base_account.context("missing module base account")?
        }
        url => {
            let vesting = crate::vesting::Account::decode(url, &wrapper.value, owner)?;
            let (seconds, _) = crate::clock::last_block_time(store)?;
            let locked = vesting.locked(seconds)?;
            return Ok(locked_amount(&locked, denom));
        }
    };
    ensure!(address(&base.address)? == owner, "account address mismatch");
    Ok(Int::zero())
}

pub(crate) fn native_supply(
    denom: &str,
    read: impl FnOnce(&[u8]) -> Result<Option<Vec<u8>>>,
) -> Result<Int> {
    validate_denom(denom)?;
    cosmos_sdk_coins::bank::get_supply(denom.as_bytes(), read, amount)
}

/// Total bank supply for a base denomination. An absent supply key
/// represents zero, including after the last voucher is burned.
pub fn supply(store: &(impl Store + ?Sized), denom: &str) -> Result<Int> {
    native_supply(denom, |key| store.get("bank", key))
}

/// Stargate follows the release's bank query. Mint, burn and native
/// Wasm still read the raw supply directly.
#[cfg(feature = "wasm-runtime")]
pub(crate) fn supply_of(
    denom: &str,
    mut read: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>>,
) -> Result<Int> {
    use cosmos_sdk_coins::bank::SupplyField;

    validate_denom(denom)?;
    cosmos_sdk_coins::bank::supply_of(
        crate::SDK_VERSION,
        denom.as_bytes(),
        |field, key| {
            let Some(bytes) = read(key)? else {
                return Ok(None);
            };
            let value = match field {
                SupplyField::Total => amount(&bytes)?,
                SupplyField::Offset => {
                    let offset = Int::unmarshal(&bytes)?;
                    ensure!(offset.marshal() == bytes, "noncanonical supply offset");
                    offset
                }
            };
            Ok(Some(value))
        },
        anyhow::Error::new,
    )
}

/// The v33 SDK's BalanceValueCodec also reads pre-migration Coin
/// values. The denomination comes from the key in either encoding.
/// Keep this fallback local to stored balances, never transaction amounts.
pub(crate) fn stored_amount(raw: &[u8]) -> Result<Int> {
    Ok(cosmos_sdk_coins::bank::BalanceCodec::Canonical.decode(raw)?)
}

/// A debit on a known balance failed. Store and codec errors must
/// propagate separately, even when their message is identical.
#[derive(Debug)]
pub(crate) struct InsufficientBalance;

impl std::fmt::Display for InsufficientBalance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("insufficient balance")
    }
}

impl std::error::Error for InsufficientBalance {}

fn locked_amount(locked: &[(String, Int)], denom: &str) -> Int {
    cosmos_sdk_types::coins::find(locked, denom, |c| &c.0).map_or_else(Int::zero, |c| c.1.clone())
}

fn after_debit(denom: &str, balance: &Int, value: &Int, locked: &[(String, Int)]) -> Result<Int> {
    use cosmos_sdk_coins::bank::{DebitError, debit_unlocked};

    debit_unlocked(
        crate::SDK_VERSION,
        denom,
        balance,
        &locked_amount(locked, denom),
        value,
    )
    .map_err(|error| match error {
        DebitError::InsufficientFunds(_) => InsufficientBalance.into(),
        other => other.into(),
    })
}

pub(crate) fn transfer(
    store: &impl Store,
    changes: &mut Changes,
    from: &[u8],
    to: &[u8],
    denom: &str,
    value: &Int,
) -> Result<()> {
    transfer_unlocked(store, changes, from, to, denom, value, &[])
}

/// Transfer only spendable funds, retaining the locked balance on the sender.
pub(crate) fn transfer_unlocked(
    store: &impl Store,
    changes: &mut Changes,
    from: &[u8],
    to: &[u8],
    denom: &str,
    value: &Int,
    locked: &[(String, Int)],
) -> Result<()> {
    ensure!(!value.is_negative(), "negative transfer");
    if value.is_zero() {
        return Ok(());
    }
    let debit = key(from, denom)?;
    let credit = key(to, denom)?;
    let balance = |key: &[u8]| -> Result<Int> {
        let Some(raw) = changes.get(store, "bank", key)? else {
            return Ok(Int::zero());
        };
        stored_amount(&raw)
    };
    let start = balance(&debit)?;
    let left = after_debit(denom, &start, value, locked)?;
    if from == to {
        // Go debits and then credits the same account. Validate the debit
        // first and keep the write even when the final amount is unchanged.
        return write(changes, from, denom, start);
    }
    let received = balance(&credit)?.checked_add(value)?;
    write(changes, from, denom, left)?;
    write(changes, to, denom, received)
}

/// Update one balance in a payment cache. A sender must be able to
/// cover the full debit before any outputs, even a payment to itself.
pub(crate) fn adjust(
    store: &impl Store,
    changes: &mut Changes,
    owner: &[u8],
    denom: &str,
    delta: &Int,
) -> Result<()> {
    adjust_unlocked(store, changes, owner, denom, delta, &[])
}

pub(crate) fn adjust_unlocked(
    store: &impl Store,
    changes: &mut Changes,
    owner: &[u8],
    denom: &str,
    delta: &Int,
    locked: &[(String, Int)],
) -> Result<()> {
    let current = changes
        .get(store, "bank", &key(owner, denom)?)?
        .as_deref()
        .map(stored_amount)
        .transpose()?
        .unwrap_or_else(Int::zero);
    let next = if delta.is_negative() {
        after_debit(denom, &current, &delta.neg(), locked)?
    } else {
        current.checked_add(delta)?
    };
    write(changes, owner, denom, next)
}

/// Issue coins to a module account. Write supply even when the protocol
/// burns the same principal before the transaction ends.
pub(crate) fn mint(
    store: &impl Store,
    changes: &mut Changes,
    module: &[u8],
    denom: &str,
    value: &Int,
) -> Result<()> {
    ensure!(value.is_positive(), "expected a positive mint amount");
    change_supply(store, changes, module, denom, value, SupplyChange::Mint)
}

/// Burn an existing module balance. Check both amounts before publishing
/// either write, even when a later message would discard the whole cache.
pub(crate) fn burn(
    store: &impl Store,
    changes: &mut Changes,
    module: &[u8],
    denom: &str,
    value: &Int,
) -> Result<()> {
    ensure!(value.is_positive(), "expected a positive burn amount");
    change_supply(store, changes, module, denom, value, SupplyChange::Burn)
}

fn change_supply(
    store: &impl Store,
    changes: &mut Changes,
    module: &[u8],
    denom: &str,
    value: &Int,
    change: SupplyChange,
) -> Result<()> {
    let current = changes
        .get(store, "bank", &key(module, denom)?)?
        .as_deref()
        .map(stored_amount)
        .transpose()?
        .unwrap_or_else(Int::zero);
    let balance = match change {
        SupplyChange::Mint => current.checked_add(value)?,
        SupplyChange::Burn => {
            let left = current.checked_sub(value)?;
            ensure!(!left.is_negative(), "insufficient module funds");
            left
        }
    };
    // The signed query offset never participates in token accounting.
    let total = supply(&changes.overlay(store), denom)?;
    let issued = change.apply(crate::SDK_VERSION, denom, &total, value)?;
    write(changes, module, denom, balance)?;
    apply_write(changes, supply_write(denom.as_bytes(), &issued))
}

fn write(changes: &mut Changes, owner: &[u8], denom: &str, amount: Int) -> Result<()> {
    let value = (!amount.is_zero()).then(|| amount.marshal());
    let writes = layout::balance_writes(
        crate::SDK_VERSION,
        &length_prefixed(owner)?,
        denom.as_bytes(),
        value,
    );
    for write in writes {
        apply_write(changes, write)?;
    }
    Ok(())
}

fn apply_write(changes: &mut Changes, write: layout::Write) -> Result<()> {
    match write {
        layout::Write::Set(key, value) => changes.set("bank", key, value),
        layout::Write::Remove(key) => changes.remove("bank", key),
        layout::Write::InsertIfMissing(..) => anyhow::bail!("unexpected legacy bank layout"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Empty;

    impl Store for Empty {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }
    }

    #[test]
    fn missing_and_malformed_balances_are_distinct() -> Result<()> {
        let owner = "osmo1ykzdxdwpudgy4lew7mpae9cfayk4m9lrzz3kqc";
        assert!(balance(&Empty, owner, "uosmo")?.is_zero());
        assert!(balance(&Empty, owner, "1uosmo").is_err());
        assert!(balance(&Empty, &owner.to_uppercase(), "uosmo").is_err());
        assert!(balance(&Empty, "osmo1bad", "uosmo").is_err());
        assert!(stored_amount(&[]).is_err());
        Ok(())
    }

    #[test]
    fn paying_oneself_validates_the_debit_and_keeps_the_credit_write() -> Result<()> {
        let owner = [7; 32];
        let debit = key(&owner, "uosmo")?;
        let mut pending = Changes::default();
        let encoded = b"\x0a\x05uosmo\x12\x01\x31".to_vec();
        pending.set("bank", debit.clone(), encoded.clone());
        assert!(
            transfer(
                &Empty,
                &mut pending,
                &owner,
                &owner,
                "uosmo",
                &amount(b"2")?
            )
            .is_err()
        );
        assert_eq!(pending.get(&Empty, "bank", &debit)?, Some(encoded));
        transfer(
            &Empty,
            &mut pending,
            &owner,
            &owner,
            "uosmo",
            &amount(b"1")?,
        )?;
        assert_eq!(pending.get(&Empty, "bank", &debit)?, Some(b"1".to_vec()));
        Ok(())
    }

    #[test]
    fn transfers_read_both_formats_and_write_plain_amounts() -> Result<()> {
        let from = [7; 20];
        let to = [8; 20];
        let debit = key(&from, "uosmo")?;
        let credit = key(&to, "uosmo")?;
        let mut changes = Changes::default();
        changes.set("bank", debit.clone(), b"\x0a\x04coin\x12\x041000".to_vec());
        changes.set("bank", credit.clone(), b"47".to_vec());
        transfer(&Empty, &mut changes, &from, &to, "uosmo", &amount(b"12")?)?;
        assert_eq!(changes.get(&Empty, "bank", &debit)?, Some(b"988".to_vec()));
        assert_eq!(changes.get(&Empty, "bank", &credit)?, Some(b"59".to_vec()));
        for owner in [from, to] {
            let index = [&b"\x03uosmo\x00\x14"[..], &owner].concat();
            assert_eq!(changes.get(&Empty, "bank", &index)?, Some(vec![]));
        }
        Ok(())
    }

    #[test]
    fn mint_and_burn_leave_the_query_offset_alone() -> Result<()> {
        let owner = module("transfer");
        let mut changes = Changes::default();
        let offset = layout::denom_key(layout::SUPPLY_OFFSET, b"ucoin");
        changes.set("bank", offset.clone(), b"-2".to_vec());
        mint(&Empty, &mut changes, &owner, "ucoin", &amount(b"7")?)?;
        burn(&Empty, &mut changes, &owner, "ucoin", &amount(b"3")?)?;
        let view = changes.overlay(&Empty);
        assert_eq!(supply(&view, "ucoin")?, amount(b"4")?);
        #[cfg(feature = "wasm-runtime")]
        assert_eq!(
            supply_of("ucoin", |key| view.get("bank", key))?,
            amount(b"2")?
        );
        assert_eq!(view.get("bank", &offset)?, Some(b"-2".to_vec()));
        Ok(())
    }

    #[test]
    fn last_burn_removes_supply_and_checks_funds_before_writing() -> Result<()> {
        let owner = module("transfer");
        let balance = key(&owner, "ucoin")?;
        let supply = layout::denom_key(layout::SUPPLY, b"ucoin");
        let mut changes = Changes::default();
        changes.set("bank", balance.clone(), b"5".to_vec());
        changes.set("bank", supply.clone(), b"4".to_vec());
        let five = amount(b"5")?;
        let Err(error) = burn(&Empty, &mut changes, &owner, "ucoin", &five) else {
            anyhow::bail!("burn accepted a negative total");
        };
        assert_eq!(error.to_string(), "negative coin amount: -1ucoin");
        assert_eq!(changes.get(&Empty, "bank", &supply)?, Some(b"4".to_vec()));
        assert_eq!(changes.get(&Empty, "bank", &balance)?, Some(b"5".to_vec()));
        changes.set("bank", supply.clone(), b"5".to_vec());
        burn(&Empty, &mut changes, &owner, "ucoin", &five)?;
        assert_eq!(changes.get(&Empty, "bank", &balance)?, None);
        assert_eq!(changes.get(&Empty, "bank", &supply)?, None);
        assert_eq!(changes.iter().count(), 3);
        Ok(())
    }

    #[test]
    fn fallback_only_accepts_complete_coins_with_canonical_amounts() {
        assert!(amount(b"\x0a\x04coin\x12\x041000").is_err());
        assert!(stored_amount(b"\x0a\x04coin\x12\x04100").is_err());
        assert!(stored_amount(b"\x0a\x04coin\x12\x0201").is_err());
        assert!(stored_amount(b"\x0a\x04coin\x12\x02-1").is_err());
        assert!(stored_amount(&[0x0a; 212]).is_err());
        assert!(stored_amount(&[&b"\x0a\x04coin\x12\x4e"[..], &[b'9'; 78]].concat()).is_err());
    }
}

#[cfg(test)]
mod spendable_tests;
