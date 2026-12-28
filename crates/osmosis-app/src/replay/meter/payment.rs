//! Meter native sends, including v33 account creation and the collection
//! index writes that are overwritten later in the same transaction.

use anyhow::Result;
use cosmos_sdk_store::{auth, bank};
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

    pub(super) fn native_send(
        &mut self,
        store: &impl Store,
        writes: &Changes,
        tx: &tx::Authenticated,
    ) -> Result<()> {
        let msg: send::Send = decode(&tx.messages[0].value)?;
        let to = balances::address(&msg.to)?;
        let after = writes.overlay(store);

        self.read(store, "bank", bank::PARAMS)?;
        self.charge(KV.has())?;
        let key = bank::denom_key(bank::SEND_ENABLED, DENOM.as_bytes());
        if let Some(enabled) = store.get("bank", &key)? {
            self.cached(&key, &enabled)?;
        }
        self.send_hooks(store)?;
        self.account(store, &tx.address)?;
        if tx.address == to {
            // Reconstruct the intermediate debit. Crediting a self-send
            // reads that balance even when the final value is unchanged.
            let mut debit = Changes::default();
            let value = amount(&msg.coins[0].amount)?;
            balances::adjust(store, &mut debit, &to, DENOM, &value.neg())?;
            let middle = debit.overlay(store);
            self.balance(store, &middle, &to)?;
            self.balance(&middle, &after, &to)?;
        } else {
            self.balance(store, &after, &tx.address)?;
            self.balance(store, &after, &to)?;
        }

        self.charge(KV.has())?;
        let key = auth::account_key(&to);
        if store.get("acc", &key)?.is_none() {
            let allocation = tx::allocate(|k| self.get(store, "acc", k))?;
            self.set(allocation.key, &allocation.value)?;
            self.write_account(&to, allocation.number, None, read(&after, "acc", &key)?)?;
        }
        Ok(())
    }
}
