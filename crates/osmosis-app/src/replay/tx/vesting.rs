//! Preserve the vesting wrapper on signed bank payments, delegations and refunds.
use super::*;
use cosmos_sdk_math::Int;

/// Keep the account type and the payment's spend limits together.
/// Plain bank messages cannot change the schedule or delegated coins.
pub(super) struct Payer {
    pub account: Account,
    pub locked: cosmos_sdk_coins::vesting::Amounts,
    pub grant: Option<Grant>,
}

#[derive(Clone)]
pub(super) struct Grant {
    url: String,
    record: crate::vesting::Account,
}

impl Payer {
    pub fn load(store: &impl Store, address: &[u8], body: &Body, now: i64) -> Result<Self> {
        let bytes = read(store, "acc", &auth::account_key(address))?;
        let wrapper: Any = decode(&bytes)?;
        if wrapper.type_url == BASE_ACCOUNT {
            return Ok(Self {
                account: decode_base(address, &wrapper)?,
                locked: Vec::new(),
                grant: None,
            });
        }
        #[cfg(feature = "wasm-runtime")]
        ensure!(
            body.extensions.is_empty(),
            "vesting authenticator unsupported"
        );
        ensure!(
            body.messages.iter().all(|msg| matches!(
                msg.type_url.as_str(),
                crate::replay::send::MSG_SEND
                    | crate::replay::send::multi::MULTI_SEND
                    | crate::replay::staking::delegate::DELEGATE
            ) || crate::replay::registration::supports(
                &msg.type_url
            )),
            "unsupported message from vesting signer"
        );
        let record = crate::vesting::Account::decode(&wrapper.type_url, &wrapper.value, address)?;
        Ok(Self {
            account: record.signer()?.clone(),
            locked: record.locked(now)?,
            grant: Some(Grant {
                url: wrapper.type_url,
                record,
            }),
        })
    }
}

pub(super) fn wrap(grant: Option<Grant>, account: &Account) -> Any {
    match grant {
        None => wrap_account(account),
        Some(grant) => Any {
            type_url: grant.url,
            value: grant.record.with_signer(account.clone()),
        },
    }
}

/// The staking keeper settles rewards before taking the delegation.
/// Reconstruct the actual pre-debit balance from the staged debit. This
/// also includes any reward credited during the same message.
pub(in crate::replay) fn track_delegation(
    store: &impl Store,
    writes: &mut Changes,
    signer: &Authenticated,
    now: i64,
    payment: &Int,
) -> Result<cosmos_sdk_coins::vesting::Amounts> {
    let address = &signer.address;
    let key = auth::account_key(address);
    let staged = writes.overlay(store);
    let mut wrapper: Any = decode(&read(&staged, "acc", &key)?)?;
    let mut account = crate::vesting::Account::decode(&wrapper.type_url, &wrapper.value, address)?;
    let number = account.signer()?.account_number;
    let balance = balances::balance(&staged, &signer.sender, "uosmo")?.checked_add(payment)?;
    let locked = account.delegate(now, "uosmo", balance, payment)?;
    wrapper.value = account.encode();
    store_account(store, writes, address, number, &wrapper, Some(number))?;
    Ok(locked)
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
    let account = crate::vesting::Account::decode(&wrapper.type_url, &wrapper.value, address)?;
    let (number, updated) = account.undelegate(denom, payout)?;
    wrapper.value = updated;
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
            let mut credit = Changes::default();
            ensure_recipient(&store, &mut credit, &OWNER)?;
            ensure_recipient(&result, &mut credit, &OWNER)?;
            assert_eq!(credit.iter().count(), 0);
            count += 1;
        }
        assert_eq!(count, 20);
        Ok(())
    }

    #[test]
    fn receiving_requires_the_vesting_record_for_this_address() -> Result<()> {
        let first = include_str!("../../../tests/fixtures/vesting-refunds.tsv")
            .lines()
            .next()
            .context("first refund")?;
        let raw = hex::decode(first.split('\t').nth(2).context("account")?)?;
        let mut wrong = Changes::default();
        let other = [0x55; 20];
        wrong.set("acc", auth::account_key(&other), raw.clone());
        let mut writes = Changes::default();
        let mut account: Any = decode(&raw)?;
        account.value.clear();
        let missing = Before(account.encode_to_vec());
        assert!(ensure_recipient(&missing, &mut writes, &OWNER).is_err());
        let mismatch = wrong.overlay(&missing);
        let err = ensure_recipient(&mismatch, &mut writes, &other)
            .err()
            .context("accepted account with the wrong address")?;
        assert!(err.to_string().contains("account address mismatch"));
        assert_eq!(writes.iter().count(), 0);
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

    // Unsupported messages must not reuse the plain bank path with stale locks.
    #[test]
    fn a_vesting_signer_requires_supported_messages() -> Result<()> {
        let first = include_str!("../../../tests/fixtures/vesting-refunds.tsv")
            .lines()
            .next()
            .context("first refund")?;
        let store = Before(hex::decode(first.split('\t').nth(2).context("account")?)?);
        let mut body = Body {
            messages: vec![Any {
                type_url: crate::replay::send::MSG_SEND.into(),
                value: Vec::new(),
            }],
            ..Default::default()
        };
        let payer = Payer::load(&store, &OWNER, &body, 106)?;
        assert!(payer.grant.is_some());
        body.messages.push(Any {
            type_url: BID.into(),
            value: Vec::new(),
        });
        let error = Payer::load(&store, &OWNER, &body, 106)
            .err()
            .context("accepted a mixed batch")?;
        assert_eq!(error.to_string(), "unsupported message from vesting signer");
        #[cfg(feature = "wasm-runtime")]
        {
            body.messages.truncate(1);
            body.extensions.push(Any::default());
            let error = Payer::load(&store, &OWNER, &body, 106)
                .err()
                .context("accepted an authenticator")?;
            assert_eq!(error.to_string(), "vesting authenticator unsupported");
        }
        Ok(())
    }
}
