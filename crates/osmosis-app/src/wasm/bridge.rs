//! Adapt the synchronous host bridge from gaia-rs. An instance owns its
//! backend, while the caller only borrows the state. Only one request can
//! be outstanding because the VM waits for the answer before continuing.

use std::sync::mpsc::{Sender, channel};

use anyhow::Result;
use cosmos_sdk_wasmd::{AddressApi, GAS_MULTIPLIER as MULTIPLIER, Verifier};
use cosmwasm_std::{Binary, ContractResult, Order, Record, SystemResult};
use cosmwasm_vm::{BackendApi, BackendError, BackendResult, GasInfo, Querier, Storage};

use super::host::Host;

// The SDK settles storage and query costs during each callback. Report
// them as external gas so the VM stops at the same instruction as wasmvm.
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
            let before = host.storage_meter.as_ref().map(|gas| gas.consumed());
            let value = host.charge(bytes).and_then(|()| op(host)).map_err(|err| {
                if host.failed.is_none() {
                    host.failed = Some(err);
                }
                BackendError::foreign_panic()
            });
            let gas = match (before, &host.storage_meter) {
                // A panic leaves the Go callback before it sets gasUsed.
                (Some(_), _) if value.is_err() => GasInfo::free(),
                (Some(start), Some(meter)) => GasInfo::with_externally_used(
                    (meter.consumed() - start).wrapping_mul(MULTIPLIER),
                ),
                // Unmetered subcalls still have a local work budget.
                _ => GasInfo::with_externally_used(1_000 * MULTIPLIER),
            };
            let _ = reply.send((value, gas));
        });
        self.0
            .send(Request::Access(access))
            .ok()
            .and_then(|()| receiver.recv().ok())
            .unwrap_or_else(|| (Err(BackendError::foreign_panic()), GasInfo::free()))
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
        gas_limit: u64,
    ) -> BackendResult<SystemResult<ContractResult<Binary>>> {
        let request = request.to_vec();
        self.ask(request.len(), move |host| {
            host.query_with_limit(&request, gas_limit)
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct Api;

pub(super) const HOST: AddressApi<'static> = AddressApi {
    prefix: "osmo",
    version: crate::MODULES.wasmd.expect("v33 requires wasmd"),
    verifier: Verifier::Osmosis,
};

fn host_result<T>((result, gas): cosmos_sdk_wasmd::Call<T>) -> BackendResult<T> {
    (
        result.map_err(BackendError::user_err),
        GasInfo::with_cost(gas),
    )
}

impl BackendApi for Api {
    fn addr_validate(&self, input: &str) -> BackendResult<()> {
        host_result(HOST.validate(input.as_bytes()))
    }

    fn addr_canonicalize(&self, human: &str) -> BackendResult<Vec<u8>> {
        host_result(HOST.canonicalize(human.as_bytes()))
    }

    fn addr_humanize(&self, canonical: &[u8]) -> BackendResult<String> {
        host_result(HOST.humanize(canonical))
    }
}
