use super::*;
use crate::replay::fee_shares::RouteFees;
use celestia_proto::cosmos::base::v1beta1::IntProto;
use cosmos_sdk_math::Int;
use osmosis_state::{Leaf, Neighbors};

#[derive(Default)]
struct Pools(BTreeMap<Vec<u8>, Vec<u8>>);

impl Store for Pools {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        ensure!(name == STORE, "unexpected store");
        Ok(self.0.get(key).cloned())
    }
}

impl OrderedStore for Pools {
    fn first_in_range(
        &self,
        name: &str,
        start: &[u8],
        end: &[u8],
        reverse: bool,
    ) -> Result<Option<Leaf>> {
        ensure!(name == STORE && !reverse, "unexpected iteration");
        Ok(self
            .0
            .range(start.to_vec()..end.to_vec())
            .next()
            .map(|(k, v)| Leaf {
                key: k.clone(),
                value: v.clone(),
            }))
    }
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        anyhow::bail!("unexpected neighbor request")
    }
}

const FACTORS: &[u8] = br#"{"asset_configs":[{"denom":"uxxx","normalization_factor":"2"},{"denom":"uyyy","normalization_factor":"3"}]}"#;
const LIQUIDITY: &[u8] =
    br#"{"total_pool_liquidity":[{"denom":"uyyy","amount":"9"},{"denom":"uxxx","amount":"2"}]}"#;

#[test]
fn fraction_counts_tokens_without_agreements_and_keeps_liquidity_order() -> Result<()> {
    let mut state = Pools::default();
    let mut agreement = Agreement {
        denom: "uxxx".into(),
        skim: b"300000000000000000".to_vec(),
        address: "recipient".into(),
    };
    state
        .0
        .insert(b"\x0b|uxxx".to_vec(), agreement.encode_to_vec());
    let partial = composition(&state, LIQUIDITY, FACTORS)?.context("expected liquidity")?;
    assert_eq!(partial.len(), 1);
    // 2/2 divided by (9/3 + 2/2), multiplied by 30%.
    assert_eq!(partial[0].skim, b"75000000000000000");
    agreement.denom = "uyyy".into();
    state
        .0
        .insert(b"\x0b|uyyy".to_vec(), agreement.encode_to_vec());
    let both = composition(&state, LIQUIDITY, FACTORS)?.context("expected liquidity")?;
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].denom, "uyyy");
    assert_eq!(both[0].skim, b"225000000000000000");
    assert_eq!(both[1].encode_to_vec(), partial[0].encode_to_vec());
    Ok(())
}

