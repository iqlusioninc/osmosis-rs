//! Meter the Osmosis v33 token factory at each keeper operation. A new
//! denomination is visible only after every message in its transaction succeeds.

pub(in crate::replay) mod authority;
pub(in crate::replay) mod supply;

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::bank::v1beta1::{DenomUnit, Metadata};
use cosmos_sdk_coins::bank::{SendStep, send_coins};
use cosmos_sdk_math::Int;
use cosmos_sdk_store::{bank, length_prefixed, tokenfactory as keys};
use cosmos_sdk_types::{
    DenomRules,
    tokenfactory::register::{self, Cost, FeeAction},
};
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{KV, Meter};
use crate::replay::{Any, Coin, balances, decode, read, rewards::community, send, tx};

pub(in crate::replay) const CREATE: &str = "/osmosis.tokenfactory.v1beta1.MsgCreateDenom";

#[derive(Clone, Message)]
pub(in crate::replay) struct Create {
    #[prost(string, tag = "1")]
    pub(in crate::replay) sender: String,
    #[prost(string, tag = "2")]
    pub(in crate::replay) subdenom: String,
}

pub(in crate::replay) fn supports(url: &str) -> bool {
    matches!(
        url,
        CREATE
            | authority::CHANGE
            | authority::SET
            | supply::MINT
            | supply::BURN
            | supply::force::FORCE
    )
}

/// BaseApp validates every message before charging the transaction fee.
pub(in crate::replay) fn validate(message: &Any) -> Result<()> {
    match message.type_url.as_str() {
        supply::MINT | supply::BURN => return supply::validate(message),
        supply::force::FORCE => return supply::force::validate(message),
        CREATE => {}
        _ => return authority::validate(message),
    }
    decode::<Create>(&message.value)?.validate()
}

impl Create {
    #[cfg(feature = "wasm-runtime")]
    pub(in crate::replay) fn new(sender: &str, subdenom: String) -> Self {
        Self {
            sender: sender.to_owned(),
            subdenom,
        }
    }

    pub(in crate::replay) fn validate(&self) -> Result<()> {
        balances::address(&self.sender)?;
        cosmos_sdk_types::tokenfactory::create(
            DenomRules::for_sdk(crate::SDK_VERSION),
            &self.sender,
            &self.subdenom,
        )
        .map_err(|_| anyhow::anyhow!("invalid token factory denomination"))?;
        Ok(())
    }

