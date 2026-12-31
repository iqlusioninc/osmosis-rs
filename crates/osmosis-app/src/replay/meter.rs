//! Charge the v33 SDK operations that the optimized replay combines.
//! A state proof can supply several keeper reads. Each still costs gas.

mod delegation;
#[cfg(feature = "wasm-runtime")]
mod outgoing;
mod payment;
#[cfg(feature = "wasm-runtime")]
pub(super) mod pool;
pub(super) mod registration;
mod unjail;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::auth::v1beta1::Params;
use cosmos_sdk_gas::ante::{Key, SignatureCosts, charge_signature, charge_size};
use cosmos_sdk_gas::{ChargeError, GasConfig, StoreCharge, TransactionGas};
use cosmos_sdk_store::{auth, bank, length_prefixed, tokenfactory, wasmd};
use osmosis_state::{Changes, OrderedStore, Store};

use super::{
    Any, Delivery, balances, decode,
    rewards::withdraw::WITHDRAW,
    send,
    staking::{
        delegate::{DELEGATE, create, unjail::UNJAIL},
        edit,
    },
    tx,
};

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

fn native_payment(msg: &Any) -> Result<bool> {
    let msg: send::Send = decode(&msg.value)?;
    Ok(matches!(msg.coins.as_slice(), [coin] if coin.denom == DENOM))
}

pub(super) fn covers(
    store: &impl Store,
    fee: &tx::FeePayment<'_>,
    messages: &[Any],
    had_key: bool,
) -> Result<bool> {
    if !messages.is_empty() && messages.iter().all(|msg| msg.type_url == WITHDRAW) {
        return Ok(had_key && fee.pool.is_none());
    }
    if messages.len() > 1 && fee.pool.is_none() {
        for msg in messages {
            match msg.type_url.as_str() {
                DELEGATE => {}
                url if registration::supports(url) => {}
                send::MSG_SEND if native_payment(msg)? => {}
                _ => return Ok(false),
            }
        }
        return Ok(true);
    }
    let [msg] = messages else { return Ok(false) };
    let supported = match msg.type_url.as_str() {
        DELEGATE => return Ok(fee.pool.is_none()),
        url if registration::supports(url) => return Ok(fee.pool.is_none()),
        UNJAIL | edit::EDIT | create::CREATE => {
            return Ok(had_key && fee.pool.is_none());
        }
        #[cfg(feature = "wasm-runtime")]
        super::ibc::TRANSFER => super::ibc::decode_transfer(&msg.value)?.token.is_some(),
        #[cfg(feature = "wasm-runtime")]
        // Both v33 message servers call the same pool manager router.
        super::swaps::EXACT_IN | super::swaps::GAMM_EXACT_IN => {
            pool::supported(store, &decode(&msg.value)?)?
        }
        #[cfg(feature = "wasm-runtime")]
        super::contracts::EXEC => {
            let exec: celestia_proto::cosmos::authz::v1beta1::MsgExec = decode(&msg.value)?;
            matches!(exec.msgs.as_slice(), [child] if child.type_url == tx::amino::EXECUTE)
        }
        send::MSG_SEND => native_payment(msg)?,
        _ => false,
    };
    if !supported {
        return Ok(false);
    }
    match fee.pool {
        None => Ok(true),
        Some(id) => Ok(matches!(crate::pools::route_type(store, id)?, 0 | 2)),
    }
}

// The blocking hook catches its SDK read panic and returns a keeper error.
#[derive(Debug)]
struct RecoveredBlockingHookGas;

impl std::fmt::Display for RecoveredBlockingHookGas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("blocking bank hook recovered a gas panic")
    }
}

impl std::error::Error for RecoveredBlockingHookGas {}

#[derive(Clone)]
pub(super) struct Meter(TransactionGas);

impl Meter {
    #[cfg(feature = "localnet")]
    pub(super) fn consumed(&self) -> Result<i64> {
        Ok(i64::try_from(self.0.consumed())?)
    }

    #[cfg(test)]
    pub(in crate::replay) fn test_consumed(&self) -> u64 {
        self.0.consumed()
    }

