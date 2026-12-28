//! The swap in 79,256,208 changes two reserves in a four-asset pool.

use super::{Prices, update};
use crate::fees::Int;
use crate::pools::{self, Estimate, Kind};
use crate::replay::recorded::Recording;
use anyhow::{Result, bail};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const INPUT: &str = "ibc/785AFEC6B3741100D15E7AF01374E3C4C36F24888E96479B1C33F5C71F364EF9";
const OUTPUT: &str = "ibc/0EF15DF2F02480ADE0BB6E85D9EBB5DAEA2836D3860E9F97F9AADE4F57A31AA0";

#[test]
fn stableswap_settles_and_accrues_every_price_pair() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/stableswap-79256207.json"
    ))?);
    let anchor = hex::decode("F1A60F781F714C4A72DE68B8D37E5283DD5F3048A608C254DCB4979BABA74A43")?;
    let mut follower = Follower::new(&rpc, 79_256_207, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_388_000, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let before = State::new(&rpc, &block);
    // During ProtoRev a trade as large as the scaled reserve is a
    // rejected candidate. It cannot become a free trade or a write.
    let hops = [
        pools::Hop {
            pool_id: 3700,
            token_out: OUTPUT.into(),
        },
        pools::Hop {
            pool_id: 3700,
            token_out: INPUT.into(),
        },
    ];
    let large = Int::from_bigint(u128::MAX.into())?;
    assert!(matches!(
        crate::protorev::search(&before, &hops, &large, 10)?,
        crate::protorev::Search::Unprofitable
    ));
    let quote = pools::quote(
        &before,
        3700,
        INPUT,
        OUTPUT,
        &Int::from_u64(5_420_000),
        Kind::ExactIn,
    )?;
    let Estimate::Stableswap(trade) = &quote else {
        bail!("wrong pool model")
    };
    assert_eq!(trade.input.net, Int::from_u64(5_414_580));
    assert_eq!(trade.output, Int::from_u64(4_067_706_690));
    let mut changes = Changes::default();
    let pool = pools::update_gamm(&before, &mut changes, 3700, INPUT, OUTPUT, &quote)?;
    update(
        &before,
        &mut changes,
        &block.block().header,
        Prices::Gamm(pool),
    )?;

    let after = State::new(&rpc, &next);
    assert_eq!(changes.iter().count(), 13);
    for (store, key, value) in changes.iter() {
        assert!(value.is_some());
        assert_eq!(
            value,
            after.get(store, key)?.as_deref(),
            "{store}/{}",
            String::from_utf8_lossy(key)
        );
    }
    Ok(())
}
