//! Offline osmosis-1 conformance cases recorded by scripts/record.py.

use anyhow::{Context as _, Result};
use osmosis_app::{bank, fees, pools};
use osmosis_state::OrderedStore as _;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::source::Source;
use osmosis_verify::state::State;
use serde_json::{Value, json};

const HEIGHT: i64 = 79_256_000;
const TRUSTED: &str = "D49153E2734C40806855958E4AD94D1D2E9863355794B268CBF12BF42BA3E8EA";
const APP_HASH: &str = "63E23227F34A19C0950ECFD1F0B567B6C0ACFD9C4B380CB1044647048E8B5BE7";
const NOW: Time = Time {
    seconds: 1_798_380_900,
    nanos: 0,
};

struct Recorded(Value);

impl Recorded {
    fn load() -> Result<Self> {
        Ok(Self(serde_json::from_str(include_str!(
            "fixtures/osmosis-79256000.json"
        ))?))
    }

    fn start(&self) -> Result<Follower> {
        Follower::new(self, HEIGHT, &hex::decode(TRUSTED)?, Config::default())
    }
}

impl Source for Recorded {
    fn get(&self, path: &str) -> Result<Value> {
        self.0
            .get(path)
            .cloned()
            .with_context(|| format!("missing recording for {path}"))
    }
}

#[test]
fn two_adjacent_blocks_and_all_v33_stores() -> Result<()> {
    let rpc = Recorded::load()?;
    let mut follower = rpc.start()?;
    let first = follower.advance(&rpc, NOW)?;
    assert_eq!(first.txs, 2);
    assert_eq!(first.height(), HEIGHT + 1);
    assert_eq!(hex::encode_upper(first.app_hash()), APP_HASH);
    let state = State::new(&rpc, &first);
    assert_eq!(state.height(), HEIGHT);
    let roots = state.roots()?;
    assert_eq!(roots.len(), 39);
    assert!(roots.contains_key("packetfowardmiddleware"));
    assert!(!roots.contains_key("crisis"));
    let second = follower.advance(&rpc, NOW)?;
    assert_eq!(second.height(), HEIGHT + 2);
    assert_eq!(second.txs, 0);
    Ok(())
}

#[test]
fn pools_and_pair_fees_at_the_same_height() -> Result<()> {
    let rpc = Recorded::load()?;
    let block = rpc.start()?.advance(&rpc, NOW)?;
    let state = State::new(&rpc, &block);
    let go: Value = serde_json::from_str(include_str!("fixtures/go-79256000.json"))?;
    assert_eq!(
        pools::count(&state)?.to_string(),
        go["num_pools"]["num_pools"]
    );
    for (id, kind) in [(1, "balancer"), (833, "stableswap"), (1136, "concentrated")] {
        let result = pools::pool(&state, id)?;
        assert_eq!(result.id, id);
        assert_eq!(result.kind, kind);
        let rust = serde_json::to_value(result)?;
        let expected = &go[format!("pools/{id}")]["pool"];
        assert_eq!(rust["address"], expected["address"]);
        if id == 1136 {
            for key in [
                "token0",
                "token1",
                "current_tick_liquidity",
                "current_sqrt_price",
                "spread_factor",
            ] {
                assert_eq!(rust[key], expected[key], "{key}");
            }
            for key in ["current_tick", "tick_spacing"] {
                assert_eq!(rust[key].to_string(), expected[key], "{key}");
            }
        } else {
            for key in ["swap_fee", "exit_fee"] {
                assert_eq!(rust["pool_params"][key], expected["pool_params"][key]);
            }
            assert_eq!(rust["total_shares"], expected["total_shares"]);
            if id == 1 {
                assert_eq!(rust["pool_assets"], expected["pool_assets"]);
                assert_eq!(rust["total_weight"], expected["total_weight"]);
            } else {
                let factors: Vec<_> = rust["scaling_factors"]
                    .as_array()
                    .context("scaling factors")?
                    .iter()
                    .map(Value::to_string)
                    .collect();
                assert_eq!(json!(factors), expected["scaling_factors"]);
                for key in ["pool_liquidity", "scaling_factor_controller"] {
                    assert_eq!(rust[key], expected[key]);
                }
            }
        }
    }
    for output in ["uion", "unknown"] {
        let rate = fees::trading_pair_fee(&state, "uosmo", output)?;
        let path = format!("trading_pair_takerfee?denom_0=uosmo&denom_1={output}");
        assert_eq!(rate.to_string(), go[path]["taker_fee"]);
    }
    let rate = fees::trading_pair_fee(&state, "uosmo", "uion")?;
    let amount = fees::Int::from_u64(1_000_000);
    let quote = fees::exact_in(&amount, &rate)?;
    assert_eq!(quote.fee, fees::Int::from_u64(8000));
    Ok(())
}

