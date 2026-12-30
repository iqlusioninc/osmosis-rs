//! The bank values and channel at height 79,259,236. Exercise creation of a
//! new escrow recipient separately from the existing account in that block.
use super::*;
use celestia_proto::cosmos::{
    bank::v1beta1::Params as BankParams,
    base::v1beta1::{Coin, IntProto},
};
use cosmos_sdk_store::{auth, bank as layout, tokenfactory};
use prost::Message;

const DENOM: &str =
    "factory/osmo1f5vfcph2dvfeqcqkhetwv75fda69z7e5c2dldm3kvgj23crkv6wqcn47a0/umilkTIA";
const FROM: &str = "osmo1a56z4hhe4gf4qd6p8t43l74sxwq7arz56yxk80";
const ESCROW: &str = "osmo17jpse0xjrq8fj2kprmhj4meaqal0rd5eclea5y";
const CHANNEL: &str = "channel-19774";

struct Before;

impl Store for Before {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(match (name, key) {
            ("bank", layout::PARAMS) => Some(
                BankParams {
                    default_send_enabled: true,
                    ..Default::default()
                }
                .encode_to_vec(),
            ),
            ("acc", k) if k == auth::next_number_key(crate::SDK_VERSION) => {
                Some(123_u64.to_be_bytes().to_vec())
            }
            _ => None,
        })
    }
}

fn message() -> MsgTransfer {
    MsgTransfer {
        sender: FROM.into(),
        source_port: PORT.into(),
        source_channel: CHANNEL.into(),
        token: Some(Coin {
            denom: DENOM.into(),
            amount: "8305421".into(),
        }),
        ..Default::default()
    }
}

#[test]
fn channel_escrow_and_global_total_increase_without_supply_writes() -> Result<()> {
    let owner = bank::address(FROM)?;
    let address = bank::address(ESCROW)?;
    let mut before = Changes::default();
    bank::adjust(
        &Before,
        &mut before,
        &owner,
        DENOM,
        &Int::from_u64(8_305_421),
    )?;
    bank::adjust(
        &Before,
        &mut before,
        &address,
        DENOM,
        &Int::from_u64(3_693_794_178),
    )?;
    let key = transfer::total_escrow_for_denom_key(DENOM);
    before.set(
        PORT,
        key.clone(),
        IntProto {
            int: "15700905793".into(),
        }
        .encode_to_vec(),
    );
    let supply = layout::denom_key(layout::SUPPLY, DENOM.as_bytes());
    before.set("bank", supply.clone(), b"1403646401601".to_vec());
    let msg = message();
    let state = before.overlay(&Before);
    let outgoing = Outgoing::resolve(&state, &msg)?;
    assert_eq!(outgoing.path, DENOM);
    assert_eq!(
        outgoing.action,
        SendAction::Escrow(address.as_slice().try_into()?)
    );
    let writes = debit(
        &state,
        &owner,
        DENOM,
        &outgoing.value,
        outgoing.action,
        || Ok(Changes::default()),
    )?;
    let after = writes.overlay(&state);
    assert_eq!(bank::balance(&after, FROM, DENOM)?, Int::zero());
    assert_eq!(
        bank::balance(&after, ESCROW, DENOM)?,
        Int::from_u64(3_702_099_599)
    );
    assert_eq!(
        bank::supply(&after, DENOM)?,
        Int::from_u64(1_403_646_401_601)
    );
    assert!(
        writes
            .iter()
            .all(|(store, k, _)| store != "bank" || k != supply)
    );
    assert_eq!(
        read(&after, PORT, &key)?,
        IntProto {
            int: "15709211214".into()
        }
        .encode_to_vec()
    );
    assert_eq!(read(&after, "acc", &auth::number_key(123))?, address);
    assert!(
        debit(
            &after,
            &owner,
            DENOM,
            &outgoing.value,
            outgoing.action,
            || Ok(Changes::default())
        )
        .is_err()
    );
    let mut unbounded = msg.clone();
    unbounded
        .token
        .as_mut()
        .context("missing transfer token")?
        .amount =
        "115792089237316195423570985008687907853269984665640564039457584007913129639935".into();
    assert_eq!(Outgoing::resolve(&state, &unbounded)?.value, outgoing.value);
    assert!(Outgoing::resolve(&after, &unbounded).is_err());
    Ok(())
}

