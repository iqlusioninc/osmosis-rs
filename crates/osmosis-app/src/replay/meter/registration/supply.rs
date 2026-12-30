//! Native token factory supply changes share the v33 message server order
//! with Wasm dispatch and use the ordinary bank keeper for payments.

pub(in crate::replay) mod force;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::auth::v1beta1::{BaseAccount, ModuleAccount};
use cosmos_sdk_store::{auth, length_prefixed};
use cosmos_sdk_types::{
    address::bech32::{Codec, Error as AddressError},
    tokenfactory::{
        parts,
        supply::{self, BurnCheck},
    },
};

use super::{
    Any, Coin, Int, Metadata, Meter, Outcome, Store, balances, bank, decode, keys, send, tx,
};
use crate::replay::{amount, restrictions};
use ctypes::Header;
use osmosis_state::Changes;
use prost::Message;

pub(in crate::replay) use cosmos_sdk_types::tokenfactory::supply::Action;

pub(in crate::replay) const MINT: &str = "/osmosis.tokenfactory.v1beta1.MsgMint";
pub(in crate::replay) const BURN: &str = "/osmosis.tokenfactory.v1beta1.MsgBurn";

const BASE_ACCOUNT: &str = "/cosmos.auth.v1beta1.BaseAccount";
const MODULE_ACCOUNT: &str = "/cosmos.auth.v1beta1.ModuleAccount";

// Both v33 messages use the same wire layout. An omitted account defaults
// to the sender after the authority check.
#[derive(Clone, Message)]
pub(in crate::replay) struct SupplyChange {
    #[prost(string, tag = "1")]
    pub(in crate::replay) sender: String,
    #[prost(message, required, tag = "2")]
    pub(in crate::replay) amount: Coin,
    #[prost(string, tag = "3")]
    pub(in crate::replay) account: String,
}

#[derive(Debug)]
enum Error {
    Rejected(u32),
    Replay(anyhow::Error),
}

impl From<anyhow::Error> for Error {
    fn from(error: anyhow::Error) -> Self {
        Self::Replay(error)
    }
}

type Checked<T> = std::result::Result<T, Error>;

fn address(text: &str) -> Checked<Vec<u8>> {
    let address = Codec::Sdk("osmo")
        .decode(text.as_bytes())
        .map_err(|error| {
            Error::Rejected(match error {
                AddressError::Empty | AddressError::TooLong(_) => 9,
                AddressError::Undefined(_) | AddressError::Logic(_) => 1,
            })
        })?;
    if !matches!(address.len(), 20 | 32) {
        return Err(Error::Rejected(9));
    }
    Ok(address)
}

fn valid_amount(coin: &Coin) -> Result<Int> {
    crate::fees::validate_denom(&coin.denom)?;
    let value = amount(&coin.amount)?;
    ensure!(value.is_positive(), "nonpositive token factory amount");
    Ok(value)
}

pub(super) fn validate(message: &Any) -> Result<()> {
    let msg: SupplyChange = decode(&message.value)?;
    msg.signer()?;
    valid_amount(&msg.amount)?;
    Ok(())
}

impl SupplyChange {
    fn signer(&self) -> Result<Vec<u8>> {
        address(&self.sender).map_err(|_| anyhow::anyhow!("invalid token factory sender"))
    }

    fn check_signer(&self, signer: &[u8]) -> Result<()> {
        ensure!(self.signer()? == signer, "factory signer mismatch");
        Ok(())
    }
}

pub(in crate::replay) fn check_signer(message: &Any, signer: &[u8]) -> Result<()> {
    match message.type_url.as_str() {
        MINT | BURN => {
            let msg: SupplyChange = decode(&message.value)?;
            msg.check_signer(signer)
        }
        force::FORCE => {
            let msg: force::ForceTransfer = decode(&message.value)?;
            msg.check_signer(signer)
        }
        _ => Ok(()),
    }
}

fn module_record(raw: &[u8], name: &str, address: &[u8]) -> Result<ModuleAccount> {
    let wrapper: Any = decode(raw)?;
    ensure!(
        wrapper.type_url == MODULE_ACCOUNT,
        "expected module account"
    );
    let account: ModuleAccount = decode(&wrapper.value)?;
    let base = account
        .base_account
        .as_ref()
        .context("missing module base account")?;
    ensure!(
        account.name == name && balances::address(&base.address)? == address,
        "invalid module account"
    );
    Ok(account)
}

pub(in crate::replay) fn verify_module(raw: &[u8], address: &[u8], permission: &str) -> Result<()> {
    let account = module_record(raw, keys::STORE, address)?;
    ensure!(
        account.permissions.iter().any(|p| p == permission),
        "invalid token factory module permission"
    );
    Ok(())
}