    #[cfg(all(test, feature = "wasm-runtime"))]
    pub(in crate::replay) fn test_charge(&mut self, units: u64) -> Result<()> {
        self.0
            .consume(units, "test parent gas")
            .map_err(|error| anyhow::anyhow!("test gas: {error:?}"))
    }

    pub(super) fn new(limit: u64) -> Self {
        Self(TransactionGas::new(limit))
    }

    pub(super) fn out_of_gas(&self) -> bool {
        self.0.first_out_of_gas().is_some()
    }

    pub(super) fn charge_recovered_blocking_post(&mut self) -> Result<u64> {
        let Some((_, first)) = self.0.first_out_of_gas() else {
            anyhow::bail!("missing blocking hook gas recovery");
        };
        ensure!(
            first == self.0.consumed(),
            "unexpected gas after blocking hook recovery"
        );
        // The blocking hook recovers the keeper panic and
        // returns an error to BaseApp. ProtoRev uses an isolated meter.
        // The classic post-handler then reads the smart-account switch.
        // Its flat read panics before loading or charging the key/value.
        match self.0.consume_deferred(KV.read_cost_flat, "ReadFlat") {
            Err(ChargeError::OutOfGas {
                first: false,
                consumed,
                ..
            }) => Ok(consumed),
            charged => anyhow::bail!("unexpected blocking hook post gas outcome: {charged:?}"),
        }
    }

    pub(super) fn settle(
        mut self,
        store: &impl OrderedStore,
        tx: &tx::Authenticated,
        header: &ctypes::Header,
        mut delivery: Delivery,
    ) -> Result<Delivery> {
        let charged = match tx.messages[0].type_url.as_str() {
            create::CREATE => self.create_validator(store, &delivery, tx, header),
            edit::EDIT => self.validator_edit(store, tx, header.time, delivery.receipt.code),
            UNJAIL => self.unjail(store, &delivery, tx),
            // Only the message loop has the intermediate reward and bank
            // writes, including those discarded on a rejected delegation.
            DELEGATE | WITHDRAW | send::MSG_SEND => Ok(()),
            url if registration::supports(url) => Ok(()),
            _ => anyhow::bail!("unmetered transaction"),
        }
        .and_then(|()| {
            // An exhausted message meter unwinds past the post-handler.
            if self.out_of_gas() {
                return Ok(());
            }
            // The post-handler checks the circuit breaker once more.
            self.read(store, "params", SMART_ACTIVE).map(|_| ())
        });
        if self.out_of_gas() {
            delivery = Delivery::failed(tx, 11);
        } else {
            charged?;
        }
        delivery.receipt.gas_used = Some(i64::try_from(self.0.consumed())?);
        Ok(delivery)
    }

    fn validator_edit(
        &mut self,
        store: &impl Store,
        tx: &tx::Authenticated,
        now: ctypes::Time,
        code: u32,
    ) -> Result<()> {
        let result = edit::evaluate(
            |key| self.get(store, "staking", key),
            now,
            tx,
            &tx.messages[0].value,
        )?;
        match result {
            edit::Outcome::Updated(key, value) => {
                ensure!(code == 0, "missing validator edit failure");
                self.set(&key, &value)
            }
            edit::Outcome::Rejected(actual) => {
                ensure!(code == actual, "inconsistent validator edit error");
                Ok(())
            }
        }
    }

    fn charge(&mut self, charge: StoreCharge) -> Result<()> {
        self.0
            .consume_store(charge)
            .map_err(|e| anyhow::anyhow!("gas charge {} failed: {e:?}", charge.descriptor))
    }

    pub(super) fn get(
        &mut self,
        store: &impl Store,
        name: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        KV.read(key.len(), || store.get(name, key), |cost| self.charge(cost))
    }