    pub(in crate::replay) fn run(
        &self,
        store: &impl Store,
        locked: &[(String, Int)],
        writes: &mut Changes,
        meter: Option<&mut Meter>,
    ) -> Result<Outcome> {
        let mut keeper = Registration {
            store,
            writes,
            locked,
            meter,
        };
        let result = register::execute(
            osmosis_state::TOKEN_FACTORY_VERSION,
            DenomRules::for_sdk(crate::SDK_VERSION),
            &self.sender,
            &self.subdenom,
            &mut keeper,
        );
        match result {
            // MsgCreateDenomResponse has a single string field with tag 1.
            Ok(denom) => Ok(Outcome::Applied(denom.encode_to_vec())),
            Err(register::Error::Native) => Ok(Outcome::Rejected(1)),
            Err(register::Error::Exists) => Ok(Outcome::Rejected(2)),
            Err(register::Error::Keeper(error)) if error.is::<balances::InsufficientBalance>() => {
                Ok(Outcome::Rejected(5))
            }
            Err(register::Error::Keeper(error)) => Err(error),
            // ValidateBasic precedes message dispatch. Preserve the replay
            // stop when unvalidated input reaches this keeper.
            Err(register::Error::Invalid(error)) => {
                anyhow::bail!("invalid creation message: {error:?}")
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct FeeCoin {
    denom: String,
    amount: String,
}

/// The Go blocking hook caught its gas panic before the bank send returned.
#[derive(Debug)]
pub(in crate::replay) struct FeeBlockingHookOutOfGas;

impl std::fmt::Display for FeeBlockingHookOutOfGas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("creation fee blocking hook exhausted gas before the post-handler")
    }
}

impl std::error::Error for FeeBlockingHookOutOfGas {}

const CREATION_FEE: &[u8] = b"tokenfactory/DenomCreationFee";

fn fee_coins(raw: &[u8]) -> Result<Option<Vec<Coin>>> {
    // The amino parameter decoder treats an empty coin list as nil.
    let fee: Option<Vec<FeeCoin>> = serde_json::from_slice(raw)?;
    Ok(fee.filter(|coins| !coins.is_empty()).map(|coins| {
        coins
            .into_iter()
            .map(|coin| Coin {
                denom: coin.denom,
                amount: coin.amount.into_bytes(),
            })
            .collect()
    }))
}

#[cfg(feature = "wasm-runtime")]
pub(in crate::replay) fn creation_fee(store: &impl Store) -> Result<Option<Vec<Coin>>> {
    fee_coins(&read(store, "params", CREATION_FEE)?)
}

pub(in crate::replay) enum Outcome {
    Applied(Vec<u8>),
    Rejected(u32),
}

pub(in crate::replay) fn apply(
    store: &impl Store,
    header: &ctypes::Header,
    tx: &tx::Authenticated,
    message: &Any,
    locked: &[(String, Int)],
    writes: &mut Changes,
    meter: Option<&mut Meter>,
) -> Result<Outcome> {
    match message.type_url.as_str() {
        supply::MINT | supply::BURN => {
            return supply::apply(store, header, tx, message, writes, meter);
        }
        supply::force::FORCE => {
            return supply::force::apply(store, header, tx, message, writes, meter);
        }
        _ => {}
    }
    if message.type_url != CREATE {
        let update = authority::Update::decode(&message.type_url, &message.value)?;
        ensure!(update.sender() == tx.sender, "factory signer mismatch");
        return update.run(store, writes, meter);
    }
    let msg: Create = decode(&message.value)?;
    ensure!(msg.sender == tx.sender, "factory signer mismatch");
    msg.run(store, locked, writes, meter)
}

struct Registration<'a, S> {
    store: &'a S,
    writes: &'a mut Changes,
    locked: &'a [(String, Int)],
    meter: Option<&'a mut Meter>,
}

impl<S: Store> Registration<'_, S> {
    fn get(&mut self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        match &mut self.meter {
            Some(m) => m.get(self.store, store, key),
            None => self.store.get(store, key),
        }
    }

    fn put(&mut self, store: &str, key: Vec<u8>, value: Vec<u8>) -> Result<()> {
        if let Some(m) = &mut self.meter {
            m.set(&key, &value)?;
        }
        self.writes.set(store, key, value);
        Ok(())
    }

    // Bill the read even on a rejected debit. Charge only completed writes.
    fn adjust(&mut self, owner: &[u8], denom: &str, delta: &Int) -> Result<()> {
        let key = bank::balance_key(&length_prefixed(owner)?, denom.as_bytes());
        if let Some(m) = &mut self.meter {
            m.get(self.store, "bank", &key)?;
        }
        balances::adjust_unlocked(self.store, self.writes, owner, denom, delta, self.locked)?;
        if let Some(m) = &mut self.meter {
            m.set_denom_balance(owner, denom, self.writes.get(self.store, "bank", &key)?)?;
        }
        Ok(())
    }
}

