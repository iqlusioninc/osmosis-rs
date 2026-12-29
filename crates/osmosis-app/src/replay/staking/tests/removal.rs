//! Validator maturity touches several stores, including pending records
//! from earlier in the block. Exercise the staking hook order together.

use super::*;
use celestia_proto::cosmos::{
    base::v1beta1::DecCoin,
    distribution::v1beta1::{FeePool, ValidatorAccumulatedCommission, ValidatorOutstandingRewards},
};
use cosmos_sdk_store::{bank, distribution as dist};
use ctypes::PubKey;

struct Parent(Records);

impl Store for Parent {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match name {
            STORE => self.0.get(name, key),
            "bank" | "distribution" | "slashing" => Ok(None),
            _ => anyhow::bail!("unexpected {name} read"),
        }
    }
}

impl OrderedStore for Parent {
    fn neighbors(&self, name: &str, seek: &[u8]) -> Result<Neighbors> {
        match name {
            STORE => self.0.neighbors(name, seek),
            "distribution" => Ok(Neighbors {
                left: None,
                right: None,
            }),
            _ => anyhow::bail!("unexpected {name} range"),
        }
    }
}

fn rewards(amount: &str) -> Vec<DecCoin> {
    vec![DecCoin {
        denom: "uosmo".to_owned(),
        amount: amount.to_owned(),
    }]
}

#[test]
fn last_shares_settle_rewards_before_removing_only_this_validator() -> Result<()> {
    let mut db = records();
    let owner = include_str!("../../restrictions/listed.txt")
        .lines()
        .find(|s| s.starts_with("osmo1"))
        .context("empty recovery list")?;
    let op = balances::address(owner)?;
    let address = bech32::encode("osmovaloper", op.to_base32(), Variant::Bech32)?;
    let field = length_prefixed(&op)?;
    let (key, mut validator) = queued_validator(&mut db, &address, 0, vec![9])?;
    validator.delegator_shares = "0".into();
    validator.tokens = "0".into();
    let public = validator.consensus_pubkey.get_or_insert_default();
    public.type_url = "/cosmos.crypto.ed25519.PubKey".into();
    public.value = vec![7u8; 32].encode_to_vec();
    let consensus = length_prefixed(&PubKey::Ed25519([7; 32]).address())?;
    db.0.insert(key.clone(), validator.encode_to_vec());
    let now = Time::from_unix(1, 0);
    let queue = keys::validator_queue(begin::timestamp(now)?.as_bytes(), 17);
    db.0.insert(
        queue.clone(),
        ValAddresses {
            addresses: vec![address],
        }
        .encode_to_vec(),
    );
    let index = address_key(keys::VALIDATORS_BY_CONS_ADDR, &consensus);
    let power = keys::power_index(0, &field);
    db.0.insert(index.clone(), op.clone());
    db.0.insert(power.clone(), op.clone());

    let parent = Parent(db);
    let mut prior = Changes::default();
    let addr = address_key(dist::WITHDRAW_ADDR, &field);
    prior.set("distribution", addr.clone(), vec![0xab; 20]);
    let outstanding = address_key(dist::OUTSTANDING_REWARDS, &field);
    prior.set(
        "distribution",
        outstanding.clone(),
        ValidatorOutstandingRewards {
            rewards: rewards("3750000000000000000"),
        }
        .encode_to_vec(),
    );
    let commission = address_key(dist::ACCUMULATED_COMMISSION, &field);
    prior.set(
        "distribution",
        commission.clone(),
        ValidatorAccumulatedCommission {
            commission: rewards("2250000000000000000"),
        }
        .encode_to_vec(),
    );
    prior.set(
        "distribution",
        vec![0],
        FeePool {
            community_pool: rewards("1000000000000000000"),
        }
        .encode_to_vec(),
    );
    let current = address_key(dist::CURRENT_REWARDS, &field);
    let historical = dist::historical(&field, 7);
    let other = dist::historical(&length_prefixed(&[9; 20])?, 7);
    let mut slash = address_key(dist::SLASH_EVENT, &field);
    slash.extend([0; 16]);
    for k in [&current, &historical, &slash, &other] {
        prior.set("distribution", k.clone(), vec![42]);
    }
    let relation = address_key(cosmos_sdk_store::slashing::ADDR_PUBKEY, &consensus);
    let signing = address_key(cosmos_sdk_store::slashing::SIGNING_INFO, &consensus);
    prior.set("slashing", relation.clone(), vec![7]);
    prior.set("slashing", signing.clone(), vec![8]);
    let source = bank::balance_key(
        &length_prefixed(&balances::module("distribution"))?,
        b"uosmo",
    );
    let dest = bank::balance_key(&field, b"uosmo");
    prior.set("bank", source.clone(), b"10".to_vec());
    let mut writes = Changes::default();
    let before = prior.overlay(&parent);
    // A late history error must discard payment and index cleanup.
    let mut broken = Changes::default();
    let mut malformed = address_key(dist::HISTORICAL_REWARDS, &field);
    malformed.push(5);
    broken.set("distribution", malformed, vec![1]);
    let fail = complete(&broken.overlay(&before), now, 75_640_600, &mut writes);
    assert!(fail.is_err_and(|e| e.to_string().contains("validator history key")));
    assert_eq!(writes.iter().count(), 0);
    complete(&before, now, 75_640_600, &mut writes)?;
    let after = writes.overlay(&before);
    for k in [key, queue, index, power, keys::unbonding_index(9)] {
        assert_eq!(after.get(STORE, &k)?, None);
    }
    assert_eq!(after.get(STORE, &keys::unbonding_type(9))?, Some(vec![3]));
    for k in [addr, outstanding, commission, current, historical, slash] {
        assert_eq!(after.get("distribution", &k)?, None);
    }
    assert_eq!(after.get("distribution", &other)?, Some(vec![42]));
    assert_eq!(after.get("bank", &source)?, Some(b"8".to_vec()));
    assert_eq!(after.get("bank", &dest)?, Some(b"2".to_vec()));
    let pool: FeePool = decode(&after.get("distribution", &[0])?.context("no pool")?)?;
    assert_eq!(pool.community_pool, rewards("2750000000000000000"));
    assert_eq!(after.get("slashing", &relation)?, None);
    assert_eq!(after.get("slashing", &signing)?, Some(vec![8]));
    Ok(())
}

