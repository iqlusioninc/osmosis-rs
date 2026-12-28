//! Manage a v33 AllOf or use it for one direct, self-paying swap.
//! All three children must be understood before a contract can run.

pub(in crate::replay) mod register;

use anyhow::{Context as _, Result, bail, ensure};
use cosmwasm_std::Binary;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use secp256k1::PublicKey;
use serde::{Deserialize, Serialize};

use super::{Account, Any, Body, Fee, amount, balances, decode, read};
use crate::replay::swaps;
use crate::wasm::Runtime;

const STORE: &str = "smartaccount";
const EXTENSION: &str = "/osmosis.smartaccount.v1beta1.TxExtension";

#[derive(Clone, Message)]
struct Selection {
    #[prost(uint64, repeated, tag = "1")]
    ids: Vec<u64>,
}

#[derive(Clone, Message)]
struct Record {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(string, tag = "2")]
    kind: String,
    #[prost(bytes, tag = "3")]
    config: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Child {
    #[serde(rename = "type")]
    kind: String,
    config: Binary,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Contract {
    contract: String,
    params: Binary,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    #[serde(rename = "@type")]
    url: String,
}

// The Go keeper uses fmt.Sprint on a byte slice before joining the fields.
fn key(owner: &str, id: u64) -> Vec<u8> {
    format!("[2]|{owner}|{id}|").into_bytes()
}

#[derive(Clone, Copy)]
enum Use<'a> {
    Manage,
    Authorize(&'a Any),
}

fn allowed(config: &[u8], purpose: Use<'_>) -> Result<()> {
    let children: Vec<Child> = serde_json::from_slice(config)?;
    ensure!(
        (2..=32).contains(&children.len()),
        "unsupported filter count"
    );
    let mut found = false;
    for child in children {
        ensure!(child.kind == "MessageFilter", "unsupported AnyOf child");
        // A field predicate must never be reduced to its type URL.
        let filter: Filter = serde_json::from_slice(&child.config)?;
        if let Use::Authorize(msg) = purpose {
            found |= filter.url == msg.type_url;
        }
    }
    if let Use::Authorize(_) = purpose {
        ensure!(found, "message excluded by smart account");
    }
    Ok(())
}

pub(super) struct Authority {
    pub(super) key: PublicKey,
    contract: Contract,
    id: u64,
}

pub(super) fn select(
    store: &impl Store,
    body: &Body,
    account: &Account,
) -> Result<Option<Authority>> {
    if body.extensions.is_empty() {
        return Ok(None);
    }
    let ([option], [msg]) = (body.extensions.as_slice(), body.messages.as_slice()) else {
        bail!("expected one extension and one smart account message");
    };
    ensure!(
        option.type_url == EXTENSION,
        "unsupported transaction extension"
    );
    let selection: Selection = decode(&option.value)?;
    let &[id] = selection.ids.as_slice() else {
        bail!("expected one selected authenticator");
    };
    validate_id(id)?;
    ensure!(
        matches!(
            msg.type_url.as_str(),
            swaps::EXACT_IN | swaps::SPLIT_IN | swaps::EXACT_OUT | swaps::SPLIT_OUT
        ),
        "unsupported smart account message"
    );
    swaps::Trade::decode(&account.address, &msg.type_url, &msg.value)?;
    require_active(store)?;
    let raw = read(store, STORE, &key(&account.address, id))?;
    ensure!(raw.len() <= super::MAX_TX_BYTES, "oversized authenticator");
    let record: Record = decode(&raw)?;
    ensure!(record.id == id, "unexpected authenticator ID");
    parse(&record, Use::Authorize(msg)).map(Some)
}

fn require_active(store: &impl Store) -> Result<()> {
    ensure!(
        read(store, "params", b"smartaccount/IsSmartAccountActive")? == b"true",
        "smart accounts disabled"
    );
    Ok(())
}

fn validate_id(id: u64) -> Result<()> {
    ensure!(
        id > 0 && i64::try_from(id).is_ok(),
        "invalid authenticator ID"
    );
    Ok(())
}

fn parse(record: &Record, purpose: Use<'_>) -> Result<Authority> {
    ensure!(record.kind == "AllOf", "unexpected authenticator");
    let [signature, wasm, filters]: [Child; 3] = serde_json::from_slice(&record.config)?;
    ensure!(
        signature.kind == "SignatureVerification"
            && wasm.kind == "CosmwasmAuthenticatorV1"
            && filters.kind == "AnyOf",
        "unsupported authenticator composition"
    );
    allowed(&filters.config, purpose)?;
    let key = PublicKey::from_byte_array_compressed(signature.config.as_slice().try_into()?)?;
    let contract: Contract = serde_json::from_slice(&wasm.config)?;
    balances::address(&contract.contract)?;
    serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(&contract.params)?;
    Ok(Authority {
        key,
        contract,
        id: record.id,
    })
}

#[derive(Serialize)]
struct LocalAny<'a> {
    type_url: &'a str,
    value: Binary,
}

