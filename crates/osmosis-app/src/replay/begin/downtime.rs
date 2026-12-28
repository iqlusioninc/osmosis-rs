//! Osmosis v33 x/downtime-detector BeginBlock.

use anyhow::{Context as _, Result, ensure};
use cosmos_sdk_types::time::{parse_time_bytes, unix_nanos};
use ctypes::Time;
use osmosis_state::{Changes, Store};

use super::{read, timestamp};

const STORE: &str = "downtimedetector";
const LAST: &[u8] = b"last_block_timestamp";

// DowntimeToDuration in v33 x/downtime-detector/types/constants.go.
// Enum names are part of the store key. The Go keeper stops on the
// first longer duration, so the order here must be increasing.
const INTERVALS: &[(i64, &str)] = &[
    (30, "30S"),
    (60, "1M"),
    (120, "2M"),
    (180, "3M"),
    (240, "4M"),
    (300, "5M"),
    (600, "10M"),
    (1200, "20M"),
    (1800, "30M"),
    (2400, "40M"),
    (3000, "50M"),
    (3600, "1H"),
    (5400, "1_5H"),
    (7200, "2H"),
    (9000, "2_5H"),
    (10_800, "3H"),
    (14_400, "4H"),
    (18_000, "5H"),
    (21_600, "6H"),
    (32_400, "9H"),
    (43_200, "12H"),
    (64_800, "18H"),
    (86_400, "24H"),
    (129_600, "36H"),
    (172_800, "48H"),
];

pub(super) fn record(store: &impl Store, now: Time, changes: &mut Changes) -> Result<String> {
    let previous = read(store, STORE, LAST)?;
    let (seconds, nanos) = parse_time_bytes(&previous).context("invalid previous block time")?;
    let current = timestamp(now)?;
    let elapsed = now.unix_nanos() - unix_nanos(seconds, nanos);
    ensure!(elapsed > 0, "nonincreasing block time");

    for &(duration, suffix) in INTERVALS {
        if elapsed < i128::from(duration) * 1_000_000_000 {
            break;
        }
        let key = format!("last_downtime_of_length/DURATION_{suffix}");
        changes.set(STORE, key.into_bytes(), current.as_bytes().to_vec());
    }
    changes.set(STORE, LAST.to_vec(), current.as_bytes().to_vec());
    Ok(current)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    struct Clock(&'static str);

    impl Store for Clock {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            assert_eq!(store, "downtimedetector");
            assert_eq!(key, b"last_block_timestamp");
            Ok(Some(self.0.as_bytes().to_vec()))
        }
    }

    #[test]
    fn begin_block_writes_every_elapsed_threshold_including_equality() -> Result<()> {
        let cases = include_str!("../../../tests/fixtures/downtime.tsv");
        assert_eq!(cases.lines().count(), 25);
        let previous = Clock("2024-02-29T23:59:40.123456789");
        let (sec, ns) = parse_time_bytes(previous.0.as_bytes()).context("reference timestamp")?;
        let mut expected = BTreeSet::from(["last_block_timestamp"]);
        for line in cases.lines() {
            let (gap, key) = line.split_once('\t').context("invalid keeper fixture")?;
            let seconds = sec + gap.parse::<i64>()?;
            for nanos in [ns - 1, ns] {
                if nanos == ns {
                    assert!(expected.insert(key));
                }
                let mut writes = Changes::default();
                let now = Time::from_unix(seconds, nanos);
                let current = record(&previous, now, &mut writes)?;
                assert_eq!(current, timestamp(now)?);
                let mut actual = BTreeSet::new();
                for (name, key, value) in writes.iter() {
                    assert_eq!(name, "downtimedetector");
                    assert_eq!(value, Some(current.as_bytes()));
                    actual.insert(std::str::from_utf8(key)?);
                }
                assert_eq!(actual, expected, "{current}");
            }
        }
        Ok(())
    }

    #[test]
    fn non_increasing_or_unreadable_parent_time_stops_before_writes() {
        let now = Time::from_unix(0, 0);
        for last in [
            "",
            "1970-01-01T0:00:00,000000000",
            "1970-01-01T00:00:00.000000001",
        ] {
            let mut changes = Changes::default();
            assert!(record(&Clock(last), now, &mut changes).is_err());
            assert_eq!(changes.iter().count(), 0);
        }
    }
}
