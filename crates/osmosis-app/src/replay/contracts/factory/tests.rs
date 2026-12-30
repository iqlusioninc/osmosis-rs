//! A pool 1878 mint from 79,255,169, before the native hop spends the output.

use celestia_proto::cosmos::auth::v1beta1::ModuleAccount;

use super::super::tests::{ADAPTER, Parent};
use super::*;
use crate::codec::Coin;
use prost::Message as _;

const POOL: &str = "osmo1k6c8jln7ejuqwtqmay3yvzrg3kueaczl96pk067ldg8u835w0yhsw27twm";
const DENOM: &str =
    "factory/osmo1k6c8jln7ejuqwtqmay3yvzrg3kueaczl96pk067ldg8u835w0yhsw27twm/alloyed/allETH";
const AMOUNT: &[u8] = b"10000000000000000";

#[derive(serde::Deserialize)]
struct Fixture {
    before: Parent,
    supply: Parent,
}

fn fixture() -> Result<Fixture> {
    Ok(serde_json::from_str(include_str!(
        "../../../../tests/fixtures/mint-v33.json"
    ))?)
}

fn mint(store: &impl Store, sender: &str, bytes: &[u8]) -> Result<Movement> {
    apply(store, sender, bytes, Action::Mint)
}

fn message() -> SupplyChange {
    SupplyChange {
        sender: POOL.to_owned(),
        amount: Coin {
            denom: DENOM.to_owned(),
            amount: AMOUNT.to_vec(),
        },
        account: ADAPTER.to_owned(),
    }
}

#[test]
fn factory_checks_the_minter_and_credits_the_adapter() -> Result<()> {
    let Fixture { before, supply } = fixture()?;
    let minted = mint(&before, POOL, &message().encode_to_vec())?;
    assert_eq!(minted.account, ADAPTER);
    assert_eq!(minted.coins, format!("10000000000000000{DENOM}"));
    let state = minted.changes.overlay(&before);
    assert_eq!(
        balances::supply(&state, DENOM)?,
        balances::supply(&supply, DENOM)?
    );
    let start = balances::balance(&before, ADAPTER, DENOM)?;
    assert_eq!(
        balances::balance(&state, ADAPTER, DENOM)?,
        start.checked_add(&amount(AMOUNT)?)?
    );
    let module = balances::module(keys::STORE);
    let key = [balances::prefix(&module)?, DENOM.as_bytes().to_vec()].concat();
    assert!(state.get("bank", &key)?.is_none());
    Ok(())
}

#[test]
fn reject_wrong_admin_module_permissions_and_unhandled_bank_hooks() -> Result<()> {
    let before = fixture()?.before;
    let bytes = message().encode_to_vec();
    assert!(mint(&before, ADAPTER, &bytes).is_err());
    let mut modified = Changes::default();
    let admin = DenomAuthorityMetadata {
        admin: ADAPTER.as_bytes().to_vec(),
    };
    modified.set(
        keys::STORE,
        keys::authority_key(DENOM),
        admin.encode_to_vec(),
    );
    assert!(mint(&modified.overlay(&before), POOL, &bytes).is_err());
    let mut hook = Changes::default();
    hook.set(
        keys::STORE,
        keys::before_send_hook_key(DENOM),
        POOL.as_bytes().to_vec(),
    );
    assert!(mint(&hook.overlay(&before), POOL, &bytes).is_err());

    let key = auth::account_key(&balances::module(keys::STORE));
    let mut wrapper: Any = decode(&read(&before, "acc", &key)?)?;
    let mut module: ModuleAccount = decode(&wrapper.value)?;
    module.permissions.retain(|p| p != "minter");
    wrapper.value = module.encode_to_vec();
    let mut revoked = Changes::default();
    revoked.set("acc", key, wrapper.encode_to_vec());
    assert!(mint(&revoked.overlay(&before), POOL, &bytes).is_err());
    Ok(())
}

