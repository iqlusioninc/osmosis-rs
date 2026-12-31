//! A bounded subset of direct and legacy Amino Cosmos SDK transactions.

pub(super) mod amino;
mod auction;
mod basic;
pub(super) mod grant;
mod vesting;
pub(super) use vesting::{track_delegation, track_undelegation};
#[cfg(feature = "wasm-runtime")]
pub(super) mod smart;
#[cfg(all(test, feature = "wasm-runtime"))]
mod smart_tests;

pub(super) use auction::BID;

pub(super) const MAX_TX_BYTES: usize = 128 * 1024;
pub(super) const MAX_MESSAGES: usize = 8;
const MAX_BANK_SENDS: usize = 32;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::auth::v1beta1::{BaseAccount as Account, ModuleAccount};
use cosmos_sdk_store::{auth, wasmd};
use cosmos_sdk_types::tx::{Phase, Rules};
use ctypes::Header;
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;
use ripemd::Ripemd160;
use secp256k1::{PublicKey, Secp256k1, ecdsa::Signature};
use sha2::{Digest as _, Sha256};

use super::{Any, Coin, amount, balances, decode, read};

const BASE_ACCOUNT: &str = "/cosmos.auth.v1beta1.BaseAccount";
const SECP256K1: &str = "/cosmos.crypto.secp256k1.PubKey";
// ModeInfo.single.mode = SIGN_MODE_DIRECT
const DIRECT: &[u8] = &[0x0a, 2, 8, 1];
const LEGACY_AMINO_JSON: &[u8] = &[0x0a, 2, 8, 127];

#[derive(Clone, Message)]
struct Raw {
    #[prost(bytes, tag = "1")]
    body: Vec<u8>,
    #[prost(bytes, tag = "2")]
    auth: Vec<u8>,
    #[prost(bytes, repeated, tag = "3")]
    signatures: Vec<Vec<u8>>,
}

#[derive(Clone, Message)]
struct Body {
    #[prost(message, repeated, tag = "1")]
    messages: Vec<Any>,
    // TxRaw signs the original body bytes. Record presence so the strict
    // wire round trip also accepts an explicit empty memo or zero timeout.
    // The SDK reads their default values when the fields are absent.
    #[prost(string, optional, tag = "2")]
    memo: Option<String>,
    #[prost(uint64, optional, tag = "3")]
    timeout: Option<u64>,
    #[cfg(feature = "wasm-runtime")]
    #[prost(message, repeated, tag = "2047")]
    extensions: Vec<Any>,
}

#[derive(Clone, Message)]
struct Auth {
    #[prost(message, repeated, tag = "1")]
    signers: Vec<Signer>,
    #[prost(message, optional, tag = "2")]
    fee: Option<Fee>,
}

#[derive(Clone, Message)]
struct Signer {
    #[prost(message, optional, tag = "1")]
    public_key: Option<celestia_proto::Any>,
    #[prost(bytes, tag = "2")]
    mode: Vec<u8>,
    #[prost(uint64, tag = "3")]
    sequence: u64,
}

#[derive(Clone, Message)]
struct Fee {
    #[prost(message, repeated, tag = "1")]
    amount: Vec<Coin>,
    #[prost(uint64, tag = "2")]
    gas_limit: u64,
    #[prost(string, tag = "3")]
    payer: String,
}

// x/txfees v33 registers each alternative fee token under its denomination.
// Ante quotes the registered pool, then transfers the original fee coin.
#[derive(Clone, Message)]
struct FeeToken {
    #[prost(string, tag = "1")]
    denom: String,
    #[prost(uint64, tag = "2")]
    pool: u64,
}

pub(super) fn fee_token_key(denom: &str) -> Vec<u8> {
    [b"fee_tokens".as_slice(), denom.as_bytes()].concat()
}

fn fee_pool(store: &impl Store, denom: &str) -> Result<Option<u64>> {
    if denom == "uosmo" {
        return Ok(None);
    }
    crate::fees::validate_denom(denom)?;
    ensure!(
        read(store, "txfees", b"base_denom")? == b"uosmo",
        "unsupported base fee token"
    );
    let key = fee_token_key(denom);
    let token: FeeToken = decode(&read(store, "txfees", &key)?)?;
    ensure!(
        token.denom == denom && token.pool > 0,
        "invalid registered fee token"
    );
    Ok(Some(token.pool))
}

// Resolve the registered token once, before invoking an authenticator.
// The hook and the subsequent bank debit use the same checked payment.
pub(super) struct FeePayment<'a> {
    pub(super) pool: Option<u64>,
    pub(super) denom: &'a str,
    amount: cosmos_sdk_math::Int,
}

