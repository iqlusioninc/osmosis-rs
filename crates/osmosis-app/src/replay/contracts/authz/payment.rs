//! Compute a delegated bank send's grant edits in message order.

use anyhow::{Context as _, Result, bail};
use celestia_proto::cosmos::{bank::v1beta1::SendAuthorization, base::v1beta1::Coin};
use cosmos_sdk_coins::bank::{RemainingLimit, SendDecision};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use prost::{Message, Name as _};

use super::{GenericAuthorization, check_generic, load_grant, send};
use crate::replay::{amount, balances, decode, tx};

pub(super) fn approve(
    store: &impl Store,
    now: Time,
    delegate: &[u8],
    msg: &send::Send,
) -> Result<Changes> {
    let owner = balances::address(&msg.from)?;
    tx::existing_recipient(store, &owner)?;
    let payment = msg.payment()?;
    let mut changes = Changes::default();
    if owner == delegate {
        return Ok(changes);
    }
    let (key, mut grant) = load_grant(store, now, &owner, delegate, send::MSG_SEND)?;
    let wrapped = grant
        .authorization
        .as_mut()
        .context("empty authorization")?;
    if wrapped.type_url == GenericAuthorization::type_url() {
        check_generic(&grant, send::MSG_SEND)?;
        return Ok(changes);
    }
    if wrapped.type_url != SendAuthorization::type_url() {
        bail!("unsupported bank authorization type");
    }
    let auth: SendAuthorization = decode(&wrapped.value)?;
    let limit = auth
        .spend_limit
        .iter()
        .map(|coin| Ok((coin.denom.as_str(), amount(coin.amount.as_bytes())?)))
        .collect::<Result<Vec<_>>>()?;
    let left = RemainingLimit::subtract(
        limit.iter().map(|(denom, amount)| (*denom, amount)),
        payment.iter().map(|(denom, amount)| (*denom, amount)),
    )?;
    // Replay checks signed outcomes and state. It does not run a gas meter.
    match left.authorize(&msg.to, &auth.allow_list, |_| Ok::<_, anyhow::Error>(()))? {
        SendDecision::Exceeded => bail!("bank authorization spend limit exceeded"),
        SendDecision::Denied => bail!("bank authorization recipient not allowed"),
        SendDecision::Update(coins) => {
            let spend_limit = coins
                .into_iter()
                .map(|(denom, amount)| Coin {
                    denom: denom.to_owned(),
                    amount: amount.to_string(),
                })
                .collect();
            wrapped.value = SendAuthorization {
                spend_limit,
                allow_list: auth.allow_list,
            }
            .encode_to_vec();
            changes.set("authz", key, grant.encode_to_vec());
        }
        SendDecision::Delete => super::delete_grant(
            store,
            &mut changes,
            key,
            &grant,
            &owner,
            delegate,
            send::MSG_SEND,
        )?,
    }
    Ok(changes)
}
