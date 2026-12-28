//! Apply stake refunds to the original vesting records.
use super::*;
use celestia_proto::cosmos::base::v1beta1::Coin as PbCoin;
use celestia_proto::cosmos::vesting::v1beta1 as pb;
use cosmos_sdk_coins::vesting::{Delegated, DelegatedCoins};
use cosmos_sdk_math::Int;

// A vesting account can hold a long periodic schedule. Keep replay bounded
// and reject unsupported records before decoding their repeated fields.
const MAX_VESTING_BYTES: usize = 128 * 1024;

fn amounts(coins: Vec<PbCoin>) -> Result<Vec<(String, Int)>> {
    ensure!(
        coins.windows(2).all(|pair| pair[0].denom < pair[1].denom),
        "unsorted or duplicate delegated coins"
    );
    coins
        .into_iter()
        .map(|coin| {
            let value = amount(coin.amount.as_bytes())?;
            ensure!(
                !coin.denom.is_empty() && value.is_positive(),
                "invalid delegated coin"
            );
            Ok((coin.denom, value))
        })
        .collect()
}

fn apply<T: Message + Default>(
    wrapper: &mut Any,
    address: &[u8],
    denom: &str,
    payout: &Int,
    base: fn(&mut T) -> &mut Option<pb::BaseVestingAccount>,
) -> Result<u64> {
    let mut record: T = decode(&wrapper.value)?;
    let vesting = base(&mut record)
        .as_mut()
        .context("missing vesting account")?;
    let account = vesting
        .base_account
        .as_ref()
        .context("missing base account")?;
    ensure!(
        balances::address(&account.address)? == address,
        "account address mismatch"
    );
    let number = account.account_number;
    let tracked = DelegatedCoins::track(
        amounts(std::mem::take(&mut vesting.delegated_vesting))?,
        amounts(std::mem::take(&mut vesting.delegated_free))?,
        [(denom, payout)],
        Delegated::undelegate,
    )?;
    (vesting.delegated_vesting, vesting.delegated_free) =
        tracked.into_coins(|denom, amount| PbCoin {
            denom,
            amount: amount.to_string(),
        });
    wrapper.value = record.encode_to_vec();
    Ok(number)
}

/// Bank TrackUndelegation runs before crediting the payout. This path only
/// supports a staking refund. Other sends and signers still require their
/// existing account checks and spendable-balance rules.
pub(in crate::replay) fn track_undelegation(
    store: &impl Store,
    changes: &mut Changes,
    address: &[u8],
    denom: &str,
    payout: &Int,
) -> Result<()> {
    ensure!(payout.is_positive(), "expected positive staking refund");
    let key = auth::account_key(address);
    let raw = changes
        .get(store, "acc", &key)?
        .context("unknown staking refund recipient")?;
    let mut wrapper: Any = decode(&raw)?;
    if wrapper.type_url == BASE_ACCOUNT {
        return decode_base(address, &wrapper).map(|_| ());
    }
    ensure!(
        wrapper.value.len() <= MAX_VESTING_BYTES,
        "staking refund account too large"
    );
    let number = match wrapper.type_url.as_str() {
        "/cosmos.vesting.v1beta1.ContinuousVestingAccount" => {
            apply::<pb::ContinuousVestingAccount>(
                &mut wrapper,
                address,
                denom,
                payout,
                |account| &mut account.base_vesting_account,
            )?
        }
        "/cosmos.vesting.v1beta1.DelayedVestingAccount" => {
            apply::<pb::DelayedVestingAccount>(&mut wrapper, address, denom, payout, |account| {
                &mut account.base_vesting_account
            })?
        }
        "/cosmos.vesting.v1beta1.PeriodicVestingAccount" => {
            apply::<pb::PeriodicVestingAccount>(&mut wrapper, address, denom, payout, |account| {
                &mut account.base_vesting_account
            })?
        }
        "/cosmos.vesting.v1beta1.PermanentLockedAccount" => {
            apply::<pb::PermanentLockedAccount>(&mut wrapper, address, denom, payout, |account| {
                &mut account.base_vesting_account
            })?
        }
        _ => anyhow::bail!("unsupported staking refund account"),
    };
    store_account(store, changes, address, number, &wrapper, Some(number))
}

#[cfg(test)]
mod tests {
    use super::*;
    const OWNER: [u8; 20] = [0x35; 20];

    struct Before(Vec<u8>);
    impl Store for Before {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            ensure!(store == "acc", "unexpected store {store}");
            if key == auth::account_key(&OWNER) {
                return Ok(Some(self.0.clone()));
            }
            if key == auth::number_key(88) {
                return Ok(Some(OWNER.to_vec()));
            }
            anyhow::bail!("unexpected account key {}", hex::encode(key))
        }
    }

    #[test]
    fn vesting_refunds_match_the_osmosis_sdk_account_bytes() -> Result<()> {
        let mut count = 0;
        for line in include_str!("../../../tests/fixtures/vesting-refunds.tsv").lines() {
            let fields = line.split('\t').collect::<Vec<_>>();
            let [kind, refund, before, after] = fields.as_slice() else {
                anyhow::bail!("malformed vesting fixture");
            };
            let store = Before(hex::decode(before)?);
            let mut changes = Changes::default();
            track_undelegation(
                &store,
                &mut changes,
                &OWNER,
                "uosmo",
                &amount(refund.as_bytes())?,
            )?;
            let result = changes.overlay(&store);
            let new = read(&result, "acc", &auth::account_key(&OWNER))?;
            assert_eq!(hex::encode(new), *after, "{kind} {refund}");
            assert_eq!(read(&result, "acc", &auth::number_key(88))?, OWNER);
            assert_eq!(changes.iter().count(), 2);
            assert!(existing_recipient(&store, &OWNER).is_err());
            count += 1;
        }
        assert_eq!(count, 20);
        Ok(())
    }

    #[test]
    fn a_second_refund_reads_the_first_update_and_an_error_leaves_it_alone() -> Result<()> {
        let mut cases = include_str!("../../../tests/fixtures/vesting-refunds.tsv").lines();
        let first = cases.next().context("first case")?;
        let second = cases.next().context("second case")?;
        let store = Before(hex::decode(first.split('\t').nth(2).context("account")?)?);
        let mut changes = Changes::default();
        for amount in [1, 2] {
            track_undelegation(
                &store,
                &mut changes,
                &OWNER,
                "uosmo",
                &Int::from_u64(amount),
            )?;
        }
        let key = auth::account_key(&OWNER);
        let expected = hex::decode(second.split('\t').nth(3).context("expected refund")?)?;
        assert_eq!(read(&changes.overlay(&store), "acc", &key)?, expected);
        assert!(track_undelegation(&store, &mut changes, &OWNER, "uosmo", &Int::zero()).is_err());
        assert_eq!(read(&changes.overlay(&store), "acc", &key)?, expected);
        Ok(())
    }
}
