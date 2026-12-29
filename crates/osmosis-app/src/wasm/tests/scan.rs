//! Contract scans through the same pending state as point reads.

use super::*;
use cosmos_sdk_gas::TransactionGas;
use osmosis_state::Leaf;
use std::ops::Bound::{Excluded, Included};

#[derive(Default)]
struct Rows(BTreeMap<Vec<u8>, Vec<u8>>);

impl Store for Rows {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        assert_eq!(store, wasmd::STORE);
        Ok(self.0.get(key).cloned())
    }
}

impl OrderedStore for Rows {
    fn first_in_range(
        &self,
        store: &str,
        start: &[u8],
        end: &[u8],
        reverse: bool,
    ) -> Result<Option<Leaf>> {
        assert_eq!(store, wasmd::STORE);
        let mut rows = self.0.range::<[u8], _>((Included(start), Excluded(end)));
        Ok((if reverse {
            rows.next_back()
        } else {
            rows.next()
        })
        .map(|(key, value)| Leaf {
            key: key.clone(),
            value: value.clone(),
        }))
    }

    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        bail!("unexpected point proof")
    }
}

const ADDRESS: [u8; 20] = [0xff; 20];

fn rows() -> Rows {
    let mut state = Rows::default();
    let prefix = wasmd::storage_prefix(&ADDRESS);
    for (k, v) in [
        (b"a".as_slice(), b"one".as_slice()),
        (b"a\0", b"two"),
        (b"b", b"old"),
        (b"c", b"gone"),
    ] {
        state.0.insert([prefix.as_slice(), k].concat(), v.to_vec());
    }
    state.0.insert(vec![4], b"outside".to_vec());
    state
}

fn prepare(state: &Rows) -> Result<Host<'_>> {
    let mut host = Host::new(state, &ADDRESS, true);
    host.set(b"b", Some(b"changed".to_vec()))?;
    host.set(b"c", None)?;
    host.set(b"d", Some(vec![]))?;
    Ok(host)
}

#[test]
fn open_iterators_retain_their_cache_and_new_scans_see_later_writes() -> Result<()> {
    let state = rows();
    let mut host = prepare(&state)?;
    let up = host.scan(None, None, Order::Ascending)?;
    let down = host.scan(None, None, Order::Descending)?;
    host.set(b"b", Some(b"later".to_vec()))?;
    host.set(b"a", None)?;
    host.set(b"aa", Some(b"insert".to_vec()))?;
    let next = host.scan(Some(b"aa"), Some(b"c"), Order::Ascending)?;
    assert_eq!(host.next(next)?, Some((b"aa".to_vec(), b"insert".to_vec())));
    assert_eq!(host.next(next)?, Some((b"b".to_vec(), b"later".to_vec())));
    assert_eq!(host.next(next)?, None);
    let original = [
        (b"a".as_slice(), b"one".as_slice()),
        (b"a\0", b"two"),
        (b"b", b"changed"),
        (b"d", b""),
    ];
    for ((k, v), (rk, rv)) in original.into_iter().zip(original.into_iter().rev()) {
        assert_eq!(host.next(up)?, Some((k.to_vec(), v.to_vec())));
        assert_eq!(host.next(down)?, Some((rk.to_vec(), rv.to_vec())));
    }
    assert_eq!(host.next(up)?, None);
    assert_eq!(host.next(down)?, None);
    Ok(())
}

// Meter readings from wasmd v0.54.12 using the Osmosis store fork.
#[test]
fn scans_meter_the_prefixed_key_and_the_entry_being_left() -> Result<()> {
    let state = rows();
    for (order, gas) in [
        (Order::Ascending, [105, 210, 318, 435, 531]),
        (Order::Descending, [96, 192, 309, 417, 522]),
    ] {
        let mut host = prepare(&state)?;
        host.storage_meter = Some(TransactionGas::new(600));
        let consumed = |host: &Host<'_>| host.storage_meter.as_ref().map(TransactionGas::consumed);
        let id = host.scan(None, None, order)?;
        assert_eq!(consumed(&host), Some(gas[0]));
        for expected in &gas[1..] {
            assert!(host.next(id)?.is_some());
            assert_eq!(consumed(&host), Some(*expected));
        }
        assert_eq!(host.next(id)?, None);
        assert_eq!(consumed(&host), Some(gas[4]));
        let empty = host.scan(None, Some(&[]), order)?;
        assert_eq!(host.next(empty)?, None);
        assert_eq!(consumed(&host), Some(gas[4] + 30));
    }
    Ok(())
}

#[test]
fn scan_stops_on_meter_and_local_budget_limits() -> Result<()> {
    let state = rows();
    for limit in [104, 105] {
        let mut host = prepare(&state)?;
        host.storage_meter = Some(TransactionGas::new(limit));
        let scan = host.scan(None, None, Order::Ascending);
        let error = if limit == 104 {
            scan.err().context("unmetered scan")?
        } else {
            host.next(scan?).err().context("unmetered step")?
        };
        assert!(error.is::<TransferOutOfGas>());
    }
    let mut host = prepare(&state)?;
    host.shared_bytes = Some(std::rc::Rc::new(std::cell::Cell::new(1)));
    assert!(host.scan(None, None, Order::Ascending).is_err());
    Ok(())
}
