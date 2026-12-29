//! Both directions at two start times. The short window has no trades.
//! The longer window crosses a price change and starts between milliseconds.

use super::*;
use crate::replay::recorded::Recording;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const DENOM1: &str = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2";
const DENOM1221: &str = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4";

fn request(id: u64, base: &str, quote: &str, seconds: i64, nanos: i32) -> Vec<u8> {
    Request {
        id,
        base: base.into(),
        quote: quote.into(),
        start: prost_types::Timestamp { seconds, nanos },
    }
    .encode_to_vec()
}

#[test]
fn recorded_windows_match_go_arithmetic_twap_to_now() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/twap-79256258.json"
    ))?);
    let hash = hex::decode("0DDF47B528D47F82E9BA103A8C201423238BE8443A52438CE6EFEBD0230B2CB1")?;
    let mut follower = Follower::new(&rpc, 79_256_258, &hash, Config::default())?;
    let verified = follower.advance(&rpc, Time::from_unix(1_798_381_400, 0))?;
    let state = State::new(&rpc, &verified);
    let time = verified.block().header.time;
    for (id, denom, short, long) in [
        (
            1,
            DENOM1,
            ["0.024887945000000000", "40.180095660000000000"],
            ["0.024887845912163843", "40.180255475909003741"],
        ),
        (
            1221,
            DENOM1221,
            ["0.023311821842777809", "42.896690217706347323"],
            ["0.023289901788882403", "42.937267629623290802"],
        ),
    ] {
        for (seconds, nanos, expected) in [
            (1_798_381_030, 0, short),
            (1_798_380_600, 123_456_789, long),
        ] {
            for ((base, quote), want) in [("uosmo", denom), (denom, "uosmo")]
                .into_iter()
                .zip(expected)
            {
                let data = request(id, base, quote, seconds, nanos);
                let json = arithmetic_to_now(&state, time, &data)?;
                assert_eq!(
                    std::str::from_utf8(&json)?,
                    format!(r#"{{"arithmetic_twap":"{want}"}}"#)
                );
            }
        }
    }
    let valid = request(1, "uosmo", DENOM1, 1_798_381_030, 0);
    let key = format!("recent_twap|{:020}|{DENOM1}|uosmo", 1);
    let mut record: Record = decode(&read(&state, "twap", key.as_bytes())?)?;
    record.last_error_time = prost_types::Timestamp {
        seconds: 1_798_381_030,
        nanos: 0,
    }
    .encode_to_vec();
    let mut writes = osmosis_state::Changes::default();
    writes.set("twap", key.into_bytes(), record.encode_to_vec());
    assert!(arithmetic_to_now(&writes.overlay(&state), time, &valid).is_err());
    assert!(arithmetic_to_now(&state, Time::from_unix(1_798_381_029, 0), &valid).is_err());
    let missing = request(1, "uosmo", DENOM1, 1_798_381_029, 0);
    let error = arithmetic_to_now(&state, time, &missing)
        .err()
        .context("accepted missing proof")?;
    assert!(format!("{error:#}").contains("missing proof"));
    Ok(())
}

#[test]
fn twap_timestamp_bounds() -> Result<()> {
    for (seconds, nanos, reason) in [
        (-62_135_596_801, -1, "invalid TWAP nanoseconds"),
        (253_402_300_800, 0, "invalid TWAP timestamp"),
    ] {
        let error = time(&prost_types::Timestamp { seconds, nanos })
            .err()
            .context("accepted invalid TWAP timestamp")?;
        assert_eq!(error.to_string(), reason);
    }
    Ok(())
}
