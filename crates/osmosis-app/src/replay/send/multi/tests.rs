use super::*;
use crate::bank;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::send::DENOM;
use crate::replay::{Transition, run_messages};
use cosmos_sdk_math::Int;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;
use prost::Message;

const HEIGHT: i64 = 79_222_445;

#[test]
fn signed_multi_send_pays_seven_existing_accounts() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/multisend-79222445.json"
    ))?);
    let anchor = hex::decode("5C2AF5BE53947A37FA1741E8D6B30DCC3196BE19CCB135FCCFB7276F5E435D4E")?;
    let mut follower = Follower::new(&rpc, HEIGHT, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_360_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let header = &block.block().header;
    let mut ante = Changes::default();
    let tx = tx::authenticate(&parent, header, &block.block().data.txs[0].0, 1, &mut ante)?;
    assert_eq!(tx.messages.len(), 1);
    assert_eq!(tx.messages[0].type_url, MULTI_SEND);
    // The authenticated bank parameters enable sends. ICS-23 cannot
    // prove this override's absence next to an empty reverse index.
    // A proof-only read must fail. Model no override for this isolated
    // payment test and compare all resulting balances to signed state.
    assert!(enabled_for(&parent, [DENOM]).is_err());
    let mut policy = Changes::default();
    policy.remove("bank", b"\x04uosmo".to_vec());
    let parent = policy.overlay(&parent);
    let state = ante.overlay(&parent);
    let delivery = run_messages(
        &state,
        header,
        &tx,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    let transition = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    transition.check_results(next.previous_results())?;
    check_balances(&after, &transition.changes, 8)?;
    assert_eq!(transition.changes.iter().count(), 16);
    let result = transition.changes.overlay(&state);
    assert_eq!(
        bank::balance(&result, &tx.sender, DENOM)?,
        Int::from_u64(210_254_291)
    );
    let msg: MsgMultiSend = decode(&tx.messages[0].value)?;
    assert_eq!(msg.outputs.len(), 7);
    for out in &msg.outputs {
        assert_eq!(
            bank::balance(&result, &out.address, DENOM)?,
            Int::from_u64(2_000_000)
        );
    }
    check_single_payment(&state, &tx, &msg)?;
    check_rejections(&state, &tx, &msg)?;
    check_self_payment(&state, &tx, &msg)?;
    Ok(())
}

fn check_single_payment(
    store: &impl osmosis_state::OrderedStore,
    tx: &tx::Authenticated,
    original: &MsgMultiSend,
) -> Result<()> {
    use crate::replay::send::{Send, apply as single};
    use anyhow::Context as _;
    let recipient = &original.outputs[0].address;
    let mut message = Send {
        from: tx.sender.clone(),
        to: recipient.clone(),
        coins: vec![crate::codec::Coin {
            denom: DENOM.to_owned(),
            amount: b"1".to_vec(),
        }],
    };
    let bytes = message.encode_to_vec();
    let mut writes = Changes::default();
    // A false BoolValue is present with zero bytes. Only an absent
    // override may fall back to the bank's default.
    for (name, key, value, reason) in [
        ("bank", b"\x04uosmo".to_vec(), Vec::new(), "disabled"),
        ("bank", vec![5], Vec::new(), "disabled"),
        (
            "tokenfactory",
            b"denoms|uosmo|beforesendhook".to_vec(),
            b"hook".to_vec(),
            "hook",
        ),
    ] {
        let mut policy = Changes::default();
        policy.set(name, key, value);
        let err = single(&policy.overlay(store), tx, &[], &bytes, &mut writes)
            .err()
            .context("bank policy not enforced")?;
        assert!(err.to_string().contains(reason), "{err:#}");
        assert_eq!(writes.iter().count(), 0);
    }
    let mut policy = Changes::default();
    policy.set("bank", vec![5], Vec::new());
    policy.set("bank", b"\x04uosmo".to_vec(), true.encode_to_vec());
    let enabled = policy.overlay(store);
    let mut missing = Changes::default();
    missing.remove(
        "acc",
        cosmos_sdk_store::auth::account_key(&bank::address(recipient)?),
    );
    assert!(single(&missing.overlay(&enabled), tx, &[], &bytes, &mut writes).is_err());
    assert_eq!(writes.iter().count(), 0);
    single(&enabled, tx, &[], &bytes, &mut writes)?;
    assert_eq!(
        bank::balance(&writes.overlay(store), recipient, DENOM)?,
        bank::balance(store, recipient, DENOM)?.checked_add(&Int::from_u64(1))?
    );

    message.to = tx.sender.clone();
    let balance = bank::balance(store, &tx.sender, DENOM)?;
    let mut writes = Changes::default();
    message.coins[0].amount = balance
        .checked_add(&Int::from_u64(1))?
        .to_string()
        .into_bytes();
    assert!(single(store, tx, &[], &message.encode_to_vec(), &mut writes).is_err());
    assert_eq!(writes.iter().count(), 0);
    message.coins[0].amount = balance.to_string().into_bytes();
    single(store, tx, &[], &message.encode_to_vec(), &mut writes)?;
    assert_eq!(
        bank::balance(&writes.overlay(store), &tx.sender, DENOM)?,
        balance
    );
    assert_eq!(writes.iter().count(), 2);
    Ok(())
}

fn check_rejections(
    store: &impl osmosis_state::OrderedStore,
    tx: &tx::Authenticated,
    msg: &MsgMultiSend,
) -> Result<()> {
    let mut writes = Changes::default();
    for (name, key, value) in [
        ("bank", b"\x04uosmo".to_vec(), Vec::new()),
        ("bank", vec![5], Vec::new()),
        (
            "tokenfactory",
            b"denoms|uosmo|beforesendhook".to_vec(),
            b"contract".to_vec(),
        ),
    ] {
        let mut masked = Changes::default();
        masked.set(name, key, value);
        assert!(
            apply(
                &masked.overlay(store),
                tx,
                &[],
                &msg.encode_to_vec(),
                &mut writes
            )
            .is_err()
        );
        assert_eq!(writes.iter().count(), 0);
    }
    let mut missing = Changes::default();
    let last = bank::address(&msg.outputs[6].address)?;
    missing.remove("acc", cosmos_sdk_store::auth::account_key(&last));
    assert!(
        apply(
            &missing.overlay(store),
            tx,
            &[],
            &msg.encode_to_vec(),
            &mut writes
        )
        .is_err()
    );
    assert_eq!(writes.iter().count(), 0);

    for n in 0..5 {
        let mut invalid = msg.clone();
        match n {
            0 => invalid.inputs[0].address = msg.outputs[0].address.clone(),
            1 => invalid.inputs.push(msg.inputs[0].clone()),
            2 => invalid.outputs[0].coins[0].amount = "200001".to_owned(),
            3 => invalid.outputs[0].coins[0].denom = "uion".to_owned(),
            _ => invalid.outputs.clear(),
        }
        assert!(apply(store, tx, &[], &invalid.encode_to_vec(), &mut writes).is_err());
        assert_eq!(writes.iter().count(), 0);
    }
    Ok(())
}

fn check_self_payment(
    store: &impl osmosis_state::OrderedStore,
    tx: &tx::Authenticated,
    original: &MsgMultiSend,
) -> Result<()> {
    let mut msg = original.clone();
    msg.outputs[0].address = tx.sender.clone();
    msg.outputs[1].address = msg.outputs[2].address.clone();
    let mut insufficient = Changes::default();
    let mut key = bank::prefix(&tx.address)?;
    key.extend_from_slice(b"uosmo");
    insufficient.set("bank", key, b"2305064".to_vec());
    let mut writes = Changes::default();
    // Net outflow would fit. The initial debit must still fail.
    assert!(
        apply(
            &insufficient.overlay(store),
            tx,
            &[],
            &msg.encode_to_vec(),
            &mut writes
        )
        .is_err()
    );
    assert_eq!(writes.iter().count(), 0);
    apply(store, tx, &[], &msg.encode_to_vec(), &mut writes)?;
    let next = writes.overlay(store);
    assert_eq!(
        bank::balance(&next, &tx.sender, DENOM)?,
        Int::from_u64(210_454_291)
    );
    assert_eq!(
        bank::balance(&next, &msg.outputs[2].address, DENOM)?,
        Int::from_u64(2_400_000)
    );
    Ok(())
}

#[test]
fn legacy_multi_send_preserves_output_order_and_uses_the_coins_field() -> Result<()> {
    use celestia_proto::cosmos::bank::v1beta1::{Input, Output};
    let value = |n: u64| {
        vec![Coin {
            denom: DENOM.to_owned(),
            amount: n.to_string(),
        }]
    };
    let msg = MsgMultiSend {
        inputs: vec![Input {
            address: "from".into(),
            coins: value(3),
        }],
        outputs: vec![
            Output {
                address: "second".into(),
                coins: value(2),
            },
            Output {
                address: "first".into(),
                coins: value(1),
            },
        ],
    };
    let doc = legacy(&msg.encode_to_vec())?;
    assert_eq!(doc["type"], "cosmos-sdk/MsgMultiSend");
    assert_eq!(doc["value"]["inputs"][0]["coins"][0]["amount"], "3");
    assert_eq!(doc["value"]["outputs"][0]["address"], "second");
    assert_eq!(doc["value"]["outputs"][1]["coins"][0]["amount"], "1");
    Ok(())
}
