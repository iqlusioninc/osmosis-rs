//! Cosmos vesting records shared by bank queries, payments and staking.

use anyhow::{Context as _, Result, bail, ensure};
use celestia_proto::cosmos::auth::v1beta1::BaseAccount;
use celestia_proto::cosmos::base::v1beta1::Coin as PbCoin;
use celestia_proto::cosmos::vesting::v1beta1 as pb;
use cosmos_sdk_coins::vesting::{self, Amounts, DelegatedCoins, Schedule};
use cosmos_sdk_math::Int;
use prost::Message;

use crate::bank::address;
use crate::codec::{amount, decode};

const MAX_VESTING_BYTES: usize = 128 * 1024;

fn amounts(coins: &[PbCoin]) -> Result<Amounts> {
    ensure!(
        coins.windows(2).all(|pair| pair[0].denom < pair[1].denom),
        "unsorted or duplicate vesting coins"
    );
    coins
        .iter()
        .map(|coin| {
            let value = amount(coin.amount.as_bytes())?;
            ensure!(
                !coin.denom.is_empty() && value.is_positive(),
                "invalid vesting coin"
            );
            Ok((coin.denom.clone(), value))
        })
        .collect()
}

#[derive(Clone)]
pub(crate) struct Account {
    base: pb::BaseVestingAccount,
    schedule: Schedule,
    periods: Vec<pb::Period>,
}

impl Account {
    pub(crate) fn decode(url: &str, bytes: &[u8], owner: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_VESTING_BYTES,
            "vesting account too large"
        );
        let mut periods = Vec::new();
        let required =
            |base: Option<pb::BaseVestingAccount>| base.context("missing vesting account");
        let (base, schedule) = match url {
            "/cosmos.vesting.v1beta1.ContinuousVestingAccount" => {
                let account: pb::ContinuousVestingAccount = decode(bytes)?;
                let base = required(account.base_vesting_account)?;
                let schedule = Schedule::Continuous {
                    start: account.start_time,
                    end: base.end_time,
                };
                (base, schedule)
            }
            "/cosmos.vesting.v1beta1.DelayedVestingAccount" => {
                let account: pb::DelayedVestingAccount = decode(bytes)?;
                let base = required(account.base_vesting_account)?;
                let end = base.end_time;
                (base, Schedule::Delayed { end })
            }
            "/cosmos.vesting.v1beta1.PeriodicVestingAccount" => {
                let account: pb::PeriodicVestingAccount = decode(bytes)?;
                let base = required(account.base_vesting_account)?;
                let schedule = Schedule::Periodic {
                    start: account.start_time,
                    end: base.end_time,
                };
                periods = account.vesting_periods;
                (base, schedule)
            }
            "/cosmos.vesting.v1beta1.PermanentLockedAccount" => {
                let account: pb::PermanentLockedAccount = decode(bytes)?;
                (required(account.base_vesting_account)?, Schedule::Permanent)
            }
            _ => bail!("unsupported account type"),
        };
        let account = base.base_account.as_ref().context("missing base account")?;
        ensure!(
            address(&account.address)? == owner,
            "account address mismatch"
        );
        Ok(Self {
            base,
            schedule,
            periods,
        })
    }

    fn unvested(&self, now: i64) -> Result<Amounts> {
        let original = amounts(&self.base.original_vesting)?;
        let vested = self
            .schedule
            .vested(
                now,
                &original,
                &self.periods,
                |p| p.length,
                |p| amounts(&p.amount),
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(vesting::unvested(&original, vested)?)
    }

    pub(crate) fn locked(&self, now: i64) -> Result<Amounts> {
        Ok(vesting::locked(
            self.unvested(now)?,
            &amounts(&self.base.delegated_vesting)?,
        )?)
    }

    // The bank allocates locked coins before free coins. Recompute the
    // lock for later messages, retaining the original schedule in the record.
    pub(crate) fn delegate(
        &mut self,
        now: i64,
        denom: &str,
        balance: Int,
        payment: &Int,
    ) -> Result<Amounts> {
        let remaining = self.unvested(now)?;
        let tracked = DelegatedCoins::delegate(
            amounts(&self.base.delegated_vesting)?,
            amounts(&self.base.delegated_free)?,
            &[(denom.to_owned(), balance)],
            &remaining,
            &[(denom.to_owned(), payment.clone())],
            |(d, n)| (d, n),
        )?;
        self.set_delegated(tracked);
        Ok(vesting::locked(
            remaining,
            &amounts(&self.base.delegated_vesting)?,
        )?)
    }

    // A refund only changes the delegated balances. Preserve the schedule
    // and account fields when writing the updated record back.
    pub(crate) fn undelegate(mut self, denom: &str, payout: &Int) -> Result<(u64, Vec<u8>)> {
        let number = self.signer()?.account_number;
        let tracked = DelegatedCoins::undelegate(
            amounts(&self.base.delegated_vesting)?,
            amounts(&self.base.delegated_free)?,
            [(denom, payout)],
        )?;
        self.set_delegated(tracked);
        Ok((number, self.encode()))
    }

    fn set_delegated(&mut self, tracked: DelegatedCoins) {
        (self.base.delegated_vesting, self.base.delegated_free) =
            tracked.into_coins(|denom, amount| PbCoin {
                denom,
                amount: amount.to_string(),
            });
    }

    pub(crate) fn signer(&self) -> Result<&BaseAccount> {
        self.base
            .base_account
            .as_ref()
            .context("missing base account")
    }

    pub(crate) fn with_signer(mut self, account: BaseAccount) -> Vec<u8> {
        self.base.base_account = Some(account);
        self.encode()
    }

    pub(crate) fn encode(self) -> Vec<u8> {
        let base_vesting_account = Some(self.base);
        match self.schedule {
            Schedule::Continuous { start, .. } => pb::ContinuousVestingAccount {
                base_vesting_account,
                start_time: start,
            }
            .encode_to_vec(),
            Schedule::Delayed { .. } => pb::DelayedVestingAccount {
                base_vesting_account,
            }
            .encode_to_vec(),
            Schedule::Periodic { start, .. } => pb::PeriodicVestingAccount {
                base_vesting_account,
                start_time: start,
                vesting_periods: self.periods,
            }
            .encode_to_vec(),
            Schedule::Permanent => pb::PermanentLockedAccount {
                base_vesting_account,
            }
            .encode_to_vec(),
        }
    }
}
