//! Osmosis v33's recovery lock and permanent freeze. Replay supports
//! ordinary self-paid transactions only. A recovery transaction requires
//! special authorization and a separate fee payer, so it must stop replay.

use std::sync::OnceLock;

use anyhow::{Result, ensure};
use cosmos_sdk_types::address::{AddressSet, ListError};
use ctypes::Header;

use super::balances;

const ACTIVATION_HEIGHT: i64 = 75_640_600;
const EXPIRY_SECONDS: i64 = 1_806_451_200;
// Pinned by Osmosis v33 app/recoverylock/params.json.
const RECOVERY: &str = "osmo1atuap9kfnt6y8ykvn3437e7j3z8qffh3gsqtcw";
const LISTED: &str = include_str!("restrictions/listed.txt");
const FROZEN: &str = include_str!("restrictions/frozen.txt");

type Cached = OnceLock<Result<AddressSet, ListError>>;

fn accounts(cache: &'static Cached, text: &'static str) -> Result<&'static AddressSet> {
    let set = cache.get_or_init(|| {
        AddressSet::parse(text, |line| {
            balances::address(line).ok().filter(|addr| addr.len() == 20)
        })
    });
    Ok(set.as_ref().map_err(|e| *e)?)
}

pub(super) fn recovery_locked(height: i64, seconds: i64, owner: &[u8]) -> Result<bool> {
    static TEMPORARY: Cached = OnceLock::new();
    Ok(height >= ACTIVATION_HEIGHT
        && seconds < EXPIRY_SECONDS
        && accounts(&TEMPORARY, LISTED)?.contains(owner))
}

pub(super) fn is_recovery(address: &[u8]) -> Result<bool> {
    Ok(address == balances::address(RECOVERY)?)
}

pub(super) fn frozen(height: i64, sender: &[u8]) -> Result<bool> {
    static PERMANENT: Cached = OnceLock::new();
    Ok(height >= ACTIVATION_HEIGHT && accounts(&PERMANENT, FROZEN)?.contains(sender))
}

/// Apply to both the outer signer and the owner of an authorized action.
/// The clock comes from the verified block, never from the local machine.
pub(super) fn check_signer(header: &Header, sender: &[u8]) -> Result<()> {
    ensure!(!frozen(header.height, sender)?, "frozen Osmosis signer");
    ensure!(
        !recovery_locked(header.height, header.time.seconds, sender)?,
        "recovery lock transaction unsupported"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use ctypes::Time;
    use sha2::{Digest as _, Sha256};

    fn first(text: &str) -> Result<Vec<u8>> {
        let line = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with('#'))
            .context("missing release account")?;
        balances::address(line)
    }

    #[test]
    fn release_lists_match_the_v33_inputs() -> Result<()> {
        for (text, count, digest) in [
            (
                LISTED,
                84_002,
                "8e9f4b9ef0787a8efd31f8de7a1c68bb5efb1359a1ee5f99c9d35be75bc40107",
            ),
            (
                FROZEN,
                64,
                "2109d55a8ad0c8926414c6de8f70d6205a380df02a57fefd77b21764dfb8ab3a",
            ),
        ] {
            assert_eq!(hex::encode(Sha256::digest(text.as_bytes())), digest);
            let set = AddressSet::parse(text, |line| {
                balances::address(line).ok().filter(|a| a.len() == 20)
            })?;
            assert_eq!(set.len(), count);
        }
        Ok(())
    }

    #[test]
    fn only_the_recovery_lock_expires() -> Result<()> {
        let listed = first(LISTED)?;
        let frozen = first(FROZEN)?;
        let mut header = Header {
            height: ACTIVATION_HEIGHT - 1,
            time: Time::from_unix(EXPIRY_SECONDS - 1, 999_999_999),
            ..Default::default()
        };
        check_signer(&header, &listed)?;
        check_signer(&header, &frozen)?;
        header.height += 1;
        assert!(check_signer(&header, &frozen).is_err());
        assert!(check_signer(&header, &listed).is_err());
        check_signer(&header, &[1; 20])?;
        header.time = Time::from_unix(EXPIRY_SECONDS, 0);
        check_signer(&header, &listed)?;
        assert!(check_signer(&header, &frozen).is_err());
        Ok(())
    }
}