impl<S: Store> register::Keeper for Registration<'_, S> {
    type Error = anyhow::Error;
    type Fee = Vec<Coin>;

    fn has_supply(&mut self, subdenom: &str) -> Result<bool> {
        if let Some(m) = &mut self.meter {
            m.charge(KV.has())?;
        }
        let key = bank::denom_key(bank::SUPPLY, subdenom.as_bytes());
        Ok(self.store.get("bank", &key)?.is_some())
    }

    fn has_metadata(&mut self, denom: &str) -> Result<bool> {
        let key = bank::denom_key(bank::DENOM_METADATA, denom.as_bytes());
        // GetDenomMetaData reports a decode error as an absent record.
        Ok(self
            .get("bank", &key)?
            .is_some_and(|raw| Metadata::decode(raw.as_slice()).is_ok()))
    }

    fn cost(&mut self) -> Result<Cost<Self::Fee>> {
        let fee = self
            .get("params", CREATION_FEE)?
            .context("missing creation fee")?;
        let gas = self
            .get("params", b"tokenfactory/DenomCreationGasConsume")?
            .context("missing creation gas")?;
        Ok(Cost {
            fee: fee_coins(&fee)?,
            gas: serde_json::from_slice::<String>(&gas)?.parse()?,
            community_pool: true,
        })
    }

    fn pay(&mut self, action: FeeAction, creator: &str, fee: &Self::Fee) -> Result<()> {
        ensure!(
            action == FeeAction::Fund,
            "unexpected token factory fee action"
        );
        let sender = balances::address(creator)?;
        let recipient = balances::module("distribution");
        let coins = send::payment(fee)?;
        if let Some(meter) = &mut self.meter {
            meter.account(self.store, &recipient)?;
        }
        send_coins(crate::SDK_VERSION, |step| -> Result<()> {
            match step {
                SendStep::BlockBeforeSend => {
                    for (denom, _) in &coins {
                        if let Some(meter) = &mut self.meter {
                            let key = keys::before_send_hook_key(denom);
                            if let Err(error) = meter.denom_hook(self.store, &key) {
                                if meter.out_of_gas() {
                                    return Err(error.context(FeeBlockingHookOutOfGas));
                                }
                                return Err(error);
                            }
                        } else {
                            send::check_hook_for(self.store, denom)?;
                        }
                    }
                }
                SendStep::TrackBeforeSend => {
                    if let Some(meter) = &mut self.meter {
                        // The blocking pass proved every hook absent.
                        // Charge those reads again in SDK tracking order.
                        for (denom, _) in &coins {
                            let key = keys::before_send_hook_key(denom);
                            if let Err(error) = meter.cached(&key, &[]) {
                                if !meter.out_of_gas() {
                                    return Err(error);
                                }
                                // The tracking hook suppresses this panic.
                                // The next LockedCoins account read unwinds.
                                break;
                            }
                        }
                    }
                }
                SendStep::Debit => {
                    if let Some(meter) = &mut self.meter {
                        meter.account(self.store, &sender)?;
                    }
                    for (denom, amount) in &coins {
                        self.adjust(&sender, denom, &amount.neg())?;
                    }
                }
                SendStep::Credit => {
                    for (denom, amount) in &coins {
                        self.adjust(&recipient, denom, amount)?;
                    }
                }
                SendStep::EnsureAccount => {
                    if let Some(meter) = &mut self.meter {
                        meter.charge(KV.has())?;
                    }
                }
                SendStep::Restrict | SendStep::Validate | SendStep::Events => {}
            }
            Ok(())
        })?;
        if let Some(meter) = &mut self.meter {
            meter.read(self.store, "distribution", &[0])?;
        }
        community::credit(self.store, self.writes, &coins)?;
        if let Some(m) = &mut self.meter {
            m.set(
                &[0],
                &read(&self.writes.overlay(self.store), "distribution", &[0])?,
            )?;
        }
        Ok(())
    }

    fn consume_gas(&mut self, amount: u64) -> Result<()> {
        if let Some(m) = &mut self.meter {
            m.0.consume(amount, "consume denom creation gas")
                .map_err(|e| anyhow::anyhow!("denomination creation gas: {e:?}"))?;
        }
        Ok(())
    }

    fn install_metadata(&mut self, denom: &str) -> Result<()> {
        let metadata = Metadata {
            denom_units: vec![DenomUnit {
                denom: denom.to_owned(),
                ..DenomUnit::default()
            }],
            base: denom.to_owned(),
            display: denom.to_owned(),
            name: denom.to_owned(),
            symbol: denom.to_owned(),
            ..Metadata::default()
        };
        cosmos_sdk_types::tokenfactory::authority::MetadataKeeper::install(self, &metadata)
    }

    fn set_admin(&mut self, denom: &str, admin: &str) -> Result<()> {
        // DenomAuthorityMetadata.admin is the only field, with tag 1.
        self.put(
            keys::STORE,
            keys::authority_key(denom),
            admin.to_owned().encode_to_vec(),
        )
    }

    fn index(&mut self, creator: &str, denom: &str) -> Result<()> {
        self.put(
            keys::STORE,
            keys::creator_key(creator, denom),
            denom.as_bytes().to_vec(),
        )
    }
}
