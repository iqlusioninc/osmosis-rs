//! v33 quotes at height 79,255,001 and the resulting pool after the next block.

use anyhow::{Context as _, Result};
use osmosis_app::concentrated::{Kind, quote};
use osmosis_app::fees::Int;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::source::Source;
use osmosis_verify::state::State;
use serde_json::Value;

const HEIGHT: i64 = 79_255_001;
const TRUSTED: &str = "F4E4400B99D87B4A9B3821EDDEB27558AAADCBA48A5C55EFC1300B204FAB229A";
const NOW: Time = Time {
    seconds: 1_798_380_060,
    nanos: 0,
};
const TOKEN0: &str = "ibc/E6931F78057F7CC5DA0FD6CEF82FF39373A6E0452BF1FD76910B93292CF356C1";

struct Recorded(Value);

impl Recorded {
    fn load() -> Result<Self> {
        Ok(Self(serde_json::from_str(include_str!(
            "fixtures/osmosis-79255001.json"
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
fn twelve_single_pool_go_estimates() -> Result<()> {
    let recording = Recorded::load()?;
    let block = recording.start()?.advance(&recording, NOW)?;
    let before = State::new(&recording, &block);
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/go-79255001.json"))?;
    assert_eq!(cases.len(), 12);
    let mut crossed = 0;
    for case in cases {
        let amount: Int = case["amount"].as_str().context("amount")?.parse()?;
        let token_in = case["token_in"].as_str().context("token in")?;
        let token_out = case["token_out"].as_str().context("token out")?;
        let kind = if case["exact_in"].as_bool().context("kind")? {
            Kind::ExactIn
        } else {
            Kind::ExactOut
        };
        let quote = osmosis_app::pools::quote(&before, 1092, token_in, token_out, &amount, kind)
            .with_context(|| format!("case {case}"))?;
        let osmosis_app::pools::Estimate::Concentrated(result) = quote else {
            anyhow::bail!("expected the concentrated pool");
        };
        if kind == Kind::ExactIn {
            assert_eq!(result.input.gross, amount);
            assert_eq!(
                result.output.to_string(),
                case["expected"]["token_out_amount"],
                "{case}"
            );
        } else {
            assert_eq!(result.output, amount);
            assert_eq!(
                result.input.gross.to_string(),
                case["expected"]["token_in_amount"],
                "{case}"
            );
        }
        if result.ticks_crossed > 0 {
            crossed += 1;
        }
    }
    assert_eq!(crossed, 4);
    Ok(())
}

#[test]
fn matches_committed_pool_after_the_swap() -> Result<()> {
    use osmosis_app::Store as _;
    use prost::Message as _;

    // Project the raw pool fields directly, separately from the quote.
    #[derive(Clone, prost::Message)]
    struct PoolAfter {
        #[prost(bytes, tag = "5")]
        liquidity: Vec<u8>,
        #[prost(string, tag = "8")]
        price: String,
        #[prost(int64, tag = "9")]
        tick: i64,
    }

    let recording = Recorded::load()?;
    let mut follower = recording.start()?;
    let height = follower.advance(&recording, NOW)?;
    let next = follower.advance(&recording, NOW)?;
    assert_eq!(height.txs, 1);
    let before = State::new(&recording, &height);
    let after = State::new(&recording, &next);
    let amount = Int::from_u64(17_841_464_150);
    let result = quote(&before, 1092, TOKEN0, "uosmo", &amount, Kind::ExactIn)?;
    assert_eq!(result.input.fee, Int::from_u64(35_682_929));
    assert_eq!(result.input.net, Int::from_u64(17_805_781_221));
    assert_eq!(result.spread.to_string(), "35611562.000000000000000000");
    assert_eq!(result.output, Int::from_u64(252_609_623));
    assert_eq!(result.ticks_crossed, 0);
    let bytes = after
        .get("concentratedliquidity", b"\x031092")?
        .context("post-swap pool")?;
    let post = PoolAfter::decode(bytes.as_slice())?;
    assert_eq!(result.sqrt_price.to_string(), post.price);
    assert_eq!(result.sqrt_price_decimal(), format!("0.{}", post.price));
    assert_eq!(result.tick, post.tick);
    assert_eq!(result.liquidity.marshal(), post.liquidity);
    Ok(())
}

#[test]
fn rejects_nonpositive_amounts_wrong_pairs_and_missing_ticks() -> Result<()> {
    let mut recording = Recorded::load()?;
    let block = recording.start()?.advance(&recording, NOW)?;
    let amount = Int::from_u64(100_000);
    let state = State::new(&recording, &block);
    assert!(quote(&state, 1092, TOKEN0, "uosmo", &Int::zero(), Kind::ExactIn).is_err());
    assert!(quote(&state, 1092, TOKEN0, "uion", &amount, Kind::ExactIn).is_err());
    assert!(quote(&state, 1092, TOKEN0, TOKEN0, &amount, Kind::ExactOut).is_err());
    recording
        .0
        .as_object_mut()
        .context("recording")?
        .retain(|path, _| !path.contains("data=0x010000000000000444"));
    let state = State::new(&recording, &block);
    let error = quote(&state, 1092, TOKEN0, "uosmo", &amount, Kind::ExactIn)
        .err()
        .context("missing proof accepted")?;
    assert!(format!("{error:#}").contains("missing recording"));
    Ok(())
}
