//! Missed votes in the SDK fork used by Osmosis v33.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::slashing::v1beta1::Params;
use cosmos_sdk_math::LegacyDec;
use cosmos_sdk_slashing::params::minimum_signed;
use std::collections::BTreeSet;

mod jail;
use cosmos_sdk_slashing::{Chunk, Downtime, MissedBlocks, SigningWindow};
use cosmos_sdk_store::{address_key, length_prefixed, slashing};
use ctypes::{BLOCK_ID_FLAG_ABSENT, BLOCK_ID_FLAG_COMMIT, BLOCK_ID_FLAG_NIL, Block, ValidatorSet};
use osmosis_state::{Changes, OrderedStore, Store};
use prost::Message;

use super::{BlockContext, decode, read};

const STORE: &str = "slashing";
const MISSED: MissedBlocks = MissedBlocks::for_sdk(crate::SDK_VERSION);

pub(super) type SigningInfo = cosmos_sdk_slashing::SigningInfo<prost_types::Timestamp>;

// The slashing hook resets the starting height on a rebond but
// preserves the vote cursor, jail and missed-block history.
pub(super) fn after_bond(
    store: &impl Store,
    writes: &mut Changes,
    address: &[u8],
    height: i64,
) -> Result<()> {
    use bech32::{ToBase32 as _, Variant};

    let key = address_key(slashing::SIGNING_INFO, &length_prefixed(address)?);
    let previous = store
        .get(STORE, &key)?
        .as_deref()
        .map(decode::<SigningInfo>)
        .transpose()?;
    let info =
        SigningInfo::after_bond(previous, height, prost_types::Timestamp::default(), || {
            bech32::encode("osmovalcons", address.to_base32(), Variant::Bech32)
        })?;
    writes.set(STORE, key, info.encode_to_vec());
    Ok(())
}

struct Limits {
    window: i64,
    min_signed: i64,
}

impl Limits {
    fn from_params(p: &Params) -> Result<Self> {
        ensure!(
            p.signed_blocks_window > 0 && (1..=19).contains(&p.min_signed_per_window.len()),
            "invalid signing window"
        );
        let minimum = LegacyDec::unmarshal(&p.min_signed_per_window)?;
        ensure!(
            !minimum.is_negative() && minimum <= LegacyDec::one(),
            "invalid minimum signing rate"
        );
        let required = minimum_signed(p.signed_blocks_window, &minimum)?;
        Ok(Self {
            window: p.signed_blocks_window,
            min_signed: required,
        })
    }
}

/// Derive the rolling vote updates from the previous height's validator set
/// and the block's last commit. An absent signature has no address, so the
/// order of validators must come from the authenticated set at H - 1.
pub fn record_votes(
    store: &impl OrderedStore,
    block: &Block,
    previous: &ValidatorSet,
) -> Result<Changes> {
    apply(
        store,
        block,
        previous,
        &[],
        &mut BlockContext::new(&block.header),
    )
}

pub(super) fn params(store: &impl Store) -> Result<Params> {
    Ok(Params::decode(read(store, STORE, &[0])?.as_slice())?)
}

pub(super) fn apply(
    store: &impl OrderedStore,
    block: &Block,
    previous: &ValidatorSet,
    active: &[ctypes::Validator],
    context: &mut BlockContext<'_>,
) -> Result<Changes> {
    let commit = block.last_commit.as_ref().context("missing commit")?;
    ensure!(
        commit.height.checked_add(1) == Some(block.header.height),
        "commit at wrong height"
    );
    let validators = &previous.validators;
    ensure!(
        !validators.is_empty() && validators.len() == commit.signatures.len(),
        "wrong previous validator count"
    );
    let params = params(store)?;
    let limits = Limits::from_params(&params)?;
    // History has already checked membership, power and jail flags
    // against the next set. A signer that has since left it can still
    // occur in either of the next two commits.
    let current: BTreeSet<_> = active.iter().map(|v| v.address.as_slice()).collect();
    let unchanged = current.is_empty() && previous.hash() == block.header.next_validators_hash;
    let mut changes = Changes::default();
    let mut charged = false;
    for (v, sig) in validators.iter().zip(&commit.signatures) {
        let absent = match sig.block_id_flag {
            BLOCK_ID_FLAG_ABSENT => {
                ensure!(
                    sig.validator_address.is_empty(),
                    "unexpected absent vote address"
                );
                true
            }
            BLOCK_ID_FLAG_COMMIT | BLOCK_ID_FLAG_NIL => {
                ensure!(
                    sig.validator_address == v.address,
                    "commit order differs from validator set"
                );
                false
            }
            _ => anyhow::bail!("unknown commit flag"),
        };
        // A prior charge can change a redelegation destination that
        // appears later in this commit. Read its updated jail status.
        if charged || (!unchanged && !current.contains(v.address.as_slice())) {
            let (_, validator) =
                super::staking::power::by_consensus(&changes.overlay(store), &v.address)?;
            if validator.jailed {
                continue;
            }
        }
        if let Some((info, penalty)) = update(
            store,
            &mut changes,
            &limits,
            block.header.height,
            &v.address,
            v.voting_power,
            absent,
        )? {
            jail::apply(
                store,
                &mut changes,
                &params,
                context,
                &v.address,
                info,
                penalty,
            )?;
            charged |= params.slash_fraction_downtime != b"0";
        }
    }
    Ok(changes)
}

