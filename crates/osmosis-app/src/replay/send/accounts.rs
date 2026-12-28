//! The recipient and counter are from Osmosis height 79,258,029.
//! Only the sender's available balance and the enabled send policy are modeled.

use super::*;
use anyhow::Context as _;
use celestia_proto::cosmos::bank::v1beta1::{Input, MsgMultiSend, Output};
use celestia_proto::cosmos::base::v1beta1::Coin as SdkCoin;
use cosmos_sdk_store::auth;
use prost::Message;

const FROM: &str = "osmo1p64w6kc8f3le84x4jqytugpqxyrcxfquwufz3g";
const TO: &str = "osmo1q3uc5wl78t23h642tawvkehfh8qxs7njtthvjh";
const NEXT: u64 = 4_735_537;

struct Before {
    occupied: Option<u64>,
}

impl Store for Before {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let raw = match name {
            "bank" if key == bank::PARAMS => Params {
                default_send_enabled: true,
                ..Params::default()
            }
            .encode_to_vec(),
            "bank"
                if key
                    == [
                        balances::prefix(&balances::address(FROM)?)?,
                        DENOM.as_bytes().to_vec(),
                    ]
                    .concat() =>
            {
                b"6013464549".to_vec()
            }
            "acc" if key == auth::next_number_key(crate::SDK_VERSION) => {
                NEXT.to_be_bytes().to_vec()
            }
            "acc" if self.occupied.is_some_and(|n| key == auth::number_key(n)) => vec![42; 20],
            _ => return Ok(None),
        };
        Ok(Some(raw))
    }
}

fn sender() -> Result<tx::Authenticated> {
    Ok(tx::Authenticated {
        sender: FROM.into(),
        address: balances::address(FROM)?,
        messages: Vec::new(),
        gas_wanted: 0,
    })
}

#[test]
fn native_send_creates_the_recorded_account() -> Result<()> {
    let before = Before { occupied: None };
    let send = Send {
        from: FROM.into(),
        to: TO.into(),
        coins: vec![Coin {
            denom: DENOM.into(),
            amount: b"6013464549".to_vec(),
        }],
    };
    let mut writes = Changes::default();
    apply(&before, &sender()?, &send.encode_to_vec(), &mut writes)?;
    let to = balances::address(TO)?;
    // The Any value includes the account number and no key or sequence.
    let value = hex::decode(concat!(
        "0a202f636f736d6f732e617574682e763162657461312e426173654163636f756e74",
        "12320a2b6f736d6f317133756335776c373874323368363432746177766b656866",
        "6838717873376e6a747468766a6818b184a102"
    ))?;
    assert_eq!(
        writes.get(&before, "acc", &auth::account_key(&to))?,
        Some(value)
    );
    assert_eq!(
        writes.get(&before, "acc", &auth::number_key(NEXT))?,
        Some(to)
    );
    assert_eq!(
        writes.get(&before, "acc", &[2])?,
        Some((NEXT + 1).to_be_bytes().to_vec())
    );
    Ok(())
}

#[test]
fn multi_send_allocates_once_per_new_address_and_rolls_back_on_collision() -> Result<()> {
    let second = "osmo1mc36ksav9622w3taareeeqsqzp348rysk4e507";
    let coins = |amount: &str| {
        vec![SdkCoin {
            denom: DENOM.into(),
            amount: amount.into(),
        }]
    };
    let msg = MsgMultiSend {
        inputs: vec![Input {
            address: FROM.into(),
            coins: coins("3"),
        }],
        outputs: [TO, second, TO]
            .map(|address| Output {
                address: address.into(),
                coins: coins("1"),
            })
            .to_vec(),
    }
    .encode_to_vec();
    let mut writes = Changes::default();
    let conflict = Before {
        occupied: Some(NEXT + 1),
    };
    let Err(err) = multi::apply(&conflict, &sender()?, &msg, &mut writes) else {
        anyhow::bail!("expected account number collision");
    };
    assert!(
        err.to_string().contains("account number already allocated"),
        "{err:#}"
    );
    assert_eq!(writes.iter().count(), 0);
    let before = Before { occupied: None };
    multi::apply(&before, &sender()?, &msg, &mut writes)?;
    for (n, recipient) in [(NEXT, TO), (NEXT + 1, second)] {
        assert_eq!(
            writes.get(&before, "acc", &auth::number_key(n))?,
            Some(balances::address(recipient)?)
        );
    }
    assert_eq!(
        writes.get(&before, "acc", &[2])?,
        Some((NEXT + 2).to_be_bytes().to_vec())
    );
    Ok(())
}

#[test]
fn absent_counter_starts_at_zero_without_a_legacy_read() -> Result<()> {
    struct EmptyAccounts;
    impl Store for EmptyAccounts {
        fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            assert_eq!(name, "acc");
            anyhow::ensure!(key != b"globalAccountNumber", "unexpected legacy lookup");
            Ok(None)
        }
    }
    let address = balances::address(TO)?;
    let mut changes = Changes::default();
    tx::ensure_recipient(&EmptyAccounts, &mut changes, &address)?;
    assert_eq!(
        changes.get(&EmptyAccounts, "acc", &[2])?,
        Some(1_u64.to_be_bytes().to_vec())
    );
    assert_eq!(
        changes.get(&EmptyAccounts, "acc", &auth::number_key(0))?,
        Some(address)
    );
    assert_eq!(changes.iter().count(), 3);
    Ok(())
}

#[test]
fn invalid_or_unproven_counters_leave_the_account_store_unchanged() -> Result<()> {
    struct Accounts(Option<Vec<u8>>);
    impl Store for Accounts {
        fn get(&self, _: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            if key == [2] {
                return self
                    .0
                    .clone()
                    .map(Some)
                    .context("unproven account sequence");
            }
            Ok(None)
        }
    }
    let address = balances::address(TO)?;
    for raw in [
        None,
        Some(vec![]),
        Some(vec![0; 7]),
        Some(u64::MAX.to_be_bytes().to_vec()),
    ] {
        let mut changes = Changes::default();
        assert!(tx::ensure_recipient(&Accounts(raw), &mut changes, &address).is_err());
        assert_eq!(changes.iter().count(), 0);
    }
    Ok(())
}
