//! Osmosis v33 app/modules.go registration order and app.BlockedAddrs.
//! Bank keys use the canonical osmo address string. Raw hex entries in
//! the application map never match those keys.

use std::{collections::BTreeSet, sync::OnceLock};

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::auth::v1beta1::ModuleAccount;
use cosmos_sdk_types::address::ModuleAccounts;

use super::{balances, decode};

const MODULES: ModuleAccounts = ModuleAccounts {
    permissions: &[
        ("fee_collector", &[]),
        ("distribution", &[]),
        ("ibchooks", &[]),
        ("interchainaccounts", &[]),
        ("interchainquery", &[]),
        ("mint", &["minter", "burner"]),
        ("developer_vesting_unvested", &[]),
        ("bonded_tokens_pool", &["burner", "staking"]),
        ("not_bonded_tokens_pool", &["burner", "staking"]),
        ("gov", &["burner"]),
        ("transfer", &["minter", "burner"]),
        ("gamm", &["minter", "burner"]),
        ("incentives", &["minter", "burner"]),
        ("protorev", &["minter", "burner"]),
        ("lockup", &["minter", "burner"]),
        ("poolincentives", &[]),
        ("superfluid", &["minter", "burner"]),
        ("txfees", &[]),
        ("non_native_fee_collector", &[]),
        ("non_native_fee_collector_stakers", &[]),
        ("non_native_fee_collector_community_pool", &[]),
        ("non_native_fee_collector_burn", &[]),
        ("taker_fee_collector", &[]),
        ("taker_fee_staking_rewards_buffer", &[]),
        ("wasm", &["burner"]),
        ("tokenfactory", &["minter", "burner"]),
        ("valsetpref", &["staking"]),
        ("poolmanager", &[]),
        ("cosmwasmpool", &[]),
        ("auction", &[]),
        ("smartaccount", &[]),
    ],
    receivers: &["protorev"],
    also_blocked: &[],
};

pub(in crate::replay) fn blocked(address: &[u8]) -> bool {
    static BLOCKED: OnceLock<BTreeSet<[u8; 20]>> = OnceLock::new();
    BLOCKED
        .get_or_init(|| MODULES.blocked_addresses())
        .contains(address)
}

#[derive(Debug)]
pub(in crate::replay) struct BlockedRecipient;

impl std::fmt::Display for BlockedRecipient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("module account does not accept bank transfers")
    }
}

impl std::error::Error for BlockedRecipient {}

// A valid module receiver is already registered and must not consume a
// new account number. This exception never applies to signer decoding.
pub(in crate::replay) fn module_recipient(address: &[u8], raw: &[u8]) -> Result<()> {
    let module: ModuleAccount = decode(raw)?;
    let base = module.base_account.context("missing module base account")?;
    let name = module.name.as_str();
    ensure!(
        MODULES.receivers.contains(&name),
        "unexpected module receiver"
    );
    let (_, permissions) = MODULES
        .permissions
        .iter()
        .find(|(entry, _)| *entry == name)
        .context("unregistered module receiver")?;
    ensure!(
        balances::module(name) == address
            && balances::address(&base.address)? == address
            && base.pub_key.is_none()
            && base.sequence == 0
            && module.permissions == *permissions,
        "invalid module receiver"
    );
    Ok(())
}
