//! The IBC rate limiter reads SupplyOf through Stargate. The native Wasm
//! bank querier reads the unadjusted keeper supply instead.
use super::*;
use crate::replay::recorded::Recording;
use osmosis_verify::chain::{Config, Follower};

fn query_supply(state: &dyn OrderedStore, stargate: bool) -> Result<String> {
    let mut host = Host::new(state, &[0x55; 32], false);
    let request = if stargate {
        &br#"{"stargate":{"path":"/cosmos.bank.v1beta1.Query/SupplyOf","data":"CgV1b3Ntbw=="}}"#[..]
    } else {
        &br#"{"bank":{"supply":{"denom":"uosmo"}}}"#[..]
    };
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(raw)) =
        host.query(request)?
    else {
        bail!("supply query failed")
    };
    let value: serde_json::Value = serde_json::from_slice(&raw)?;
    assert_eq!(value["amount"]["denom"], "uosmo");
    Ok(value["amount"]["amount"]
        .as_str()
        .context("coin amount")?
        .to_owned())
}

#[test]
fn rate_limiter_resets_its_quota_from_offset_supply() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/supply-offset-79267170.json"
    ))?);
    let checkpoint =
        hex::decode("7CD5233A3BE21BACA57ED23D7784E0A086A7798E549D6AA67669C8C4BA179167")?;
    let mut follower = Follower::for_replay(&rpc, 79_267_170, &checkpoint, Config::default())?;
    let now = ctypes::Time::from_unix(1_798_400_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let state = osmosis_verify::state::State::new(&rpc, &block);
    let after = osmosis_verify::state::State::new(&rpc, &next);
    let mut key =
        hex::decode("03f0fc06b942b6a447695863b7a4ff775c8a0f09aad0ce2c6a00225e19f415d613")?;
    key.extend_from_slice(b"\x00\x04flow\x00\x03anyuosmo");
    let flow = |store: &dyn Store| -> Result<serde_json::Value> {
        let bytes = store.get("wasm", &key)?.context("missing rate quota")?;
        Ok(serde_json::from_slice(&bytes)?)
    };
    let before = flow(&state)?;
    let committed = flow(&after)?;
    assert_eq!(committed[0]["quota"]["name"], "OSMO-DAY-1");
    assert_ne!(
        before[0]["flow"]["period_end"],
        committed[0]["flow"]["period_end"]
    );
    assert_eq!(query_supply(&state, false)?, "845203111893063");
    assert_eq!(
        query_supply(&state, true)?,
        committed[0]["quota"]["channel_value"]
    );
    Ok(())
}

#[test]
fn signed_offsets_apply_only_to_stargate_and_floor_at_zero() -> Result<()> {
    for (offset, expected) in [("5", "12"), ("-3", "4"), ("-8", "0")] {
        let mut state = State::default();
        state
            .0
            .insert(("bank".into(), b"\x00uosmo".to_vec()), b"7".to_vec());
        state.0.insert(
            ("bank".into(), b"\x58uosmo".to_vec()),
            offset.as_bytes().to_vec(),
        );
        assert_eq!(query_supply(&state, false)?, "7");
        assert_eq!(query_supply(&state, true)?, expected);
    }
    Ok(())
}

/// A failed or unusable offset read cannot fall back to raw supply.
#[test]
fn invalid_offsets_and_overflow_stop_the_stargate_query() -> Result<()> {
    let maximum = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    for offset in ["", "01", "-0", "utest", maximum] {
        let mut state = State::default();
        state
            .0
            .insert(("bank".into(), b"\x00uosmo".to_vec()), b"1".to_vec());
        state.0.insert(
            ("bank".into(), b"\x58uosmo".to_vec()),
            offset.as_bytes().to_vec(),
        );
        assert_eq!(query_supply(&state, false)?, "1");
        assert!(query_supply(&state, true).is_err());
    }
    Ok(())
}
