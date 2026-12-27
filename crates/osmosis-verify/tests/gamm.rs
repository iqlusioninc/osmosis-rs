//! Authenticated pool proofs and Go reference estimates for native swap routes.

use anyhow::{Context as _, Result};
use osmosis_app::{
    fees::Int,
    pools::{self, Kind},
};
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::source::Source;
use osmosis_verify::state::State;
use serde_json::Value;

struct Recording(Value);

impl Source for Recording {
    fn get(&self, path: &str) -> Result<Value> {
        self.0
            .get(path)
            .cloned()
            .with_context(|| format!("missing RPC response {path}"))
    }
}

fn recording() -> Result<Recording> {
    let mut data: Value = serde_json::from_str(include_str!("fixtures/osmosis-79256000.json"))?;
    let extra = serde_json::from_str::<serde_json::Map<String, Value>>(include_str!(
        "fixtures/gamm-79256000.json"
    ))?;
    data.as_object_mut().context("recording")?.extend(extra);
    let gaps = serde_json::from_str::<serde_json::Map<String, Value>>(include_str!(
        "fixtures/routes-79256000.json"
    ))?;
    data.as_object_mut().context("recording")?.extend(gaps);
    Ok(Recording(data))
}

fn verified(rpc: &Recording) -> Result<osmosis_verify::chain::Verified> {
    let hash = hex::decode("D49153E2734C40806855958E4AD94D1D2E9863355794B268CBF12BF42BA3E8EA")?;
    let mut follower = Follower::new(rpc, 79_256_000, &hash, Config::default())?;
    follower.advance(rpc, Time::from_unix(1_798_380_900, 0))
}

#[test]
fn balancer_and_stableswap_against_go() -> Result<()> {
    let rpc = recording()?;
    let block = verified(&rpc)?;
    let store = State::new(&rpc, &block);
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/go-gamm-79256000.json"))?;
    assert_eq!(cases.len(), 28);
    for case in cases {
        let id = case["pool_id"].as_u64().context("pool id")?;
        let amount: Int = case["amount"].as_str().context("amount")?.parse()?;
        let token_in = case["token_in"].as_str().context("token in")?;
        let token_out = case["token_out"].as_str().context("token out")?;
        let kind = if case["exact_in"].as_bool().context("kind")? {
            Kind::ExactIn
        } else {
            Kind::ExactOut
        };
        let result = pools::quote(&store, id, token_in, token_out, &amount, kind)
            .with_context(|| format!("case {case}"))?;
        assert_eq!(
            result.model(),
            if id == 833 { "stableswap" } else { "balancer" }
        );
        if kind == Kind::ExactIn {
            assert_eq!(result.input().gross, amount);
            assert_eq!(
                result.output().to_string(),
                case["expected"]["token_out_amount"],
                "{case}"
            );
        } else {
            assert_eq!(result.output(), &amount);
            assert_eq!(
                result.input().gross.to_string(),
                case["expected"]["token_in_amount"],
                "{case}"
            );
        }
    }
    assert!(
        pools::quote(
            &store,
            2,
            "uosmo",
            "uion",
            &Int::from_u64(387_848_721),
            Kind::ExactOut
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn chained_quotes_match_the_native_go_router_in_both_directions() -> Result<()> {
    use osmosis_app::pools::Hop;
    let rpc = recording()?;
    let block = verified(&rpc)?;
    let store = State::new(&rpc, &block);
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/go-routes-79256000.json"))?;
    assert_eq!(cases.len(), 12);
    for case in cases {
        let ids = case["pools"].as_array().context("pool IDs")?;
        let tokens = case["tokens"].as_array().context("tokens")?;
        assert_eq!(tokens.len(), ids.len() + 1);
        let token_in = tokens[0].as_str().context("token in")?;
        let mut hops = Vec::new();
        for (pool, token) in ids.iter().zip(&tokens[1..]) {
            hops.push(Hop {
                pool_id: pool.as_u64().context("id")?,
                token_out: token.as_str().context("output")?.to_owned(),
            });
        }
        let specified: Int = case["amount"].as_str().context("amount")?.parse()?;
        let kind = if case["exact_in"].as_bool().context("type")? {
            Kind::ExactIn
        } else {
            Kind::ExactOut
        };
        let results = pools::route(&store, token_in, &hops, &specified, kind)
            .with_context(|| format!("{case}"))?;
        assert_eq!(results.len(), hops.len());
        for pair in results.windows(2) {
            assert_eq!(pair[0].output(), &pair[1].input().gross);
        }
        let input = &results[0].input().gross;
        let output = results.last().context("empty result")?.output();
        match kind {
            Kind::ExactIn => {
                assert_eq!(input, &specified);
                assert_eq!(output.to_string(), case["expected"], "{case}");
            }
            Kind::ExactOut => {
                assert_eq!(output, &specified);
                assert_eq!(input.to_string(), case["expected"], "{case}");
            }
        }
    }
    let hop = Hop {
        pool_id: 2,
        token_out: "uion".to_owned(),
    };
    let value = Int::from_u64(1_000_000);
    assert!(pools::route(&store, "uosmo", &[], &value, Kind::ExactIn).is_err());
    let looped = [
        hop.clone(),
        Hop {
            pool_id: 2,
            token_out: "uosmo".to_owned(),
        },
    ];
    let err = pools::route(&store, "uosmo", &looped, &value, Kind::ExactOut)
        .err()
        .context("accepted repeated pool")?;
    assert!(err.to_string().contains("occurs twice"));
    let too_long = vec![hop; pools::MAX_HOPS + 1];
    assert!(pools::route(&store, "uosmo", &too_long, &value, Kind::ExactIn).is_err());
    Ok(())
}
