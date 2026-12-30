//! Compare the net staking and slashing writes and both pool balances with
//! the v33 keepers in scripts/record_rotation.go.

mod downtime;
mod evidence;
mod messages;
mod unjail;

use super::*;
use crate::replay::{Delivery, run_messages};
use cosmos_sdk_coins::staking::{BONDED_POOL, NOT_BONDED_POOL};
use cosmos_sdk_store::bank::balance_key;
use serde::Deserialize;

type Rows = BTreeMap<String, String>;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Fixture {
    parent: Rows,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Case {
    name: String,
    pending: Rows,
    #[serde(rename = "Final")]
    expected: Rows,
    bonded: i64,
}

struct Empty;

impl Store for Empty {
    fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

impl OrderedStore for Empty {
    fn first_at_or_after(&self, _: &str, _: &[u8]) -> Result<Option<Leaf>> {
        Ok(None)
    }

    fn first_in_range(&self, _: &str, _: &[u8], _: &[u8], _: bool) -> Result<Option<Leaf>> {
        Ok(None)
    }

    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        Ok(Neighbors {
            left: None,
            right: None,
        })
    }
}

fn records(rows: &Rows) -> Result<Changes> {
    let mut writes = Changes::default();
    for (path, value) in rows {
        let (name, raw) = path.split_once('/').context("invalid keeper path")?;
        if value == "-" {
            writes.remove(name, hex::decode(raw)?);
        } else {
            writes.set(name, hex::decode(raw)?, hex::decode(value)?);
        }
    }
    Ok(writes)
}

fn delta(base: &impl Store, writes: &Changes) -> Result<Rows> {
    store_delta(base, writes, false)
}

// Creation uses the real bank keeper. Older fixtures capture only
// aggregate transfers between staking pools.
fn store_delta(base: &impl Store, writes: &Changes, with_bank: bool) -> Result<Rows> {
    let mut net = Rows::new();
    for (name, key, value) in writes.iter() {
        if (!with_bank && name == "bank") || base.get(name, key)?.as_deref() == value {
            continue;
        }
        net.insert(
            format!("{name}/{}", hex::encode(key)),
            value.map(hex::encode).unwrap_or_else(|| "-".into()),
        );
    }
    Ok(net)
}

fn sample() -> Result<Fixture> {
    Ok(serde_json::from_str(include_str!("rotation.json"))?)
}

fn balance(pool: &str) -> Result<Vec<u8>> {
    Ok(balance_key(
        &length_prefixed(&balances::module(pool))?,
        b"uosmo",
    ))
}

fn header() -> ctypes::Header {
    ctypes::Header {
        height: 42,
        time: Time::from_unix(1_750_000_000, 123_456_789),
        ..Default::default()
    }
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

fn metered(
    store: &impl OrderedStore,
    tx: &tx::Authenticated,
    result: Delivery,
    gas: u64,
    name: &str,
) -> Result<Changes> {
    use crate::replay::meter::Meter;
    let code = result.receipt.code;
    // Go records the handler in isolation. The post-handler also
    // reads the smart account circuit breaker (four bytes of JSON).
    let total = gas + 1000 + 3 * (b"smartaccount/IsSmartAccountActive".len() as u64 + 4);
    let result = Meter::new(total).settle(store, tx, &header(), result)?;
    assert_eq!(result.receipt.code, code, "{name}");
    assert_eq!(
        result.receipt.gas_used,
        Some(i64::try_from(total)?),
        "{name}"
    );
    // A stateless failure has no handler gas. Check the post-handler
    // in that case and the final message charge otherwise.
    let limit = if gas == 0 { total - 1 } else { gas - 1 };
    let short = Meter::new(limit).settle(store, tx, &header(), deliver(store, tx)?)?;
    assert_eq!(short.receipt.code, 11, "{name}");
    assert!(short.changes.iter().next().is_none());
    Ok(result.changes)
}

fn finish(parent: &impl OrderedStore, pending: &mut Changes) -> Result<()> {
    power::finish_block(parent, &header(), pending)
}

#[test]
fn keeper_rank_and_membership_changes() -> Result<()> {
    const INITIAL: i64 = 100_000_000;
    let fixture = sample()?;
    let mut state = records(&fixture.parent)?;
    for pool in [BONDED_POOL, NOT_BONDED_POOL] {
        state.set("bank", balance(pool)?, INITIAL.to_string().into_bytes());
    }
    let parent = state.overlay(&Empty);
    assert_eq!(fixture.cases.len(), 7);
    for case in fixture.cases {
        let mut writes = records(&case.pending)?;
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
        if case.bonded == 0 {
            assert!(!writes.iter().any(|(name, _, _)| name == "bank"));
        }
    }
    Ok(())
}

#[test]
fn no_partial_membership_update_when_the_pool_transfer_fails() -> Result<()> {
    let fixture = sample()?;
    let state = records(&fixture.parent)?;
    let parent = state.overlay(&Empty);
    let pair = fixture
        .cases
        .iter()
        .find(|c| c.name == "two_departures")
        .context("missing rotation")?;
    let mut writes = records(&pair.pending)?;
    let before = delta(&parent, &writes)?;
    let err = finish(&parent, &mut writes)
        .err()
        .context("accepted insufficient pool funds")?;
    assert!(format!("{err:#}").contains("insufficient"), "{err:#}");
    assert_eq!(delta(&parent, &writes)?, before);
    Ok(())
}

#[test]
fn inconsistent_rank_and_oversized_set_stop_before_writes() -> Result<()> {
    let fixture = sample()?;
    let pair = fixture
        .cases
        .iter()
        .find(|c| c.name == "two_departures")
        .context("missing rotation")?;
    let mut base = records(&fixture.parent)?;
    let mut pending = records(&pair.pending)?;
    let before = delta(&base.overlay(&Empty), &pending)?;
    let mut params: Params = decode(&read(&base.overlay(&Empty), STORE, keys::PARAMS)?)?;
    let limit = params.max_validators;
    params.max_validators = u32::try_from(MAX_RECORDS + 1)?;
    base.set(STORE, keys::PARAMS.to_vec(), params.encode_to_vec());
    let error = finish(&base.overlay(&Empty), &mut pending)
        .err()
        .context("accepted unsupported validator count")?;
    assert_eq!(error.to_string(), "unsupported validator count");
    assert_eq!(delta(&base.overlay(&Empty), &pending)?, before);

    params.max_validators = limit;
    base.set(STORE, keys::PARAMS.to_vec(), params.encode_to_vec());
    // The unbonding candidate has seven units of power. A stale extra
    // rank must fail before the keeper touches its signing record.
    let op = [3; 20];
    base.set(
        STORE,
        keys::power_index(10, &length_prefixed(&op)?),
        op.to_vec(),
    );
    let error = finish(&base.overlay(&Empty), &mut pending)
        .err()
        .context("accepted stale rank")?;
    assert_eq!(error.to_string(), "incorrect power index");
    assert_eq!(delta(&base.overlay(&Empty), &pending)?, before);
    Ok(())
}

// Use the real v33 staking index, delegation shares and module accounts
// so the tally and escrow transfers are checked together.
#[test]
fn governance_deadlines() -> Result<()> {
    let f: Fixture = serde_json::from_str(include_str!("rotation/governance.json"))?;
    let state = records(&f.parent)?;
    let parent = state.overlay(&Empty);
    assert_eq!(f.cases.len(), 11);
    for case in f.cases {
        let staged = records(&case.pending)?;
        let store = staged.overlay(&parent);
        let mut writes = Changes::default();
        crate::replay::governance::finish(&store, header().time, &mut writes)
            .with_context(|| case.name.clone())?;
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
fn proposal_cancellations_match_v33_message_server() -> Result<()> {
    use crate::replay::governance::cancel;
    use celestia_proto::cosmos::gov::v1::MsgCancelProposal;
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Cancellations {
        parent: Rows,
        cases: Vec<Case>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Case {
        name: String,
        request: String,
        code: u32,
        response: String,
        pending: Rows,
        #[serde(rename = "Final")]
        expected: Rows,
    }
    let fixture: Cancellations = serde_json::from_str(include_str!("rotation/cancel.json"))?;
    let base = records(&fixture.parent)?;
    let parent = base.overlay(&Empty);
    assert_eq!(fixture.cases.len(), 12);
    for case in fixture.cases {
        let pending = records(&case.pending)?;
        let store = pending.overlay(&parent);
        let raw = hex::decode(&case.request)?;
        let msg: MsgCancelProposal = decode(&raw)?;
        let sender = tx::Authenticated {
            address: crate::bank::address(&msg.proposer)?,
            sender: msg.proposer,
            messages: Vec::new(),
            gas_wanted: 0,
        };
        let mut writes = Changes::default();
        let result = cancel::apply(&store, &header(), &sender, &raw, &mut writes)
            .with_context(|| case.name.clone())?;
        let (code, response) = match result {
            cancel::Outcome::Cancelled(bytes) => (0, hex::encode(bytes)),
            cancel::Outcome::Rejected(code) => {
                assert_eq!(writes.iter().count(), 0, "{}", case.name);
                (code, String::new())
            }
        };
        assert_eq!(code, case.code, "{}", case.name);
        assert_eq!(response, case.response, "{}", case.name);
        assert_eq!(
            store_delta(&store, &writes, true)?,
            case.expected,
            "{}",
            case.name
        );
    }
    Ok(())
}