impl FeePayment<'_> {
    pub(super) fn collector(&self) -> &'static str {
        if self.pool.is_some() {
            "non_native_fee_collector"
        } else {
            "fee_collector"
        }
    }
}

impl Fee {
    fn payment(&self, store: &impl Store) -> Result<Option<FeePayment<'_>>> {
        ensure!(self.amount.len() <= 1, "multiple fee tokens unsupported");
        let Some(coin) = self.amount.first() else {
            return Ok(None);
        };
        let pool = fee_pool(store, &coin.denom)?;
        let value = amount(&coin.amount)?;
        ensure!(value.is_positive(), "nonpositive transaction fee");
        Ok(Some(FeePayment {
            pool,
            denom: &coin.denom,
            amount: value,
        }))
    }
}

pub(super) struct Authenticated {
    pub sender: String,
    pub address: Vec<u8>,
    pub messages: Vec<Any>,
    pub gas_wanted: i64,
}

fn base_account(store: &impl Store, address: &[u8]) -> Result<Account> {
    decode_account(address, &read(store, "acc", &auth::account_key(address))?)
}

fn decode_account(address: &[u8], raw: &[u8]) -> Result<Account> {
    decode_base(address, &decode(raw)?)
}

fn decode_base(address: &[u8], wrapper: &Any) -> Result<Account> {
    ensure!(wrapper.type_url == BASE_ACCOUNT, "expected base account");
    let account: Account = decode(&wrapper.value)?;
    ensure!(
        balances::address(&account.address)? == address,
        "account address mismatch"
    );
    Ok(account)
}

pub(super) fn existing_recipient(store: &impl Store, address: &[u8]) -> Result<()> {
    base_account(store, address).map(|_| ())
}

fn wrap_account(account: &Account) -> Any {
    Any {
        type_url: BASE_ACCOUNT.to_owned(),
        value: account.encode_to_vec(),
    }
}

fn store_account(
    store: &impl Store,
    changes: &mut Changes,
    address: &[u8],
    number: u64,
    wrapper: &Any,
    previous: Option<u64>,
) -> Result<()> {
    // The caller has read the previous account or established its absence.
    // An unchanged index still receives a new IAVL version on every write.
    let writes = auth::account_writes::<anyhow::Error>(
        crate::SDK_VERSION,
        address.to_vec(),
        number,
        wrapper.encode_to_vec(),
        |_| Ok(previous),
    )?;
    for write in writes {
        match write {
            auth::Write::Remove(key) => changes.remove("acc", key),
            auth::Write::Set(key, value) => changes.set("acc", key, value),
            auth::Write::Insert(key, value) => {
                ensure!(
                    changes.get(store, "acc", &key)?.is_none(),
                    "account number already allocated"
                );
                changes.set("acc", key, value);
            }
        }
    }
    Ok(())
}

pub(super) fn allocate(
    lookup: impl FnMut(&[u8]) -> Result<Option<Vec<u8>>>,
) -> Result<auth::Allocation> {
    auth::next_account_number(crate::SDK_VERSION, lookup).map_err(|error| match error {
        auth::SequenceError::Read(err) => err,
        auth::SequenceError::InvalidNumber => anyhow::anyhow!("invalid account number counter"),
        auth::SequenceError::Legacy(err) => err.into(),
    })
}

/// The SDK checks the recipient after crediting it. A multi-send can
/// repeat an output or allocate several consecutive account numbers.
pub(super) fn ensure_recipient(
    store: &impl Store,
    changes: &mut Changes,
    address: &[u8],
) -> Result<()> {
    if let Some(raw) = changes.get(store, "acc", &auth::account_key(address))? {
        let wrapper: Any = decode(&raw)?;
        if wrapper.type_url == "/cosmos.auth.v1beta1.ModuleAccount" {
            return super::send::module_recipient(address, &wrapper.value);
        }
        if wrapper.type_url != BASE_ACCOUNT {
            // An incoming transfer does not change the grant or authorize spending.
            return crate::vesting::Account::decode(&wrapper.type_url, &wrapper.value, address)
                .map(|_| ());
        }
        return decode_base(address, &wrapper).map(|_| ());
    }
    let allocation = allocate(|key| changes.get(store, "acc", key))?;
    let account = new_base_account(address, allocation.number)?;
    store_new_account(store, changes, address, allocation, &wrap_account(&account))
}

