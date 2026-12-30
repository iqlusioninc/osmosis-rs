//! The v33 auth vesting message server. Vesting recipients get a new
//! account and all original coins in the same message cache.

mod message;

use super::{Any, Authenticated, allocate, balances, decode, store_account};
use crate::SDK_VERSION;
use crate::replay::send::{self, coins};
use anyhow::{Result, ensure};
use celestia_proto::cosmos::{
    auth::v1beta1::BaseAccount, base::v1beta1::Coin, vesting::v1beta1 as pb,
};
use cosmos_sdk_coins::{
    CoinTotals,
    vesting::{Grant, GrantCheck, GrantKind, PeriodicError, PeriodicGrant},
};
use cosmos_sdk_store::auth;
use message::Request;
pub(in crate::replay) use message::{CREATE, LOCK, PERIODIC, legacy};
use osmosis_state::{Changes, Store};
use prost::Name;

enum Schedule {
    Timed(Grant),
    Permanent,
    Periodic {
        grant: PeriodicGrant,
        start: i64,
        periods: Vec<pb::Period>,
    },
}

fn pack<T: Name>(account: T) -> Any {
    Any {
        type_url: T::type_url(),
        value: account.encode_to_vec(),
    }
}

impl Schedule {
    fn checks(&self) -> Result<&'static [GrantCheck]> {
        Ok(match self {
            Self::Timed(_) => GrantKind::Timed.checks(SDK_VERSION)?,
            Self::Permanent => GrantKind::Permanent.checks(SDK_VERSION)?,
            Self::Periodic { grant, .. } => grant.checks(),
        })
    }

    // A periodic end is checked by the account constructor, after
    // the bank checks and the account number allocation.
    fn account(self, mut base: pb::BaseVestingAccount) -> Option<Any> {
        Some(match self {
            Self::Timed(grant) => {
                base.end_time = grant.end;
                match grant.start {
                    Some(start_time) => pack(pb::ContinuousVestingAccount {
                        base_vesting_account: Some(base),
                        start_time,
                    }),
                    None => pack(pb::DelayedVestingAccount {
                        base_vesting_account: Some(base),
                    }),
                }
            }
            Self::Permanent => pack(pb::PermanentLockedAccount {
                base_vesting_account: Some(base),
            }),
            Self::Periodic {
                grant,
                start,
                periods,
            } => {
                base.end_time = grant.end_time().ok()?;
                pack(pb::PeriodicVestingAccount {
                    base_vesting_account: Some(base),
                    start_time: start,
                    vesting_periods: periods,
                })
            }
        })
    }
}

// A rejected message gets an ABCI code. A decoding failure or an
// unsupported integer overflow must instead stop replay.
enum GrantError {
    Coins,
    Time,
    Unsupported(anyhow::Error),
}

type Payment = Vec<(String, crate::fees::Int)>;

fn checked(amount: &[Coin]) -> Result<Payment, GrantError> {
    let payment = coins::decode_payment(amount).map_err(GrantError::Unsupported)?;
    if payment.is_empty() || !coins::valid(&payment) {
        return Err(GrantError::Coins);
    }
    Ok(payment
        .into_iter()
        .map(|(denom, n)| (denom.to_owned(), n))
        .collect())
}

fn prepare(request: Request, now: i64) -> Result<(Schedule, Payment), GrantError> {
    match request {
        Request::Timed(m) => {
            let payment = checked(&m.amount)?;
            let grant = Grant::for_message(SDK_VERSION, 0, m.end_time, now, m.delayed)
                .map_err(|_| GrantError::Time)?;
            Ok((Schedule::Timed(grant), payment))
        }
        Request::Locked(m) => Ok((Schedule::Permanent, checked(&m.amount)?)),
        Request::Periodic(m) => {
            let mut totals = CoinTotals::default();
            let grant = PeriodicGrant::for_message(
                SDK_VERSION,
                m.start_time,
                m.vesting_periods
                    .iter()
                    .map(|p| (p.length, p.amount.as_slice())),
                |coins| {
                    for (denom, n) in checked(coins)? {
                        totals
                            .add(denom, n)
                            .map_err(|e| GrantError::Unsupported(e.into()))?;
                    }
                    Ok(())
                },
            )
            .map_err(|err| match err {
                PeriodicError::Amount(e) => e,
                PeriodicError::Start(_) | PeriodicError::Length { .. } => GrantError::Time,
                PeriodicError::Unsupported | PeriodicError::End => {
                    GrantError::Unsupported(anyhow::anyhow!("unsupported periodic vesting rules"))
                }
            })?;
            let schedule = Schedule::Periodic {
                grant,
                start: m.start_time,
                periods: m.vesting_periods,
            };
            Ok((schedule, totals.into_iter().collect()))
        }
    }
}

fn check_recipient(
    store: &impl Store,
    checks: &[GrantCheck],
    to: &[u8],
    payment: &[(String, crate::fees::Int)],
) -> Result<Option<u32>> {
    for check in checks {
        match check {
            GrantCheck::SendEnabled => {
                if !send::enabled_for(store, payment.iter().map(|(denom, _)| denom.as_str()))? {
                    return Ok(Some(5));
                }
            }
            GrantCheck::Blocked => {
                if send::blocked(to) {
                    return Ok(Some(4));
                }
            }
            GrantCheck::Existing => {
                if let Some(raw) = store.get("acc", &auth::account_key(to))? {
                    let existing: Any = decode(&raw)?;
                    ensure!(
                        !existing.type_url.is_empty(),
                        "missing recipient account type"
                    );
                    return Ok(Some(18));
                }
            }
        }
    }
    Ok(None)
}

pub(in crate::replay) fn apply(
    store: &impl Store,
    now: i64,
    signer: &Authenticated,
    message: &Any,
    changes: &mut Changes,
) -> Result<Option<u32>> {
    let msg = Request::decode(message)?;
    let (from, to_address) = msg.addresses();
    ensure!(from == signer.sender, "vesting signer mismatch");
    let to = balances::address(to_address)?;
    let address = to_address.to_owned();

    let (schedule, payment) = match prepare(msg, now) {
        Ok(plan) => plan,
        Err(GrantError::Coins) => return Ok(Some(10)),
        Err(GrantError::Time) => return Ok(Some(18)),
        Err(GrantError::Unsupported(e)) => return Err(e),
    };
    if let Some(code) = check_recipient(store, schedule.checks()?, &to, &payment)? {
        return Ok(Some(code));
    }

    let allocation = allocate(|key| store.get("acc", key))?;
    let number = allocation.number;
    ensure!(number != u64::MAX, "account number overflow");
    let base = pb::BaseVestingAccount {
        base_account: Some(BaseAccount {
            address,
            account_number: number,
            ..Default::default()
        }),
        original_vesting: payment
            .iter()
            .map(|(denom, n)| Coin {
                denom: denom.clone(),
                amount: n.to_string(),
            })
            .collect(),
        ..Default::default()
    };
    let Some(account) = schedule.account(base) else {
        return Ok(Some(18));
    };
    let mut staged = Changes::default();
    staged.set("acc", allocation.key.to_vec(), allocation.value);
    store_account(store, &mut staged, &to, number, &account, None)?;
    for (denom, _) in &payment {
        send::check_hook_for(store, denom)?;
    }
    for (denom, value) in payment {
        if let Err(error) =
            balances::transfer(store, &mut staged, &signer.address, &to, &denom, &value)
        {
            if error.is::<balances::InsufficientBalance>() {
                return Ok(Some(5));
            }
            return Err(error);
        }
    }
    changes.extend(staged);
    Ok(None)
}