#[test]
fn equal_snapshots_still_write_but_empty_pools_are_skipped() -> Result<()> {
    let mut state = Pools::default();
    for id in [10, 2, 3] {
        let pool = Registered {
            contract: format!("contract{id}"),
            agreements: Vec::new(),
        };
        state.0.insert(
            format!("\x0c|{id}|factory/contract{id}/alloyed/token").into_bytes(),
            pool.encode_to_vec(),
        );
    }
    let mut seen = Vec::new();
    let changes = refresh(&state, |contract, msg| {
        if msg == br#"{"get_total_pool_liquidity":{}}"# {
            seen.push(contract.to_owned());
            if contract == "contract3" {
                return Ok(br#"{"total_pool_liquidity":[]}"#.to_vec());
            }
            Ok(LIQUIDITY.to_vec())
        } else {
            ensure!(msg == br#"{"list_asset_configs":{}}"#, "unexpected query");
            Ok(FACTORS.to_vec())
        }
    })?;
    assert_eq!(seen, ["contract2", "contract3", "contract10"]);
    assert_eq!(changes.iter().count(), 2);
    for (store, key, value) in changes.iter() {
        assert!(!key.starts_with(b"\x0c|3|"));
        assert_eq!(value, state.get(store, key)?.as_deref());
    }
    Ok(())
}

#[test]
fn incomplete_factors_and_oversized_responses_stop_replay() {
    let state = Pools::default();
    assert!(composition(&state, LIQUIDITY, br#"{"asset_configs":[]}"#).is_err());
    assert!(composition(&state, &vec![b' '; MAX_BYTES + 1], FACTORS).is_err());
    assert!(
        composition(
            &state,
            LIQUIDITY,
            br#"{"asset_configs":[{"denom":"uyyy","normalization_factor":"0"}]}"#
        )
        .is_err()
    );
}

fn share(denom: &str, percent: u64) -> Agreement {
    Agreement {
        denom: denom.to_owned(),
        skim: (percent * 10_000_000_000_000_000).to_string().into_bytes(),
        address: "recipient".into(),
    }
}

fn register(state: &mut Pools, id: u64, shares: Vec<Agreement>) -> String {
    let contract = format!("contract{id}");
    let denom = format!("factory/{contract}/alloyed/token");
    let record = Registered {
        contract,
        agreements: shares,
    };
    state.0.insert(
        format!("\x0c|{id}|{denom}").into_bytes(),
        record.encode_to_vec(),
    );
    denom
}

fn accrual(n: u64) -> Vec<u8> {
    IntProto { int: n.to_string() }.encode_to_vec()
}

#[test]
fn direct_route_agreements_take_priority_and_group_fees_before_rounding() -> Result<()> {
    let mut state = Pools::default();
    let token = register(&mut state, 3, vec![share("uother", 80)]);
    state
        .0
        .insert(b"\x0b|uout".to_vec(), share("uout", 50).encode_to_vec());
    let mut route = RouteFees::default();
    route.charge(&token, &Int::from_u64(1))?;
    route.charge("umid", &Int::from_u64(1))?;
    route.charge(&token, &Int::from_u64(3))?;
    let mut changes = Changes::default();
    let first = format!("\x0a|uout|{token}").into_bytes();
    changes.set(STORE, first.clone(), accrual(7));
    route.accrue(&state, &mut changes, "uout")?;
    assert_eq!(changes.iter().count(), 2);
    assert_eq!(changes.get(&state, STORE, &first)?, Some(accrual(9)));
    assert_eq!(
        changes.get(&state, STORE, b"\x0a|uout|umid")?,
        Some(accrual(0))
    );
    Ok(())
}

#[test]
fn repeated_base_assets_round_separately_and_excess_shares_do_not_write() -> Result<()> {
    let mut state = Pools::default();
    let left = register(&mut state, 2, vec![share("ubase", 25)]);
    let right = register(&mut state, 3, vec![share("ubase", 25)]);
    let mut changes = Changes::default();
    let accrue = |state: &Pools, writes: &mut Changes| -> Result<()> {
        let mut route = RouteFees::default();
        route.charge("uin", &Int::from_u64(7))?;
        route.charge(&left, &Int::zero())?;
        route.accrue(state, writes, &right)
    };
    accrue(&state, &mut changes)?;
    assert_eq!(changes.iter().count(), 1);
    let key = b"\x0a|ubase|uin";
    let expected = IntProto { int: "2".into() }.encode_to_vec();
    assert_eq!(changes.get(&state, STORE, key)?, Some(expected.clone()));
    register(&mut state, 3, vec![share("ubase", 76)]);
    let err = accrue(&state, &mut changes)
        .err()
        .context("accepted excess fee shares")?;
    assert!(err.to_string().contains("exceed 100 percent"));
    assert_eq!(changes.get(&state, STORE, key)?, Some(expected));
    Ok(())
}

#[test]
fn fee_share_reads_follow_the_route_even_when_fees_are_sorted() -> Result<()> {
    let mut state = Pools::default();
    for denom in ["uzzz", "uaaa"] {
        state.0.insert(
            format!("\x0b|{denom}").into_bytes(),
            share(denom, 25).encode_to_vec(),
        );
    }
    let mut route = RouteFees::default();
    route.charge("uzzz", &Int::from_u64(5))?;
    route.charge("uaaa", &Int::from_u64(4))?;
    route.charge("uzzz", &Int::from_u64(3))?;
    let mut writes = Changes::default();
    writes.set(STORE, b"\x0a|uaaa|uzzz".to_vec(), accrual(7));
    let mut seen = Vec::new();
    route.accrue_observed(&state, &mut writes, "uaaa", |key, prior, next| {
        seen.push((key.to_vec(), prior.map(<[u8]>::to_vec), next.to_vec()));
        Ok(())
    })?;
    assert_eq!(
        seen,
        vec![
            (b"\x0a|uzzz|uaaa".to_vec(), None, accrual(1)),
            (b"\x0a|uaaa|uaaa".to_vec(), None, accrual(1)),
            (b"\x0a|uzzz|uzzz".to_vec(), None, accrual(2)),
            (b"\x0a|uaaa|uzzz".to_vec(), Some(accrual(7)), accrual(9)),
        ]
    );
    Ok(())
}