pub(super) fn create_module_account(
    store: &impl Store,
    changes: &mut Changes,
    address: &[u8],
    name: &str,
    permissions: &[&str],
) -> Result<()> {
    let allocation = allocate(|key| changes.get(store, "acc", key))?;
    let account = ModuleAccount {
        base_account: Some(new_base_account(address, allocation.number)?),
        name: name.to_owned(),
        permissions: permissions
            .iter()
            .map(|permission| (*permission).to_owned())
            .collect(),
    };
    let wrapper = Any {
        type_url: "/cosmos.auth.v1beta1.ModuleAccount".into(),
        value: account.encode_to_vec(),
    };
    store_new_account(store, changes, address, allocation, &wrapper)
}

fn new_base_account(address: &[u8], account_number: u64) -> Result<Account> {
    use bech32::{ToBase32, Variant};

    // The supported mainnet subset stops before reusing account numbers.
    ensure!(account_number != u64::MAX, "account number overflow");
    Ok(Account {
        address: bech32::encode("osmo", address.to_base32(), Variant::Bech32)?,
        account_number,
        ..Default::default()
    })
}

fn store_new_account(
    store: &impl Store,
    changes: &mut Changes,
    address: &[u8],
    allocation: auth::Allocation,
    wrapper: &Any,
) -> Result<()> {
    let mut staged = Changes::default();
    staged.set("acc", allocation.key.to_vec(), allocation.value);
    store_account(
        &changes.overlay(store),
        &mut staged,
        address,
        allocation.number,
        wrapper,
        None,
    )?;
    changes.extend(staged);
    Ok(())
}

pub(super) struct Admission {
    pub tx: Authenticated,
    // An empty vesting lock still requires tracking new delegations.
    pub locked: Option<cosmos_sdk_coins::vesting::Amounts>,
    pub gas: Option<super::meter::Meter>,
    #[cfg(feature = "wasm-runtime")]
    pub hooks: Option<smart::Hooks>,
}

pub(super) fn authenticate_at(
    store: &impl OrderedStore,
    block: &ctypes::Block,
    index: usize,
    changes: &mut Changes,
    #[cfg(feature = "wasm-runtime")] vm: Option<&mut crate::wasm::Runtime<'_>>,
) -> Result<Admission> {
    let raw = block.data.txs.get(index).context("missing transaction")?;
    let mut staged = Changes::default();
    let admission = admit(
        store,
        &block.header,
        &raw.0,
        u32::try_from(index)?,
        &mut staged,
        #[cfg(feature = "wasm-runtime")]
        vm,
    )?;
    auction::apply(store, block, index, &admission.tx, &mut staged)?;
    changes.extend(staged);
    Ok(admission)
}

