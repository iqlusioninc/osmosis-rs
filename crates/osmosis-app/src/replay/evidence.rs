//! Execute the v33 x/evidence BeginBlock hook on a private write set.
//! Each item sees the previous tombstones in the same block.

use anyhow::{Context as _, Result, ensure};
use bech32::{ToBase32 as _, Variant};
use celestia_proto::cosmos::evidence::v1beta1::Equivocation;
use cosmos_sdk_coins::staking::BondStatus;
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_slashing::evidence::{self, Error, Keeper, MaxAge, Validator};
use cosmos_sdk_store::{address_key, length_prefixed, slashing};
use cosmos_sdk_types::time::{duration_from_proto, validate_timestamp};
use ctypes::proto::{abci::Misbehavior, types::ConsensusParams};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{BlockContext, decode, read, staking, votes::SigningInfo};

fn limits(store: &impl Store) -> Result<Option<MaxAge>> {
    let params = ConsensusParams::decode(read(store, "consensus", b"Consensus")?.as_slice())?;
    let Some(age) = params.evidence else {
        return Ok(None);
    };
    let duration = age.max_age_duration.context("missing evidence duration")?;
    Ok(Some(MaxAge {
        blocks: age.max_age_num_blocks,
        nanos: duration_from_proto(duration.seconds, duration.nanos)
            .context("invalid evidence duration")?,
    }))
}

pub(super) fn apply(
    store: &impl OrderedStore,
    context: &mut BlockContext<'_>,
    items: impl IntoIterator<Item = Misbehavior>,
) -> Result<Changes> {
    let mut changes = Changes::default();
    let mut recognized = items
        .into_iter()
        .filter(|m| evidence::recognized(m.r#type))
        .peekable();
    if recognized.peek().is_none() {
        return Ok(changes);
    }
    let limit = limits(store)?;
    let header = context.header;
    let now = (header.time.seconds, header.time.nanos);
    for item in recognized {
        let validator = item.validator.context("missing evidence validator")?;
        let time = item.time.context("missing evidence time")?;
        validate_timestamp(time.seconds, time.nanos).context("invalid evidence time")?;
        let address = validator.address;
        ensure!(address.len() == 20, "invalid evidence consensus address");
        let infraction = evidence::Equivocation {
            kind: item.r#type,
            height: item.height,
            time: (time.seconds, time.nanos),
            power: validator.power,
        };
        let mut keeper = Adapter {
            store,
            changes: &mut changes,
            context,
            address: &address,
            signing_key: address_key(slashing::SIGNING_INFO, &length_prefixed(&address)?),
            record: Equivocation {
                height: item.height,
                time: Some(time),
                power: validator.power,
                consensus_address: bech32::encode(
                    "osmovalcons",
                    address.to_base32(),
                    Variant::Bech32,
                )?,
            },
        };
        infraction
            .handle(
                crate::MODULES.evidence,
                &mut keeper,
                header.height,
                now,
                limit,
            )
            .map_err(|error| match error {
                Error::Keeper(error) => error,
                Error::MissingValidator => anyhow::anyhow!("missing evidence validator in staking"),
                Error::MissingSigningInfo => anyhow::anyhow!("missing evidence signing info"),
            })?;
    }
    Ok(changes)
}

struct Adapter<'a, 'b, S> {
    store: &'a S,
    changes: &'a mut Changes,
    context: &'a mut BlockContext<'b>,
    address: &'a [u8],
    signing_key: Vec<u8>,
    record: Equivocation,
}

impl<S: Store> Adapter<'_, '_, S> {
    fn signing(&self) -> Result<SigningInfo> {
        let raw = self
            .changes
            .get(self.store, "slashing", &self.signing_key)?
            .context("missing evidence signing info")?;
        let info: SigningInfo = decode(&raw)?;
        ensure!(
            info.address == self.record.consensus_address,
            "wrong signing address"
        );
        Ok(info)
    }

    fn save(&mut self, info: &SigningInfo) {
        self.changes
            .set("slashing", self.signing_key.clone(), info.encode_to_vec());
    }
}

impl<S: OrderedStore> Keeper for Adapter<'_, '_, S> {
    type Error = anyhow::Error;

    fn validator(&mut self) -> Result<Option<Validator>> {
        let state = self.changes.overlay(self.store);
        let Some((_, validator)) = staking::power::find_by_consensus(&state, self.address)? else {
            return Ok(None);
        };
        let status = BondStatus::from_i32(validator.status);
        ensure!(
            status != BondStatus::Unspecified,
            "invalid evidence validator status"
        );
        Ok(Some(Validator {
            has_operator: !validator.operator_address.is_empty(),
            unbonded: status == BondStatus::Unbonded,
            jailed: validator.jailed,
        }))
    }

    fn has_pubkey(&mut self) -> Result<bool> {
        let key = address_key(slashing::ADDR_PUBKEY, &length_prefixed(self.address)?);
        Ok(self.changes.get(self.store, "slashing", &key)?.is_some())
    }

    fn has_signing_info(&mut self) -> Result<bool> {
        Ok(self
            .changes
            .get(self.store, "slashing", &self.signing_key)?
            .is_some())
    }

    fn is_tombstoned(&mut self) -> Result<bool> {
        Ok(self.signing()?.tombstoned)
    }

    fn slash(&mut self, power: i64, distribution_height: i64) -> Result<()> {
        let state = self.changes.overlay(self.store);
        let params = super::votes::params(&state)?;
        let fraction = LegacyDec::unmarshal(&params.slash_fraction_double_sign)?;
        let writes = staking::slash::apply(
            &state,
            self.context,
            self.address,
            power,
            distribution_height,
            &fraction,
        )?;
        self.changes.extend(writes);
        Ok(())
    }

    fn jail(&mut self) -> Result<()> {
        let (key, mut record) =
            staking::power::by_consensus(&self.changes.overlay(self.store), self.address)?;
        record.jailed = true;
        self.changes.set("staking", key, record.encode_to_vec());
        Ok(())
    }

    fn jail_until(&mut self, seconds: i64) -> Result<()> {
        let mut info = self.signing()?;
        info.jailed_until = prost_types::Timestamp { seconds, nanos: 0 };
        self.save(&info);
        Ok(())
    }

    fn tombstone(&mut self) -> Result<()> {
        let mut info = self.signing()?;
        info.tombstoned = true;
        self.save(&info);
        Ok(())
    }

    fn persist(&mut self) -> Result<()> {
        let (key, bytes) = evidence::record(self.record.encode_to_vec());
        self.changes.set("evidence", key.to_vec(), bytes);
        Ok(())
    }
}