#[derive(Serialize)]
struct Request<'a> {
    authenticator_id: String,
    account: &'a str,
    fee_payer: &'a str,
    fee: [cosmwasm_std::Coin; 1],
    msg: LocalAny<'a>,
    msg_index: u64,
}

#[derive(Serialize)]
struct Hook<'a> {
    #[serde(flatten)]
    request: &'a Request<'a>,
    authenticator_params: &'a Binary,
}

#[derive(Serialize)]
struct SignMode<'a> {
    sign_mode_direct: Binary,
    sign_mode_textual: &'a str,
}

#[derive(Serialize)]
struct TxData<'a> {
    chain_id: &'a str,
    account_number: u64,
    sequence: u64,
    timeout_height: u64,
    msgs: [&'a LocalAny<'a>; 1],
    memo: &'a str,
}

#[derive(Serialize)]
struct SignatureData<'a> {
    signers: [&'a str; 1],
    signatures: [&'a Binary; 1],
}

#[derive(Serialize)]
struct Authentication<'a> {
    #[serde(flatten)]
    request: &'a Request<'a>,
    signature: &'a Binary,
    sign_mode_tx_data: SignMode<'a>,
    tx_data: TxData<'a>,
    signature_data: SignatureData<'a>,
    simulate: bool,
    authenticator_params: &'a Binary,
}

