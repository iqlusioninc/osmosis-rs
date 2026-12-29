//! Compare each BeginBlock penalty and the resulting validator selection
//! with the linked Osmosis v33 keepers.

use super::*;
use crate::replay::evidence;
use ctypes::ValidatorSet;
use ctypes::proto::abci::Misbehavior;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PenaltyFixture {
    parent: Rows,
    cases: Vec<PenaltyCase>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct PenaltyCase {
    #[serde(default)]
    removed_destination: bool,
    name: String,
    initial: Rows,
    // Only evidence cases supply a list of misbehaviors.
    items: Option<Vec<String>>,
    begin: Rows,
    history: Vec<String>,
    #[serde(rename = "Final")]
    expected: Rows,
}

fn evidence_header() -> ctypes::Header {
    ctypes::Header {
        height: 54,
        time: Time::from_unix(1_750_000_012, 123_456_789),
        ..Default::default()
    }
}

fn compare(parent: &impl OrderedStore, case: PenaltyCase) -> Result<()> {
    let header = evidence_header();
    let mut initial = records(&case.initial)?;
    let base = initial.overlay(parent);
    let outcome = if let Some(raw) = case.items {
        let items = raw
            .iter()
            .map(|raw| decode::<Misbehavior>(&hex::decode(raw)?))
            .collect::<Result<Vec<_>>>()?;
        evidence::apply(&base, &mut crate::replay::BlockContext::new(&header), items)
    } else {
        // The infraction is charged at H - 2. The signing power comes
        // from the commit, even if the validator has since lost stake.
        let previous = ValidatorSet::new(&[super::downtime::member(2, 6)])?;
        let mut block = super::downtime::block_at(header.height, "m", &previous, &previous);
        block.header.time = header.time;
        crate::replay::record_votes(&base, &block, &previous)
    };
    if case.removed_destination {
        let error = outcome.err().context("accepted a removed destination")?;
        assert_eq!(
            error.to_string(),
            "missing redelegation destination after slash"
        );
        return Ok(());
    }
    let mut pending = outcome?;
    // The replay stages power ranks once for all in-block changes. Compare
    // these rows after that pass, including all inserts and removals.
    let mut begin = case.begin;
    begin.retain(|path, _| !path.starts_with("staking/23"));
    assert_eq!(
        store_delta(&base, &pending, true)?,
        begin,
        "{} BeginBlock",
        case.name
    );
    let mut history = Vec::new();
    for id in [1u8, 2] {
        let field = length_prefixed(&[id; 20])?;
        if base
            .get(STORE, &keys::last_validator_power(&field))?
            .is_some()
        {
            history.push(read(&base, STORE, &address_key(keys::VALIDATORS, &field))?);
        }
    }
    power::apply_penalties(&mut history, &pending)?;
    assert_eq!(
        history.iter().map(hex::encode).collect::<Vec<_>>(),
        case.history,
        "{} history",
        case.name
    );
    if case.name == "jailed" {
        // A downtime jail earlier in this block was still awaiting the
        // EndBlock index pass when the evidence handler was called.
        initial.extend(pending);
        power::finish_block(parent, &header, &mut initial)?;
        let prior = records(&case.initial)?;
        assert_eq!(
            store_delta(&prior.overlay(parent), &initial, true)?,
            case.expected,
            "{}",
            case.name
        );
    } else {
        power::finish_block(&base, &header, &mut pending)?;
        assert_eq!(
            store_delta(&base, &pending, true)?,
            case.expected,
            "{}",
            case.name
        );
    }
    Ok(())
}

#[test]
fn evidence_penalties_match_v33_keepers() -> Result<()> {
    let fixture: PenaltyFixture = serde_json::from_str(include_str!("evidence.json"))?;
    assert_eq!(fixture.cases.len(), 19);
    assert!(fixture.cases.iter().all(|case| case.items.is_some()));
    assert_eq!(
        fixture
            .cases
            .iter()
            .filter(|case| case.removed_destination)
            .count(),
        1
    );
    let state = records(&fixture.parent)?;
    let parent = state.overlay(&Empty);
    for case in fixture.cases {
        let name = case.name.clone();
        compare(&parent, case).with_context(|| name)?;
    }
    Ok(())
}

#[test]
fn evidence_requires_complete_state_and_discards_failed_batches() -> Result<()> {
    let fixture: PenaltyFixture = serde_json::from_str(include_str!("evidence.json"))?;
    let header = evidence_header();
    let state = records(&fixture.parent)?;
    let parent = state.overlay(&Empty);
    let case = fixture
        .cases
        .into_iter()
        .find(|case| case.name == "outgoing")
        .context("missing outgoing fixture")?;
    let initial = records(&case.initial)?;
    let base = initial.overlay(&parent);
    let execute = |state: &_, items| {
        evidence::apply(state, &mut crate::replay::BlockContext::new(&header), items)
    };
    let items = case.items.context("missing evidence")?;
    let item: Misbehavior = decode(&hex::decode(&items[0])?)?;
    let mut missing = Changes::default();
    missing.remove("consensus", b"Consensus".to_vec());
    let absent = missing.overlay(&base);
    assert!(execute(&absent, vec![item.clone()]).is_err());
    assert_eq!(
        execute(&absent, vec![Misbehavior::default()])?
            .iter()
            .count(),
        0
    );

    let mut missing = Changes::default();
    let primary = case
        .initial
        .keys()
        .find_map(|k| k.strip_prefix("staking/34"))
        .context("missing fixture redelegation")?;
    missing.remove(STORE, hex::decode(format!("34{primary}"))?);
    let err = execute(&missing.overlay(&base), vec![item.clone()])
        .err()
        .context("accepted missing indexed redelegation")?;
    assert_eq!(err.to_string(), "missing indexed redelegation");

    let untouched = Changes::default();
    let input = untouched.overlay(&base);
    let mut incomplete = item.clone();
    incomplete.time = None;
    let err = execute(&input, vec![item.clone(), incomplete])
        .err()
        .context("accepted missing evidence timestamp")?;
    assert_eq!(err.to_string(), "missing evidence time");
    let result = execute(&input, vec![item])?;
    let mut expected = case.begin;
    expected.retain(|path, _| !path.starts_with("staking/23"));
    assert_eq!(store_delta(&input, &result, true)?, expected);
    Ok(())
}

#[test]
fn charged_downtime_penalties_match_v33_keepers() -> Result<()> {
    let fixture: PenaltyFixture = serde_json::from_str(include_str!("penalties.json"))?;
    assert_eq!(fixture.cases.len(), 9);
    assert!(fixture.cases.iter().all(|case| case.items.is_none()));
    let state = records(&fixture.parent)?;
    let parent = state.overlay(&Empty);
    for case in fixture.cases {
        let name = case.name.clone();
        compare(&parent, case).with_context(|| name)?;
    }
    Ok(())
}
