//! A Wasm submessage that can trigger a reply has its own cache.
//! Work spent in that cache still counts against the transaction limits.

use super::*;
use cosmos_sdk_wasmd::submessage::{Action, ReplyOn as Policy};
use cosmwasm_std::{Reply, SubMsg, SubMsgResult, WasmMsg};

impl<S: OrderedStore> Dispatch<'_, '_, S> {
    pub(super) fn execute_with_reply(
        &mut self,
        contract: &str,
        sub: SubMsg<crate::wasm::RawCustom>,
        depth: usize,
        policy: Policy,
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
        let on_success = policy.on_success();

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
        if !policy.on_error() {
            child.pool_meter = self.pool_meter.take();
        }
        child.events = self.events.child(on_success);
        let outcome = child.execute(contract, &contract_addr, funds, &msg, depth);
        self.remaining = child.remaining;
        let events = child.events;
        let action = policy.after(outcome);
        let reply_events = if action.commits() {
            self.changes.extend(writes);
            self.touched.prices.extend(activity.prices);
            self.touched.swaps.extend(activity.swaps);
            self.events.commit(events, on_success)
        } else {
            Vec::new()
        };
        match action {
            Action::Abort(error) => Err(error),
            Action::Continue => Ok(None),
            Action::Reply(Ok(data)) => {
                Ok(Some(execute_reply(sub.id, sub.payload, data, reply_events)))
            }
            Action::Reply(Err(error)) => {
                // VM and host failures cannot be turned into a contract
                // reply, or treated as an unhandled transaction error.
                let reason = if error.is::<super::events::InvalidEvent>() {
                    use cosmos_sdk_wasmd::{errors, submessage::ReplyError};
                    ReplyError::Redacted {
                        codespace: errors::CODESPACE,
                        code: errors::INVALID_EVENT,
                    }
                    .into_text()
                } else {
                    error
                        .downcast_ref::<crate::wasm::ContractRejection>()
                        .and_then(crate::wasm::ContractRejection::reply_text)
                        .with_context(|| format!("unsupported contract error reply ({error:#})"))?
                };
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
