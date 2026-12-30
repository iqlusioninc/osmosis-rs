//! v33 token factory authority updates routed through the Wasm SDK handler.

use std::fmt;

use anyhow::{Result, ensure};
use osmosis_state::{Changes, OrderedStore};

use crate::replay::{
    balances,
    registration::{Outcome, authority::Update},
    restrictions,
};

pub(super) use crate::replay::registration::authority::{CHANGE, SET};

#[derive(Debug)]
pub(super) struct AuthorityRejected(pub(super) u32);

impl fmt::Display for AuthorityRejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "factory authority update rejected with code {}", self.0)
    }
}

impl std::error::Error for AuthorityRejected {}

impl<S: OrderedStore> super::Dispatch<'_, '_, S> {
    pub(super) fn factory_authority(
        &mut self,
        contract: &str,
        url: &str,
        bytes: &[u8],
    ) -> Result<Vec<u8>> {
        ensure!(
            bytes.len() <= 512 * 1024,
            "authority update exceeds the Wasm SDK message limit"
        );
        let message = Update::decode(url, bytes)?;
        message.validate()?;
        ensure!(message.sender() == contract, "factory signer mismatch");
        restrictions::check_signer(self.header, &balances::address(contract)?)?;

        let before = self.changes.overlay(self.store);
        let mut changes = Changes::default();
        let result = match &mut self.pool_meter {
            Some(meter) => {
                meter.pool_step(|child| message.run(&before, &mut changes, Some(child)))?
            }
            None => message.run(&before, &mut changes, None)?,
        };
        match result {
            Outcome::Applied(data) => {
                self.events.factory_authority(&message)?;
                self.changes.extend(changes);
                Ok(data)
            }
            Outcome::Rejected(code) => Err(AuthorityRejected(code).into()),
        }
    }
}
