//! Compare the native pool update and all its TWAP pairs with the values
//! captured by scripts/record_balancer.py. Other stores and pools in the
//! block are outside this test.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, bail};
use ctypes::{Header, Time};
use osmosis_state::{Changes, Neighbors, OrderedStore, Store};
use serde::Deserialize;

use super::{Prices, update};
use crate::fees::Int;
use crate::pools::{self, Estimate, Kind};

const ID: u64 = 2477;
const INPUT: &str = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4";
const OUTPUT: &str = "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2";

#[derive(Deserialize)]
struct Fixture {
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
}

fn field<'a>(store: &'a str, key: &'a [u8]) -> Result<&'a str> {
    match store {
        "gamm" if key == [&[2][..], &ID.to_be_bytes()].concat() => Ok(store),
        "poolmanager" if key == format!("\x04|{INPUT}|{OUTPUT}").as_bytes() => Ok(store),
        "twap" => Ok(std::str::from_utf8(key)?),
        _ => bail!("unexpected {store} key {}", hex::encode(key)),
    }
}

impl Store for Fixture {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let value = self
            .before
            .get(field(store, key)?)
            .context("unexpected read")?;
        Ok(Some(hex::decode(value)?))
    }
}

impl OrderedStore for Fixture {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        bail!("unexpected ordered read")
    }
}

#[test]
fn four_assets_settle_one_swap_and_accrue_every_price_pair() -> Result<()> {
    let data: Fixture = serde_json::from_str(include_str!(
        "../../../tests/fixtures/balancer-79255111.json"
    ))?;
    let header = Header {
        height: 79_255_111,
        time: Time::from_unix(1_798_380_096, 35_861_320),
        ..Default::default()
    };
    let quote = pools::quote(
        &data,
        ID,
        INPUT,
        OUTPUT,
        &Int::from_u64(810_848),
        Kind::ExactIn,
    )?;
    let Estimate::Balancer(quote) = quote else {
        bail!("wrong pool model")
    };
    assert_eq!(quote.input.net, Int::from_u64(809_226));
    assert_eq!(quote.output, Int::from_u64(867_146));
    let mut changes = Changes::default();
    let pool = pools::update_balancer(&data, &mut changes, ID, INPUT, OUTPUT, &quote)?;
    assert_eq!(pool.denoms().count(), 4);
    let prices = Prices::Balancer(pool);
    // Volume may use a third asset as the quote denomination.
    assert_eq!(prices.osmo_spot(INPUT)?.marshal(), b"43233935600000000000");
    update(&data, &mut changes, &header, prices)?;
    let mut expected = data.after;
    assert_eq!(expected.len(), 13);
    for (store, key, value) in changes.iter() {
        let name = field(store, key)?;
        let want = expected.remove(name).context("unexpected write")?;
        assert_eq!(
            hex::encode(value.context("unexpected delete")?),
            want,
            "{name}"
        );
    }
    assert!(expected.is_empty());
    Ok(())
}