#[derive(Serialize)]
struct Registration<'a> {
    account: &'a str,
    authenticator_params: &'a Binary,
    authenticator_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Sudo<'a> {
    OnAuthenticatorAdded(Registration<'a>),
    OnAuthenticatorRemoved(Registration<'a>),
    Authenticate(Authentication<'a>),
    Track(Hook<'a>),
    ConfirmExecution(Hook<'a>),
}

pub(in crate::replay) struct Hooks {
    contract: String,
    authenticate: Vec<u8>,
    track: Vec<u8>,
    confirm: Vec<u8>,
}

impl Authority {
    pub(super) fn hooks(
        self,
        account: &Account,
        chain_id: &str,
        body: &Body,
        fee: &Fee,
        sign_bytes: Vec<u8>,
        signature: &[u8],
    ) -> Result<Hooks> {
        let [coin] = fee.amount.as_slice() else {
            bail!("expected one smart account fee");
        };
        ensure!(coin.denom == "uosmo", "unsupported smart account fee token");
        let amount: u128 = amount(&coin.amount)?.to_string().parse()?;
        ensure!(amount != 0, "nonpositive transaction fee");
        let owner = &account.address;
        let msg = &body.messages[0];
        let request = Request {
            authenticator_id: format!("{}.1", self.id),
            account: owner,
            fee_payer: owner,
            fee: [cosmwasm_std::Coin::new(amount, &coin.denom)],
            msg: LocalAny {
                type_url: &msg.type_url,
                value: Binary::from(&msg.value[..]),
            },
            msg_index: 0,
        };
        let signature = Binary::from(signature);
        let params = &self.contract.params;
        let authentication = Authentication {
            request: &request,
            signature: &signature,
            sign_mode_tx_data: SignMode {
                sign_mode_direct: Binary::from(sign_bytes),
                sign_mode_textual: "",
            },
            tx_data: TxData {
                chain_id,
                account_number: account.number,
                sequence: account.sequence,
                timeout_height: body.timeout(),
                msgs: [&request.msg],
                memo: body.memo(),
            },
            signature_data: SignatureData {
                signers: [owner],
                signatures: [&signature],
            },
            simulate: false,
            authenticator_params: params,
        };
        let hook = || Hook {
            request: &request,
            authenticator_params: params,
        };
        // Match encoding/json for user-controlled strings in the Go sudo message.
        let authenticate =
            super::amino::escape_html(serde_json::to_string(&Sudo::Authenticate(authentication))?)
                .into_bytes();
        Ok(Hooks {
            contract: self.contract.contract,
            authenticate,
            track: serde_json::to_vec(&Sudo::Track(hook()))?,
            confirm: serde_json::to_vec(&Sudo::ConfirmExecution(hook()))?,
        })
    }
}

fn call(
    contract: &str,
    vm: &mut Runtime<'_>,
    store: &impl OrderedStore,
    index: u32,
    bytes: &[u8],
) -> Result<Changes> {
    let (writes, response) = vm.dispatch(store, index, contract, None, bytes)?;
    ensure!(
        response.messages.is_empty(),
        "unsupported authenticator submessage"
    );
    Ok(writes)
}

impl Hooks {
    pub(super) fn authenticate(
        &self,
        vm: &mut Runtime<'_>,
        store: &impl OrderedStore,
        index: u32,
    ) -> Result<()> {
        // v33 discards the authentication cache even on success.
        call(&self.contract, vm, store, index, &self.authenticate)
            .context("authenticator check")?;
        Ok(())
    }

    pub(super) fn track(
        &self,
        vm: &mut Runtime<'_>,
        store: &impl OrderedStore,
        index: u32,
    ) -> Result<Changes> {
        call(&self.contract, vm, store, index, &self.track).context("authenticator tracking")
    }

    pub(in crate::replay) fn confirm(
        &self,
        vm: &mut Runtime<'_>,
        store: &impl OrderedStore,
        index: u32,
    ) -> Result<Changes> {
        call(&self.contract, vm, store, index, &self.confirm).context("authenticator confirmation")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unrecognized_predicate_or_child_cannot_be_ignored() -> Result<()> {
        let msg = Any {
            type_url: swaps::EXACT_IN.to_owned(),
            value: Vec::new(),
        };
        let filter = |value: serde_json::Value| {
            serde_json::json!({
                "type": "MessageFilter", "config": Binary::from(value.to_string().as_bytes())
            })
        };
        let matching = filter(serde_json::json!({"@type": swaps::EXACT_IN}));
        let other = filter(serde_json::json!({"@type": swaps::EXACT_OUT}));
        let conditional =
            filter(serde_json::json!({"@type": swaps::EXACT_IN, "sender": "restricted"}));
        let unknown = serde_json::json!({"type":"AnotherAuthenticator", "config": ""});
        allowed(
            &serde_json::to_vec(&[&other, &matching])?,
            Use::Authorize(&msg),
        )?;
        allowed(&serde_json::to_vec(&[&other, &other])?, Use::Manage)?;
        assert!(
            allowed(
                &serde_json::to_vec(&[&matching, &conditional])?,
                Use::Manage
            )
            .is_err()
        );
        assert!(allowed(&serde_json::to_vec(&[&matching, &unknown])?, Use::Manage).is_err());
        for filters in [
            [&other, &other],
            [&conditional, &other],
            [&matching, &unknown],
            [&matching, &conditional],
        ] {
            assert!(allowed(&serde_json::to_vec(&filters)?, Use::Authorize(&msg)).is_err());
        }
        Ok(())
    }
}
