//! The v33 staking message server checks the minimum commission before
//! validator lookup, then the keeper reads it again on a valid rate
//! change. The registered BeforeValidatorModified hooks are no-ops.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1 as pb;
use cosmos_sdk_coins::staking::{
    CommissionError, CommissionRates, Description, ValidatorEdit, commission_below_minimum,
};
use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_store::{address_key, length_prefixed, staking as keys};
use cosmos_sdk_types::time::saturating_sub;
use ctypes::Time;
use prost::Message;
use serde_json::{Value, json};

use super::{amount, decode, operator, tx};

pub(in crate::replay) const EDIT: &str = "/cosmos.staking.v1beta1.MsgEditValidator";

pub(in crate::replay) enum Outcome {
    Updated(Vec<u8>, Vec<u8>),
    Rejected(u32),
}

pub(super) fn view(d: &pb::Description) -> Description<'_> {
    Description {
        moniker: &d.moniker,
        identity: &d.identity,
        website: &d.website,
        security_contact: &d.security_contact,
        details: &d.details,
    }
}

pub(super) fn minimum(raw: Option<Vec<u8>>) -> Result<LegacyDec> {
    let params: pb::Params = decode(&raw.context("missing staking parameters")?)?;
    ensure!(
        !params.min_commission_rate.is_empty(),
        "missing commission minimum"
    );
    Ok(LegacyDec::unmarshal(params.min_commission_rate.as_bytes())?)
}

fn validate_rate(validator: &pb::Validator, rate: &LegacyDec, now: Time) -> Result<Option<u32>> {
    let commission = validator
        .commission
        .as_ref()
        .context("missing commission")?;
    let rates = commission
        .commission_rates
        .as_ref()
        .context("missing commission rates")?;
    let updated = commission
        .update_time
        .as_ref()
        .context("missing commission timestamp")?;
    let elapsed = saturating_sub((now.seconds, now.nanos), (updated.seconds, updated.nanos));
    let current = CommissionRates {
        rate: &LegacyDec::unmarshal(rates.rate.as_bytes())?,
        max_rate: &LegacyDec::unmarshal(rates.max_rate.as_bytes())?,
        max_change_rate: &LegacyDec::unmarshal(rates.max_change_rate.as_bytes())?,
    };
    match current.validate_new_rate(rate, elapsed) {
        Ok(()) => Ok(None),
        Err(CommissionError::TooSoon) => Ok(Some(12)),
        Err(CommissionError::AboveMaximum) => Ok(Some(11)),
        Err(CommissionError::IncreaseTooLarge) => Ok(Some(15)),
        Err(other) => Err(other.into()),
    }
}

// The metered path supplies a charging lookup. Reuse the same branch
// decisions for failed messages, including failures before any reads.
pub(in crate::replay) fn evaluate(
    mut get: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>>,
    now: Time,
    tx: &tx::Authenticated,
    raw: &[u8],
) -> Result<Outcome> {
    let msg: pb::MsgEditValidator = decode(raw)?;
    ensure!(
        operator(&msg.validator_address)? == tx.address,
        "wrong validator edit signer"
    );
    let desc = msg.description.unwrap_or_default();
    let min_self = (!msg.min_self_delegation.is_empty())
        .then(|| Int::unmarshal(msg.min_self_delegation.as_bytes()))
        .transpose()?;
    let proposed = (!msg.commission_rate.is_empty())
        .then(|| LegacyDec::unmarshal(msg.commission_rate.as_bytes()))
        .transpose()?;
    let Ok(fields) =
        ValidatorEdit::validate_basic(view(&desc), || Ok(min_self), || Ok(proposed), |_| ())
    else {
        return Ok(Outcome::Rejected(18));
    };
    enum LimitError {
        Read(anyhow::Error),
        Invalid,
    }
    match fields.check_commission(
        crate::SDK_VERSION,
        || {
            get(keys::PARAMS)
                .and_then(minimum)
                .map_err(LimitError::Read)
        },
        |_| LimitError::Invalid,
    ) {
        Ok(()) => {}
        Err(LimitError::Read(e)) => return Err(e),
        Err(LimitError::Invalid) => return Ok(Outcome::Rejected(18)),
    }
    let key = address_key(keys::VALIDATORS, &length_prefixed(&tx.address)?);
    let Some(bytes) = get(&key)? else {
        return Ok(Outcome::Rejected(3));
    };
    let mut val: pb::Validator = decode(&bytes)?;
    ensure!(
        val.operator_address == msg.validator_address,
        "validator address mismatch"
    );
    let current = val
        .description
        .as_ref()
        .context("missing stored description")?;
    let Ok(next) = view(current).updated(view(&desc), str::len) else {
        return Ok(Outcome::Rejected(18));
    };
    val.description = Some(pb::Description {
        moniker: next.moniker.to_owned(),
        identity: next.identity.to_owned(),
        website: next.website.to_owned(),
        security_contact: next.security_contact.to_owned(),
        details: next.details.to_owned(),
    });
    if let Some(rate) = &fields.rate {
        if let Some(code) = validate_rate(&val, rate, now)? {
            return Ok(Outcome::Rejected(code));
        }
        if commission_below_minimum(crate::SDK_VERSION, rate, || minimum(get(keys::PARAMS)?))?
            .is_some()
        {
            return Ok(Outcome::Rejected(1));
        }
        let commission = val.commission.as_mut().context("missing commission")?;
        let rates = commission
            .commission_rates
            .as_mut()
            .context("missing commission rates")?;
        rates.rate = String::from_utf8(rate.marshal())?;
        let updated = commission
            .update_time
            .as_mut()
            .context("missing commission timestamp")?;
        updated.seconds = now.seconds;
        updated.nanos = now.nanos;
    }
    if let Some(minimum) = &fields.min_self {
        let old = amount(val.min_self_delegation.as_bytes())?;
        let tokens = amount(val.tokens.as_bytes())?;
        if let Err(err) = fields.check_minimum(&old, &tokens) {
            return Ok(Outcome::Rejected(err.code()));
        }
        val.min_self_delegation = minimum.to_string();
    }
    Ok(Outcome::Updated(key, val.encode_to_vec()))
}

pub(super) fn legacy_description(desc: pb::Description) -> Value {
    let mut description = json!({});
    for (key, value) in [
        ("moniker", desc.moniker),
        ("identity", desc.identity),
        ("website", desc.website),
        ("security_contact", desc.security_contact),
        ("details", desc.details),
    ] {
        if !value.is_empty() {
            description[key] = Value::String(value);
        }
    }
    description
}

// Optional custom fields are emitted as decimal strings in sign bytes.
// A description's empty string clears a value, but its JSON key is omitted.
pub(in crate::replay) fn legacy(raw: &[u8]) -> Result<Value> {
    let msg: pb::MsgEditValidator = decode(raw)?;
    let desc = msg.description.unwrap_or_default();
    let description = legacy_description(desc);
    let mut value = json!({"description":description,"validator_address":msg.validator_address});
    if !msg.commission_rate.is_empty() {
        let rate = LegacyDec::unmarshal(msg.commission_rate.as_bytes())?;
        value["commission_rate"] = Value::String(rate.to_string());
    }
    if !msg.min_self_delegation.is_empty() {
        let minimum = Int::unmarshal(msg.min_self_delegation.as_bytes())?;
        value["min_self_delegation"] = Value::String(minimum.to_string());
    }
    Ok(json!({"type":"cosmos-sdk/MsgEditValidator","value":value}))
}
