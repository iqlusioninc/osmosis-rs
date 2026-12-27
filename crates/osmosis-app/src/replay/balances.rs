//! SDK account, bank balance and module address encodings.

use anyhow::{Result, ensure};
use bech32::{FromBase32 as _, Variant};
use osmosis_state::{Changes, Store};
use sha2::{Digest as _, Sha256};

use super::{Int, amount};

pub(super) fn address(s: &str) -> Result<Vec<u8>> {
    ensure!(
        s.len() <= 90 && !s.bytes().any(|b| b.is_ascii_uppercase()),
        "expected lowercase Osmosis address"
    );
    let (hrp, digits, variant) = bech32::decode(s)?;
    ensure!(
        hrp == "osmo" && variant == Variant::Bech32,
        "wrong address format"
    );
    let addr = Vec::from_base32(&digits)?;
    ensure!(
        matches!(addr.len(), 20 | 32),
        "invalid Osmosis address length"
    );
    Ok(addr)
}

pub(super) fn module(name: &str) -> [u8; 20] {
    let hash = Sha256::digest(name.as_bytes());
    let mut out = [0; 20];
    out.copy_from_slice(&hash[..20]);
    out
}

fn key(owner: &[u8], denom: &str) -> Result<Vec<u8>> {
    ensure!(
        (3..=128).contains(&denom.len()),
        "invalid bank denomination length"
    );
    let prefix = [2, u8::try_from(owner.len())?];
    Ok([&prefix[..], owner, denom.as_bytes()].concat())
}

pub(super) fn transfer(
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
    ensure!(from != to, "self-transfer unsupported");
    let debit = key(from, denom)?;
    let credit = key(to, denom)?;
    let balance = |key: &[u8]| -> Result<Int> {
        let Some(raw) = changes.get(store, "bank", key)? else {
            return Ok(Int::zero());
        };
        amount(&raw)
    };
    let left = balance(&debit)?.checked_sub(value)?;
    ensure!(!left.is_negative(), "insufficient balance");
    let received = balance(&credit)?.checked_add(value)?;
    write(changes, debit, from, denom, left)?;
    write(changes, credit, to, denom, received)
}

fn write(
    changes: &mut Changes,
    key: Vec<u8>,
    owner: &[u8],
    denom: &str,
    amount: Int,
) -> Result<()> {
    // collections.IndexedMap updates the reverse pair even when it was
    // already present. Each reference stores an empty, versioned leaf.
    let owner_key = [
        &[3][..],
        denom.as_bytes(),
        &[0, u8::try_from(owner.len())?],
        owner,
    ]
    .concat();
    if amount.is_zero() {
        changes.remove("bank", key);
        changes.remove("bank", owner_key);
    } else {
        changes.set("bank", key, amount.marshal());
        changes.set("bank", owner_key, Vec::new());
    }
    Ok(())
}