pub(super) fn apply(
    store: &impl Store,
    header: &Header,
    tx: &tx::Authenticated,
    message: &Any,
    writes: &mut Changes,
    meter: Option<&mut Meter>,
) -> Result<Outcome> {
    let msg: SupplyChange = decode(&message.value)?;
    msg.check_signer(&tx.address)?;
    let action = if message.type_url == MINT {
        Action::Mint
    } else {
        Action::Burn
    };
    msg.run(store, header, action, None, writes, meter)
}

impl SupplyChange {
    pub(in crate::replay) fn run(
        &self,
        store: &impl Store,
        header: &Header,
        action: Action,
        mint_payment: Option<&[u8]>,
        writes: &mut Changes,
        meter: Option<&mut Meter>,
    ) -> Result<Outcome> {
        let mut keeper = Factory::new(
            store,
            header,
            &self.amount.denom,
            valid_amount(&self.amount)?,
            meter,
        );
        let result = supply::execute(
            osmosis_state::TOKEN_FACTORY_VERSION,
            action,
            &self.sender,
            &self.account,
            &mut keeper,
        )
        .and_then(|_| {
            if let Some(recipient) = mint_payment {
                // The v33 custom binding checks the recipient only after
                // minting to the contract, then calls bank.SendCoins.
                if send::registered(recipient) {
                    return Err(Error::Rejected(13));
                }
                keeper.pay(&address(&self.sender)?, recipient)?;
            }
            Ok(())
        });
        keeper.finish(result, writes)
    }
}

struct Factory<'a, S> {
    store: &'a S,
    header: &'a Header,
    denom: &'a str,
    value: Int,
    writes: Changes,
    meter: Option<&'a mut Meter>,
}

impl<'a, S: Store> Factory<'a, S> {
    fn new(
        store: &'a S,
        header: &'a Header,
        denom: &'a str,
        value: Int,
        meter: Option<&'a mut Meter>,
    ) -> Self {
        Self {
            store,
            header,
            denom,
            value,
            writes: Changes::default(),
            meter,
        }
    }

    fn finish(self, result: Checked<()>, writes: &mut Changes) -> Result<Outcome> {
        match result {
            Ok(()) => {
                writes.extend(self.writes);
                Ok(Outcome::Applied(Vec::new()))
            }
            Err(Error::Rejected(code)) => Ok(Outcome::Rejected(code)),
            Err(Error::Replay(error)) => Err(error),
        }
    }

    fn get(&mut self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let cached = self.writes.overlay(self.store);
        match &mut self.meter {
            Some(meter) => meter.get(&cached, store, key),
            None => cached.get(store, key),
        }
    }

    fn module(&mut self, permission: &str) -> Result<[u8; 20]> {
        let address = balances::module(keys::STORE);
        let raw = self
            .get("acc", &auth::account_key(&address))?
            .context("missing factory module account")?;
        verify_module(&raw, &address, permission)?;
        Ok(address)
    }

    fn adjust(&mut self, owner: &[u8], delta: &Int, locked: &[(String, Int)]) -> Checked<()> {
        let key = bank::balance_key(
            &length_prefixed(owner).map_err(anyhow::Error::from)?,
            self.denom.as_bytes(),
        );
        if let Some(meter) = &mut self.meter {
            meter.get(&self.writes.overlay(self.store), "bank", &key)?;
        }
        let result = balances::adjust_unlocked(
            self.store,
            &mut self.writes,
            owner,
            self.denom,
            delta,
            locked,
        );
        if let Err(error) = result {
            return Err(if error.is::<balances::InsufficientBalance>() {
                Error::Rejected(5)
            } else {
                Error::Replay(error)
            });
        }
        if let Some(meter) = &mut self.meter {
            meter.set_denom_balance(
                owner,
                self.denom,
                self.writes.get(self.store, "bank", &key)?,
            )?;
        }
        Ok(())
    }

