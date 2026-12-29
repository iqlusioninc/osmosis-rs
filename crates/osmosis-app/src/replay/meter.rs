//! Charge the v33 SDK operations that the optimized replay combines.
//! A state proof can supply several keeper reads. Each still costs gas.

#[cfg(feature = "wasm")]
mod burn;
mod delegation;
mod payment;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::auth::v1beta1::Params;
use cosmos_sdk_gas::ante::{Key, SignatureCosts, charge_signature, charge_size};
use cosmos_sdk_gas::{GasConfig, StoreCharge, TransactionGas};
use cosmos_sdk_store::{auth, bank, length_prefixed, tokenfactory, wasmd};
use osmosis_state::{Changes, OrderedStore, Store};

use super::{Any, Delivery, balances, decode, send, staking::delegate::DELEGATE, tx};

const KV: GasConfig = GasConfig::kv();
const SMART_ACTIVE: &[u8] = b"smartaccount/IsSmartAccountActive";
const DENOM: &str = "uosmo";

pub(super) struct Ante<'a> {
    pub fee: &'a tx::FeePayment<'a>,
    pub number: u64,
    pub size: usize,
    pub memo_params: Option<Vec<u8>>,
    pub first_key: Option<Vec<u8>>,
}

pub(super) fn covers(
    store: &impl Store,
    fee: &tx::FeePayment<'_>,
    messages: &[Any],
    had_key: bool,
) -> Result<bool> {
    let [msg] = messages else { return Ok(false) };
    match msg.type_url.as_str() {
        DELEGATE => Ok(had_key && fee.pool.is_none()),
        #[cfg(feature = "wasm")]
        super::ibc::TRANSFER if fee.pool.is_none() => {
            let transfer = super::ibc::decode_transfer(&msg.value)?;
            Ok(transfer
                .token
                .is_some_and(|coin| coin.denom.starts_with("ibc/")))
        }
        send::MSG_SEND => {
            let msg: send::Send = decode(&msg.value)?;
            if !matches!(msg.coins.as_slice(), [coin] if coin.denom == DENOM) {
                return Ok(false);
            }
            match fee.pool {
                None => Ok(true),
                Some(id) => Ok(crate::pools::route_type(store, id)? == 0),
            }
        }
        _ => Ok(false),
    }
}

#[derive(Clone)]
pub(super) struct Meter(TransactionGas);

impl Meter {
    pub(super) fn settle(
        mut self,
        store: &impl OrderedStore,
        tx: &tx::Authenticated,
        height: i64,
        mut delivery: Delivery,
    ) -> Result<Delivery> {
        let charged = match tx.messages[0].type_url.as_str() {
            DELEGATE => self.delegate(store, &delivery.changes, tx, u64::try_from(height)?),
            send::MSG_SEND => self.native_send(store, &delivery, tx),
            _ => anyhow::bail!("unmetered transaction"),
        }
        .and_then(|()| {
            // The post-handler checks the circuit breaker once more.
            self.read(store, "params", SMART_ACTIVE).map(|_| ())
        });
        if self.0.first_out_of_gas().is_some() {
            delivery = Delivery::failed(tx, 11);
        } else {
            charged?;
        }
        delivery.receipt.gas_used = Some(i64::try_from(self.0.consumed())?);
        Ok(delivery)
    }

    fn charge(&mut self, charge: StoreCharge) -> Result<()> {
        self.0
            .consume_store(charge)
            .map_err(|e| anyhow::anyhow!("gas charge {} failed: {e:?}", charge.descriptor))
    }

    fn get(&mut self, store: &impl Store, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        KV.read(key.len(), || store.get(name, key), |cost| self.charge(cost))
    }

    fn read(&mut self, store: &impl Store, name: &str, key: &[u8]) -> Result<Vec<u8>> {
        self.get(store, name, key)?
            .with_context(|| format!("missing metered {name} record"))
    }

    // Charge a repeated read from the same cache or an intermediate value.
    fn cached(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        KV.read(key.len(), || Ok(Some(value)), |cost| self.charge(cost))?;
        Ok(())
    }

    fn set(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        KV.write(key.len(), value.len(), |cost| self.charge(cost))
    }

    fn account(&mut self, store: &impl Store, address: &[u8]) -> Result<()> {
        self.read(store, "acc", &auth::account_key(address))?;
        Ok(())
    }

    fn base_denom(&mut self, store: &impl Store) -> Result<()> {
        self.charge(KV.has())?;
        ensure!(
            self.read(store, "txfees", b"base_denom")? == DENOM.as_bytes(),
            "unsupported base fee token"
        );
        Ok(())
    }

    fn send_enabled(&mut self, store: &impl Store, denom: &str) -> Result<()> {
        self.read(store, "bank", bank::PARAMS)?;
        self.charge(KV.has())?;
        let enabled = bank::denom_key(bank::SEND_ENABLED, denom.as_bytes());
        if let Some(raw) = store.get("bank", &enabled)? {
            self.cached(&enabled, &raw)?;
        }
        Ok(())
    }

    fn send_hooks(&mut self, store: &impl Store) -> Result<()> {
        self.denom_hooks(store, DENOM)
    }

    fn denom_hooks(&mut self, store: &impl Store, denom: &str) -> Result<()> {
        let key = tokenfactory::before_send_hook_key(denom);
        // The token factory calls its blocking and tracking hooks separately.
        ensure!(
            self.get(store, "tokenfactory", &key)?.is_none(),
            "metered token hook unsupported"
        );
        self.cached(&key, &[])
    }

