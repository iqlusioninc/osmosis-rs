//! Compare an operator's message result and the next membership transition
//! to the same inputs passed through the v33 slashing and staking keepers.

use super::*;
use crate::replay::{Any, Delivery, Responses, run_messages};
use celestia_proto::cosmos::slashing::v1beta1::MsgUnjail;

const INITIAL: i64 = 100_000_000;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Cases {
    parent: Rows,
    cases: Vec<Attempt>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Attempt {
    name: String,
    address: String,
    before: Rows,
    code: u32,
    gas: u64,
    #[serde(rename = "Final")]
    expected: Rows,
    bonded: i64,
}

fn fixture() -> Result<(Changes, Vec<Attempt>)> {
    let cases: Cases = serde_json::from_str(include_str!("unjail.json"))?;
    let mut state = records(&cases.parent)?;
    for pool in [BONDED_POOL, NOT_BONDED_POOL] {
        state.set("bank", balance(pool)?, INITIAL.to_string().into_bytes());
    }
    state.set(
        "params",
        b"smartaccount/IsSmartAccountActive".to_vec(),
        b"true".to_vec(),
    );
    Ok((state, cases.cases))
}

fn request(op: &str) -> Result<tx::Authenticated> {
    let address = operator(op)?;
    Ok(tx::Authenticated {
        sender: bech32::encode("osmo", address.to_base32(), Variant::Bech32)?,
        address,
        messages: vec![Any {
            type_url: "/cosmos.slashing.v1beta1.MsgUnjail".into(),
            value: MsgUnjail {
                validator_addr: op.to_owned(),
            }
            .encode_to_vec(),
        }],
        gas_wanted: 200_000,
    })
}

fn deliver(store: &impl OrderedStore, tx: &tx::Authenticated) -> Result<Delivery> {
    run_messages(
        store,
        &header(),
        tx,
        #[cfg(feature = "wasm")]
        None,
        #[cfg(feature = "wasm")]
        0,
    )
}

#[test]
fn keeper_unjail_result_and_membership() -> Result<()> {
    let (base, cases) = fixture()?;
    assert_eq!(cases.len(), 11);
    for case in cases {
        let initial = base.overlay(&Empty);
        let input = records(&case.before)?;
        let parent = input.overlay(&initial);
        let tx = request(&case.address)?;
        let result = deliver(&parent, &tx).with_context(|| case.name.clone())?;
        assert_eq!(result.receipt.code, case.code, "{}", case.name);
        if case.code == 0 {
            let response: Responses = decode(&result.receipt.data)?;
            assert_eq!(response.responses.len(), 1);
            let first = &response.responses[0];
            assert_eq!(first.type_url, "/cosmos.slashing.v1beta1.MsgUnjailResponse");
            assert!(first.value.is_empty());
        } else {
            assert!(result.receipt.data.is_empty());
            assert!(result.changes.iter().next().is_none());
        }
        // v33 records the message alone. Settlement also loads the
        // post-handler circuit breaker (four bytes of JSON).
        let total = case.gas + 1000 + 3 * (b"smartaccount/IsSmartAccountActive".len() as u64 + 4);
        let result = crate::replay::meter::Meter::new(total).settle(&parent, &tx, 42, result)?;
        assert_eq!(result.receipt.code, case.code, "{}", case.name);
        assert_eq!(
            result.receipt.gas_used,
            Some(i64::try_from(total)?),
            "{}",
            case.name
        );
        let short = crate::replay::meter::Meter::new(case.gas - 1).settle(
            &parent,
            &tx,
            42,
            deliver(&parent, &tx)?,
        )?;
        assert_eq!(short.receipt.code, 11, "{}", case.name);
        assert!(short.changes.iter().next().is_none());
        let mut writes = result.changes;
        finish(&parent, &mut writes).with_context(|| case.name.clone())?;
        assert_eq!(delta(&parent, &writes)?, case.expected, "{}", case.name);
        for (pool, change) in [(BONDED_POOL, case.bonded), (NOT_BONDED_POOL, -case.bonded)] {
            let actual = read(&writes.overlay(&parent), "bank", &balance(pool)?)?;
            assert_eq!(
                actual,
                (INITIAL + change).to_string().as_bytes(),
                "{}",
                case.name
            );
        }
    }
    Ok(())
}

#[test]
fn unjail_requires_the_operator_and_rolls_back_on_later_failure() -> Result<()> {
    let (mut base, cases) = fixture()?;
    let case = cases
        .iter()
        .find(|c| c.name == "exact")
        .context("missing exact deadline")?;
    base.extend(records(&case.before)?);
    let parent = base.overlay(&Empty);
    let mut tx = request(&case.address)?;
    let mut other = request(
        &cases
            .iter()
            .find(|c| c.name == "never_bonded")
            .context("missing other operator")?
            .address,
    )?;
    other.messages = tx.messages.clone();
    let error = deliver(&parent, &other)
        .err()
        .context("accepted wrong operator")?;
    assert!(format!("{error:#}").contains("unjail signer"), "{error:#}");
    tx.messages.push(tx.messages[0].clone());
    let result = deliver(&parent, &tx)?;
    assert_eq!(result.receipt.code, 5);
    assert!(result.changes.iter().next().is_none());
    Ok(())
}

#[test]
fn unjail_propagates_a_missing_proof_before_membership_changes() -> Result<()> {
    struct Unproven;
    impl Store for Unproven {
        fn get(&self, name: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            ensure!(name != "slashing", "unproven signing record");
            Ok(None)
        }
    }
    let (mut input, cases) = fixture()?;
    let case = cases
        .iter()
        .find(|c| c.name == "never_bonded")
        .context("missing standby")?;
    input.extend(records(&case.before)?);
    let tx = request(&case.address)?;
    let mut writes = Changes::default();
    let err = delegate::unjail::apply(
        &input.overlay(&Unproven),
        header().time,
        &tx,
        &tx.messages[0].value,
        &mut writes,
    )
    .err()
    .context("accepted unproven absence")?;
    assert_eq!(err.to_string(), "unproven signing record");
    assert!(writes.iter().next().is_none());
    Ok(())
}
