//! v33 token factory authority updates routed through the Wasm SDK handler.

use anyhow::{Result, ensure};
use osmosis_state::OrderedStore;

use crate::replay::{balances, registration::authority::Update, restrictions};

pub(super) use crate::replay::registration::authority::{CHANGE, SET};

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

        self.apply_factory(
            "factory authority update",
            |state, changes, meter| message.run(state, changes, meter),
            |events, _, _| events.factory_authority(&message),
        )
    }
}
