use super::super::read;
use super::*;
use osmosis_state::{Leaf, Neighbors, Store};
use prost_types::Timestamp;

struct Empty;
impl Store for Empty {
    fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}
impl OrderedStore for Empty {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        Ok(Neighbors {
            left: None,
            right: None,
        })
    }
    fn first_in_range(&self, _: &str, _: &[u8], _: &[u8], _: bool) -> Result<Option<Leaf>> {
        Ok(None)
    }
}

fn state() -> Result<State> {
    // AfterEpochEnd for day 2017.
    let raw = hex::decode("0801120c08dac9bad90610ae8fbeae0120a41d")?;
    let mut state: State = decode(&raw)?;
    assert_eq!(state.last_pool, 3748);
    state.last_pool = 2;
    Ok(state)
}

fn history(pool: u64, pair: &str, cutoff: &Timestamp, before_ns: i32) -> Result<Vec<u8>> {
    let t = Time::from_unix(cutoff.seconds, cutoff.nanos - before_ns);
    Ok(format!("historical_pool_index|{pool}|{pair}|{}", timestamp(t)?).into_bytes())
}

#[test]
fn prunes_in_pair_order_keeps_one_predecessor_and_revisits_the_boundary_pool() -> Result<()> {
    let start = state()?;
    let mut parent = Changes::default();
    parent.set(STORE, KEY.to_vec(), start.encode_to_vec());
    let first = "uone|utwo";
    let second = "uone|uzzz";
    let denoms = |_: u64| Ok(vec!["uzzz".into(), "utwo".into(), "uone".into()]);
    for offset in -1..=202 {
        parent.set(STORE, history(2, first, &start.cutoff, offset)?, vec![1]);
    }
    for pool in [1, 2] {
        for offset in 1..=2 {
            parent.set(
                STORE,
                history(pool, second, &start.cutoff, offset)?,
                vec![2],
            );
        }
    }
    let edits = prune(&parent.overlay(&Empty), denoms)?;
    let original = parent.overlay(&Empty);
    let after = edits.overlay(&original);
    assert_eq!(edits.iter().count(), 201);
    assert_eq!(read(&after, STORE, KEY)?, start.encode_to_vec());
    for offset in [-1, 0, 1, 202] {
        assert!(
            after
                .get(STORE, &history(2, first, &start.cutoff, offset)?)?
                .is_some()
        );
    }
    for offset in [2, 201] {
        assert!(
            after
                .get(STORE, &history(2, first, &start.cutoff, offset)?)?
                .is_none()
        );
    }
    for pool in [1, 2] {
        assert!(
            after
                .get(STORE, &history(pool, second, &start.cutoff, 2)?)?
                .is_some()
        );
    }
    let done = prune(&after, denoms)?;
    assert_eq!(done.iter().count(), 4);
    let final_view = done.overlay(&after);
    let finish: State = decode(&read(&final_view, STORE, KEY)?)?;
    assert!(!finish.active);
    assert_eq!(finish.last_pool, start.last_pool);
    assert_eq!(finish.cutoff, start.cutoff);
    assert_eq!(
        prune(&final_view, |_| anyhow::bail!("unexpected lookup"))?
            .iter()
            .count(),
        0
    );
    Ok(())
}

#[test]
fn malformed_cursor_or_ambiguous_denominations_stop_before_any_pruning_commits() -> Result<()> {
    let mut bad = state()?;
    let mut parent = Changes::default();
    parent.set(STORE, KEY.to_vec(), bad.encode_to_vec());
    assert!(
        prune(&parent.overlay(&Empty), |_| Ok(vec![
            "uosmo".into(),
            "uosmo".into()
        ]))
        .is_err()
    );
    bad.cutoff.nanos = 1_000_000_000;
    parent.set(STORE, KEY.to_vec(), bad.encode_to_vec());
    assert!(prune(&parent.overlay(&Empty), |_| Ok(vec![])).is_err());
    assert_eq!(
        prune(&Empty, |_| anyhow::bail!("unexpected lookup"))?
            .iter()
            .count(),
        0
    );
    Ok(())
}

#[test]
fn cursor_moves_to_the_pool_that_used_the_last_deletion() -> Result<()> {
    let start = state()?;
    let mut parent = Changes::default();
    parent.set(STORE, KEY.to_vec(), start.encode_to_vec());
    for offset in 1..=201 {
        parent.set(
            STORE,
            history(1, "uone|utwo", &start.cutoff, offset)?,
            vec![1],
        );
    }
    let changes = prune(&parent.overlay(&Empty), |_| {
        Ok(vec!["uone".into(), "utwo".into()])
    })?;
    let cursor: State = decode(&read(&changes.overlay(&Empty), STORE, KEY)?)?;
    assert!(cursor.active);
    assert_eq!(cursor.last_pool, 1);
    assert_eq!(changes.iter().count(), 201);
    Ok(())
}
