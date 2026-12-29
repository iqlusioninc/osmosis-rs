//! SDK account, bank balance and module address encodings.

use anyhow::{Result, ensure};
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
    let key = key(&address(owner)?, denom)?;
    match store.get("bank", &key)? {
        Some(raw) => stored_amount(&raw),
        None => Ok(Int::zero()),
    }
}

fn supply_key(denom: &str) -> Result<Vec<u8>> {
    validate_denom(denom)?;
    Ok(layout::denom_key(layout::SUPPLY, denom.as_bytes()))
}

/// Total bank supply for a base denomination. An absent supply key
/// represents zero, including after the last voucher is burned.
pub fn supply(store: &(impl Store + ?Sized), denom: &str) -> Result<Int> {
    let key = supply_key(denom)?;
    match store.get("bank", &key)? {
        Some(raw) => amount(&raw),
        None => Ok(Int::zero()),
    }
}

/// Stargate follows the release's bank query. Mint, burn and native
/// Wasm still read the raw supply directly.
#[cfg(feature = "wasm")]
pub(crate) fn supply_of(store: &(impl Store + ?Sized), denom: &str) -> Result<Int> {
    use cosmos_sdk_coins::bank::SupplyField;

    validate_denom(denom)?;
    cosmos_sdk_coins::bank::supply_of(
        crate::SDK_VERSION,
        denom.as_bytes(),
        |field, key| {
            let Some(bytes) = store.get("bank", key)? else {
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

fn after_debit(denom: &str, balance: &Int, value: &Int) -> Result<Int> {
    use cosmos_sdk_coins::bank::{DebitError, debit_unlocked};

    debit_unlocked(crate::SDK_VERSION, denom, balance, &Int::zero(), value).map_err(|error| {
        match error {
            DebitError::InsufficientFunds(_) => InsufficientBalance.into(),
            other => other.into(),
        }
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
    // Supported transfer sources have no vesting lock. Unsupported
    // vesting signers remain excluded at admission.
    let left = after_debit(denom, &start, value)?;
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
    let current = changes
        .get(store, "bank", &key(owner, denom)?)?
        .as_deref()
        .map(stored_amount)
        .transpose()?
        .unwrap_or_else(Int::zero);
    let next = if delta.is_negative() {
        after_debit(denom, &current, &delta.neg())?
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
    let credit = key(module, denom)?;
    let supply = supply_key(denom)?;
    let current = changes
        .get(store, "bank", &credit)?
        .as_deref()
        .map(stored_amount)
        .transpose()?
        .unwrap_or_else(Int::zero);
    let total = changes
        .get(store, "bank", &supply)?
        .as_deref()
        .map(amount)
        .transpose()?
        .unwrap_or_else(Int::zero);
    let issued = total.checked_add(value)?;
    write(changes, module, denom, current.checked_add(value)?)?;
    changes.set("bank", supply, issued.marshal());
    Ok(())
}

/// Burn an existing module balance. Staging both updates here keeps a
/// failed debit or supply check from producing a partial bank change.
pub(crate) fn burn(
    store: &impl Store,
    changes: &mut Changes,
    module: &[u8],
    denom: &str,
    value: &Int,
) -> Result<()> {
    use anyhow::Context as _;

    ensure!(value.is_positive(), "expected a positive burn amount");
    let debit = key(module, denom)?;
    let supply = supply_key(denom)?;
    let balance = changes
        .get(store, "bank", &debit)?
        .context("missing module balance")?;
    let total = changes
        .get(store, "bank", &supply)?
        .context("missing supply")?;
    let left = stored_amount(&balance)?.checked_sub(value)?;
    let issued = amount(&total)?.checked_sub(value)?;
    ensure!(!left.is_negative(), "insufficient module funds");
    ensure!(!issued.is_negative(), "burn exceeds bank supply");
    write(changes, module, denom, left)?;
    if issued.is_zero() {
        changes.remove("bank", supply);
    } else {
        changes.set("bank", supply, issued.marshal());
    }
    Ok(())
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
        match write {
            layout::Write::Set(key, value) => changes.set("bank", key, value),
            layout::Write::Remove(key) => changes.remove("bank", key),
            layout::Write::InsertIfMissing(..) => anyhow::bail!("unexpected legacy bank layout"),
        }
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
    fn last_burn_removes_supply_and_checks_funds_before_writing() -> Result<()> {
        let owner = module("transfer");
        let balance = key(&owner, "ucoin")?;
        let supply = supply_key("ucoin")?;
        let mut changes = Changes::default();
        changes.set("bank", balance.clone(), b"5".to_vec());
        changes.set("bank", supply.clone(), b"4".to_vec());
        let five = amount(b"5")?;
        assert!(burn(&Empty, &mut changes, &owner, "ucoin", &five).is_err());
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
