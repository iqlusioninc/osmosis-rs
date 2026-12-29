//! A lower bound for a direct ICS-20 return. The rate limiter runs on
//! the message gas meter after the voucher burn. Count the SDK store
//! operations, including the transient transfer-module balance, even when
//! the final state cancels a write. VM instructions and nested queries
//! are outside this bound, so it can prove exhaustion but not final gas.

use super::{KV, Meter, balances};
use anyhow::{Context as _, Result, ensure};
use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;
use cosmos_sdk_gas::TransactionGas;
use cosmos_sdk_ibc::{
    host,
    transfer::{self, PORT_ID},
};
use cosmos_sdk_math::Int;
use cosmos_sdk_store::{bank, length_prefixed, tokenfactory, wasmd};
use osmosis_state::{Changes, Store};

impl Meter {
    // Only enter after the debit is valid. A missing proof or malformed
    // amount remains a replay error, never a contract rejection.
    pub(in crate::replay) fn burn(
        mut self,
        store: &impl Store,
        debits: &Changes,
        msg: &MsgTransfer,
        value: &Int,
        limiter: &str,
    ) -> Result<TransactionGas> {
        let result = self.before_sudo(store, debits, msg, value, limiter);
        if self.0.first_out_of_gas().is_some() {
            return Err(crate::wasm::StorageOutOfGas.into());
        }
        result?;
        Ok(self.0)
    }

    fn before_sudo(
        &mut self,
        store: &impl Store,
        debits: &Changes,
        msg: &MsgTransfer,
        value: &Int,
        limiter: &str,
    ) -> Result<()> {
        let denom = &msg.token.as_ref().context("missing voucher")?.denom;
        let hash = transfer::voucher_hash(denom)
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .context("expected a voucher")?;
        let owner = balances::address(&msg.sender)?;
        let module = balances::module(PORT_ID);
        ensure!(owner != module, "expected a user voucher return");
        self.read(store, PORT_ID, transfer::PARAMS_KEY)?;
        self.read(store, "bank", bank::PARAMS)?;
        self.charge(KV.has())?;
        let enabled = bank::denom_key(bank::SEND_ENABLED, denom.as_bytes());
        if let Some(raw) = store.get("bank", &enabled)? {
            self.cached(&enabled, &raw)?;
        }
        self.read(
            store,
            "ibc",
            &host::channel_key(PORT_ID, &msg.source_channel),
        )?;
        let path = host::channel_capability_path(PORT_ID, &msg.source_channel);
        let cap = cosmos_sdk_capability::rev_capability_key(PORT_ID, &path);
        // The verified owners populate an in-memory big-endian uint64.
        self.cached(&cap, &[0; 8])?;
        self.read(store, PORT_ID, &crate::IBC_HOST.denom_key(&hash))?;
        self.account(store, &module)?;
        let hook = tokenfactory::before_send_hook_key(denom);
        ensure!(
            self.get(store, "tokenfactory", &hook)?.is_none(),
            "unsupported transfer hook"
        );
        self.cached(&hook, &[])?;
        self.account(store, &owner)?;

        let mut credit = Changes::default();
        balances::adjust(store, &mut credit, &module, denom, value)?;
        let middle = credit.overlay(store);
        let after = debits.overlay(store);
        self.denom_balance(store, &after, &owner, denom)?;
        self.denom_balance(store, &middle, &module, denom)?;
        self.charge(KV.has())?;
        self.account(store, &module)?;
        self.account(store, &module)?;
        self.denom_balance(&middle, &after, &module, denom)?;
        let supply = bank::denom_key(bank::SUPPLY, denom.as_bytes());
        self.read(store, "bank", &supply)?;
        match after.get("bank", &supply)? {
            Some(raw) => self.set(&supply, &raw)?,
            None => self.charge(KV.delete())?,
        }

        self.read(store, "params", b"rate-limited-ibc/contract")?;
        let addr = balances::address(limiter)?;
        self.read(store, wasmd::STORE, &wasmd::contract_key(&addr))?;
        let id = crate::wasm::contract_code_id(store, &addr)?;
        self.read(store, wasmd::STORE, &wasmd::code_key(id))?;
        self.charge(KV.has())?;
        // wasmd v0.54.12 DefaultInstanceCostDiscount is the minimum
        // setup charge, including for a pinned or previously used code.
        self.0
            .consume(
                cosmos_sdk_wasmd::events::setup_cost(true),
                "Loading CosmWasm module: sudo",
            )
            .map_err(|e| anyhow::anyhow!("contract setup gas: {e:?}"))?;
        Ok(())
    }

