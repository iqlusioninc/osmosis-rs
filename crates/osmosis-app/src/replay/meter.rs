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

pub(super) fn covers(messages: &[Any], had_key: bool) -> Result<bool> {
    let [msg] = messages else { return Ok(false) };
    match msg.type_url.as_str() {
        DELEGATE => Ok(had_key),
        #[cfg(feature = "wasm")]
        super::ibc::TRANSFER => {
            let transfer = super::ibc::decode_transfer(&msg.value)?;
            Ok(transfer
                .token
                .is_some_and(|coin| coin.denom.starts_with("ibc/")))
        }
        send::MSG_SEND => {
            let msg: send::Send = decode(&msg.value)?;
            Ok(matches!(msg.coins.as_slice(), [coin] if coin.denom == DENOM))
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
            send::MSG_SEND => self.native_send(store, &delivery.changes, tx),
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

    fn send_hooks(&mut self, store: &impl Store) -> Result<()> {
        let key = tokenfactory::before_send_hook_key(DENOM);
        // The token factory calls its blocking and tracking hooks separately.
        ensure!(
            self.get(store, "tokenfactory", &key)?.is_none(),
            "native token hook"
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
        let key = Self::balance_key(owner)?;
        self.get(before, "bank", &key)?;
        self.set_balance(owner, after.get("bank", &key)?)
    }

    // Classic v33 ante, one secp256k1 signer paying a native fee.
    // An ante gas failure has a different rollback boundary, so it stops
    // replay before the message meter can classify a failed transaction.
    pub(super) fn ante(
        store: &impl Store,
        writes: &Changes,
        tx: &tx::Authenticated,
        number: u64,
        size: usize,
        memo_params: Option<Vec<u8>>,
        first_key: Option<Vec<u8>>,
    ) -> Result<Self> {
        let mut meter = Self(TransactionGas::new(u64::try_from(tx.gas_wanted)?));
        let signed = &tx.address;
        let after = writes.overlay(store);
        let counter = wasmd::TX_COUNTER;
        meter.get(store, wasmd::STORE, counter)?;
        meter.set(counter, &super::read(&after, wasmd::STORE, counter)?)?;
        // Native fee checks in the mempool fee decorator and fee conversion.
        for _ in 0..3 {
            meter.base_denom(store)?;
        }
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

        let collector = balances::module("fee_collector");
        let key = auth::account_key(signed);
        let account = meter.read(store, "acc", &key)?;
        meter.base_denom(store)?;
        meter.account(store, &collector)?;
        meter.send_hooks(store)?;
        meter.cached(&key, &account)?;
        meter.balance(store, &after, signed)?;
        meter.balance(store, &after, &collector)?;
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
