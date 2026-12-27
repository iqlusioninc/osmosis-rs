//! Adapt the synchronous host bridge from gaia-rs. An instance owns its
//! backend, while the caller only borrows the state. Only one request can
//! be outstanding because the VM waits for the answer before continuing.

use std::sync::mpsc::{Sender, channel};

use anyhow::Result;
use bech32::ToBase32 as _;
use cosmwasm_std::{Binary, ContractResult, Order, Record, SystemResult};
use cosmwasm_vm::{BackendApi, BackendError, BackendResult, GasInfo, Querier, Storage};

use super::host::Host;
use crate::replay::balances::address;

// These are client execution bounds. The VM does not simulate SDK gas.
const MULTIPLIER: u64 = 140_000;
type Job = Box<dyn FnOnce(&mut Host<'_>) + Send>;

pub(super) enum Request {
    Access(Job),
    Finished,
}

pub(super) struct Finished(pub Sender<Request>);

impl Drop for Finished {
    fn drop(&mut self) {
        let _ = self.0.send(Request::Finished);
    }
}

pub(super) struct Bridge(pub Sender<Request>);

impl Bridge {
    fn ask<T: Send + 'static>(
        &self,
        bytes: usize,
        op: impl FnOnce(&mut Host<'_>) -> Result<T> + Send + 'static,
    ) -> BackendResult<T> {
        let (reply, receiver) = channel();
        let access: Job = Box::new(move |host| {
            let value = host.charge(bytes).and_then(|()| op(host)).map_err(|err| {
                if host.failed.is_none() {
                    host.failed = Some(err);
                }
                BackendError::foreign_panic()
            });
            let _ = reply.send(value);
        });
        let value = self
            .0
            .send(Request::Access(access))
            .ok()
            .and_then(|()| receiver.recv().ok())
            .unwrap_or_else(|| Err(BackendError::foreign_panic()));
        (value, GasInfo::with_externally_used(1_000 * MULTIPLIER))
    }
}

impl Storage for Bridge {
    fn get(&self, key: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        let key = key.to_vec();
        self.ask(key.len(), move |host| host.get(&key))
    }
    fn scan(
        &mut self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        order: Order,
    ) -> BackendResult<u32> {
        let start = start.map(<[u8]>::to_vec);
        let end = end.map(<[u8]>::to_vec);
        let size = start.as_ref().map_or(0, Vec::len) + end.as_ref().map_or(0, Vec::len);
        self.ask(size, move |host| {
            host.scan(start.as_deref(), end.as_deref(), order)
        })
    }
    fn next(&mut self, id: u32) -> BackendResult<Option<Record>> {
        self.ask(0, move |host| host.next(id))
    }
    fn set(&mut self, key: &[u8], value: &[u8]) -> BackendResult<()> {
        let (key, value) = (key.to_vec(), value.to_vec());
        self.ask(key.len() + value.len(), move |host| {
            host.set(&key, Some(value))
        })
    }
    fn remove(&mut self, key: &[u8]) -> BackendResult<()> {
        let key = key.to_vec();
        self.ask(key.len(), move |host| host.set(&key, None))
    }
}

impl Querier for Bridge {
    fn query_raw(
        &self,
        request: &[u8],
        _gas_limit: u64,
    ) -> BackendResult<SystemResult<ContractResult<Binary>>> {
        let request = request.to_vec();
        self.ask(request.len(), move |host| host.query(&request))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Api;

fn parse(human: &str) -> Result<Vec<u8>, BackendError> {
    address(human).map_err(|err| BackendError::user_err(err.to_string()))
}

impl BackendApi for Api {
    fn addr_validate(&self, input: &str) -> BackendResult<()> {
        (parse(input).map(|_| ()), GasInfo::with_cost(9 * MULTIPLIER))
    }
    fn addr_canonicalize(&self, human: &str) -> BackendResult<Vec<u8>> {
        (parse(human), GasInfo::with_cost(4 * MULTIPLIER))
    }
    fn addr_humanize(&self, canonical: &[u8]) -> BackendResult<String> {
        let result = if matches!(canonical.len(), 20 | 32) {
            bech32::encode("osmo", canonical.to_base32(), bech32::Variant::Bech32)
                .map_err(|err| BackendError::user_err(err.to_string()))
        } else {
            Err(BackendError::user_err("invalid canonical address length"))
        };
        (result, GasInfo::with_cost(5 * MULTIPLIER))
    }
}
