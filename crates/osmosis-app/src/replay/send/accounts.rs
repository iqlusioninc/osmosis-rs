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
    apply(&before, &sender()?, &[], &send.encode_to_vec(), &mut writes)?;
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
    let Err(err) = multi::apply(&conflict, &sender()?, &[], &msg, &mut writes) else {
        anyhow::bail!("expected account number collision");
    };
    assert!(
        err.to_string().contains("account number already allocated"),
        "{err:#}"
    );
    assert_eq!(writes.iter().count(), 0);
    let before = Before { occupied: None };
    multi::apply(&before, &sender()?, &[], &msg, &mut writes)?;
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

// Osmosis 79,259,124. The balance pairs come from the previous and resulting
// bank stores. The account number and unrelated balances are modeled.
#[test]
fn factory_send_credits_the_recorded_asset_and_checks_every_denom() -> Result<()> {
    let asset = "factory/osmo1q77cw0mmlluxu0wr29fcdd0tdnh78gzhkvhe4n6ulal9qvrtu43qtd0nh8/t7s";
    let from = "osmo1hdsmz2kqftgk2ypa5t62aauvl0y3c2nfzvy6re";
    let to = "osmo16s5kxa5mcrzyv44e8ve6x3tyyrszydgs94l75n";
    let before = Before { occupied: None };
    let mut initial = Changes::default();
    tx::ensure_recipient(&before, &mut initial, &balances::address(to)?)?;
    for (who, denom, value) in [
        (from, asset, "52600794"),
        (to, asset, "1733252781557"),
        (from, DENOM, "9"),
    ] {
        balances::adjust(
            &before,
            &mut initial,
            &balances::address(who)?,
            denom,
            &amount(value.as_bytes())?,
        )?;
    }
    let signed = tx::Authenticated {
        sender: from.into(),
        address: balances::address(from)?,
        ..sender()?
    };
    let run = |extra: &Changes, coins: Vec<Coin>, writes: &mut Changes| {
        let msg = Send {
            from: from.into(),
            to: to.into(),
            coins,
        };
        apply(
            &extra.overlay(&initial.overlay(&before)),
            &signed,
            &[],
            &msg.encode_to_vec(),
            writes,
        )
    };
    let coin = |denom: &str, n: u64| Coin {
        denom: denom.into(),
        amount: n.to_string().into_bytes(),
    };
    let factory = coin(asset, 52_000_000);
    let empty = Changes::default();
    let mut writes = Changes::default();
    run(&empty, vec![factory.clone()], &mut writes)?;
    let parent = initial.overlay(&before);
    let after = writes.overlay(&parent);
    assert_eq!(
        balances::balance(&after, from, asset)?.to_string(),
        "600794"
    );
    assert_eq!(
        balances::balance(&after, to, asset)?.to_string(),
        "1733304781557"
    );
    assert_eq!(balances::balance(&after, from, DENOM)?.to_string(), "9");
    let both = vec![factory.clone(), coin(DENOM, 9)];
    let mut mixed = Changes::default();
    run(&empty, both.clone(), &mut mixed)?;
    assert!(balances::balance(&mixed.overlay(&parent), from, DENOM)?.is_zero());
    assert_eq!(
        balances::balance(&mixed.overlay(&parent), to, DENOM)?.to_string(),
        "9"
    );

    let mut hooked = Changes::default();
    hooked.set(
        tokenfactory::STORE,
        tokenfactory::before_send_hook_key(DENOM),
        b"contract".to_vec(),
    );
    let mut disabled = Changes::default();
    disabled.set(
        "bank",
        bank::denom_key(bank::SEND_ENABLED, asset.as_bytes()),
        vec![],
    );
    for (state, coins) in [
        (&hooked, both.clone()),
        (&disabled, both),
        (&empty, vec![factory.clone(), coin(DENOM, 10)]),
        (&empty, vec![factory.clone(), factory.clone()]),
        (&empty, vec![coin(DENOM, 1), factory]),
        (&empty, vec![coin(asset, 0)]),
        (&empty, vec![]),
    ] {
        let mut rejected = Changes::default();
        assert!(run(state, coins, &mut rejected).is_err());
        assert_eq!(rejected.iter().count(), 0);
    }
    Ok(())
}

// Users may send to protorev. The bank refuses a blocked module before
// consulting the sender's balance or dispatching a before-send hook.
#[test]
fn direct_and_multi_sends_reject_a_blocked_receiver_before_debit() -> Result<()> {
    use crate::replay::{Any, recorded::Empty, run_messages};
    use bech32::{ToBase32 as _, Variant};

    let to = bech32::encode("osmo", balances::module("gov").to_base32(), Variant::Bech32)?;
    let direct = Send {
        from: FROM.into(),
        to: to.clone(),
        coins: vec![Coin {
            denom: DENOM.into(),
            amount: b"1".to_vec(),
        }],
    };
    let coins = |amount: &str| {
        vec![SdkCoin {
            denom: DENOM.into(),
            amount: amount.into(),
        }]
    };
    let multi = MsgMultiSend {
        inputs: vec![Input {
            address: FROM.into(),
            coins: coins("2"),
        }],
        outputs: vec![
            Output {
                address: TO.into(),
                coins: coins("1"),
            },
            Output {
                address: to,
                coins: coins("1"),
            },
        ],
    };
    let mut parent = Changes::default();
    let params = Params {
        default_send_enabled: true,
        ..Params::default()
    };
    parent.set("bank", bank::PARAMS.to_vec(), params.encode_to_vec());
    let state = parent.overlay(&Empty);
    let header = ctypes::Header::default();
    for (url, raw) in [
        (MSG_SEND, direct.encode_to_vec()),
        (multi::MULTI_SEND, multi.encode_to_vec()),
    ] {
        let mut signer = sender()?;
        signer.messages.push(Any {
            type_url: url.into(),
            value: raw,
        });
        let delivery = run_messages(
            &state,
            &header,
            &signer,
            #[cfg(feature = "wasm-runtime")]
            None,
            #[cfg(feature = "wasm-runtime")]
            0,
        )?;
        assert_eq!(delivery.receipt.code, 4, "{url}");
        assert_eq!(delivery.changes.iter().count(), 0);
    }
    Ok(())
}
