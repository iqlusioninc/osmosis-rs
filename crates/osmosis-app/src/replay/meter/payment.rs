//! Meter native sends, including v33 account creation and the collection
//! index writes that are overwritten later in the same transaction.

use anyhow::Result;
use cosmos_sdk_store::auth;
use osmosis_state::{Changes, Store};

use super::{DENOM, KV, Meter};
use crate::replay::{amount, balances, decode, read, send, tx};

impl Meter {
    // The number stays fixed across key and sequence updates. A new
    // recipient has no old number, so its insert has no preceding delete.
    pub(super) fn write_account(
        &mut self,
        owner: &[u8],
        number: u64,
        old: Option<&[u8]>,
        next: Vec<u8>,
    ) -> Result<()> {
        let writes = auth::account_writes(
            crate::SDK_VERSION,
            owner.to_vec(),
            number,
            next,
            |key| -> Result<_> {
                self.cached(key, old.unwrap_or_default())?;
                Ok(old.map(|_| number))
            },
        )?;
        for write in writes {
            match write {
                auth::Write::Remove(_) => self.charge(KV.delete())?,
                auth::Write::Set(key, value) => self.set(&key, &value)?,
                auth::Write::Insert(key, value) => {
                    self.charge(KV.has())?;
                    self.set(&key, &value)?;
                }
            }
        }
        Ok(())
    }

    pub(in crate::replay) fn native_send(
        &mut self,
        store: &impl Store,
        writes: &Changes,
        owner: &[u8],
        message: &[u8],
        code: u32,
    ) -> Result<()> {
        let msg: send::Send = decode(message)?;
        let to = balances::address(&msg.to)?;
        let after = writes.overlay(store);

        self.send_enabled(store, DENOM)?;
        if code == 5 && !send::enabled_for(store, [DENOM])? {
            return Ok(());
        }
        if code == 4 {
            anyhow::ensure!(send::blocked(&to), "recipient was not blocked");
            return Ok(());
        }
        self.send_hooks(store)?;
        self.account(store, owner)?;
        if code == 5 {
            // A rejected debit reads the locked coins and balance, then
            // returns before the first balance write or recipient lookup.
            self.get(store, "bank", &Self::balance_key(owner)?)?;
            return Ok(());
        }
        self.send_balances(store, &after, owner, &to, &msg.coins[0])
    }

    pub(super) fn send_balances(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        from: &[u8],
        to: &[u8],
        coin: &crate::replay::Coin,
    ) -> Result<()> {
        let denom = &coin.denom;
        if from == to {
            // A self-send reads its own intermediate debit.
            let mut debit = Changes::default();
            let value = amount(&coin.amount)?;
            balances::adjust(store, &mut debit, to, denom, &value.neg())?;
            let middle = debit.overlay(store);
            self.denom_balance(store, &middle, to, denom)?;
            self.denom_balance(&middle, after, to, denom)?;
        } else {
            self.denom_balance(store, after, from, denom)?;
            self.denom_balance(store, after, to, denom)?;
        }
        self.recipient_account(store, after, to)
    }

    // Escrow and direct sends both create a base account on first receipt.
    pub(super) fn recipient_account(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        to: &[u8],
    ) -> Result<()> {
        self.charge(KV.has())?;
        if store.get("acc", &auth::account_key(to))?.is_none() {
            self.allocate_account(store, after, to)?;
        }
        Ok(())
    }

    // The caller already charged the recipient existence or module lookup.
    pub(super) fn allocate_account(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        owner: &[u8],
    ) -> Result<()> {
        let allocation = tx::allocate(|key| self.get(store, "acc", key))?;
        self.set(allocation.key, &allocation.value)?;
        self.write_account(
            owner,
            allocation.number,
            None,
            read(after, "acc", &auth::account_key(owner))?,
        )
    }
}
