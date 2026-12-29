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
struct Fixture<const POOL: u64> {
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
}

fn field<'a, const POOL: u64>(store: &'a str, key: &'a [u8]) -> Result<&'a str> {
    match store {
        "gamm" if key == [&[2][..], &POOL.to_be_bytes()].concat() => Ok(store),
        "poolmanager" if key == format!("\x04|{INPUT}|{OUTPUT}").as_bytes() => Ok(store),
        "twap" => Ok(std::str::from_utf8(key)?),
        _ => bail!("unexpected {store} key {}", hex::encode(key)),
    }
}

impl<const POOL: u64> Store for Fixture<POOL> {
    fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let value = self
            .before
            .get(field::<POOL>(store, key)?)
            .context("unexpected read")?;
        Ok(Some(hex::decode(value)?))
    }
}

impl<const POOL: u64> OrderedStore for Fixture<POOL> {
    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        bail!("unexpected ordered read")
    }
}

#[test]
fn four_assets_settle_one_swap_and_accrue_every_price_pair() -> Result<()> {
    let data: Fixture<ID> = serde_json::from_str(include_str!(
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
    let Estimate::Balancer(trade) = &quote else {
        bail!("wrong pool model")
    };
    assert_eq!(trade.input.net, Int::from_u64(809_226));
    assert_eq!(trade.output, Int::from_u64(867_146));
    let mut changes = Changes::default();
    let pool = pools::update_gamm(&data, &mut changes, ID, INPUT, OUTPUT, &quote)?;
    assert_eq!(pool.denoms().len(), 4);
    let prices = Prices::Gamm(pool);
    // Volume may use a third asset as the quote denomination.
    assert_eq!(prices.osmo_spot(INPUT)?.marshal(), b"43233935600000000000");
    update(&data, &mut changes, &header, prices)?;
    assert_eq!(data.after.len(), 13);
    verify(&changes, data)
}

fn verify<const POOL: u64>(changes: &Changes, data: Fixture<POOL>) -> Result<()> {
    let mut expected = data.after;
    for (store, key, value) in changes.iter() {
        let name = field::<POOL>(store, key)?;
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

#[test]
fn one_zero_spot_preserves_the_reverse_price_and_geometric_total() -> Result<()> {
    use crate::fees::QuoteFees;
    const POOL: u64 = 3320;
    let data: Fixture<POOL> = serde_json::from_str(include_str!(
        "../../../tests/fixtures/balancer-79258804.json"
    ))?;
    let header = Header {
        height: 79_258_804,
        time: Time::from_unix(1_798_383_272, 718_067_408),
        ..Default::default()
    };
    let input = "ibc/776917313EC3252954ED622945D4979651ACD909A18E528283F46D7B166F20BF";
    let output =
        "factory/osmo1z6r6qdknhgsc0zeracktgpcxf43j6sekq07nw8sxduc9lg0qjjlqfu25e3/alloyed/allBTC";
    // Use the observed net input so this test needs no fee parameter store.
    let quotes = pools::route_with_fee(
        &data,
        input,
        &[pools::Hop {
            pool_id: POOL,
            token_out: output.to_owned(),
        }],
        &Int::unmarshal(b"199800000000000000000000")?,
        Kind::ExactIn,
        QuoteFees::Protocol,
    )?;
    let quote = quotes.first().context("missing Balancer hop")?;
    assert_eq!(quote.output(), &Int::from_u64(18_121));
    let mut changes = Changes::default();
    let pool = pools::update_gamm(&data, &mut changes, POOL, input, output, quote)?;
    // A regular spot query must still report the precision error.
    assert!(pool.spot(output, input).is_err());
    update(&data, &mut changes, &header, Prices::Gamm(pool))?;
    assert_eq!(data.after.len(), 3);
    verify(&changes, data)
}