#[test]
fn rejects_wrong_checkpoint_chain_or_expired_trust() -> Result<()> {
    let mut rpc = Recorded::load()?;
    assert!(Follower::new(&rpc, HEIGHT, &[0; 32], Config::default()).is_err());
    let mut follower = rpc.start()?;
    let late = Time {
        seconds: NOW.seconds + 7 * 86400,
        nanos: 0,
    };
    assert!(follower.advance(&rpc, late).is_err());
    assert_eq!(follower.trusted_header()?.height, HEIGHT);
    rpc.0["/commit?height=79256000"]["signed_header"]["header"]["chain_id"] = json!("cosmoshub-4");
    assert!(rpc.start().is_err());
    Ok(())
}

#[test]
fn invalid_validators_or_consensus_params_do_not_advance_trust() -> Result<()> {
    let mut rpc = Recorded::load()?;
    let mut follower = rpc.start()?;
    let validators = "/validators?height=79256001&page=1&per_page=100";
    let power = std::mem::replace(
        &mut rpc.0[validators]["validators"][0]["voting_power"],
        json!("1"),
    );
    assert!(follower.advance(&rpc, NOW).is_err());
    assert_eq!(follower.trusted_header()?.height, HEIGHT);
    rpc.0[validators]["validators"][0]["voting_power"] = power;
    rpc.0["/consensus_params?height=79256001"]["consensus_params"]["block"]["max_bytes"] =
        json!("42");
    assert!(follower.advance(&rpc, NOW).is_err());
    assert_eq!(follower.trusted_header()?.height, HEIGHT);
    Ok(())
}

#[test]
fn validator_pages_and_consensus_parameters_belong_to_the_requested_height() -> Result<()> {
    let mut rpc = Recorded::load()?;
    let mut follower = rpc.start()?;
    let validators = "/validators?height=79256001&page=1&per_page=100";
    let params = "/consensus_params?height=79256001";
    for (path, field, bad) in [
        (validators, "block_height", json!(HEIGHT)),
        (validators, "count", json!("29")),
        (validators, "total", json!("29")),
        (params, "block_height", json!(HEIGHT)),
    ] {
        let original = std::mem::replace(&mut rpc.0[path][field], bad);
        assert!(follower.advance(&rpc, NOW).is_err(), "{path} {field}");
        assert_eq!(follower.trusted_header()?.height, HEIGHT);
        rpc.0[path][field] = original;
    }

    // A proxy can serve smaller complete pages. Split the same signed
    // validator set and keep the original order.
    let second = "/validators?height=79256001&page=2&per_page=100";
    let tail = rpc.0[validators]["validators"]
        .as_array_mut()
        .context("validators")?
        .split_off(15);
    rpc.0[validators]["count"] = json!(15);
    rpc.0[second] = rpc.0[validators].clone();
    rpc.0[second]["validators"] = json!(tail);
    rpc.0[second]["total"] = json!("31");
    assert!(follower.advance(&rpc, NOW).is_err());
    assert_eq!(follower.trusted_header()?.height, HEIGHT);
    rpc.0[second]["total"] = json!("30");
    assert_eq!(follower.advance(&rpc, NOW)?.height(), HEIGHT + 1);
    Ok(())
}

