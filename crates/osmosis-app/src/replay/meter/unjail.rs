//! Charge x/slashing's unjail message, including staking's second read
//! by consensus address and both validator index writes.

use anyhow::Result;
use celestia_proto::cosmos::staking::v1beta1::Validator;
use cosmos_sdk_coins::staking::{PowerReduction, UnjailError};
use cosmos_sdk_store::{address_key, length_prefixed, slashing, staking};
use osmosis_state::Store;

use super::Meter;
use crate::replay::{Delivery, amount, decode, read, staking::power, tx};

impl Meter {
    pub(super) fn unjail(
        &mut self,
        store: &impl Store,
        delivery: &Delivery,
        tx: &tx::Authenticated,
    ) -> Result<()> {
        let field = length_prefixed(&tx.address)?;
        let key = address_key(staking::VALIDATORS, &field);
        let Some(raw) = self.get(store, "staking", &key)? else {
            return Ok(());
        };
        let delegation = staking::delegation(&field, &field);
        if self.get(store, "staking", &delegation)?.is_none() {
            return Ok(());
        }
        // Insufficient stake and an already active operator both stop
        // before reading signing history.
        if delivery.receipt.code != 0 && delivery.receipt.code != UnjailError::StillJailed.code() {
            return Ok(());
        }
        let validator: Validator = decode(&raw)?;
        let cons = length_prefixed(&power::consensus_key(&validator)?.address())?;
        let signing = address_key(slashing::SIGNING_INFO, &cons);
        self.get(store, "slashing", &signing)?;
        if delivery.receipt.code != 0 {
            return Ok(());
        }

        let index = address_key(staking::VALIDATORS_BY_CONS_ADDR, &cons);
        self.read(store, "staking", &index)?;
        self.cached(&key, &raw)?;
        let after = delivery.changes.overlay(store);
        self.set(&key, &read(&after, "staking", &key)?)?;
        let rank = PowerReduction::default().potential(&amount(validator.tokens.as_bytes())?)?;
        self.set(&staking::power_index(rank, &field), &tx.address)
    }
}
