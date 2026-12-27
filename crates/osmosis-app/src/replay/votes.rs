//! Missed votes in the SDK fork used by Osmosis v33.

use anyhow::{Context as _, Result, ensure};
use bech32::{FromBase32 as _, Variant};
use cosmos_sdk_slashing::{CHUNK_BITS, Chunk, MissedBlocks};
use ctypes::{BLOCK_ID_FLAG_ABSENT, BLOCK_ID_FLAG_COMMIT, BLOCK_ID_FLAG_NIL, Block, ValidatorSet};
use math::LegacyDec;
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{decode, read};

const STORE: &str = "slashing";
const MISSED: MissedBlocks = MissedBlocks::for_sdk(crate::SDK_VERSION);

#[derive(Clone, Message)]
struct Params {
    #[prost(int64, tag = "1")]
    window: i64,
    #[prost(bytes, tag = "2")]
    minimum: Vec<u8>,
}

#[derive(Clone, Message)]
struct SigningInfo {
    #[prost(string, tag = "1")]
    address: String,
    #[prost(int64, tag = "2")]
    start: i64,
    #[prost(int64, tag = "3")]
    offset: i64,
    #[prost(bytes, required, tag = "4")]
    jailed_until: Vec<u8>,
    #[prost(bool, tag = "5")]
    tombstoned: bool,
    #[prost(int64, tag = "6")]
    missed: i64,
}

struct Limits {
    window: i64,
    max_missed: i64,
}

impl Limits {
    fn load(store: &impl Store) -> Result<Self> {
        let p = Params::decode(read(store, STORE, &[0])?.as_slice())?;
        ensure!(
            p.window > 0 && (1..=19).contains(&p.minimum.len()),
            "invalid signing window"
        );
        let minimum = LegacyDec::unmarshal(&p.minimum)?;
        ensure!(
            !minimum.is_negative() && minimum <= LegacyDec::one(),
            "invalid minimum signing rate"
        );
        let required = minimum.checked_mul_int64(p.window)?.round_int64()?;
        Ok(Self {
            window: p.window,
            max_missed: p.window - required,
        })
    }
}

/// Derive the rolling vote updates from the previous height's validator set
/// and the block's last commit. An absent signature has no address, so the
/// order of validators must come from the authenticated set at H - 1.
pub fn record_votes(store: &impl Store, block: &Block, previous: &ValidatorSet) -> Result<Changes> {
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
    let limits = Limits::load(store)?;
    let mut changes = Changes::default();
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
        update(
            store,
            &mut changes,
            &limits,
            block.header.height,
            &v.address,
            absent,
        )?;
    }
    Ok(changes)
}

fn update(
    store: &impl Store,
    changes: &mut Changes,
    limits: &Limits,
    height: i64,
    address: &[u8],
    absent: bool,
) -> Result<()> {
    ensure!(address.len() == 20, "unexpected consensus address length");
    let key = [&[1, 20][..], address].concat();
    let mut info: SigningInfo = decode(&read(store, STORE, &key)?)?;
    let (hrp, data, variant) = bech32::decode(&info.address)?;
    ensure!(
        hrp == "osmovalcons" && variant == Variant::Bech32 && Vec::from_base32(&data)? == address,
        "signing address mismatch"
    );
    ensure!(!info.tombstoned, "tombstoned validator");
    ensure!(
        (0..=height).contains(&info.start),
        "invalid validator start height"
    );
    ensure!(
        (0..=limits.window).contains(&info.missed),
        "bad missed vote count"
    );
    // Osmosis indexes by height relative to bonding, without incrementing
    // the legacy IndexOffset field each block.
    let age = height - info.start;
    let vote = MISSED
        .position(limits.window, height, info.start, info.offset)
        .context("invalid signing window")?;
    let chunk = MISSED.key(address, vote.index)?;
    let stored = store.get(STORE, &chunk)?;
    let mut bitmap = stored
        .as_deref()
        .map(Chunk::from_canonical)
        .transpose()
        .context("malformed vote bitmap")?
        .unwrap_or_default();
    let bit = usize::try_from(vote.index % CHUNK_BITS)?;
    if bitmap.set(bit, absent)? {
        info.offset = vote.next_offset;
        info.missed = info
            .missed
            .checked_add(if absent { 1 } else { -1 })
            .context("missed votes overflow")?;
        ensure!(
            (0..=limits.window).contains(&info.missed),
            "inconsistent missed vote counter"
        );
        changes.set(STORE, chunk, bitmap.encode());
        changes.set(STORE, key, info.encode_to_vec());
    }
    ensure!(
        age <= limits.window || info.missed <= limits.max_missed,
        "downtime jailing unsupported"
    );
    Ok(())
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
