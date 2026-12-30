//! Execute an authorized ICS-07 recovery in the proposal's message cache.

use super::*;
use celestia_proto::ibc::core::client::v1::MsgRecoverClient;
use cosmos_sdk_ibc::client::RecoveryError;
use tm_store::{ConsensusKeys, RecoveryState, RestoreError};

pub(in crate::replay) enum Recovery {
    Applied(Changes),
    Failed(String),
}

impl Client {
    fn recovery_state(&self) -> Result<RecoveryState<'_, Vec<u8>, Duration>> {
        Ok(RecoveryState {
            chain_id: &self.chain_id,
            trust_level: (self.trust.numerator, self.trust.denominator),
            trusting_period: self.trusting_period,
            unbonding_period_ns: i128::from(nanos(&self.unbonding_period)?),
            max_clock_drift_ns: i128::from(nanos(&self.max_clock_drift)?),
            frozen_height: wire_height(&self.frozen),
            latest_height: wire_height(&self.latest),
            proof_specs: &self.specs,
            upgrade_path: &self.upgrade_path,
            allow_update_after_expiry: self.allow_update_after_expiry,
            allow_update_after_misbehaviour: self.allow_update_after_misbehaviour,
        })
    }
}

fn proto(height: WireHeight) -> Height {
    Height {
        revision_number: height.revision_number,
        revision_height: height.revision_height,
    }
}

fn processing_time(store: &impl Store, key: &[u8]) -> Result<Option<u64>> {
    let Some(raw) = store.get(STORE, key)?.filter(|bytes| !bytes.is_empty()) else {
        return Ok(None);
    };
    Ok(Some(u64::from_be_bytes(raw.as_slice().try_into()?)))
}

/// Only keeper rejections produce a failed proposal. Propagate proof
/// errors and unsupported client encodings to the block replay caller.
pub(in crate::replay) fn recover(
    store: &impl Store,
    now: Time,
    action: &MsgRecoverClient,
) -> Result<Recovery> {
    let id = &action.subject_client_id;
    let other = &action.substitute_client_id;
    let Some(mut subject) = Client::find(store, id)? else {
        return Ok(Recovery::Failed(format!(
            "subject client with ID {id}: light client not found"
        )));
    };
    let (old, _) = subject.status(store, now, id)?;
    if let Err(e) = crate::IBC_HOST.check_recovery_subject(id, old.as_str()) {
        return Ok(Recovery::Failed(e.to_string()));
    }
    let Some(sub) = Client::find(store, other)? else {
        return Ok(Recovery::Failed(format!(
            "substitute client with ID {other}: light client not found"
        )));
    };
    let mut tip = None;
    let checked = crate::IBC_HOST.check_recovery_substitute(
        other,
        &mut tip,
        |tip| {
            let (status, record) = sub.status(store, now, other)?;
            *tip = record;
            Ok(status.as_str())
        },
        |_| Ok((wire_height(&subject.latest), wire_height(&sub.latest))),
        anyhow::Error::new,
    );
    if let Err(error) = checked {
        return Ok(Recovery::Failed(
            error.downcast::<RecoveryError>()?.to_string(),
        ));
    }
    let mut delta = Changes::default();
    let restored = subject.recovery_state()?.restore(
        sub.recovery_state()?,
        &mut delta,
        // Both statuses were checked on this same immutable snapshot.
        |_| Ok::<_, anyhow::Error>(()),
        |delta, height| {
            let Some(state) = tip else { return Ok(false) };
            let key = host::full_consensus_state_key(id, height);
            delta.set(STORE, key, state.wrapped());
            Ok(true)
        },
        |_, height| {
            let key = ConsensusKeys::new(other, height).processed_height();
            let bytes = store.get(STORE, &key)?;
            Ok(bytes
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok()?.parse().ok()))
        },
        |_, height| processing_time(store, &ConsensusKeys::new(other, height).processed_time()),
    );
    let restored = match restored {
        Ok(result) => result,
        Err(RestoreError::Source(e)) => return Err(e),
        Err(RestoreError::Keeper(e)) => return Ok(Recovery::Failed(e.keeper_log(crate::IBC_HOST))),
    };
    let update = restored.client;
    for (key, value) in tm_store::consensus_metadata(
        update.latest_height,
        restored.processed_height,
        restored.processed_time_ns,
    ) {
        delta.set(STORE, tm_store::client_key(id, &key), value);
    }
    // Retain the original proof specs, upgrade path and deprecated flags.
    let chain_id = update.chain_id.to_owned();
    let period = update.trusting_period;
    let latest = proto(update.latest_height);
    let frozen = proto(update.frozen_height);
    subject.frozen = frozen;
    subject.latest = latest;
    subject.trusting_period = period;
    subject.chain_id = chain_id;
    delta.set(STORE, host::full_client_state_key(id), subject.wrapped());
    Ok(Recovery::Applied(delta))
}
