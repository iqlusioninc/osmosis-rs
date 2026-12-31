//! Fee order and cache isolation for rejected native exact-input hops.
use super::*;
use crate::pools::{GammRejection, NoQuote};

struct Empty;
impl Store for Empty {
    fn get(&self, name: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
        ensure!(name == "bank", "unexpected read");
        Ok(None)
    }
}

fn rounded() -> anyhow::Error {
    anyhow::Error::new(NoQuote::ZeroOutput)
        .context(GammRejection {
            fee: crate::fees::Int::from_u64(2),
            code: 8,
        })
        .context("quoting pool")
}

#[test]
fn rounded_gamm_hop_charges_fee_before_reverting() -> Result<()> {
    let tx = tx::Authenticated {
        sender: String::new(),
        address: vec![4; 20],
        messages: vec![Any {
            type_url: swaps::EXACT_IN.to_owned(),
            value: Vec::new(),
        }],
        gas_wanted: 450_000,
    };
    let key = |address: &[u8]| -> Result<Vec<u8>> {
        Ok([balances::prefix(address)?, b"uatom".to_vec()].concat())
    };
    let debit = key(&tx.address)?;
    let credit = key(&balances::module("taker_fee_collector"))?;
    let mut writes = Changes::default();
    writes.set("gamm", vec![3], vec![4]);
    writes.set("bank", debit.clone(), b"11".to_vec());
    let error = swaps::input_error(&Empty, &mut writes, &tx.address, "uatom", rounded());
    assert_eq!(writes.get(&Empty, "bank", &debit)?, Some(b"9".to_vec()));
    assert_eq!(writes.get(&Empty, "bank", &credit)?, Some(b"2".to_vec()));
    let failed = Delivery::failed_direct_swap(&tx, writes, error)?;
    assert_eq!(failed.receipt.code, 8);
    assert_eq!(failed.receipt.gas_wanted, tx.gas_wanted);
    assert!(failed.receipt.data.is_empty());
    assert_eq!(failed.changes.iter().count(), 0);
    assert!(failed.touched.swaps.is_empty());
    #[cfg(feature = "wasm-runtime")]
    {
        let confirmed = failed.confirm(|cache| {
            assert_eq!(cache.get(&Empty, "gamm", &[3])?, Some(vec![4]));
            assert_eq!(cache.get(&Empty, "bank", &credit)?, Some(b"2".to_vec()));
            let mut post = Changes::default();
            post.set("wasm", vec![5], vec![6]);
            Ok(post)
        })?;
        assert_eq!(confirmed.changes.iter().count(), 0);
    }

    // A raw estimate and concentrated liquidity rounding have no GAMM receipt.
    assert!(Delivery::failed_direct_swap(&tx, Changes::default(), rounded()).is_err());
    let mut clean = Changes::default();
    let error = swaps::input_error(
        &Empty,
        &mut clean,
        &tx.address,
        "uatom",
        NoQuote::ZeroOutput.into(),
    );
    assert!(Delivery::failed_direct_swap(&tx, clean, error).is_err());
    let mut unpaid = Changes::default();
    let error = swaps::input_error(&Empty, &mut unpaid, &tx.address, "uatom", rounded());
    let failed = Delivery::failed_direct_swap(&tx, unpaid, error)?;
    assert_eq!(failed.receipt.code, 5);
    assert_eq!(failed.changes.iter().count(), 0);
    Ok(())
}

// The signed trade ended with a native hop after two other pools. Exercise
// that hop in isolation, including a competing minimum and fee debit.
#[test]
fn scaled_reserve_check_precedes_the_minimum_on_exact_input() -> Result<()> {
    use crate::{
        fees::Int,
        pools::{self, Kind},
    };
    use osmosis_verify::chain::{Config, Follower};
    use osmosis_verify::state::State;
    const INPUT: &str = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2";
    const OUTPUT: &str = "ibc/FA602364BEC305A696CBDF987058E99D8B479F0318E47314C49173E8838C5BAC";
    let rpc = recorded::Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/stableswap-limit-79300580.json"
    ))?);
    let anchor = hex::decode("73F83DA0CEA060784C41C1D54FD9DBD665C1DD5F296D5E731B96235EEDD89001")?;
    let mut follower = Follower::new(&rpc, 79_300_580, &anchor, Config::default())?;
    let now = ctypes::Time::from_unix(1_798_419_130, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let before = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let key = pools::gamm_key(944);
    assert_eq!(before.get("gamm", &key)?, after.get("gamm", &key)?);
    assert_eq!(next.previous_results().len(), 1);
    let result = &next.previous_results()[0];
    assert_eq!(result.code, 66);
    // CalcOutAmtGivenIn is a read-only estimate. SwapOutAmtGivenIn
    // additionally checks the integer-scaled reserves before calculating.
    let amount = Int::from_u64(10_000);
    let quote = pools::quote(&before, 944, INPUT, OUTPUT, &amount, Kind::ExactIn)?;
    assert!(quote.output().is_positive());
    assert!(quote.input().fee.is_positive());
    let sender = "osmo1cw44ucscven38knc79vjgrhj20ymqkxnf5t7nw";
    let address = balances::address(sender)?;
    let mut state = Changes::default();
    state.set(
        "params",
        b"poolmanager/ReducedTakerFeeByWhitelist".to_vec(),
        b"[]".to_vec(),
    );
    let bank_key = |who: &[u8]| -> Result<Vec<u8>> {
        Ok([balances::prefix(who)?, INPUT.as_bytes().to_vec()].concat())
    };
    let fee_key = bank_key(&balances::module("taker_fee_collector"))?;
    state.set("bank", fee_key.clone(), b"1".to_vec());
    for (balance, minimum, expected) in [
        (10_000, "1", result.code),
        (10_000, "999999999", 66),
        (0, "1", 5),
    ] {
        if balance == 0 {
            state.remove("bank", bank_key(&address)?);
        } else {
            state.set(
                "bank",
                bank_key(&address)?,
                balance.to_string().into_bytes(),
            );
        }
        let value = swaps::ExactIn {
            sender: sender.to_owned(),
            routes: vec![swaps::Route {
                pool_id: 944,
                denom: OUTPUT.to_owned(),
            }],
            token_in: Coin {
                denom: INPUT.to_owned(),
                amount: amount.marshal(),
            },
            minimum_output: minimum.as_bytes().to_vec(),
        }
        .encode_to_vec();
        let trade = swaps::Trade::decode(sender, swaps::EXACT_IN, &value)?;
        let tx = tx::Authenticated {
            sender: sender.to_owned(),
            address: address.clone(),
            messages: vec![Any {
                type_url: swaps::EXACT_IN.to_owned(),
                value,
            }],
            gas_wanted: result.gas_wanted,
        };
        let mut writes = Changes::default();
        let mut activity = swaps::Activity::default();
        let input = state.overlay(&before);
        let error = trade
            .settle(
                &input,
                &mut writes,
                block.block().header.time,
                &mut activity,
            )
            .err()
            .context("expected Stableswap rejection")?;
        if balance > 0 {
            let charged = quote.input().fee.checked_add(&Int::from_u64(1))?;
            assert_eq!(
                writes.get(&input, "bank", &fee_key)?,
                Some(charged.marshal())
            );
        }
        let failed = Delivery::failed_direct_swap(&tx, writes, error)?;
        assert_eq!(failed.receipt.code, expected);
        assert!(failed.changes.iter().next().is_none());
        assert!(failed.touched.swaps.is_empty());
    }
    Ok(())
}