// The recovery hook also runs when a validator has no rewards to pay.
// Only a listed operator with a third-party destination is reset.
#[test]
fn recovery_reset_respects_safe_addresses_and_expires() -> Result<()> {
    use crate::replay::rewards::removal::Removals;
    let parent = Parent(records());
    let owner = include_str!("../../restrictions/listed.txt")
        .lines()
        .find(|s| s.starts_with("osmo1"))
        .context("empty recovery list")?;
    let op = balances::address(owner)?;
    let recovery = balances::address("osmo1atuap9kfnt6y8ykvn3437e7j3z8qffh3gsqtcw")?;
    let other = vec![5; 20];
    let start = 75_640_600;
    let expiry = 1_806_451_200;
    for (operator, to, height, seconds, reset) in [
        (&op, &other, start, expiry - 1, true),
        (&op, &other, start - 1, expiry - 1, false),
        (&op, &other, start, expiry, false),
        (&op, &op, start, expiry - 1, false),
        (&op, &recovery, start, expiry - 1, false),
        (&other, &op, start, expiry - 1, false),
    ] {
        let mut prior = Changes::default();
        let key = address_key(dist::WITHDRAW_ADDR, &length_prefixed(operator)?);
        prior.set("distribution", key.clone(), to.clone());
        prior.set("distribution", vec![0], FeePool::default().encode_to_vec());
        let mut updates = Changes::default();
        let state = prior.overlay(&parent);
        Removals::new(height, seconds).settle(&state, operator, &mut updates)?;
        assert_eq!(
            updates.get(&state, "distribution", &key)?,
            (!reset).then(|| to.clone())
        );
    }
    Ok(())
}