#[test]
fn transmuter_burn_matches_the_committed_supply_after_the_mixed_swap() -> Result<()> {
    let Fixture { before, supply } =
        serde_json::from_str(include_str!("../../../../tests/fixtures/burn-v33.json"))?;
    let admin = "osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0";
    let denom = format!("factory/{admin}/alloyed/allUSDC");
    let msg = SupplyChange {
        sender: admin.into(),
        amount: Coin {
            denom: denom.clone(),
            amount: b"12086966".to_vec(),
        },
        account: String::new(),
    };
    let encoded = msg.encode_to_vec();
    assert!(apply(&before, admin, &encoded, Action::Burn).is_err());
    // The router transfers the output of hop 3505 before the pool sudo call.
    let pool_key = [
        balances::prefix(&balances::address(admin)?)?,
        denom.as_bytes().to_vec(),
    ]
    .concat();
    let mut payment = Changes::default();
    payment.set("bank", pool_key.clone(), msg.amount.amount.clone());
    let paid = payment.overlay(&before);
    let result = apply(&paid, admin, &encoded, Action::Burn)?;
    assert_eq!(result.account, admin);
    let after = result.changes.overlay(&paid);
    assert_eq!(
        balances::supply(&after, &denom)?,
        balances::supply(&supply, &denom)?
    );
    assert!(after.get("bank", &pool_key)?.is_none());
    assert_eq!(result.changes.iter().count(), 5);

    let mut revoked = Changes::default();
    let key = auth::account_key(&balances::module(keys::STORE));
    let mut wrapper: Any = decode(&read(&before, "acc", &key)?)?;
    let mut module: ModuleAccount = decode(&wrapper.value)?;
    module
        .permissions
        .retain(|permission| permission != "burner");
    wrapper.value = module.encode_to_vec();
    revoked.set("acc", key, wrapper.encode_to_vec());
    assert!(apply(&revoked.overlay(&paid), admin, &encoded, Action::Burn).is_err());
    Ok(())
}

#[test]
fn vault_burn_uses_its_own_contract_balance_and_matches_signed_supply() -> Result<()> {
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};
    use osmosis_verify::state::State;
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/position-79258586.json"
    ))?);
    let hash = hex::decode("AF0EF1F8908B8A3B484ADC58B4822092B87C8C49993C7C6EEF6331DBF713F20C")?;
    let now = ctypes::Time::from_unix(1_798_383_660, 0);
    let mut follower = Follower::new(&rpc, 79_258_586, &hash, Config::default())?;
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let sender = "osmo1lq8g8jax6wh0dfwfjnyqm69q6zuv08dkppeemllqlwdyhfv06njquhcejr";
    let denom = format!("factory/{sender}/arbOSMO");
    let mut msg = SupplyChange {
        sender: sender.into(),
        amount: Coin {
            denom: denom.clone(),
            amount: b"2787161".to_vec(),
        },
        account: String::new(),
    };
    let addr = balances::address(sender)?;
    let vault = bank::balance_key(&cosmos_sdk_store::length_prefixed(&addr)?, denom.as_bytes());
    let factory = bank::balance_key(
        &cosmos_sdk_store::length_prefixed(&balances::module(keys::STORE))?,
        denom.as_bytes(),
    );
    let encoded = msg.encode_to_vec();
    assert!(super::super::pool_identity(&parent, sender).is_err());
    assert!(parent.get("bank", &vault)?.is_none());
    assert!(apply(&parent, sender, &encoded, Action::Burn).is_err());
    // MsgExecuteContract transfers the shares to the vault before MsgBurn.
    let mut funds = Changes::default();
    funds.set("bank", vault.clone(), msg.amount.amount.clone());
    let paid = funds.overlay(&parent);
    let result = apply(&paid, sender, &encoded, Action::Burn)?;
    assert_eq!(result.account, sender);
    let output = result.changes.overlay(&paid);
    assert_eq!(
        balances::supply(&output, &denom)?,
        balances::supply(&after, &denom)?
    );
    for key in [vault, factory] {
        assert_eq!(output.get("bank", &key)?, after.get("bank", &key)?);
    }
    let mut no_code = Changes::default();
    no_code.remove("wasm", cosmos_sdk_store::wasmd::contract_key(&addr));
    assert!(apply(&no_code.overlay(&paid), sender, &encoded, Action::Burn).is_err());
    let key = auth::account_key(&addr);
    let mut wrapper: Any = decode(&read(&paid, "acc", &key)?)?;
    let mut base: celestia_proto::cosmos::auth::v1beta1::BaseAccount = decode(&wrapper.value)?;
    base.address = ADAPTER.to_owned();
    wrapper.value = base.encode_to_vec();
    let mut mismatched = Changes::default();
    mismatched.set("acc", key, wrapper.encode_to_vec());
    assert!(apply(&mismatched.overlay(&paid), sender, &encoded, Action::Burn).is_err());
    msg.account = ADAPTER.into();
    assert!(apply(&paid, sender, &msg.encode_to_vec(), Action::Burn).is_err());
    Ok(())
}

#[test]
fn mint_rejects_the_registered_bank_receiver() -> Result<()> {
    use bech32::{ToBase32 as _, Variant};
    let before = fixture()?.before;
    let mut msg = message();
    msg.account = bech32::encode(
        "osmo",
        balances::module("protorev").to_base32(),
        Variant::Bech32,
    )?;
    let err = mint(&before, POOL, &msg.encode_to_vec())
        .err()
        .context("expected a rejected mint")?;
    assert_eq!(err.to_string(), "token factory module account prohibited");
    Ok(())
}