    pub(super) fn read(&mut self, store: &impl Store, name: &str, key: &[u8]) -> Result<Vec<u8>> {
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

    pub(super) fn account(&mut self, store: &impl Store, address: &[u8]) -> Result<()> {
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
        // The token factory calls its blocking and tracking hooks separately.
        let key = tokenfactory::before_send_hook_key(denom);
        self.denom_hook(store, &key)?;
        self.cached(&key, &[])
    }

    fn factory_payment_hooks(&mut self, store: &impl Store, denom: &str) -> Result<()> {
        let key = tokenfactory::before_send_hook_key(denom);
        let blocking = self.denom_hook(store, &key);
        let blocking_recovered = self.out_of_gas();
        let charge = blocking.and_then(|()| self.cached(&key, &[]));
        if self.out_of_gas() {
            // Uncapped native accounting reaches the post-handler after
            // blocking fails, or LockedCoins after tracking fails.
            let next = self.charge(StoreCharge {
                amount: Some(KV.read_cost_flat),
                descriptor: "ReadFlat",
            });
            if blocking_recovered {
                return next.context(RecoveredBlockingHookGas);
            }
            next?;
        }
        charge
    }

    fn denom_hook(&mut self, store: &impl Store, key: &[u8]) -> Result<()> {
        ensure!(
            self.get(store, "tokenfactory", key)?.is_none(),
            "metered token hook unsupported"
        );
        Ok(())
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

    // After the transfer, both IBC and the token factory check the
    // burner module twice, debit it, then reduce the total supply.
    #[cfg(feature = "wasm-runtime")]
    pub(super) fn module_burn(
        &mut self,
        credited: &impl Store,
        after: &impl Store,
        module: &[u8],
        denom: &str,
    ) -> Result<()> {
        self.account(credited, module)?;
        self.account(credited, module)?;
        self.denom_balance(credited, after, module, denom)?;
        self.change_supply(credited, after, denom)
    }

    fn change_supply(
        &mut self,
        before: &impl Store,
        after: &impl Store,
        denom: &str,
    ) -> Result<()> {
        let supply = bank::denom_key(bank::SUPPLY, denom.as_bytes());
        self.get(before, "bank", &supply)?;
        match after.get("bank", &supply)? {
            Some(raw) => self.set(&supply, &raw)?,
            None => self.charge(KV.delete())?,
        }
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
        self.quote_pool(store, id)
    }

    // Balancer checks for a pool before GetPool. The concentrated
    // liquidity keeper gets the decimal-ID record directly.
    fn quote_pool(&mut self, store: &impl Store, id: u64) -> Result<()> {
        let route = self.read(store, "poolmanager", &crate::pools::route_key(id))?;
        match crate::pools::decode_route(id, &route)? {
            0 => {
                self.charge(KV.has())?;
                self.read(store, "gamm", &crate::pools::gamm_key(id))?;
            }
            2 => {
                self.read(
                    store,
                    "concentratedliquidity",
                    &crate::pools::concentrated_key(id),
                )?;
            }
            _ => anyhow::bail!("unmetered fee quote route"),
        }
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
        let mut meter = Self::new(u64::try_from(tx.gas_wanted)?);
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

#[cfg(test)]
mod tests {
    use super::*;

    // The v33 keeper traces at 79,268,037 and 79,274,808 have
    // two-byte routes and pool values of 419 and 397 bytes.
    #[test]
    fn concentrated_fee_conversion_reads_only_route_and_pool() -> Result<()> {
        struct Quotes;
        impl Store for Quotes {
            fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                let bytes = match (store, key) {
                    ("poolmanager", b"\x023499" | b"\x021248") => vec![8, 2],
                    ("concentratedliquidity", b"\x033499") => vec![0; 419],
                    ("concentratedliquidity", b"\x031248") => vec![0; 397],
                    _ => anyhow::bail!("unexpected pool query"),
                };
                Ok(Some(bytes))
            }
        }
        for (id, cost) in [(3499, 3293), (1248, 3227)] {
            let mut meter = Meter(TransactionGas::new(cost));
            meter.quote_pool(&Quotes, id)?;
            assert_eq!(meter.0.consumed(), cost);
            let mut short = Meter(TransactionGas::new(cost - 1));
            assert!(short.quote_pool(&Quotes, id).is_err());
        }
        Ok(())
    }
}
