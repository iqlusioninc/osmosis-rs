//! Missed votes in the SDK fork used by Osmosis v33.

use anyhow::{Context as _, Result, ensure};
use bech32::{FromBase32 as _, Variant};
use ctypes::{BLOCK_ID_FLAG_ABSENT, BLOCK_ID_FLAG_COMMIT, BLOCK_ID_FLAG_NIL, Block, ValidatorSet};
use math::LegacyDec;
use osmosis_state::{Changes, Store};
use prost::Message;

use super::{decode, read};

const STORE: &str = "slashing";
const BITS: i64 = 1024;
const BYTES: usize = 8 + (BITS as usize / 8);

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
    let index = age % limits.window;
    let chunk = [&[0x10, 20][..], address, &(index / BITS).to_le_bytes()].concat();
    let mut bitmap = store.get(STORE, &chunk)?.unwrap_or_else(empty);
    if change_bit(&mut bitmap, usize::try_from(index % BITS)?, absent)? {
        info.missed = info
            .missed
            .checked_add(if absent { 1 } else { -1 })
            .context("missed votes overflow")?;
        ensure!(
            (0..=limits.window).contains(&info.missed),
            "inconsistent missed vote counter"
        );
        changes.set(STORE, chunk, bitmap);
        changes.set(STORE, key, info.encode_to_vec());
    }
    ensure!(
        age <= limits.window || info.missed <= limits.max_missed,
        "downtime jailing unsupported"
    );
    Ok(())
}

fn empty() -> Vec<u8> {
    let mut bytes = vec![0; BYTES];
    bytes[..8].copy_from_slice(&BITS.to_be_bytes());
    bytes
}

// bits-and-blooms/bitset encodes the length then big-endian uint64 words.
// Within each word bit zero is the least significant bit.
fn change_bit(bytes: &mut [u8], index: usize, absent: bool) -> Result<bool> {
    ensure!(
        bytes.len() == BYTES && bytes[..8] == BITS.to_be_bytes(),
        "malformed vote bitmap"
    );
    ensure!(index < BITS as usize, "vote index outside chunk");
    let byte = &mut bytes[8 + (index / 64) * 8 + 7 - (index % 64) / 8];
    let mask = 1 << (index % 8);
    if (*byte & mask != 0) == absent {
        return Ok(false);
    }
    *byte ^= mask;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_round_trip_in_big_endian_words() -> Result<()> {
        let mut bitmap = empty();
        for (bit, pos, expected) in [
            (0, 15, 1),
            (63, 8, 128),
            (64, 23, 1),
            (149, 29, 32),
            (1023, 128, 128),
        ] {
            assert!(change_bit(&mut bitmap, bit, true)?);
            assert_eq!(bitmap[pos], expected);
            assert!(!change_bit(&mut bitmap, bit, true)?);
            assert!(change_bit(&mut bitmap, bit, false)?);
            assert_eq!(bitmap, empty());
        }
        assert!(change_bit(&mut bitmap, 1024, true).is_err());
        bitmap[7] = 1;
        assert!(change_bit(&mut bitmap, 0, true).is_err());
        Ok(())
    }
}