#[test]
fn wrapped_base64_preserves_proofs_and_signed_transaction_results() -> Result<()> {
    let mut rpc = Recorded::load()?;
    let mut follower = rpc.start()?;
    let first = follower.advance(&rpc, NOW)?;
    let expected = State::new(&rpc, &first).roots()?;
    let bank = "/abci_query?path=%22/store/bank/key%22&data=0x00&height=79256000&prove=true";
    let proof = &mut rpc.0[bank]["response"]["proofOps"]["ops"][0]["data"];
    let encoded = proof.as_str().context("missing bank proof")?;
    *proof = json!(format!("{}\r\n{}", &encoded[..2], &encoded[2..]));
    assert_eq!(State::new(&rpc, &first).roots()?, expected);

    let path = "/block_results?height=79256001";
    let data = &rpc.0[path]["txs_results"][0]["data"];
    let encoded = data
        .as_str()
        .context("missing transaction data")?
        .to_owned();
    rpc.0[path]["txs_results"][0]["data"] = json!("AQ=\n!");
    assert!(follower.advance(&rpc, NOW).is_err());
    assert_eq!(follower.trusted_header()?.height, HEIGHT + 1);
    rpc.0[path]["txs_results"][0]["data"] =
        json!(format!("\r{}\n{}", &encoded[..1], &encoded[1..]));
    let second = follower.advance(&rpc, NOW)?;
    assert_eq!(second.height(), HEIGHT + 2);
    Ok(())
}

#[test]
fn changed_block_or_results_do_not_advance_trust() -> Result<()> {
    let good = Recorded::load()?;
    let mut bad = Recorded::load()?;
    let mut follower = good.start()?;
    bad.0["/block?height=79256001"]["block"]["data"]["txs"][0] = json!("AQ==");
    assert!(follower.advance(&bad, NOW).is_err());
    assert_eq!(follower.trusted_header()?.height, HEIGHT);
    follower.advance(&good, NOW)?;
    bad.0["/block_results?height=79256001"]["txs_results"][0]["gas_used"] = json!("123");
    assert!(follower.advance(&bad, NOW).is_err());
    assert_eq!(follower.trusted_header()?.height, HEIGHT + 1);
    follower.advance(&good, NOW)?;
    Ok(())
}

#[test]
fn invalid_proof_cannot_select_the_default_fee() -> Result<()> {
    let mut rpc = Recorded::load()?;
    let block = rpc.start()?.advance(&rpc, NOW)?;
    let pair = "/abci_query?path=%22/store/poolmanager/key%22&data=0x047c756f736d6f7c75696f6e&height=79256000&prove=true";
    for (pointer, bad) in [
        ("/response/height", json!("79255999")),
        ("/response/code", json!(1)),
        ("/response/key", json!("AA==")),
        ("/response/proofOps/ops/0/key", json!("AQ==")),
        ("/response/proofOps/ops/1/key", json!("YmFuaw==")),
        ("/response/proofOps/ops/0/type", json!("ics23:simple")),
        ("/response/value", Value::Null),
        ("/response/proofOps/ops/0/data", json!("AQ==")),
        ("/response/proofOps/ops/1/type", json!("ics23:iavl")),
    ] {
        let original = std::mem::replace(
            rpc.0[pair]
                .pointer_mut(pointer)
                .context("missing recording field")?,
            bad,
        );
        let state = State::new(&rpc, &block);
        assert!(
            fees::trading_pair_fee(&state, "uosmo", "uion").is_err(),
            "{pointer}"
        );
        *rpc.0[pair]
            .pointer_mut(pointer)
            .context("missing recording field")? = original;
    }
    Ok(())
}

#[test]
fn proved_gap_contains_both_adjacent_pool_records() -> Result<()> {
    struct Count<'a>(&'a Recorded, std::cell::Cell<usize>);
    impl Source for Count<'_> {
        fn get(&self, path: &str) -> Result<Value> {
            self.1.set(self.1.get() + 1);
            self.0.get(path)
        }
    }

    let rpc = Recorded::load()?;
    let block = rpc.start()?.advance(&rpc, NOW)?;
    let count = Count(&rpc, std::cell::Cell::new(0));
    let state = State::new(&count, &block);
    let key = |id: u64| [&[2][..], &id.to_be_bytes()].concat();
    let neighbors = state.neighbors("gamm", &key(1136))?;
    assert_eq!(count.1.get(), 1);
    assert_eq!(neighbors.left.context("left pool")?.key, key(1132));
    assert_eq!(neighbors.right.context("right pool")?.key, key(1137));
    assert!(state.neighbors("gamm", &key(1)).is_err());
    Ok(())
}

