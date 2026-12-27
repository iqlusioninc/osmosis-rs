//! The second route at 79,255,111. The two Balancer pools and the input
//! state come from the parent height. Model the preceding transfer into
//! the adapter, then dispatch the native swap it requests.

mod transfer;

use super::*;
use crate::bank;
use crate::fees::Int;
use cosmwasm_std::AnyMsg;
use osmosis_state::{Neighbors, Store};

const ADAPTER: &str = "osmo1xzphwrc9aahmq7smwaggukwx5w2w8mmtqf5mk0ky0v6hh75paxsszfnlu5";
const INPUT: &str =
    "factory/osmo1f5vfcph2dvfeqcqkhetwv75fda69z7e5c2dldm3kvgj23crkv6wqcn47a0/umilkTIA";
const HOP: &str = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4";
const OUTPUT: &str = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2";

#[derive(serde::Deserialize)]
struct Parent(Vec<(String, String, Option<String>)>);

impl Store for Parent {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let encoded = hex::encode(key);
        let (_, _, raw) = self
            .0
            .iter()
            .find(|(s, k, _)| s == store && k == &encoded)
            .with_context(|| format!("unexpected read of {store} {encoded}"))?;
        Ok(raw.as_deref().map(hex::decode).transpose()?)
    }
}

impl OrderedStore for Parent {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        bail!("unexpected ordered read")
    }
}

fn message(minimum: &str) -> CosmosMsg {
    let swap = swaps::ExactIn {
        sender: ADAPTER.to_owned(),
        routes: vec![
            swaps::Route {
                pool_id: 1339,
                denom: HOP.to_owned(),
            },
            swaps::Route {
                pool_id: 2477,
                denom: OUTPUT.to_owned(),
            },
        ],
        token_in: Coin {
            denom: INPUT.to_owned(),
            amount: b"2777297".to_vec(),
        },
        minimum_output: minimum.as_bytes().to_vec(),
    };
    CosmosMsg::Any(AnyMsg {
        type_url: swaps::EXACT_IN.into(),
        value: swap.encode_to_vec().into(),
    })
}

#[test]
fn contract_swaps_use_the_active_sender_and_only_publish_successful_hops() -> Result<()> {
    let parent = Parent(serde_json::from_str(include_str!(
        "../../../tests/fixtures/contract-route-79255110.json"
    ))?);
    let header = Header {
        chain_id: "osmosis-1".into(),
        height: 79_255_111,
        time: ctypes::Time::from_unix(1_798_380_096, 35_861_320),
        ..Default::default()
    };
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), &header)?;
    let mut changes = Changes::default();
    let mut key = bank::prefix(&bank::address(ADAPTER)?)?;
    key.extend_from_slice(INPUT.as_bytes());
    changes.set("bank", key, b"2777297".to_vec());
    let mut touched = BTreeMap::new();
    let mut dispatch = Dispatch::new(&parent, &mut changes, &mut vm, 0, &header, &mut touched);
    let other = "osmo1terperqs85x46axyye3k533894m8ute577tnju";
    let wrong = dispatch.message(other, message("1"), 1);
    assert!(wrong.is_err_and(|e| e.to_string().contains("signer mismatch")));
    let protected = dispatch.message(ADAPTER, message("867147"), 1);
    assert!(protected.is_err_and(|e| e.to_string().contains("minimum output")));
    assert_eq!(dispatch.changes.iter().count(), 1);
    assert!(dispatch.touched.is_empty());

    dispatch.message(ADAPTER, message("1"), 1)?;
    assert!(touched.contains_key(&1339));
    assert!(touched.contains_key(&2477));
    let after = changes.overlay(&parent);
    assert!(bank::balance(&after, ADAPTER, INPUT)?.is_zero());
    assert!(bank::balance(&after, ADAPTER, HOP)?.is_zero());
    assert_eq!(
        bank::balance(&after, ADAPTER, OUTPUT)?,
        Int::from_u64(867_146)
    );
    Ok(())
}

#[test]
fn a_single_contract_pool_keeps_its_input_and_minimum() -> Result<()> {
    let parent = Parent(vec![(
        "poolmanager".into(),
        hex::encode(b"\x023497"),
        Some("0803".into()),
    )]);
    let swap = swaps::ExactIn {
        sender: ADAPTER.to_owned(),
        routes: vec![swaps::Route {
            pool_id: 3497,
            denom: OUTPUT.into(),
        }],
        token_in: Coin {
            denom: INPUT.into(),
            amount: b"12".to_vec(),
        },
        minimum_output: b"8".to_vec(),
    };
    let trade = swaps::Trade::decode(ADAPTER, swaps::EXACT_IN, &swap.encode_to_vec())?;
    let pool = trade.contract_pool(&parent)?.context("expected VM pool")?;
    assert_eq!(pool.id, 3497);
    assert_eq!(pool.input.denom, swap.token_in.denom);
    assert_eq!(pool.input.amount, swap.token_in.amount);
    assert_eq!(pool.output, OUTPUT);
    assert_eq!(pool.minimum, Int::from_u64(8));
    Ok(())
}
