//! A Wasm submessage whose parent can handle failure has its own cache.
//! Work spent in that cache still counts against the transaction limits.

use super::*;
use cosmwasm_std::{Reply, SubMsg, SubMsgResult, WasmMsg};

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn recoverable_execute(
        &mut self,
        contract: &str,
        sub: SubMsg,
        depth: usize,
    ) -> Result<Option<Reply>> {
        ensure!(depth <= MAX_DEPTH, "reply exceeds contract call depth");
        let CosmosMsg::Wasm(WasmMsg::Execute {
            contract_addr,
            msg,
            funds,
        }) = sub.msg
        else {
            bail!("expected a Wasm execution");
        };
        let on_success = sub.reply_on == ReplyOn::Always;
        ensure!(
            !on_success || contract_addr == contract,
            "reply to a different contract unsupported"
        );

        // Erase the backend type at this boundary so every nested cache
        // has the same type. No prior writes or contract code are copied.
        let state = self.changes.overlay(self.store as &dyn OrderedStore);
        let mut writes = Changes::default();
        let mut activity = swaps::Activity::default();
        let mut child = Dispatch::new(
            &state,
            &mut writes,
            self.vm,
            self.index,
            self.header,
            &mut activity,
        );
        child.remaining = self.remaining;
        child.events = self.events.child(on_success)?;
        let outcome = child.execute(contract, &contract_addr, funds, &msg, depth);
        self.remaining = child.remaining;
        match outcome {
            Ok(data) => {
                let reply = if on_success {
                    Some(execute_reply(
                        sub.id,
                        sub.payload,
                        data,
                        child.events.finish(),
                    ))
                } else {
                    self.events.accept(child.events)?;
                    None
                };
                self.changes.extend(writes);
                self.touched.prices.extend(activity.prices);
                self.touched.swaps.extend(activity.swaps);
                Ok(reply)
            }
            Err(error) => {
                // Only explicit execution errors have the deterministic
                // wasmd text here. Never turn a VM or local failure into
                // a reply, or classify an unmodeled reply as a failed tx.
                let reason = error
                    .downcast_ref::<crate::wasm::ContractRejection>()
                    .and_then(crate::wasm::ContractRejection::execute_text)
                    .with_context(|| format!("unsupported contract error reply ({error:#})"))?;
                Ok(Some(Reply {
                    id: sub.id,
                    payload: sub.payload,
                    gas_used: 0,
                    result: SubMsgResult::Err(reason),
                }))
            }
        }
    }
}
