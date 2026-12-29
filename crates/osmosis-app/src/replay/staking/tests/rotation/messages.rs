//! Compare creation and validator edits with Osmosis v33's staking keeper.

use super::*;
use crate::replay::{Any, Responses};
use celestia_proto::cosmos::staking::v1beta1::{MsgCreateValidator, MsgEditValidator};

const CREATE: &str = "/cosmos.staking.v1beta1.MsgCreateValidator";
const EDIT: &str = "/cosmos.staking.v1beta1.MsgEditValidator";

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MessageCases {
    parent: Rows,
    cases: Vec<MessageCase>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MessageCase {
    name: String,
    message: String,
    code: u32,
    gas: u64,
    #[serde(rename = "Final")]
    expected: Rows,
}

fn request(case: &MessageCase, kind: &str) -> Result<tx::Authenticated> {
    let value = hex::decode(&case.message)?;
    let validator = match kind {
        CREATE => decode::<MsgCreateValidator>(&value)?.validator_address,
        EDIT => decode::<MsgEditValidator>(&value)?.validator_address,
        _ => anyhow::bail!("unexpected validator message"),
    };
    let address = operator(&validator)?;
    Ok(tx::Authenticated {
        sender: bech32::encode("osmo", address.to_base32(), Variant::Bech32)?,
        address,
        messages: vec![Any {
            type_url: kind.into(),
            value,
        }],
        gas_wanted: 200_000,
    })
}

fn edits() -> Result<MessageCases> {
    Ok(serde_json::from_str(include_str!("edits.json"))?)
}

#[test]
fn validator_edits_match_the_keeper_and_end_block() -> Result<()> {
    compare(edits()?, EDIT, 15)
}

#[test]
fn validator_creation_matches_all_keeper_writes_and_gas() -> Result<()> {
    compare(
        serde_json::from_str(include_str!("creations.json"))?,
        CREATE,
        16,
    )
}

fn compare(fixture: MessageCases, kind: &str, count: usize) -> Result<()> {
    let mut initial = records(&fixture.parent)?;
    initial.set(
        "params",
        b"smartaccount/IsSmartAccountActive".to_vec(),
        b"true".to_vec(),
    );
    let store = initial.overlay(&Empty);
    assert_eq!(fixture.cases.len(), count);
    for case in &fixture.cases {
        let tx = request(case, kind)?;
        let result = deliver(&store, &tx).with_context(|| case.name.clone())?;
        assert_eq!(result.receipt.code, case.code, "{}", case.name);
        if case.code == 0 {
            let data: Responses = decode(&result.receipt.data)?;
            assert_eq!(data.responses.len(), 1);
            assert_eq!(data.responses[0].type_url, format!("{kind}Response"));
            assert!(data.responses[0].value.is_empty());
        } else {
            assert!(result.receipt.data.is_empty());
            assert!(result.changes.iter().next().is_none());
        }
        let mut writes = metered(&store, &tx, result, case.gas, &case.name)?;
        finish(&store, &mut writes)?;
        assert_eq!(
            store_delta(&store, &writes, true)?,
            case.expected,
            "{}",
            case.name
        );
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
            EDIT,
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
    let tx = request(case, EDIT)?;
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

#[test]
fn validator_creation_checks_the_signer_and_rolls_back_earlier_writes() -> Result<()> {
    let fixture: MessageCases = serde_json::from_str(include_str!("creations.json"))?;
    let initial = records(&fixture.parent)?;
    let store = initial.overlay(&Empty);
    let case = fixture
        .cases
        .iter()
        .find(|c| c.name == "bonded")
        .context("missing creation")?;
    let mut tx = request(case, CREATE)?;
    tx.messages.push(tx.messages[0].clone());
    let result = deliver(&store, &tx)?;
    assert_eq!(result.receipt.code, 4);
    assert!(result.changes.iter().next().is_none());
    tx.messages.truncate(1);
    tx.address[0] ^= 1;
    let err = deliver(&store, &tx)
        .err()
        .context("accepted a different operator")?;
    assert!(format!("{err:#}").contains("creation signer"), "{err:#}");
    Ok(())
}

#[test]
fn validator_creation_requires_proven_lookups_and_consistent_indexes() -> Result<()> {
    let fixture: MessageCases = serde_json::from_str(include_str!("creations.json"))?;
    let initial = records(&fixture.parent)?;
    let store = initial.overlay(&Empty);
    let case = fixture
        .cases
        .iter()
        .find(|c| c.name == "standby")
        .context("missing standby")?;
    let tx = request(case, CREATE)?;
    let result = deliver(&store, &tx)?;
    assert_eq!(result.receipt.code, 0);
    let validator = address_key(keys::VALIDATORS, &length_prefixed(&tx.address)?);
    let pending = result.changes.overlay(&store);
    let record = decode(&read(&pending, STORE, &validator)?)?;
    let address = length_prefixed(&power::consensus_key(&record)?.address())?;
    let operator = address_key(keys::VALIDATORS_BY_CONS_ADDR, &address);
    let pubkey = address_key(cosmos_sdk_store::slashing::ADDR_PUBKEY, &address);
    let reads = [keys::PARAMS, validator.as_slice(), &operator, keys::PARAMS];
    for fail_at in 0..reads.len() {
        let mut index = 0;
        let failed = delegate::create::evaluate(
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
        let error = failed.err().context("ignored failed registration lookup")?;
        assert_eq!(error.to_string(), "unavailable staking proof");
        assert_eq!(index, fail_at);
    }
    for (name, key) in [(STORE, operator), ("slashing", pubkey)] {
        let mut writes = deliver(&store, &tx)?.changes;
        writes.set(name, key, vec![1; 20]);
        let before = store_delta(&store, &writes, true)?;
        let err = finish(&store, &mut writes)
            .err()
            .context("accepted inconsistent new validator")?;
        assert!(err.to_string().contains("new validator index"), "{err:#}");
        assert_eq!(store_delta(&store, &writes, true)?, before);
    }
    Ok(())
}
