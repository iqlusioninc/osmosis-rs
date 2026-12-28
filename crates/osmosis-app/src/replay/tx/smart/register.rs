//! Owner-signed v33 AllOf registration and removal. Authentication by an existing
//! delegated key is restricted to swaps in the selection path.

use super::*;
use serde_json::{Value, json};

pub(in crate::replay) const ADD: &str = "/osmosis.smartaccount.v1beta1.MsgAddAuthenticator";
pub(in crate::replay) const REMOVE: &str = "/osmosis.smartaccount.v1beta1.MsgRemoveAuthenticator";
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

#[derive(Clone, Message)]
struct Remove {
    #[prost(string, tag = "1")]
    sender: String,
    #[prost(uint64, tag = "2")]
    id: u64,
}

enum Change {
    Add(Add),
    Remove(Remove),
}

impl Change {
    fn decode(message: &Any) -> Result<Self> {
        match message.type_url.as_str() {
            ADD => Ok(Self::Add(decode(&message.value)?)),
            REMOVE => Ok(Self::Remove(decode(&message.value)?)),
            _ => bail!("unsupported authenticator change"),
        }
    }

    // Removal uses the exact configuration stored under this signer's
    // identifier. Only additions read or advance the global sequence.
    fn record(self, store: &impl Store, signer: &str) -> Result<(Record, Option<u64>)> {
        match self {
            Self::Add(msg) => {
                ensure!(msg.sender == signer, "registration signer mismatch");
                let id = match store.get(STORE, NEXT)? {
                    Some(bytes) => decode::<u64>(&bytes)?,
                    None => 1,
                };
                validate_id(id)?;
                let next = id.checked_add(1).context("authenticator ID overflow")?;
                ensure!(
                    store.get(STORE, &key(signer, id))?.is_none(),
                    "authenticator ID already in use"
                );
                Ok((
                    Record {
                        id,
                        kind: msg.kind,
                        config: msg.config,
                    },
                    Some(next),
                ))
            }
            Self::Remove(msg) => {
                ensure!(msg.sender == signer, "removal signer mismatch");
                validate_id(msg.id)?;
                let record: Record = decode(&read(store, STORE, &key(signer, msg.id))?)?;
                ensure!(record.id == msg.id, "authenticator ID mismatch");
                Ok((record, None))
            }
        }
    }
}

pub(in crate::replay::tx) fn legacy(message: &Any) -> Result<Value> {
    match Change::decode(message)? {
        Change::Add(msg) => Ok(json!({
            "type":"osmosis/smartaccount/add-authenticator",
            "value":{
                "authenticator_type":msg.kind,
                "data":Binary::from(msg.config),
                "sender":msg.sender,
            }
        })),
        Change::Remove(msg) => {
            validate_id(msg.id)?;
            Ok(json!({
                "type":"osmosis/smartaccount/remove-authenticator",
                "value":{"id":msg.id.to_string(),"sender":msg.sender},
            }))
        }
    }
}

pub(in crate::replay) fn apply(
    store: &impl OrderedStore,
    signer: &str,
    message: &Any,
    vm: &mut Runtime<'_>,
    index: u32,
) -> Result<Changes> {
    require_active(store)?;
    let (record, next) = Change::decode(message)?.record(store, signer)?;
    let authority = parse(&record, Use::Manage)?;
    // The contract is the second AllOf child. The suffix gives its
    // zero-based position in the composite.
    let registration = Registration {
        account: signer,
        authenticator_params: &authority.contract.params,
        authenticator_id: format!("{}.1", record.id),
    };
    let request = if next.is_some() {
        Sudo::OnAuthenticatorAdded(registration)
    } else {
        Sudo::OnAuthenticatorRemoved(registration)
    };
    // The contract may veto removal. Leave the record in place until
    // the hook succeeds and merge its writes into this message only.
    let mut writes = call(
        &authority.contract.contract,
        vm,
        store,
        index,
        &serde_json::to_vec(&request)?,
    )
    .context("updating contract authenticator")?;
    let account_key = key(signer, record.id);
    if let Some(next) = next {
        writes.set(STORE, NEXT.to_vec(), next.encode_to_vec());
        writes.set(STORE, account_key, record.encode_to_vec());
    } else {
        writes.remove(STORE, account_key);
    }
    Ok(writes)
}
