//! A complete fee-sharing route at 79,261,677.

use super::*;
use crate::replay::recorded::Recording;
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

#[test]
fn accruals_match_the_signed_parent_and_successor() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/fee-shares-79261676.json"
    ))?);
    let hash = hex::decode("20C903EEC12BC51F0F560360498A691F82A5D07157195D0DBBEC68F79AAA78B6")?;
    let mut follower = Follower::new(&rpc, 79_261_676, &hash, Config::default())?;
    let now = Time::from_unix(1_798_387_200, 0);
    let current = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &current);
    let after = State::new(&rpc, &next);
    // Third transaction, pools 2477, 1253, 3191 and 631. The first
    // and final denominations coincide. Only the third has an agreement.
    let denoms = [
        "uosmo",
        "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4",
        "ibc/75345531D87BD90BF108BE7240BD721CB2CB0A1F16D4EBA71B09EC3C43E15C8F",
        "ibc/297C64CC42B5A8D8F82FE2EBE208A6FE8F94B86037FA28C4529A23701C228F7A",
    ];
    let mut route = RouteFees::default();
    for (d, n) in denoms.iter().zip([15_154, 44, 2_877_634, 78]) {
        route.charge(d, &Int::from_u64(n))?;
    }
    let mut changes = Changes::default();
    route.accrue(&parent, &mut changes, denoms[0])?;
    assert_eq!(changes.iter().count(), 4);
    for (d, n) in denoms.iter().zip([1515, 4, 287763, 7]) {
        let key = format!("\x0a|{}|{d}", denoms[2]);
        assert!(parent.get(STORE, key.as_bytes())?.is_none());
        let committed = after
            .get(STORE, key.as_bytes())?
            .context("missing accrual")?;
        let expected = celestia_proto::cosmos::base::v1beta1::IntProto { int: n.to_string() };
        assert_eq!(committed, expected.encode_to_vec());
        assert_eq!(
            changes.get(&parent, STORE, key.as_bytes())?,
            Some(committed)
        );
    }
    Ok(())
}
