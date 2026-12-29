//! Compare validator edits with Osmosis v33's staking keeper.

use super::*;
use crate::replay::{Any, Responses};
use celestia_proto::cosmos::staking::v1beta1::MsgEditValidator;

const EDIT: &str = "/cosmos.staking.v1beta1.MsgEditValidator";

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EditCases {
    parent: Rows,
    cases: Vec<Edit>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Edit {
    name: String,
    message: String,
    code: u32,
    gas: u64,
    #[serde(rename = "Final")]
    expected: Rows,
}

fn request(case: &Edit) -> Result<tx::Authenticated> {
    let value = hex::decode(&case.message)?;
    let msg: MsgEditValidator = decode(&value)?;
    let address = operator(&msg.validator_address)?;
    Ok(tx::Authenticated {
        sender: bech32::encode("osmo", address.to_base32(), Variant::Bech32)?,
        address,
        messages: vec![Any {
            type_url: EDIT.into(),
            value,
        }],
        gas_wanted: 200_000,
    })
}

fn edits() -> Result<EditCases> {
    Ok(serde_json::from_str(include_str!("edits.json"))?)
}

#[test]
fn validator_edits_match_the_keeper_and_end_block() -> Result<()> {
    let fixture = edits()?;
    let mut initial = records(&fixture.parent)?;
    initial.set(
        "params",
        b"smartaccount/IsSmartAccountActive".to_vec(),
        b"true".to_vec(),
    );
    let store = initial.overlay(&Empty);
    assert_eq!(fixture.cases.len(), 15);
    for case in &fixture.cases {
        let tx = request(case)?;
        let result = deliver(&store, &tx).with_context(|| case.name.clone())?;
        assert_eq!(result.receipt.code, case.code, "{}", case.name);
        if case.code == 0 {
            let data: Responses = decode(&result.receipt.data)?;
            assert_eq!(data.responses.len(), 1);
            assert_eq!(data.responses[0].type_url, format!("{EDIT}Response"));
            assert!(data.responses[0].value.is_empty());
        } else {
            assert!(result.receipt.data.is_empty());
            assert!(result.changes.iter().next().is_none());
        }
        let mut writes = metered(&store, &tx, result, case.gas, &case.name)?;
        finish(&store, &mut writes)?;
        assert_eq!(delta(&store, &writes)?, case.expected, "{}", case.name);
        assert!(!writes.iter().any(|(name, _, _)| name == "bank"));
    }
    Ok(())
}

#[test]
fn validator_edit_signer_and_repeated_rate_checks() -> Result<()> {
    let fixture = edits()?;
    let initial = records(&fixture.parent)?;
    let store = initial.overlay(&Empty);
    let find = |name: &str| -> Result<tx::Authenticated> {
        request(
            fixture
                .cases
                .iter()
                .find(|c| c.name == name)
                .context("missing edit")?,
        )
    };
    let mut tx = find("exact_day")?;
    let mut other = find("absent")?;
    other.messages = tx.messages.clone();
    let err = deliver(&store, &other)
        .err()
        .context("accepted another signer")?;
    assert!(
        format!("{err:#}").contains("validator edit signer"),
        "{err:#}"
    );
    tx.messages.push(tx.messages[0].clone());
    let failed = deliver(&store, &tx)?;
    assert_eq!(failed.receipt.code, 12);
    assert!(failed.changes.iter().next().is_none());
    Ok(())
}

#[test]
fn validator_edit_reads_fail_closed() -> Result<()> {
    let fixture = edits()?;
    let initial = records(&fixture.parent)?;
    let store = initial.overlay(&Empty);
    let case = fixture
        .cases
        .iter()
        .find(|c| c.name == "exact_day")
        .context("missing edit")?;
    let tx = request(case)?;
    let validator = address_key(keys::VALIDATORS, &length_prefixed(&tx.address)?);
    let reads = [keys::PARAMS, validator.as_slice(), keys::PARAMS];
    for fail_at in 0..reads.len() {
        let mut index = 0;
        let failed = edit::evaluate(
            |key| {
                assert_eq!(key, reads[index]);
                ensure!(index != fail_at, "unavailable staking proof");
                index += 1;
                store.get(STORE, key)
            },
            header().time,
            &tx,
            &tx.messages[0].value,
        );
        let error = failed.err().context("ignored a failed keeper read")?;
        assert_eq!(error.to_string(), "unavailable staking proof");
        assert_eq!(index, fail_at);
    }
    Ok(())
}