    fn balance_key(owner: &[u8]) -> Result<Vec<u8>> {
        Ok(bank::balance_key(
            &length_prefixed(owner)?,
            DENOM.as_bytes(),
        ))
    }

    fn set_balance(&mut self, owner: &[u8], amount: Option<Vec<u8>>) -> Result<()> {
        self.set_denom_balance(owner, DENOM, amount)
    }

    fn set_denom_balance(
        &mut self,
        owner: &[u8],
        denom: &str,
        amount: Option<Vec<u8>>,
    ) -> Result<()> {
        for op in bank::balance_writes(
            crate::SDK_VERSION,
            &length_prefixed(owner)?,
            denom.as_bytes(),
            amount,
        ) {
            match op {
                bank::Write::Set(key, value) => self.set(&key, &value)?,
                bank::Write::Remove(_) => self.charge(KV.delete())?,
                bank::Write::InsertIfMissing(..) => {
                    anyhow::bail!("unexpected legacy balance index")
                }
            }
        }
        Ok(())
    }

    fn balance(&mut self, before: &impl Store, after: &impl Store, owner: &[u8]) -> Result<()> {
        self.denom_balance(before, after, owner, DENOM)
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

    // In FinalizeBlock, the fee decorator checks registration before
    // IsSufficientFee, ConvertToBaseToken and CalcFeeSpotPrice each
    // consult the base denomination. Both conversion paths look up the
    // fee token again. An in-memory route hit costs the same as a read.
    fn conversion(&mut self, store: &impl Store, fee: &tx::FeePayment<'_>) -> Result<()> {
        self.base_denom(store)?;
        let Some(id) = fee.pool else {
            self.base_denom(store)?;
            return self.base_denom(store);
        };
        let key = tx::fee_token_key(fee.denom);
        self.charge(KV.has())?;
        let registered = self.read(store, "txfees", &key)?;
        self.base_denom(store)?;
        for _ in 0..2 {
            self.base_denom(store)?;
            self.charge(KV.has())?;
            self.cached(&key, &registered)?;
        }
        self.read(store, "poolmanager", &crate::pools::route_key(id))?;
        self.charge(KV.has())?;
        self.read(store, "gamm", &crate::pools::gamm_key(id))?;
        Ok(())
    }

    // Classic v33 ante with one secp256k1 signer.
    // An ante gas failure has a different rollback boundary, so it stops
    // replay before the message meter can classify a failed transaction.
    pub(super) fn ante(
        store: &impl Store,
        writes: &Changes,
        tx: &tx::Authenticated,
        input: Ante<'_>,
    ) -> Result<Self> {
        let Ante {
            fee,
            number,
            size,
            memo_params,
            first_key,
        } = input;
        let mut meter = Self(TransactionGas::new(u64::try_from(tx.gas_wanted)?));
        let signed = &tx.address;
        let after = writes.overlay(store);
        let counter = wasmd::TX_COUNTER;
        meter.get(store, wasmd::STORE, counter)?;
        meter.set(counter, &super::read(&after, wasmd::STORE, counter)?)?;
        meter.conversion(store, fee)?;
        // The memo decorator conditionally reads the same parameters as
        // the size decorator. Reuse its proof, but charge both SDK reads.
        let raw = if let Some(params) = memo_params {
            meter.cached(auth::PARAMS, &params)?;
            meter.cached(auth::PARAMS, &params)?;
            params
        } else {
            meter.read(store, "acc", auth::PARAMS)?
        };
        let params: Params = decode(&raw)?;
        charge_size(
            u64::try_from(size)?,
            params.tx_size_cost_per_byte,
            |cost, label| meter.0.consume(cost, label),
        )
        .map_err(|e| anyhow::anyhow!("tx size: {e:?}"))?;
        meter.read(store, "params", SMART_ACTIVE)?;

        let collector = balances::module(fee.collector());
        let key = auth::account_key(signed);
        let account = meter.read(store, "acc", &key)?;
        meter.base_denom(store)?;
        meter.account(store, &collector)?;
        meter.denom_hooks(store, fee.denom)?;
        meter.cached(&key, &account)?;
        for owner in [signed.as_slice(), collector.as_slice()] {
            meter.denom_balance(store, &after, owner, fee.denom)?;
        }
        meter.charge(KV.has())?;

        // SetPubKey, ValidateSigCount, SigGasConsume and SigVerification.
        meter.cached(&key, &account)?;
        let account = if let Some(updated) = first_key {
            meter.write_account(signed, number, Some(&account), updated.clone())?;
            updated
        } else {
            account
        };
        meter.cached(auth::PARAMS, &raw)?;
        meter.cached(auth::PARAMS, &raw)?;
        meter.cached(&key, &account)?;
        let costs = SignatureCosts {
            ed25519: params.sig_verify_cost_ed25519,
            secp256k1: params.sig_verify_cost_secp256k1,
        };
        charge_signature(crate::SDK_VERSION, Key::Secp256k1, costs, |cost, label| {
            meter.0.consume(cost, label)
        })
        .map_err(|e| anyhow::anyhow!("signature gas: {e:?}"))?;
        meter.cached(&key, &account)?;

        // IncrementSequence reads the signer. The collections index
        // loads the old number again inside write_account.
        meter.cached(&key, &account)?;
        meter.write_account(
            signed,
            number,
            Some(&account),
            super::read(&after, "acc", &key)?,
        )?;
        Ok(meter)
    }
}
