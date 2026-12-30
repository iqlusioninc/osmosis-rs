//! SDK denomination creation from an executing v33 Wasm contract.

use anyhow::{Result, ensure};
use osmosis_state::OrderedStore;

use crate::replay::{balances, decode, registration::Create, restrictions};

pub(super) use crate::replay::registration::CREATE;

impl<S: OrderedStore> super::Dispatch<'_, '_, S> {
    pub(super) fn factory_create(&mut self, contract: &str, bytes: &[u8]) -> Result<Vec<u8>> {
        ensure!(
            bytes.len() <= 512 * 1024,
            "factory creation exceeds the Wasm SDK message limit"
        );
        let message: Create = decode(bytes)?;
        message.validate()?;
        ensure!(message.sender == contract, "factory signer mismatch");
        restrictions::check_signer(self.header, &balances::address(contract)?)?;

        self.create_denom(&message)
    }

    pub(super) fn create_denom(&mut self, message: &Create) -> Result<Vec<u8>> {
        // Wasmd prunes pre-existing vesting accounts at instantiation.
        // The executing contract has no locked coins.
        self.apply_factory(
            "factory creation",
            |state, changes, meter| message.run(state, &[], changes, meter),
            |events, before, data| {
                let denom: String = decode(data)?;
                events.factory_create(before, &message.sender, &denom)
            },
        )
    }
}