    fn pay(&mut self, from: &[u8], to: &[u8]) -> Checked<()> {
        // The SDK drops zero coins before sending. Account checks and
        // recipient allocation still run with an empty coin list.
        let has_coins = self.value.is_positive();
        if has_coins {
            let before = self.writes.overlay(self.store);
            if let Some(meter) = &mut self.meter {
                meter.factory_payment_hooks(&before, self.denom)?;
            } else {
                send::check_hook_for(&before, self.denom)?;
            }
        }
        let locked = match self.get("acc", &auth::account_key(from))? {
            None => Vec::new(),
            Some(raw) => {
                let wrapper: Any = decode(&raw)?;
                match wrapper.type_url.as_str() {
                    BASE_ACCOUNT => {
                        let base: BaseAccount = decode(&wrapper.value)?;
                        if balances::address(&base.address)? != from {
                            return Err(anyhow::anyhow!("account address mismatch").into());
                        }
                        Vec::new()
                    }
                    MODULE_ACCOUNT => Vec::new(),
                    url => crate::vesting::Account::decode(url, &wrapper.value, from)?
                        .locked(self.header.time.seconds)?,
                }
            }
        };
        if has_coins {
            self.adjust(from, &self.value.neg(), &locked)?;
        }
        let height = self.header.height;
        if restrictions::recovery_locked(height, self.header.time.seconds, from)?
            || restrictions::frozen(height, from)?
        {
            // The bank restrictions run after the debit and reject
            // sends to the factory with their module's code 1.
            return Err(Error::Rejected(1));
        }
        if has_coins {
            self.adjust(to, &self.value.clone(), &[])?;
        }

        let mut created = Changes::default();
        let cached = self.writes.overlay(self.store);
        if cached.get("acc", &auth::account_key(to))?.is_none() {
            tx::ensure_recipient(&cached, &mut created, to)?;
        }
        if let Some(meter) = &mut self.meter {
            meter.recipient_account(&cached, &created.overlay(&cached), to)?;
        }
        self.writes.extend(created);
        Ok(())
    }

    fn change_supply(&mut self, module: &[u8], action: Action) -> Result<()> {
        let before = self.writes.overlay(self.store);
        let mut changes = Changes::default();
        match action {
            Action::Mint => balances::mint(&before, &mut changes, module, self.denom, &self.value)?,
            Action::Burn => balances::burn(&before, &mut changes, module, self.denom, &self.value)?,
        }
        if let Some(meter) = &mut self.meter {
            let after = changes.overlay(&before);
            meter.denom_balance(&before, &after, module, self.denom)?;
            meter.change_supply(&before, &after, self.denom)?;
        }
        self.writes.extend(changes);
        Ok(())
    }
}

impl<S: Store> supply::Keeper for Factory<'_, S> {
    type Address = Vec<u8>;
    type Error = Error;

    fn check_metadata(&mut self) -> Checked<()> {
        let key = bank::denom_key(bank::DENOM_METADATA, self.denom.as_bytes());
        if !self
            .get("bank", &key)?
            .is_some_and(|raw| Metadata::decode(raw.as_slice()).is_ok())
        {
            return Err(Error::Rejected(10));
        }
        Ok(())
    }

    fn check_admin(&mut self, sender: &str) -> Checked<()> {
        let raw = self
            .get(keys::STORE, &keys::authority_key(self.denom))?
            .unwrap_or_default();
        let admin: String = decode(&raw)?;
        if admin != sender {
            return Err(Error::Rejected(3));
        }
        Ok(())
    }

    fn check_burn_source(&mut self, check: BurnCheck<'_>) -> Checked<()> {
        let BurnCheck::TextAccount(text) = check else {
            return Err(anyhow::anyhow!("unexpected token factory capability check").into());
        };
        if let Some(raw) = self.get("acc", &auth::account_key(text))? {
            let wrapper: Any = decode(&raw)?;
            if wrapper.type_url == MODULE_ACCOUNT {
                return Err(Error::Rejected(11));
            }
        }
        Ok(())
    }

    fn check_denom(&mut self) -> Checked<()> {
        let (creator, _) = parts(self.denom).ok_or(Error::Rejected(4))?;
        address(creator).map_err(|_| Error::Rejected(4))?;
        Ok(())
    }

    fn account(&mut self, action: Action, owner: &str) -> Checked<Self::Address> {
        let address = address(owner)?;
        if send::registered(&address) {
            return Err(Error::Rejected(match action {
                Action::Mint => 13,
                Action::Burn => 11,
            }));
        }
        Ok(address)
    }

    fn mint(&mut self) -> Checked<Self::Address> {
        let module = self.module("minter")?;
        self.change_supply(&module, Action::Mint)?;
        Ok(module.to_vec())
    }

    fn credit(&mut self, module: &Self::Address, recipient: &Self::Address) -> Checked<()> {
        if send::blocked(recipient) {
            return Err(Error::Rejected(4));
        }
        self.pay(module, recipient)
    }

    fn debit(&mut self, source: &Self::Address) -> Checked<()> {
        let module = self.module("burner")?;
        self.pay(source, &module)
    }

    fn burn(&mut self) -> Checked<()> {
        let module = self.module("burner")?;
        self.get("acc", &auth::account_key(&module))?;
        self.change_supply(&module, Action::Burn)?;
        Ok(())
    }
}
