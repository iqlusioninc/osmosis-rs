//! Fee order and cache isolation for native exact-input hops that return zero.
use super::*;
use crate::pools::{GammZeroOutput, NoQuote};

struct Empty;
impl Store for Empty {
    fn get(&self, name: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
        ensure!(name == "bank", "unexpected read");
        Ok(None)
    }
}

fn rounded() -> anyhow::Error {
    anyhow::Error::new(NoQuote::ZeroOutput)
        .context(GammZeroOutput(crate::fees::Int::from_u64(2)))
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
    #[cfg(feature = "wasm")]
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