#[test]
fn escrow_updates_share_pending_writes_and_remove_an_exhausted_total() -> Result<()> {
    let key = transfer::total_escrow_for_denom_key(DENOM);
    for empty in [None, Some(Vec::new())] {
        let mut changes = Changes::default();
        if let Some(raw) = empty {
            changes.set(PORT, key.clone(), raw);
        }
        let amount = Int::from_u64(9);
        adjust_escrow(&Before, &mut changes, DENOM, &amount)?;
        adjust_escrow(&Before, &mut changes, DENOM, &amount.neg())?;
        assert_eq!(changes.get(&Before, PORT, &key)?, None);
        assert!(adjust_escrow(&Before, &mut changes, DENOM, &amount.neg()).is_err());
    }
    Ok(())
}

#[test]
fn escrow_checks_bank_policy_and_hooks_before_moving_funds() -> Result<()> {
    let msg = message();
    let plan = Outgoing::resolve(&Before, &msg)?;
    let owner = bank::address(FROM)?;
    for (store, key, reason) in [
        (
            "bank",
            layout::denom_key(layout::SEND_ENABLED, DENOM.as_bytes()),
            "disabled",
        ),
        (
            tokenfactory::STORE,
            tokenfactory::before_send_hook_key(DENOM),
            "hook unsupported",
        ),
    ] {
        let mut block = Changes::default();
        block.set(store, key, vec![]);
        let err = debit(
            &block.overlay(&Before),
            &owner,
            DENOM,
            &plan.value,
            plan.action,
            || {
                assert_eq!(store, tokenfactory::STORE, "hook ran on a disabled send");
                crate::replay::send::check_hook_for(&block.overlay(&Before), DENOM)?;
                Ok(Changes::default())
            },
        )
        .err()
        .context("expected rejection")?;
        assert!(err.to_string().contains(reason), "{err}");
    }
    Ok(())
}

#[test]
fn bank_policy_rejects_a_blocked_ibc_sender_before_the_hook() -> Result<()> {
    let blocked_sender = bank::module(PORT);
    assert!(crate::replay::send::blocked(&blocked_sender));
    // `protorev` is the v33 registered bank receiver; it stays unblocked.
    assert!(!crate::replay::send::blocked(&bank::module("protorev")));

    // v8 checks send-enabled before the blocked sender policy.
    let mut disabled = Changes::default();
    disabled.set(
        "bank",
        layout::denom_key(layout::SEND_ENABLED, DENOM.as_bytes()),
        vec![],
    );
    for (policy, reason) in [
        (disabled, "bank sends disabled"),
        (Changes::default(), "blocked IBC transfer sender"),
    ] {
        let mut hook_called = false;
        let error = debit(
            &policy.overlay(&Before),
            &blocked_sender,
            DENOM,
            &Int::from_u64(1),
            SendAction::Escrow(transfer::escrow_address(PORT, CHANNEL)),
            || {
                hook_called = true;
                Ok(Changes::default())
            },
        )
        .err()
        .context("expected IBC send rejection")?;
        assert!(error.to_string().contains(reason), "{error}");
        assert!(!hook_called);
    }
    Ok(())
}

#[test]
fn escrow_updates_preserve_unrecognized_or_noncanonical_records() -> Result<()> {
    let key = transfer::total_escrow_for_denom_key(DENOM);
    for raw in [b"\x0a\x011\x10\x01".to_vec(), b"\x0a\x0201".to_vec()] {
        let mut changes = Changes::default();
        changes.set(PORT, key.clone(), raw.clone());
        assert!(adjust_escrow(&Before, &mut changes, DENOM, &Int::from_u64(1)).is_err());
        assert_eq!(changes.get(&Before, PORT, &key)?, Some(raw));
    }
    Ok(())
}
