//! Route-level taker fee sharing for v33 x/poolmanager.
//! Accrue once per path after combining fees charged in the same token.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::base::v1beta1::IntProto;
use cosmos_sdk_math::{Int, LegacyDec};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use crate::codec::{amount, decode};
use crate::fees::validate_denom;

pub(super) const STORE: &str = "poolmanager";
const MAX_POOLS: usize = 16;
pub(super) const MAX_ASSETS: usize = 256;
pub(super) const MAX_BYTES: usize = 64 << 10;

#[derive(Clone, Message)]
pub(super) struct Registered {
    #[prost(string, tag = "1")]
    pub(super) contract: String,
    #[prost(message, repeated, tag = "2")]
    pub(super) agreements: Vec<Agreement>,
}

#[derive(Clone, Message)]
pub(super) struct Agreement {
    #[prost(string, tag = "1")]
    pub(super) denom: String,
    #[prost(bytes, tag = "2")]
    pub(super) skim: Vec<u8>,
    #[prost(string, tag = "3")]
    pub(super) address: String,
}

// v33 sorts by numeric pool ID after iterating the decimal-keyed prefix.
pub(super) fn registered(
    store: &impl OrderedStore,
) -> Result<BTreeMap<u64, (Vec<u8>, Registered)>> {
    let mut pools = BTreeMap::new();
    let mut seek = vec![0x0c];
    for _ in 0..=MAX_POOLS {
        let Some(row) = store.first_in_range(STORE, &seek, &[0x0d], false)? else {
            return Ok(pools);
        };
        ensure!(pools.len() < MAX_POOLS, "too many registered alloy pools");
        ensure!(row.key >= seek && row.key.len() <= 192, "invalid alloy key");
        let key = row.key.strip_prefix(b"\x0c|").context("alloy prefix")?;
        let (id, denom) = std::str::from_utf8(key)?
            .split_once('|')
            .context("alloy denom")?;
        let number: u64 = id.parse()?;
        ensure!(
            number > 0 && number.to_string() == id,
            "invalid alloy pool ID"
        );
        validate_denom(denom)?;
        ensure!(
            row.value.len() <= MAX_BYTES,
            "oversized registered alloy pool"
        );
        let pool: Registered = decode(&row.value)?;
        ensure!(
            pool.agreements.len() <= MAX_ASSETS,
            "too many alloy agreements"
        );
        ensure!(
            denom.starts_with(&format!("factory/{}/alloyed/", pool.contract)),
            "alloy contract mismatch"
        );
        seek.clone_from(&row.key);
        seek.push(0);
        ensure!(
            pools.insert(number, (row.key, pool)).is_none(),
            "duplicate registered pool ID"
        );
    }
    anyhow::bail!("alloy pool scan incomplete")
}

impl Agreement {
    pub(super) fn load(store: &impl Store, denom: &str) -> Result<Option<Self>> {
        let Some(raw) = store.get(STORE, format!("\x0b|{denom}").as_bytes())? else {
            return Ok(None);
        };
        ensure!(raw.len() <= 512, "oversized taker fee agreement");
        let agreement: Self = decode(&raw)?;
        ensure!(agreement.denom == denom, "wrong taker fee denomination");
        Ok(Some(agreement))
    }

    pub(super) fn fraction(&self) -> Result<LegacyDec> {
        validate_denom(&self.denom)?;
        ensure!(self.skim.len() <= 19, "oversized skim fraction");
        let skim = LegacyDec::unmarshal(&self.skim)?;
        ensure!(
            skim.marshal() == self.skim && !skim.is_negative() && skim <= LegacyDec::one(),
            "invalid skim fraction"
        );
        Ok(skim)
    }
}

#[derive(Default)]
pub(super) struct RouteFees {
    // SDK Coins are sorted. Agreements follow the first occurrence
    // of each denom in the path, including a zero-fee input.
    fees: BTreeMap<String, Int>,
    denoms: Vec<String>,
}

impl RouteFees {
    pub(super) fn charge(&mut self, denom: &str, fee: &Int) -> Result<()> {
        validate_denom(denom)?;
        ensure!(!fee.is_negative(), "negative taker fee");
        let charged = self.fees.entry(denom.to_owned()).or_insert_with(|| {
            self.denoms.push(denom.to_owned());
            Int::zero()
        });
        *charged = charged.checked_add(fee)?;
        ensure!(
            self.denoms.len() <= crate::pools::MAX_HOPS,
            "too many fee denominations"
        );
        Ok(())
    }

    // Direct agreements take precedence over every alloy in the route.
    // Use the keeper's previous composition snapshot, before EndBlock.
    fn agreements(&self, store: &impl OrderedStore) -> Result<Vec<Agreement>> {
        let mut direct = Vec::new();
        for denom in &self.denoms {
            if let Some(agreement) = Agreement::load(store, denom)? {
                direct.push(agreement);
            }
        }
        if !direct.is_empty()
            || !self
                .denoms
                .iter()
                .any(|d| d.starts_with("factory/") && d.contains("/alloyed/"))
        {
            return Ok(direct);
        }
        let mut by_denom = BTreeMap::new();
        for (_, (key, pool)) in registered(store)? {
            let (_, denom) = std::str::from_utf8(&key)?
                .rsplit_once('|')
                .context("missing alloyed denom")?;
            ensure!(
                by_denom.insert(denom.to_owned(), pool.agreements).is_none(),
                "duplicate alloyed denom"
            );
        }
        let mut agreements = Vec::new();
        for denom in &self.denoms {
            if let Some(shares) = by_denom.remove(denom) {
                agreements.extend(shares);
            }
        }
        Ok(agreements)
    }

    #[cfg(any(feature = "wasm-runtime", test))]
    pub(super) fn accrue(
        self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        output: &str,
    ) -> Result<()> {
        self.accrue_observed(store, changes, output, |_, _, _| Ok(()))
    }

    pub(super) fn accrue_observed(
        mut self,
        store: &impl OrderedStore,
        changes: &mut Changes,
        output: &str,
        mut observe: impl FnMut(&[u8], Option<&[u8]>, &[u8]) -> Result<()>,
    ) -> Result<()> {
        // The last token participates even if no fee is paid in it.
        validate_denom(output)?;
        if !self.fees.contains_key(output) {
            self.denoms.push(output.to_owned());
        }
        let state = changes.overlay(store);
        let mut total = LegacyDec::zero();
        let mut shares = Vec::new();
        for agreement in self.agreements(&state)? {
            let fraction = agreement.fraction()?;
            total = total.checked_add(&fraction)?;
            ensure!(
                total <= LegacyDec::one(),
                "taker fee shares exceed 100 percent"
            );
            shares.push((agreement.denom, fraction));
        }
        let mut writes = Changes::default();
        for (token, fee) in self.fees {
            if fee.is_zero() {
                continue;
            }
            for (denom, fraction) in &shares {
                let key = format!("\x0a|{denom}|{token}").into_bytes();
                let previous = writes.get(&state, STORE, &key)?;
                let prior = if let Some(raw) = previous.as_deref() {
                    let old: IntProto = decode(raw)?;
                    amount(old.int.as_bytes())?
                } else {
                    Int::zero()
                };
                // Go rounds each agreement down separately and writes even
                // a zero accrual, which changes the IAVL leaf version.
                let delta = fraction.checked_mul_int(&fee)?.truncate_int();
                let record = IntProto {
                    int: prior.checked_add(&delta)?.to_string(),
                };
                let value = record.encode_to_vec();
                observe(&key, previous.as_deref(), &value)?;
                writes.set(STORE, key, value);
            }
        }
        changes.extend(writes);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