fn update(
    store: &impl Store,
    changes: &mut Changes,
    limits: &Limits,
    height: i64,
    address: &[u8],
    power: i64,
    absent: bool,
) -> Result<Option<(SigningInfo, Downtime)>> {
    ensure!(address.len() == 20, "unexpected consensus address length");
    let key = address_key(slashing::SIGNING_INFO, &length_prefixed(address)?);
    let mut info: SigningInfo = decode(&read(store, STORE, &key)?)?;
    let signing = cosmos_sdk_types::address::bech32::Codec::Sdk("osmovalcons")
        .decode(info.address.as_bytes())?;
    ensure!(signing == address, "signing address mismatch");
    ensure!(!info.tombstoned, "tombstoned validator");
    ensure!(
        (0..=height).contains(&info.start_height),
        "invalid validator start height"
    );
    ensure!(
        (0..=limits.window).contains(&info.missed_blocks_counter),
        "bad missed vote count"
    );
    // Osmosis indexes by height relative to bonding, without incrementing
    // the legacy IndexOffset field each block.
    let vote = MISSED
        .position(limits.window, height, info.start_height, info.index_offset)
        .context("invalid signing window")?;
    let chunk = MISSED.key(address, vote.index)?;
    let stored = store.get(STORE, &chunk)?;
    let mut bitmap = stored
        .as_deref()
        .map(Chunk::from_canonical)
        .transpose()
        .context("malformed vote bitmap")?
        .unwrap_or_default();
    let update =
        MISSED.record_bitmap(&mut bitmap, vote.index, info.missed_blocks_counter, absent)?;
    ensure!(
        (0..=limits.window).contains(&update.counter),
        "inconsistent missed vote counter"
    );
    info.record_vote(vote, update);
    let signing = SigningWindow {
        start_height: info.start_height,
        size: limits.window,
        min_signed: limits.min_signed,
    };
    if let Some(penalty) = signing.downtime(height, update.counter, power) {
        // The jail clears the whole bitmap, including this vote. A
        // first block past the height threshold can jail even when
        // neither the counter nor the current bit changed.
        return Ok(Some((info, penalty)));
    }
    if update.write_vote {
        changes.set(STORE, chunk, bitmap.encode());
    }
    if update.write_signing_info {
        changes.set(STORE, key, info.encode_to_vec());
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osmosis_cursor_tracks_bond_height_and_keeps_offset() -> Result<()> {
        let vote = MISSED.position(2000, 3125, 100, 7).context("position")?;
        assert_eq!(vote.index, 1025);
        assert_eq!(vote.next_offset, 7);
        let address = [0x42; 20];
        let expected = [&[0x10, 20][..], &address, &1i64.to_le_bytes()].concat();
        assert_eq!(MISSED.key(&address, vote.index)?, expected);
        Ok(())
    }

    #[test]
    fn unchanged_votes_skip_both_writes_and_keep_index_offset() -> Result<()> {
        use bech32::{ToBase32 as _, Variant};
        struct Votes {
            key: Vec<u8>,
            info: SigningInfo,
            chunk: Vec<u8>,
        }

        impl Store for Votes {
            fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                ensure!(store == STORE, "unexpected store");
                if key == self.key {
                    return Ok(Some(self.info.encode_to_vec()));
                }
                ensure!(key == self.chunk, "unexpected chunk");
                Ok(None)
            }
        }

        let address = [0x42; 20];
        let state = Votes {
            key: [&[1, 20][..], &address].concat(),
            info: SigningInfo {
                address: bech32::encode("osmovalcons", address.to_base32(), Variant::Bech32)?,
                start_height: 100,
                index_offset: 7,
                jailed_until: prost_types::Timestamp {
                    seconds: 1_723_445_600,
                    nanos: 12,
                },
                ..Default::default()
            },
            chunk: MISSED.key(&address, 1025)?,
        };
        let limits = Limits {
            window: 2000,
            min_signed: 1000,
        };
        let mut changes = Changes::default();
        assert!(update(&state, &mut changes, &limits, 3125, &address, 6, false)?.is_none());
        assert_eq!(changes.iter().count(), 0);
        assert!(update(&state, &mut changes, &limits, 3125, &address, 6, true)?.is_none());
        assert_eq!(changes.iter().count(), 2);
        let next = changes
            .get(&state, STORE, &state.key)?
            .context("no signing info")?;
        let info = SigningInfo::decode(next.as_slice())?;
        assert_eq!(info.missed_blocks_counter, 1);
        assert_eq!(info.index_offset, 7);
        assert_eq!(info.start_height, state.info.start_height);
        assert_eq!(info.jailed_until, state.info.jailed_until);
        let proto = celestia_proto::cosmos::slashing::v1beta1::ValidatorSigningInfo::decode(
            next.as_slice(),
        )?;
        assert_eq!(proto.encode_to_vec(), next);
        let bitmap = changes
            .get(&state, STORE, &state.chunk)?
            .context("no bitmap")?;
        assert!(Chunk::from_canonical(&bitmap)?.get(1)?);
        Ok(())
    }

    #[test]
    fn positions_round_trip_in_big_endian_words() -> Result<()> {
        let mut bitmap = Chunk::default();
        for (bit, pos, expected) in [
            (0, 15, 1),
            (63, 8, 128),
            (64, 23, 1),
            (149, 29, 32),
            (1023, 128, 128),
        ] {
            assert!(bitmap.set(bit, true)?);
            assert_eq!(bitmap.encode()[pos], expected);
            assert!(!bitmap.set(bit, true)?);
            assert!(bitmap.set(bit, false)?);
            assert_eq!(bitmap, Chunk::default());
        }
        assert!(bitmap.set(1024, true).is_err());
        let mut bytes = bitmap.encode();
        bytes[7] = 1;
        assert!(Chunk::from_canonical(&bytes).is_err());
        Ok(())
    }
}
