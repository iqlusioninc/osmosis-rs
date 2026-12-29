//! Keeper boundaries and wire bytes from the v33 daily transition.
use super::*;

const DAY: &str =
    "0a0364617912060890a2b386061a040880a30520e10f2a0c08d9ecbfd90610e4b2a3ac03300140e988e025";
const NEXT: &str =
    "0a0364617912060890a2b386061a040880a30520e20f2a0c08d98fc5d90610e4b2a3ac03300140b596e625";
const WEEK: &str =
    "0a047765656b12060890a2b386061a040880f52420a0022a0b088fc3bad90610bdd3bf6d300140baf8d925";

struct Empty;
impl osmosis_state::Store for Empty {
    fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}
impl OrderedStore for Empty {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<osmosis_state::Neighbors> {
        Ok(osmosis_state::Neighbors {
            left: None,
            right: None,
        })
    }
}

fn parent() -> Result<Changes> {
    let mut state = Changes::default();
    state.set("epochs", b"\x01day".to_vec(), hex::decode(DAY)?);
    state.set("epochs", b"\x01week".to_vec(), hex::decode(WEEK)?);
    Ok(state)
}

#[test]
fn daily_epoch_starts_strictly_after_the_deadline() -> Result<()> {
    let input = parent()?;
    let state = input.overlay(&Empty);
    let mut changes = Changes::default();
    let boundary = Info::decode(hex::decode(NEXT)?.as_slice())?.current_start;
    let at = Time::from_unix(boundary.seconds, boundary.nanos);
    advance(&state, at, 79_268_661, &mut changes, |_, _, _| {
        anyhow::bail!("early hook")
    })?;
    assert_eq!(changes.iter().count(), 0);
    let mut hooks = Vec::new();
    advance(
        &state,
        Time::from_unix(at.seconds, at.nanos + 1),
        79_268_661,
        &mut changes,
        |id, epoch, cache| {
            hooks.push((id.to_owned(), epoch));
            assert_eq!(
                cache.get(&state, "epochs", b"\x01day")?,
                Some(hex::decode(DAY)?)
            );
            Ok(())
        },
    )?;
    assert_eq!(hooks, vec![("day".to_owned(), 2017)]);
    assert_eq!(changes.iter().count(), 1);
    assert_eq!(
        changes.get(&state, "epochs", b"\x01day")?,
        Some(hex::decode(NEXT)?)
    );
    Ok(())
}

#[test]
fn late_block_advances_once_and_keeps_hook_order() -> Result<()> {
    let input = parent()?;
    let state = input.overlay(&Empty);
    let mut changes = Changes::default();
    let mut hooks = Vec::new();
    let time = Time::from_unix(1_800_000_000, 0);
    advance(&state, time, 79_268_661, &mut changes, |id, _, _| {
        hooks.push(id.to_owned());
        Ok(())
    })?;
    assert_eq!(hooks, ["day", "week"]);
    assert_eq!(
        changes.get(&state, "epochs", b"\x01day")?,
        Some(hex::decode(NEXT)?)
    );
    let mut failed = Changes::default();
    assert!(
        advance(&state, time, 79_268_661, &mut failed, |id, _, cache| {
            cache.set("bank", vec![1], vec![1]);
            ensure!(id != "week", "unsupported hook");
            Ok(())
        })
        .is_err()
    );
    assert_eq!(failed.iter().count(), 0);
    Ok(())
}

#[test]
fn mismatched_or_missing_epoch_records_stop_execution() -> Result<()> {
    let mut input = parent()?;
    input.set("epochs", b"\x01week".to_vec(), hex::decode(DAY)?);
    for state in [input, Changes::default()] {
        assert!(
            advance(
                &state.overlay(&Empty),
                Time::from_unix(1_798_391_770, 0),
                79_268_661,
                &mut Changes::default(),
                |_, _, _| Ok(())
            )
            .is_err()
        );
    }
    Ok(())
}

mod daily;
