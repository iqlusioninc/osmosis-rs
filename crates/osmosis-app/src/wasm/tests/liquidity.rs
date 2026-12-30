//! TotalPoolLiquidity responses from v33 ProtoCodec.MarshalJSON. Both
//! whitelisted GAMM routes encode the same coins on native GAMM pools.
use super::*;
use crate::replay::recorded::Recording;
use osmosis_verify::chain::{Config, Follower};

const RESPONSES: &str = include_str!("../../../tests/fixtures/total-pool-liquidity.jsonl");

fn query(host: &mut Host<'_>, module: &str, data: &str) -> Result<Vec<u8>> {
    let request = format!(
        r#"{{"stargate":{{"path":"/osmosis.{module}.v1beta1.Query/TotalPoolLiquidity","data":"{data}"}}}}"#
    );
    let cosmwasm_std::SystemResult::Ok(cosmwasm_std::ContractResult::Ok(value)) =
        host.query(request.as_bytes())?
    else {
        bail!("pool liquidity query failed")
    };
    Ok(value.to_vec())
}

#[test]
fn concentrated_liquidity_reads_both_bank_balances_in_the_current_view() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/pool-liquidity-79291531.json"
    ))?);
    let hash = hex::decode("A31AFDF77EE9290CCDCC53BAC024B81DABC25C75C8686ECB45B07F91C6B8C2EB")?;
    let mut follower = Follower::new(&rpc, 79_291_531, &hash, Config::default())?;
    let verified = follower.advance(&rpc, ctypes::Time::from_unix(1_798_500_000, 0))?;
    let state = osmosis_verify::state::State::new(&rpc, &verified);
    let mut host = Host::new(&state, &[1; 32], false);
    let mut want = RESPONSES.lines();
    let mut check = |host: &mut Host<'_>| -> Result<()> {
        let actual = query(host, "poolmanager", "CIIP")?;
        assert_eq!(
            actual,
            want.next().context("missing Go response")?.as_bytes()
        );
        Ok(())
    };
    check(&mut host)?;
    let pool = hex::decode("082e4f7350ae08c7111dc4eea67f3c1f9075a6b8429d877e7dea901d2c6ddf4c")?;
    let key = |denom: &[u8]| [&[2, 32][..], &pool, denom].concat();
    let bone = b"factory/osmo1s3l0lcqc7tu0vpj6wdjz9wqpxv8nk6eraevje4fuwkyjnwuy82qsx3lduv/boneOsmo";
    host.changes.remove("bank", key(b"uosmo"));
    check(&mut host)?;
    host.changes.remove("bank", key(bone));
    check(&mut host)?;
    host.changes.set("bank", key(b"uosmo"), b"9".to_vec());
    check(&mut host)?;
    host.changes.set("bank", key(b"uosmo"), b"09".to_vec());
    assert!(query(&mut host, "poolmanager", "CIIP").is_err());
    Ok(())
}

#[test]
fn gamm_liquidity_matches_balancer_and_stableswap_records() -> Result<()> {
    let mut state = State::default();
    let mut want = RESPONSES.lines().skip(4);
    for (id, raw, data) in [
        (
            1_u64,
            include_str!("../../../tests/fixtures/pool-1.hex"),
            "CAE=",
        ),
        (
            3700,
            include_str!("../../../tests/fixtures/pool-3700.hex"),
            "CPQc",
        ),
    ] {
        let key = [&[2][..], &id.to_be_bytes()].concat();
        state
            .0
            .insert(("gamm".into(), key), hex::decode(raw.trim())?);
        let mut host = Host::new(&state, &[1; 32], false);
        let expected = want.next().context("missing GAMM response")?.as_bytes();
        for module in ["poolmanager", "gamm"] {
            assert_eq!(query(&mut host, module, data)?, expected);
        }
    }
    let mut host = Host::new(&state, &[1; 32], false);
    for data in ["", "CAA=", "CAI=", "CA=="] {
        assert!(query(&mut host, "poolmanager", data).is_err());
    }
    Ok(())
}
