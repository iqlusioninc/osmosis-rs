//! A bounded view of one contract's storage. All VM requests are handled
//! on the caller's thread, which owns the borrowed block state.

use anyhow::{Context as _, Result, bail, ensure};
use cosmwasm_std::{
    BankQuery, Binary, ContractResult, Empty, Order, QueryRequest, Record, SystemResult,
};
use osmosis_state::{Changes, OrderedStore};
use serde_json::json;

use crate::replay::balances::address;

const MAX_OPERATIONS: usize = 32_768;
const MAX_HOST_BYTES: usize = 32 << 20;
const MAX_BALANCES: usize = 256;
const MAX_CURSORS: usize = 1024;

struct Cursor {
    start: Vec<u8>,
    end: Vec<u8>,
    reverse: bool,
}

fn prefix_end(prefix: &[u8]) -> Result<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.last_mut() {
        if *last != u8::MAX {
            *last += 1;
            return Ok(end);
        }
        end.pop();
    }
    bail!("unbounded store prefix")
}

pub(super) struct Host<'a> {
    base: &'a dyn OrderedStore,
    prefix: Vec<u8>,
    cursors: Vec<Cursor>,
    remaining_calls: usize,
    remaining_bytes: usize,
    pub(super) failed: Option<anyhow::Error>,
    pub(super) changes: Changes,
    writable: bool,
}

impl<'a> Host<'a> {
    pub(super) fn new(base: &'a dyn OrderedStore, contract: &[u8], writable: bool) -> Self {
        Self {
            base,
            prefix: [&[3][..], contract].concat(),
            cursors: Vec::new(),
            remaining_calls: MAX_OPERATIONS,
            remaining_bytes: MAX_HOST_BYTES,
            failed: None,
            changes: Changes::default(),
            writable,
        }
    }

    pub(super) fn bytes_used(&self) -> usize {
        MAX_HOST_BYTES - self.remaining_bytes
    }

    pub(super) fn charge(&mut self, bytes: usize) -> Result<()> {
        ensure!(self.failed.is_none(), "contract host already failed");
        self.remaining_calls = self
            .remaining_calls
            .checked_sub(1)
            .context("too many contract calls")?;
        self.remaining_bytes = self
            .remaining_bytes
            .checked_sub(bytes)
            .context("contract storage byte budget exhausted")?;
        Ok(())
    }

    fn key(&self, key: &[u8]) -> Vec<u8> {
        [self.prefix.as_slice(), key].concat()
    }

    pub(super) fn get(&mut self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let value = self.changes.get(self.base, "wasm", &self.key(key))?;
        self.charge(value.as_ref().map_or(0, Vec::len))?;
        Ok(value)
    }

    pub(super) fn set(&mut self, key: &[u8], value: Option<Vec<u8>>) -> Result<()> {
        ensure!(self.writable, "write during a read-only contract query");
        ensure!(!key.is_empty(), "empty contract key");
        let full = self.key(key);
        match value {
            Some(bytes) => self.changes.set("wasm", full, bytes),
            None => self.changes.remove("wasm", full),
        }
        Ok(())
    }

    pub(super) fn scan(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
    ) -> Result<u32> {
        ensure!(
            self.cursors.len() < MAX_CURSORS,
            "too many contract iterators"
        );
        let lower = self.key(start.unwrap_or_default());
        let upper = match end {
            Some(bound) => self.key(bound),
            None => prefix_end(&self.prefix)?,
        };
        self.cursors.push(Cursor {
            start: lower,
            end: upper,
            reverse: order == Order::Descending,
        });
        Ok(u32::try_from(self.cursors.len())?)
    }

    pub(super) fn next(&mut self, id: u32) -> Result<Option<Record>> {
        let index = usize::try_from(id.checked_sub(1).context("bad iterator ID")?)?;
        let cursor = self
            .cursors
            .get_mut(index)
            .context("unknown contract iterator")?;
        if cursor.start >= cursor.end {
            return Ok(None);
        }
        let row = self.changes.overlay(self.base).first_in_range(
            "wasm",
            &cursor.start,
            &cursor.end,
            cursor.reverse,
        )?;
        let Some(row) = row else {
            cursor.start.clone_from(&cursor.end);
            return Ok(None);
        };
        ensure!(
            row.key.starts_with(&self.prefix) && row.key >= cursor.start && row.key < cursor.end,
            "contract iterator escaped its bounds"
        );
        if cursor.reverse {
            cursor.end.clone_from(&row.key);
        } else {
            cursor.start.clone_from(&row.key);
            cursor.start.push(0);
        }
        self.charge(row.key.len() + row.value.len())?;
        Ok(Some((row.key[self.prefix.len()..].to_vec(), row.value)))
    }

    // The legacy AllBalances call is used by deployed adapters. Limit the
    // list here because the legacy API has no pagination.
    #[allow(deprecated, reason = "Osmosis v33 supports BankQuery::AllBalances")]
    pub(super) fn query(&mut self, request: &[u8]) -> Result<SystemResult<ContractResult<Binary>>> {
        let query: QueryRequest<Empty> = serde_json::from_slice(request)?;
        let value = match query {
            QueryRequest::Bank(BankQuery::Balance {
                address: owner,
                denom,
            }) => {
                ensure!(
                    (3..=128).contains(&denom.len()),
                    "invalid bank denomination"
                );
                let key = [bank_prefix(&owner)?.as_slice(), denom.as_bytes()].concat();
                let raw = self
                    .base
                    .get("bank", &key)?
                    .unwrap_or_else(|| b"0".to_vec());
                json!({"amount":{"denom":denom,"amount":token_amount(&raw)?}})
            }
            QueryRequest::Bank(BankQuery::AllBalances { address: owner }) => {
                let prefix = bank_prefix(&owner)?;
                let end = prefix_end(&prefix)?;
                let mut key = prefix.clone();
                let mut balances = Vec::new();
                for _ in 0..=MAX_BALANCES {
                    let Some(row) = self.base.first_in_range("bank", &key, &end, false)? else {
                        break;
                    };
                    self.charge(row.key.len() + row.value.len())?;
                    ensure!(
                        balances.len() < MAX_BALANCES,
                        "too many balances in bank query"
                    );
                    ensure!(
                        row.key.starts_with(&prefix) && row.key >= key,
                        "invalid bank iterator"
                    );
                    let denom = std::str::from_utf8(&row.key[prefix.len()..])?;
                    balances.push(json!({"denom":denom,"amount":token_amount(&row.value)?}));
                    key = row.key;
                    key.push(0);
                }
                json!({"amount":balances})
            }
            _ => bail!(
                "unsupported contract query {}",
                String::from_utf8_lossy(&request[..request.len().min(200)])
            ),
        };
        let data = serde_json::to_vec(&value)?;
        self.charge(data.len())?;
        Ok(SystemResult::Ok(ContractResult::Ok(Binary::from(data))))
    }
}

fn bank_prefix(owner: &str) -> Result<Vec<u8>> {
    let bytes = address(owner)?;
    Ok([&[2, u8::try_from(bytes.len())?][..], &bytes].concat())
}

fn token_amount(raw: &[u8]) -> Result<String> {
    ensure!(
        (1..=78).contains(&raw.len()) && raw.iter().all(u8::is_ascii_digit),
        "invalid bank amount"
    );
    Ok(std::str::from_utf8(raw)?.to_owned())
}
