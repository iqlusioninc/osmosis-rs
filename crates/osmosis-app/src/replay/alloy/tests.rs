use super::*;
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
