//! v33 validator registration up to and including the initial self-bond.
//! Power ranking and batch selection run once in EndBlock.

use anyhow::{Context as _, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use celestia_proto::{
    Any,
    cosmos::{crypto::ed25519, staking::v1beta1 as pb},
};
use cosmos_sdk_coins::staking::{InitialRates, ValidatorCreation};
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{address_key, distribution, length_prefixed, slashing, staking as keys};
use ctypes::{Header, Time};
use osmosis_state::{Changes, OrderedStore};
use prost::Message;
use serde_json::{Value, json};

use super::{Funding, Owner, Position, STORE, balances, decode, operator, tx};
use crate::replay::staking::{edit, power};

pub(in crate::replay) const CREATE: &str = "/cosmos.staking.v1beta1.MsgCreateValidator";

pub(in crate::replay) enum Decision {
    Reject(u32),
    Create(Box<Registration>),
}

pub(in crate::replay) struct Registration {
    pub(in crate::replay) validator: pb::Validator,
    value: Int,
}

fn consensus_key(key: &Any) -> Result<ed25519::PubKey> {
    ensure!(
        key.type_url == "/cosmos.crypto.ed25519.PubKey",
        "unsupported consensus key"
    );
    let parsed: ed25519::PubKey = decode(&key.value)?;
    ensure!(parsed.key.len() == 32, "invalid consensus key length");
    Ok(parsed)
}

// Both execution and gas accounting use the keeper's actual lookup order.
// A failed proof read must never be converted to an ordinary ABCI rejection.
pub(in crate::replay) fn evaluate(
    mut get: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>>,
    now: Time,
    tx: &tx::Authenticated,
    raw: &[u8],
) -> Result<Decision> {
    let msg: pb::MsgCreateValidator = decode(raw)?;
    ensure!(
        tx.address.len() == 20 && operator(&msg.validator_address)? == tx.address,
        "wrong validator creation signer"
    );
    let desc = msg.description.unwrap_or_default();
    let rates = msg.commission.unwrap_or_default();
    let coin = msg.value.unwrap_or_default();
    let value = Int::parse(&coin.amount)
        .ok()
        .filter(|_| crate::fees::validate_denom(&coin.denom).is_ok());
    let terms = match ValidatorCreation::validate_basic(
        msg.pubkey.is_some(),
        value.as_ref(),
        edit::view(&desc),
        InitialRates {
            rate: &rates.rate,
            max_rate: &rates.max_rate,
            max_change_rate: &rates.max_change_rate,
        },
        &msg.min_self_delegation,
    ) {
        Ok(terms) => terms,
        Err(error) => {
            return match error.abci() {
                Some((_, code)) => Ok(Decision::Reject(code)),
                None => Err(error.into()),
            };
        }
    };
    let value = value.context("missing validator self-bond")?;
    if let Err(error) = terms.check_commission(
        crate::SDK_VERSION,
        || edit::minimum(get(keys::PARAMS)?),
        anyhow::Error::new,
    ) {
        if let Some((_, code)) = error
            .downcast_ref::<cosmos_sdk_coins::staking::CreationError>()
            .and_then(|e| e.abci())
        {
            return Ok(Decision::Reject(code));
        }
        return Err(error);
    }
    let key = address_key(keys::VALIDATORS, &length_prefixed(&tx.address)?);
    if let Some(raw) = get(&key)? {
        let _: pb::Validator = decode(&raw)?;
        return Ok(Decision::Reject(4));
    }
    let pk = consensus_key(msg.pubkey.as_ref().context("missing consensus key")?)?;
    let consensus = ctypes::PubKey::Ed25519(pk.key.as_slice().try_into()?).address();
    let by_key = address_key(keys::VALIDATORS_BY_CONS_ADDR, &length_prefixed(&consensus)?);
    if let Some(owner) = get(&by_key)? {
        let found = get(&address_key(keys::VALIDATORS, &length_prefixed(&owner)?))?
            .context("missing indexed validator")?;
        let existing: pb::Validator = decode(&found)?;
        ensure!(
            operator(&existing.operator_address)? == owner
                && power::consensus_key(&existing)?.address() == consensus,
            "inconsistent consensus key index"
        );
        return Ok(Decision::Reject(5));
    }
    let params: pb::Params = decode(&get(keys::PARAMS)?.context("missing staking parameters")?)?;
    ensure!(params.bond_denom == "uosmo", "unexpected bond denomination");
    if coin.denom != params.bond_denom || edit::view(&desc).validate(str::len).is_err() {
        return Ok(Decision::Reject(18));
    }
    let validator = pb::Validator {
        operator_address: msg.validator_address,
        consensus_pubkey: Some(Any::pack(&pk)),
        status: pb::BondStatus::Unbonded as i32,
        tokens: "0".into(),
        delegator_shares: "0".into(),
        description: Some(desc),
        unbonding_time: Some(Time::from_unix(0, 0).to_proto()),
        commission: Some(pb::Commission {
            commission_rates: Some(pb::CommissionRates {
                rate: String::from_utf8(terms.rates.rate.marshal())?,
                max_rate: String::from_utf8(terms.rates.max_rate.marshal())?,
                max_change_rate: String::from_utf8(terms.rates.max_change_rate.marshal())?,
            }),
            update_time: Some(now.to_proto()),
        }),
        min_self_delegation: terms.min_self.to_string(),
        ..Default::default()
    };
    Ok(Decision::Create(Box::new(Registration {
        validator,
        value,
    })))
}

// The initial zero-power rank is replaced during the self-bond and so is
// charged only in the gas pass. Each hook sees a zero-token validator.
impl Registration {
    pub(in crate::replay) fn initial(&self) -> Result<Changes> {
        let op = operator(&self.validator.operator_address)?;
        let field = length_prefixed(&op)?;
        let cons = length_prefixed(&power::consensus_key(&self.validator)?.address())?;
        let mut initial = Changes::default();
        initial.set(
            STORE,
            address_key(keys::VALIDATORS, &field),
            self.validator.encode_to_vec(),
        );
        initial.set(STORE, address_key(keys::VALIDATORS_BY_CONS_ADDR, &cons), op);
        for (key, value) in distribution::initial_validator_rewards(&field) {
            initial.set("distribution", key, value);
        }
        let pubkey = self
            .validator
            .consensus_pubkey
            .as_ref()
            .context("missing consensus key")?;
        initial.set(
            "slashing",
            address_key(slashing::ADDR_PUBKEY, &cons),
            pubkey.encode_to_vec(),
        );
        Ok(initial)
    }

    pub(in crate::replay) fn bond(
        &self,
        before: &impl OrderedStore,
        header: &Header,
        tx: &tx::Authenticated,
        writes: &mut Changes,
    ) -> Result<()> {
        let sender = Owner::from(tx);
        let position = Position::read_position(before, sender, &self.validator.operator_address)?
            .context("missing new validator")?;
        ensure!(
            position.held.is_none(),
            "delegation predates validator creation"
        );
        position.bond(
            before,
            writes,
            header.height,
            sender,
            Funding::Account,
            &self.value,
        )?;
        Ok(())
    }
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    header: &Header,
    tx: &tx::Authenticated,
    raw: &[u8],
    writes: &mut Changes,
) -> Result<Option<u32>> {
    let start = match evaluate(|key| store.get(STORE, key), header.time, tx, raw)? {
        Decision::Create(start) => start,
        Decision::Reject(code) => return Ok(Some(code)),
    };
    let initial = start.initial()?;
    let mut bonded = Changes::default();
    match start.bond(&initial.overlay(store), header, tx, &mut bonded) {
        Ok(()) => {}
        Err(err) if err.is::<balances::InsufficientBalance>() => return Ok(Some(5)),
        Err(err) => return Err(err),
    }
    writes.extend(initial);
    writes.extend(bonded);
    Ok(None)
}

// The v33 codec emits the Ed25519 public key as a registered Amino
// value. An omitted delegator is the common case for this SDK release.
pub(in crate::replay) fn legacy(raw: &[u8]) -> Result<Value> {
    let msg: pb::MsgCreateValidator = decode(raw)?;
    let pk = consensus_key(msg.pubkey.as_ref().context("missing consensus key")?)?;
    let rates = msg.commission.context("missing commission")?;
    let decimal =
        |raw: &str| -> Result<String> { Ok(LegacyDec::unmarshal(raw.as_bytes())?.to_string()) };
    let coin = msg.value.context("missing self bond")?;
    let mut value = json!({
        "description":edit::legacy_description(msg.description.unwrap_or_default()),
        "commission":{"rate":decimal(&rates.rate)?,"max_rate":decimal(&rates.max_rate)?,"max_change_rate":decimal(&rates.max_change_rate)?},
        "min_self_delegation":Int::unmarshal(msg.min_self_delegation.as_bytes())?.to_string(),
        "validator_address":msg.validator_address,
        "pubkey":{"type":"tendermint/PubKeyEd25519","value":STANDARD.encode(pk.key)},
        "value":{"denom":coin.denom,"amount":Int::unmarshal(coin.amount.as_bytes())?.to_string()},
    });
    #[allow(
        deprecated,
        reason = "Legacy sign bytes retain the optional delegator field"
    )]
    if !msg.delegator_address.is_empty() {
        value["delegator_address"] = Value::String(msg.delegator_address);
    }
    Ok(json!({"type":"cosmos-sdk/MsgCreateValidator","value":value}))
}
