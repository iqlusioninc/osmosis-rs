//! Owner-signed v33 AllOf registrations. Authentication by an existing
//! delegated key is restricted to swaps in the selection path.

use super::*;
use serde_json::{Value, json};

pub(in crate::replay) const ADD: &str = "/osmosis.smartaccount.v1beta1.MsgAddAuthenticator";
const NEXT: &[u8] = b"[1]|";

#[derive(Clone, Message)]
struct Add {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(string, tag = "2")]
    kind: String,
    #[prost(bytes, tag = "3")]
    config: Vec<u8>,
}

pub(in crate::replay::tx) fn legacy(bytes: &[u8]) -> Result<Value> {
    let msg: Add = decode(bytes)?;
    Ok(json!({
        "type":"osmosis/smartaccount/add-authenticator",
        "value":{
            "authenticator_type":msg.kind,
            "data":Binary::from(msg.config),
            "sender":msg.sender,
        }
    }))
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    signer: &str,
    bytes: &[u8],
    vm: &mut Runtime<'_>,
    index: u32,
) -> Result<Changes> {
    let msg: Add = decode(bytes)?;
    ensure!(msg.sender == signer, "registration signer mismatch");
    require_active(store)?;
    let id = match store.get(STORE, NEXT)? {
        Some(bytes) => decode::<u64>(&bytes)?,
        None => 1,
    };
    validate_id(id)?;
    let next = id.checked_add(1).context("authenticator ID overflow")?;
    let record = Record {
        id,
        kind: msg.kind,
        config: msg.config,
    };
    let authority = parse(&record, Use::Register)?;
    let account_key = key(signer, id);
    ensure!(
        store.get(STORE, &account_key)?.is_none(),
        "authenticator ID already in use"
    );
    // The contract is the second AllOf child. The suffix gives its
    // zero-based position in the composite.
    let request = Sudo::OnAuthenticatorAdded {
        account: signer,
        authenticator_params: &authority.contract.params,
        authenticator_id: format!("{id}.1"),
    };
    let mut writes = call(
        &authority.contract.contract,
        vm,
        store,
        index,
        &serde_json::to_vec(&request)?,
    )
    .context("registering contract authenticator")?;
    writes.set(STORE, NEXT.to_vec(), next.encode_to_vec());
    writes.set(STORE, account_key, record.encode_to_vec());
    Ok(writes)
}
