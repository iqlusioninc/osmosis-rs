//! Apply stake grant changes against the private overlay for this `MsgExec`.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::staking::v1beta1::{
    AuthorizationType, MsgDelegate, StakeAuthorization, stake_authorization::Policy,
};
use cosmos_sdk_coins::staking::{StakeUpdate, ValidatorPolicy};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use prost::{Message, Name as _};

use super::{GenericAuthorization, check_generic, delete_grant, load_grant};
use crate::replay::{amount, balances, decode, staking::delegate::DELEGATE, tx};

pub(super) fn approve(
    store: &impl Store,
    now: Time,
    grantee: &[u8],
    msg: &MsgDelegate,
) -> Result<Changes> {
    let owner = balances::address(&msg.delegator_address)?;
    // The direct path also requires a base account. Vesting delegations
    // need additional writes to the owner's account.
    tx::existing_recipient(store, &owner)?;
    let coin = msg.amount.as_ref().context("missing delegated stake")?;
    let value = amount(coin.amount.as_bytes())?;
    ensure!(
        coin.denom == "uosmo" && value.is_positive(),
        "invalid delegated stake"
    );
    let mut changes = Changes::default();
    if owner == grantee {
        return Ok(changes);
    }
    let (key, mut grant) = load_grant(store, now, &owner, grantee, DELEGATE)?;
    let wrapped = grant.authorization.as_mut().context("empty stake grant")?;
    if wrapped.type_url == GenericAuthorization::type_url() {
        check_generic(&grant, DELEGATE)?;
        return Ok(changes);
    }
    ensure!(
        wrapped.type_url == StakeAuthorization::type_url(),
        "unsupported stake grant"
    );
    let mut permission: StakeAuthorization = decode(&wrapped.value)?;
    ensure!(
        permission.authorization_type == AuthorizationType::Delegate as i32,
        "expected a delegation authorization"
    );
    let policy = match &permission.policy {
        Some(Policy::AllowList(list)) => ValidatorPolicy::Allow(&list.address),
        Some(Policy::DenyList(list)) => ValidatorPolicy::Deny(&list.address),
        None => ValidatorPolicy::Allow(&[]),
    };
    // The replay receipt checks the outcome. Gas estimation is separate.
    ensure!(
        policy.permits(&msg.validator_address, |_| Ok::<_, anyhow::Error>(()))?,
        "validator not authorized"
    );
    let max = permission
        .max_tokens
        .as_ref()
        .map(|c| Ok::<_, anyhow::Error>((c.denom.as_str(), amount(c.amount.as_bytes())?)))
        .transpose()?;
    let update = StakeUpdate::spend(
        crate::SDK_VERSION,
        max.as_ref().map(|(denom, limit)| (*denom, limit)),
        (&coin.denom, &value),
    )?;
    match update {
        StakeUpdate::Delete => {
            delete_grant(store, &mut changes, key, &grant, &owner, grantee, DELEGATE)?
        }
        StakeUpdate::Remaining(left) => {
            let limit = permission
                .max_tokens
                .as_mut()
                .context("missing stake limit")?;
            limit.amount = left.to_string();
            wrapped.value = permission.encode_to_vec();
            changes.set("authz", key, grant.encode_to_vec());
        }
        // Even an unchanged value updates the IAVL leaf version.
        StakeUpdate::Unlimited => changes.set("authz", key, grant.encode_to_vec()),
    }
    Ok(changes)
}