#[cfg(test)]
pub(super) fn authenticate(
    store: &impl OrderedStore,
    header: &Header,
    bytes: &[u8],
    count: u32,
    changes: &mut Changes,
) -> Result<Authenticated> {
    let mut staged = Changes::default();
    let admission = admit(
        store,
        header,
        bytes,
        count.checked_sub(1).context("invalid transaction count")?,
        &mut staged,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?;
    changes.extend(staged);
    Ok(admission.tx)
}

// Inspecting the signer for an auction never substitutes for ordinary
// admission. Each transaction still verifies its signature and sequence.
struct Envelope {
    raw: Raw,
    body: Body,
    public: celestia_proto::Any,
    pubkey: PublicKey,
    address: Vec<u8>,
    sequence: u64,
    mode: Vec<u8>,
    fee: Option<Fee>,
}

// These limits bound replay work locally. A block can include longer
// batches of plain payments than the general path handles.
fn check_message_count(messages: &[Any]) -> Result<()> {
    ensure!(!messages.is_empty(), "empty transaction");
    if messages.len() > MAX_MESSAGES {
        ensure!(
            messages.len() <= MAX_BANK_SENDS
                && messages
                    .iter()
                    .all(|msg| msg.type_url == super::send::MSG_SEND),
            "transaction outside replay message limit"
        );
    }
    Ok(())
}

fn envelope(bytes: &[u8], height: i64) -> Result<Envelope> {
    ensure!(
        bytes.len() <= MAX_TX_BYTES,
        "transaction outside replay size limit"
    );
    let raw: Raw = decode(bytes)?;
    // Use a filtered view for the application decoder only. Sign bytes
    // and transaction-size gas both cover the original, complete body.
    let mut unknown = cosmos_sdk_signing::body::UnknownFields::new(true);
    let fields = unknown.body_fields(crate::SDK_VERSION, &raw.body)?;
    let body: Body = decode(&fields)?;
    let auth: Auth = decode(&raw.auth)?;
    check_message_count(&body.messages)?;
    for message in &body.messages {
        if super::registration::supports(&message.type_url) {
            super::registration::validate(message)?;
        }
    }
    Rules::for_sdk(crate::SDK_VERSION)
        .check_height(Phase::Deliver, height, body.timeout())
        .context("transaction expired")?;
    let [signer]: [Signer; 1] = auth
        .signers
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected one signer and signature"))?;
    ensure!(
        raw.signatures.len() == 1,
        "expected one signer and signature"
    );
    ensure!(
        !unknown.seen() || signer.mode == DIRECT,
        "unknown noncritical body data requires direct signing"
    );
    let public = signer.public_key.context("missing signer key")?;
    ensure!(public.type_url == SECP256K1, "unsupported public key");
    let key: Vec<u8> = decode(&public.value)?;
    let pubkey = PublicKey::from_byte_array_compressed(key.as_slice().try_into()?)?;
    let address = Ripemd160::digest(Sha256::digest(&key)).to_vec();
    for message in &body.messages {
        super::registration::supply::check_signer(message, &address)?;
    }
    Ok(Envelope {
        raw,
        body,
        public,
        pubkey,
        address,
        sequence: signer.sequence,
        mode: signer.mode,
        fee: auth.fee,
    })
}

#[cfg(feature = "localnet")]
pub(super) fn check_localnet(
    #[cfg(feature = "wasm-runtime")] store: &impl Store,
    bytes: &[u8],
    height: i64,
) -> Result<()> {
    let envelope = envelope(bytes, height)?;
    ensure!(envelope.mode == DIRECT, "localnet requires direct signing");
    #[cfg(feature = "wasm-runtime")]
    ensure!(
        envelope.body.extensions.is_empty(),
        "unsupported localnet extension"
    );
    let [message] = envelope.body.messages.as_slice() else {
        anyhow::bail!("localnet requires a single message");
    };
    check_localnet_message(
        #[cfg(feature = "wasm-runtime")]
        store,
        message,
    )?;
    let fee = envelope.fee.context("missing fee")?;
    ensure!(
        matches!(fee.amount.as_slice(), [coin] if coin.denom == "uosmo"),
        "localnet requires a native fee"
    );
    ensure!(fee.gas_limit > 0, "missing gas limit");
    Ok(())
}

#[cfg(feature = "localnet")]
fn check_localnet_message(
    #[cfg(feature = "wasm-runtime")] store: &impl Store,
    message: &Any,
) -> Result<()> {
    use celestia_proto::cosmos::staking::v1beta1::MsgDelegate;

    use super::registration::{CREATE, authority, supply};
    use super::send;
    use super::staking::delegate::DELEGATE;

    match message.type_url.as_str() {
        send::MSG_SEND => {
            let send: send::Send = decode(&message.value)?;
            ensure!(
                matches!(send.coins.as_slice(), [coin] if coin.denom == "uosmo"),
                "localnet requires a native bank send"
            );
        }
        DELEGATE => {
            let delegate: MsgDelegate = decode(&message.value)?;
            let coin = delegate
                .amount
                .context("missing localnet delegation amount")?;
            ensure!(
                coin.denom == "uosmo",
                "localnet requires a native delegation"
            );
            ensure!(
                amount(coin.amount.as_bytes())?.is_positive(),
                "nonpositive delegation"
            );
        }
        CREATE | authority::CHANGE | authority::SET | supply::MINT | supply::BURN => {}
        #[cfg(feature = "wasm-runtime")]
        super::swaps::EXACT_IN => check_localnet_swap(store, &decode(&message.value)?)?,
        url => anyhow::bail!("unsupported localnet message {url}"),
    }
    Ok(())
}

#[cfg(all(feature = "localnet", feature = "wasm-runtime"))]
fn check_localnet_swap(store: &impl Store, swap: &super::swaps::ExactIn) -> Result<()> {
    use std::collections::BTreeSet;

    use crate::{fees::validate_denom, pools};

    ensure!(
        (1..=pools::MAX_HOPS).contains(&swap.routes.len()),
        "invalid localnet swap route length"
    );
    validate_denom(&swap.token_in.denom)?;
    ensure!(
        amount(&swap.token_in.amount)?.is_positive(),
        "nonpositive swap input"
    );
    ensure!(
        amount(&swap.minimum_output)?.is_positive(),
        "nonpositive swap minimum"
    );
    let mut pool_ids = BTreeSet::new();
    let mut input = swap.token_in.denom.as_str();
    for hop in &swap.routes {
        ensure!(
            hop.pool_id > 0 && pool_ids.insert(hop.pool_id),
            "invalid localnet swap pool ID"
        );
        validate_denom(&hop.denom)?;
        ensure!(input != hop.denom, "swap must change denominations");
        ensure!(
            pools::protocol_type(store, hop.pool_id)? == 2,
            "localnet swap requires native concentrated pools"
        );
        input = &hop.denom;
    }
    Ok(())
}

fn admit(
    store: &impl OrderedStore,
    header: &Header,
    bytes: &[u8],
    index: u32,
    changes: &mut Changes,
    #[cfg(feature = "wasm-runtime")] mut vm: Option<&mut crate::wasm::Runtime<'_>>,
) -> Result<Admission> {
    let Envelope {
        raw,
        body,
        public,
        pubkey,
        address,
        sequence,
        mode,
        fee,
    } = envelope(bytes, header.height)?;
    let rules = Rules::for_sdk(crate::SDK_VERSION);
    let mut memo_params = None;
    if let Some(err) = rules.memo_excess(body.memo().len(), || -> Result<_> {
        let raw = read(store, "acc", auth::PARAMS)?;
        let params: celestia_proto::cosmos::auth::v1beta1::Params = decode(&raw)?;
        memo_params = Some(raw);
        Ok(params.max_memo_characters)
    })? {
        return Err(err.into());
    }
    let vesting::Payer {
        mut account,
        locked,
        grant,
    } = vesting::Payer::load(store, &address, &body, header.time.seconds)?;
    ensure!(account.sequence == sequence, "account sequence mismatch");
    #[cfg(feature = "wasm-runtime")]
    let selected = smart::select(store, &body, &account)?;
    #[cfg(feature = "wasm-runtime")]
    let pubkey = if let Some(authority) = &selected {
        ensure!(mode == DIRECT, "smart account requires direct signing");
        ensure!(
            account.pub_key.is_some(),
            "smart account requires an existing key"
        );
        authority.key
    } else {
        pubkey
    };
    let had_key = account.pub_key.is_some();
    if let Some(existing) = &account.pub_key {
        ensure!(existing == &public, "account key mismatch");
    } else {
        account.pub_key = Some(public);
    }
    let fee = fee.context("missing fee")?;
    fee.validate(&address, raw.signatures.len())?;
    let (sign_bytes, invalid) = match mode.as_slice() {
        DIRECT => (
            cosmos_sdk_signing::Direct {
                body: &raw.body,
                chain_id: header.chain_id.as_bytes(),
                account_number: account.account_number,
            }
            .encode(&raw.auth),
            "invalid direct signature",
        ),
        LEGACY_AMINO_JSON => (
            amino::sign_bytes(
                &header.chain_id,
                account.account_number,
                account.sequence,
                &body,
                &fee,
            )?,
            "invalid legacy Amino signature",
        ),
        _ => anyhow::bail!("unsupported sign mode"),
    };
    let digest = Sha256::digest(&sign_bytes);
    let sig = Signature::from_compact(&raw.signatures[0])?;
    Secp256k1::verification_only()
        .verify_ecdsa(
            secp256k1::Message::from_digest(digest.into()),
            &sig,
            &pubkey,
        )
        .context(invalid)?;

    super::restrictions::check_signer(header, &address)?;
    let payment = fee.payment(store)?;
    // The Wasm keeper counts delivered transactions per height even if the
    // tx has no contract messages.
    changes.set(
        wasmd::STORE,
        wasmd::TX_COUNTER.to_vec(),
        wasmd::encode_count(
            header.height,
            index.checked_add(1).context("transaction count overflow")?,
        ),
    );
    #[cfg(feature = "wasm-runtime")]
    let hooks = selected
        .map(|authority| {
            authority.hooks(
                &account,
                &header.chain_id,
                &body,
                payment.as_ref().context("expected one smart account fee")?,
                sign_bytes,
                &raw.signatures[0],
            )
        })
        .transpose()?;
    #[cfg(feature = "wasm-runtime")]
    if let Some(hooks) = &hooks {
        hooks.authenticate(
            vm.as_deref_mut()
                .context("smart account requires a Wasm runtime")?,
            &changes.overlay(store),
            index,
        )?;
    }
    if let Some(payment) = &payment {
        balances::transfer_unlocked(
            store,
            changes,
            &address,
            &balances::module(payment.collector()),
            payment.denom,
            &payment.amount,
            &locked,
        )?;
    }
    #[cfg(feature = "wasm-runtime")]
    if let Some(hooks) = &hooks {
        let tracked = hooks.track(
            vm.as_deref_mut()
                .context("smart account requires a Wasm runtime")?,
            &changes.overlay(store),
            index,
        )?;
        changes.extend(tracked);
    }
    // Both classic modes use the same size and signature decorators.
    // An authenticator handles its own gas and post-handler charges.
    // Localnet exact-input routes are prevalidated against the native
    // concentrated keeper, so execution has the meter without a runtime.
    #[cfg(all(feature = "wasm-runtime", feature = "localnet"))]
    let native_local_input = header.chain_id == crate::execution::CHAIN_ID
        && matches!(body.messages.as_slice(), [msg] if msg.type_url == super::swaps::EXACT_IN);
    #[cfg(all(feature = "wasm-runtime", not(feature = "localnet")))]
    let native_local_input = false;
    let metered = match payment.as_ref() {
        #[cfg(feature = "wasm-runtime")]
        _ if hooks.is_some() => None,
        // Authentication without a Wasm runtime cannot execute pool
        // contracts and should not require their route proofs.
        #[cfg(feature = "wasm-runtime")]
        _ if vm.is_none()
            && !native_local_input
            && matches!(body.messages.as_slice(),[msg] if matches!(msg.type_url.as_str(),super::contracts::EXEC | super::swaps::EXACT_IN | super::swaps::GAMM_EXACT_IN)) =>
        {
            None
        }
        Some(fee) if super::meter::covers(store, fee, &body.messages, had_key)? => Some(fee),
        _ => None,
    };
    // SetPubKey writes the first key before IncrementSequence overwrites
    // the same account. Only the gas calculation needs the first encoding.
    let first_key = (metered.is_some() && !had_key)
        .then(|| vesting::wrap(grant.clone(), &account).encode_to_vec());
    account.sequence = account
        .sequence
        .checked_add(1)
        .context("sequence overflow")?;
    let locked = grant.is_some().then_some(locked);
    let wrapper = vesting::wrap(grant, &account);
    store_account(
        store,
        changes,
        &address,
        account.account_number,
        &wrapper,
        Some(account.account_number),
    )?;
    let tx = Authenticated {
        sender: account.address,
        address,
        messages: body.messages,
        gas_wanted: i64::try_from(fee.gas_limit)?,
    };
    let gas = metered
        .map(|fee| {
            super::meter::Meter::ante(
                store,
                changes,
                &tx,
                super::meter::Ante {
                    fee,
                    number: account.account_number,
                    size: bytes.len(),
                    memo_params,
                    first_key,
                },
            )
        })
        .transpose()?;
    Ok(Admission {
        tx,
        locked,
        gas,
        #[cfg(feature = "wasm-runtime")]
        hooks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_message_bounds_only_expand_for_plain_bank_sends() -> Result<()> {
        let msg = Any {
            type_url: crate::replay::send::MSG_SEND.into(),
            value: Vec::new(),
        };
        let mut batch = vec![msg; MAX_BANK_SENDS + 1];
        assert!(check_message_count(&[]).is_err());
        check_message_count(&batch[..MAX_BANK_SENDS])?;
        assert!(check_message_count(&batch).is_err());
        batch[MAX_MESSAGES].type_url = crate::replay::gamm::JOIN.into();
        check_message_count(&batch[..MAX_MESSAGES])?;
        assert!(check_message_count(&batch[..=MAX_MESSAGES]).is_err());
        batch[0].type_url = crate::replay::gamm::EXIT.into();
        check_message_count(&batch[..MAX_MESSAGES])
    }

    #[test]
    fn explicit_body_defaults_keep_their_wire_presence() -> Result<()> {
        for wire in [
            b"".as_slice(),
            b"\x12\x00",
            b"\x18\x00",
            b"\x12\x00\x18\x00",
        ] {
            let body: super::Body = crate::codec::decode(wire)?;
            assert_eq!(body.memo(), "");
            assert_eq!(body.timeout(), 0);
        }
        // Keep rejecting ambiguous duplicates and unmodeled fields.
        for wire in [
            b"\x12\x00\x12\x00".as_slice(),
            b"\x18\x00\x18\x00",
            b"\x20\x00",
        ] {
            assert!(crate::codec::decode::<super::Body>(wire).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_pure_withdrawal_batches_get_the_reward_meter() -> Result<()> {
        use crate::replay::{meter, rewards::withdraw, send};

        struct Unused;
        impl Store for Unused {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                anyhow::bail!("withdrawal metering does not inspect fee pools")
            }
        }
        let mut fee = FeePayment {
            pool: None,
            denom: "uosmo",
            amount: cosmos_sdk_math::Int::one(),
        };
        let message = || Any {
            type_url: withdraw::WITHDRAW.into(),
            value: Vec::new(),
        };
        let mut messages = [message(), message()];
        assert!(!meter::covers(&Unused, &fee, &[], true)?);
        assert!(meter::covers(&Unused, &fee, &messages, true)?);
        assert!(!meter::covers(&Unused, &fee, &messages, false)?);
        fee.pool = Some(1);
        assert!(!meter::covers(&Unused, &fee, &messages, true)?);
        fee.pool = None;
        messages[1].type_url = send::MSG_SEND.into();
        assert!(!meter::covers(&Unused, &fee, &messages, true)?);
        messages.swap(0, 1);
        assert!(!meter::covers(&Unused, &fee, &messages, true)?);
        Ok(())
    }

    #[cfg(feature = "localnet")]
    #[test]
    fn localnet_rejects_unselected_message_types() {
        use crate::replay::{registration, staking, swaps};

        #[cfg(feature = "wasm-runtime")]
        struct Empty;
        #[cfg(feature = "wasm-runtime")]
        impl Store for Empty {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                Ok(None)
            }
        }

        for type_url in [
            registration::supply::force::FORCE,
            staking::delegate::REDELEGATE,
            swaps::EXACT_OUT,
        ] {
            let message = Any {
                type_url: type_url.to_owned(),
                value: Vec::new(),
            };
            assert!(
                check_localnet_message(
                    #[cfg(feature = "wasm-runtime")]
                    &Empty,
                    &message,
                )
                .is_err()
            );
        }
    }

    #[cfg(all(feature = "localnet", feature = "wasm-runtime"))]
    #[test]
    fn localnet_swap_requires_distinct_native_concentrated_hops() -> Result<()> {
        use crate::pools::{Route, route_key};
        use crate::replay::swaps::ExactIn;

        struct Empty;
        impl Store for Empty {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                Ok(None)
            }
        }
        let mut state = Changes::default();
        state.set("poolmanager", route_key(1), vec![8, 2]);
        state.set("poolmanager", route_key(2), vec![8, 2]);
        state.set("poolmanager", route_key(3), vec![8, 3]);
        let store = state.overlay(&Empty);
        let mut swap = ExactIn {
            sender: String::new(),
            routes: vec![
                Route {
                    pool_id: 1,
                    denom: "uatom".to_owned(),
                },
                Route {
                    pool_id: 2,
                    denom: "uusdc".to_owned(),
                },
            ],
            token_in: Coin {
                denom: "uosmo".to_owned(),
                amount: b"1000000".to_vec(),
            },
            minimum_output: b"1".to_vec(),
        };
        check_localnet_swap(&store, &swap)?;
        swap.routes[1].pool_id = 1;
        assert!(check_localnet_swap(&store, &swap).is_err());
        swap.routes[1].pool_id = 3;
        assert!(check_localnet_swap(&store, &swap).is_err());
        swap.routes[1].pool_id = 2;
        swap.minimum_output = b"0".to_vec();
        assert!(check_localnet_swap(&store, &swap).is_err());
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn pool_meter_single_authorized_contract() -> Result<()> {
        use crate::replay::{contracts, meter, swaps};
        struct Parent;
        impl Store for Parent {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                anyhow::bail!("selecting an authz call does not read a grant")
            }
        }
        use celestia_proto::cosmos::authz::v1beta1::MsgExec;
        let fee = FeePayment {
            pool: None,
            denom: "uosmo",
            amount: cosmos_sdk_math::Int::one(),
        };
        let child = celestia_proto::Any {
            type_url: amino::EXECUTE.to_owned(),
            value: amino::Execute::default().encode_to_vec(),
        };
        let request = |msgs| Any {
            type_url: contracts::EXEC.to_owned(),
            value: MsgExec {
                grantee: String::new(),
                msgs,
            }
            .encode_to_vec(),
        };
        let exec = request(vec![child.clone()]);
        assert!(meter::covers(
            &Parent,
            &fee,
            std::slice::from_ref(&exec),
            true
        )?);
        assert!(!meter::covers(&Parent, &fee, &[exec.clone(), exec], true)?);
        let pair = request(vec![child.clone(), child]);
        assert!(!meter::covers(&Parent, &fee, &[pair], true)?);
        let swap = request(vec![celestia_proto::Any {
            type_url: swaps::EXACT_IN.to_owned(),
            value: vec![],
        }]);
        assert!(!meter::covers(&Parent, &fee, &[swap], true)?);
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn pool_meter_only_starts_on_a_supported_direct_input_route() -> Result<()> {
        use crate::replay::{meter, swaps};
        struct Routes;
        impl Store for Routes {
            fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                if store == "gamm" {
                    if key == crate::pools::gamm_key(1) {
                        return Ok(Some(hex::decode(
                            include_str!("../../tests/fixtures/pool-1.hex").trim(),
                        )?));
                    }
                    return Ok(None);
                }
                assert_eq!(store, "poolmanager");
                match key {
                    b"\x021" => Ok(Some(Vec::new())),
                    b"\x022" | b"\x025" => Ok(Some(vec![8, 2])),
                    b"\x023" => Ok(Some(vec![8, 3])),
                    _ => anyhow::bail!("missing route"),
                }
            }
        }
        let fee = FeePayment {
            pool: None,
            denom: "uosmo",
            amount: cosmos_sdk_math::Int::one(),
        };
        let swap = |ids: &[u64], input: &str| Any {
            type_url: swaps::EXACT_IN.into(),
            value: swaps::ExactIn {
                routes: ids
                    .iter()
                    .map(|id| swaps::Route {
                        pool_id: *id,
                        denom: format!("out{id}"),
                    })
                    .collect(),
                token_in: crate::replay::Coin {
                    denom: input.to_owned(),
                    amount: b"10".to_vec(),
                },
                ..Default::default()
            }
            .encode_to_vec(),
        };
        for ids in [&[3][..], &[1, 3, 2], &[2], &[2, 5], &[2, 2]] {
            for url in [swaps::EXACT_IN, swaps::GAMM_EXACT_IN] {
                let mut msg = swap(ids, "uosmo");
                msg.type_url = url.into();
                assert!(
                    meter::covers(&Routes, &fee, std::slice::from_ref(&msg), true)?,
                    "{url}"
                );
                assert!(!meter::covers(&Routes, &fee, &[msg.clone(), msg], true)?);
            }
        }
        assert!(meter::covers(&Routes, &fee, &[swap(&[2], "ucash")], true)?);
        for ids in [&[1][..], &[2, 3], &[2, 5, 1], &[1, 1, 3]] {
            assert!(!meter::covers(&Routes, &fee, &[swap(ids, "uosmo")], true)?);
        }
        assert!(!meter::covers(
            &Routes,
            &fee,
            &[swap(&[1, 3], "ucash")],
            true
        )?);
        assert!(meter::covers(&Routes, &fee, &[swap(&[4], "uosmo")], true).is_err());
        assert!(meter::covers(&Routes, &fee, &[swap(&[2, 4], "uosmo")], true).is_err());
        Ok(())
    }

    #[cfg(feature = "wasm-runtime")]
    #[test]
    fn direct_transfer_meter_requires_a_supported_fee_route() -> Result<()> {
        use crate::replay::{ibc, meter};
        use celestia_proto::cosmos::base::v1beta1::Coin as Token;
        use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;

        struct Unused;
        impl Store for Unused {
            fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
                anyhow::bail!("the message does not need a pool lookup")
            }
        }
        struct Route(u8);
        impl Store for Route {
            fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                assert_eq!(store, "poolmanager");
                assert_eq!(key, b"\x021");
                Ok(Some(if self.0 == 0 {
                    Vec::new()
                } else {
                    vec![8, self.0]
                }))
            }
        }
        let mut fee = FeePayment {
            pool: None,
            denom: "uosmo",
            amount: cosmos_sdk_math::Int::one(),
        };
        for denom in [
            "uosmo",
            "factory/osmo1issuer/usdx",
            &format!("ibc/{}", "AB".repeat(32)),
        ] {
            let transfer = MsgTransfer {
                token: Some(Token {
                    denom: denom.to_owned(),
                    amount: "1".to_owned(),
                }),
                ..MsgTransfer::default()
            };
            let message = Any {
                type_url: ibc::TRANSFER.into(),
                value: transfer.encode_to_vec(),
            };
            fee.pool = None;
            assert!(
                meter::covers(&Unused, &fee, std::slice::from_ref(&message), true)?,
                "{denom}"
            );
            fee.pool = Some(1);
            for kind in 0..=3 {
                assert_eq!(
                    meter::covers(&Route(kind), &fee, std::slice::from_ref(&message), true)?,
                    matches!(kind, 0 | 2),
                    "{denom} route {kind}"
                );
            }
        }
        Ok(())
    }
}