    fn denom_balance(
        &mut self,
        before: &impl Store,
        after: &impl Store,
        owner: &[u8],
        denom: &str,
    ) -> Result<()> {
        let key = bank::balance_key(&length_prefixed(owner)?, denom.as_bytes());
        self.get(before, "bank", &key)?;
        self.set_denom_balance(owner, denom, after.get("bank", &key)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celestia_proto::cosmos::base::v1beta1::Coin;
    use cosmos_sdk_store::auth;

    // Model the encoded lengths observed in the v33 keeper trace at
    // 79,270,125. Only the bank amounts and code ID need decoding here.
    const USER: &str = "osmo1g32lq8few2695px392lfm2z76dux7t2ym0hj56";
    const LIMITER: &str = "osmo17r7qdw2zk6jyw62cvwm6flmhtj9q7zd26r8zc6sqyf0pnaq46cfss8hgxg";

    struct Parent;

    impl Store for Parent {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            let account = balances::address(USER)?;
            let module = balances::module(PORT_ID);
            Ok(match (store, key.len()) {
                ("transfer", 6) => Some(vec![0; 4]),
                ("transfer", 33) => Some(vec![0; 27]),
                ("bank", 1) => Some(vec![0; 2]),
                ("bank", 69) if key[0] == bank::SEND_ENABLED => None,
                ("bank", 69) if key[0] == bank::SUPPLY => Some(b"3000000000000".to_vec()),
                ("bank", 90) if key[2..22] == account => Some(b"2917261".to_vec()),
                ("bank", 90) if key[2..22] == module => None,
                ("ibc", 45) => Some(vec![0; 52]),
                ("acc", _) if key == auth::account_key(&account) => Some(vec![0; 161]),
                ("acc", _) if key == auth::account_key(&module) => Some(vec![0; 115]),
                ("tokenfactory", 90) => None,
                ("params", 25) => Some(vec![0; 65]),
                ("wasm", 33) => {
                    let mut record = vec![8, 0xf1, 0x0e, 0x12, 119];
                    record.resize(124, b'a');
                    Some(record)
                }
                ("wasm", _) if key == wasmd::code_key(1905) => Some(vec![0; 83]),
                _ => anyhow::bail!("unexpected {store} key {key:?}"),
            })
        }
    }

    #[test]
    fn voucher_burn_includes_transient_module_balance_and_setup() -> Result<()> {
        let denom = format!("ibc/{}", "AB".repeat(32));
        let value = Int::from_u64(2_917_261);
        let msg = MsgTransfer {
            source_port: PORT_ID.into(),
            source_channel: "channel-0".into(),
            token: Some(Coin {
                denom: denom.clone(),
                amount: value.to_string(),
            }),
            sender: USER.into(),
            ..Default::default()
        };
        let mut debits = Changes::default();
        balances::burn(
            &Parent,
            &mut debits,
            &balances::address(USER)?,
            &denom,
            &value,
        )?;
        let run = |limit| {
            let mut meter = Meter(TransactionGas::new(limit));
            assert!(meter.0.consume(75_046, "ante").is_ok());
            meter.burn(&Parent, &debits, &msg, &value, LIMITER)
        };
        assert_eq!(run(121_282)?.consumed(), 121_282);
        assert!(run(121_281).is_err_and(|e| e.is::<crate::wasm::StorageOutOfGas>()));
        Ok(())
    }
}