#[test]
fn rejects_a_changed_neighbor_leaf() -> Result<()> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use prost::Message as _;
    let mut rpc = Recorded::load()?;
    let block = rpc.start()?.advance(&rpc, NOW)?;
    let path = "/abci_query?path=%22/store/gamm/key%22&data=0x020000000000000470&height=79256000&prove=true";
    let data = &mut rpc.0[path]["response"]["proofOps"]["ops"][0]["data"];
    let raw = STANDARD.decode(data.as_str().context("missing proof")?)?;
    let mut proof = ics23::CommitmentProof::decode(raw.as_slice())?;
    let Some(ics23::commitment_proof::Proof::Nonexist(gap)) = &mut proof.proof else {
        anyhow::bail!("expected a gap")
    };
    gap.right.as_mut().context("right leaf")?.value.push(0);
    *data = json!(STANDARD.encode(proof.encode_to_vec()));
    let key = [&[2][..], &1136u64.to_be_bytes()].concat();
    assert!(State::new(&rpc, &block).neighbors("gamm", &key).is_err());
    Ok(())
}

#[test]
fn osmosis_uses_its_own_trust_interval_and_result_height() -> Result<()> {
    const DAY_NS: i64 = 86_400_000_000_000;
    assert_eq!(Config::default().trusting_period_ns, 7 * DAY_NS);
    let invalid = Config {
        trusting_period_ns: 14 * DAY_NS,
        ..Config::default()
    };
    let no_rpc = Recorded(json!({}));
    let err = Follower::new(&no_rpc, HEIGHT, &hex::decode(TRUSTED)?, invalid)
        .err()
        .context("accepted the Hub trust period")?;
    assert!(err.to_string().contains("trust period"));

    let mut wrong = Recorded::load()?;
    let mut follower = wrong.start()?;
    wrong.0["/block_results?height=79256000"]["height"] = json!("79255999");
    let err = follower
        .advance(&wrong, NOW)
        .err()
        .context("accepted wrong result height")?;
    assert!(err.to_string().contains("results height"));
    assert_eq!(follower.trusted_header()?.height, HEIGHT);
    follower.advance(&Recorded::load()?, NOW)?;
    Ok(())
}

#[test]
fn bank_supply_checks_the_commitment_for_issued_and_missing_denominations() -> Result<()> {
    let mut rpc = Recorded::load()?;
    let supplies: serde_json::Map<String, Value> =
        serde_json::from_str(include_str!("fixtures/supply-79256000.json"))?;
    rpc.0.as_object_mut().context("recording")?.extend(supplies);
    let block = rpc.start()?.advance(&rpc, NOW)?;
    let state = State::new(&rpc, &block);
    assert_eq!(
        bank::supply(&state, "uosmo")?.to_string(),
        "845203111893063"
    );
    let atom = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2";
    assert_eq!(bank::supply(&state, atom)?.to_string(), "3679045646027");
    assert!(bank::supply(&state, "unknown")?.is_zero());
    let path =
        "/abci_query?path=%22/store/bank/key%22&data=0x00756f736d6f&height=79256000&prove=true";
    rpc.0[path]["response"]["value"] = json!("MA==");
    assert!(bank::supply(&State::new(&rpc, &block), "uosmo").is_err());
    Ok(())
}

#[test]
fn replay_uses_only_the_rpc_data_needed_for_the_signed_transition() -> Result<()> {
    use std::cell::RefCell;

    let rpc = Recorded::load()?;
    let paths = RefCell::new(Vec::new());
    let counted = |path: &str| {
        paths.borrow_mut().push(path.to_owned());
        rpc.get(path)
    };
    let mut full = rpc.start()?;
    let mut replay =
        Follower::for_replay(&counted, HEIGHT, &hex::decode(TRUSTED)?, Config::default())?;
    for _ in 0..2 {
        let expected = full.advance(&rpc, NOW)?;
        let checked = replay.advance(&counted, NOW)?;
        assert_eq!(checked.hash, expected.hash);
        assert_eq!(checked.app_hash(), expected.app_hash());
        assert_eq!(checked.block(), expected.block());
        assert_eq!(
            checked.previous_validators().hash(),
            expected.previous_validators().hash()
        );
        // record_chain retains exactly the signed fields.
        assert_eq!(checked.previous_results(), expected.previous_results());
    }
    let paths = paths.into_inner();
    assert_eq!(paths.len(), 8);
    assert_eq!(
        paths
            .iter()
            .filter(|p| p.starts_with("/validators?"))
            .count(),
        1
    );
    assert_eq!(
        paths
            .iter()
            .filter(|p| p.starts_with("/block_results?"))
            .collect::<Vec<_>>(),
        ["/block_results?height=79256001"]
    );
    Ok(())
}
