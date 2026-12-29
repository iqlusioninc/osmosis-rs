//! An operator can return once its own delegation and signing record
//! both allow it. Selection and transfers still happen in EndBlock.

use anyhow::{Result, ensure};
use celestia_proto::cosmos::slashing::v1beta1::MsgUnjail;
use cosmos_sdk_coins::staking::{UnjailError, check_unjail_signing, check_unjail_stake};
use cosmos_sdk_store::{address_key, length_prefixed, slashing};
use cosmos_sdk_types::time::unix_nanos;
use ctypes::Time;
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{Position, STORE, amount, decode, operator, tx};
use crate::replay::{staking::power, votes::SigningInfo};

pub(in crate::replay) const UNJAIL: &str = "/cosmos.slashing.v1beta1.MsgUnjail";

pub(in crate::replay) fn apply(
    store: &impl Store,
    now: Time,
    tx: &tx::Authenticated,
    raw: &[u8],
    writes: &mut Changes,
) -> Result<Option<UnjailError>> {
    let msg: MsgUnjail = decode(raw)?;
    ensure!(
        operator(&msg.validator_addr)? == tx.address,
        "wrong unjail signer"
    );
    let Some(mut position) = Position::read_position(store, tx.into(), &msg.validator_addr)? else {
        return Ok(Some(UnjailError::NoValidator(crate::SDK_VERSION)));
    };
    let Some(held) = &position.held else {
        return Ok(Some(UnjailError::NoSelfDelegation(crate::SDK_VERSION)));
    };
    // Only an existing delegation needs conversion. A zero token
    // balance with outstanding shares yields a stake below the minimum.
    ensure!(position.supply.is_positive(), "invalid share supply");
    let stake = position.rate().tokens_from_shares(held)?;
    let minimum = amount(position.validator.min_self_delegation.as_bytes())?;
    if let Err(err) = check_unjail_stake(&stake, &minimum, position.validator.jailed) {
        return Ok(Some(err));
    }

    // Only confirmed absence means this operator has never bonded.
    let cons = power::consensus_key(&position.validator)?.address();
    let key = address_key(slashing::SIGNING_INFO, &length_prefixed(&cons)?);
    if let Some(value) = store.get("slashing", &key)? {
        let info: SigningInfo = decode(&value)?;
        let until = info.jailed_until;
        if let Err(err) = check_unjail_signing(
            info.tombstoned,
            now.unix_nanos(),
            unix_nanos(until.seconds, until.nanos),
        ) {
            return Ok(Some(err));
        }
    }
    let (key, _) = power::by_consensus(store, &cons)?;
    ensure!(
        key == position.validator_key,
        "unjail validator index mismatch"
    );
    position.validator.jailed = false;
    writes.set(STORE, key, position.validator.encode_to_vec());
    Ok(None)
}
