//! Underlying lock links outlive the lockup keeper's period record.
//! A position update clears both links once the period has ended.

use anyhow::{Context as _, Result, ensure};
use ctypes::Time;
use osmosis_state::{Changes, Store};
use prost::Message;

use super::STORE;

// Read-only projection. Ownership, duration and the locked coins stay
// with the lockup keeper. Only the end time controls withdrawal.
#[derive(Clone, Message)]
struct PeriodLock {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(bytes, optional, tag = "4")]
    end: Option<Vec<u8>>,
}

fn position_key(id: u64) -> Vec<u8> {
    format!("\x0d{id}").into_bytes()
}

pub(super) fn check_new(store: &impl Store, id: u64) -> Result<()> {
    ensure!(
        store.get(STORE, &position_key(id))?.is_none(),
        "new position already has a lock"
    );
    Ok(())
}

pub(super) struct Links {
    position: Vec<u8>,
    lock: Vec<u8>,
}

impl Links {
    /// Match IsLockMature. An absent period is complete. Equal block
    /// and end times leave the position locked for the current block.
    pub(super) fn released(store: &impl Store, id: u64, now: Time) -> Result<Option<Self>> {
        let position = position_key(id);
        let Some(bytes) = store.get(STORE, &position)? else {
            return Ok(None);
        };
        let raw: [u8; 8] = bytes
            .as_slice()
            .try_into()
            .context("invalid position lock ID")?;
        let lock_id = u64::from_be_bytes(raw);
        ensure!(lock_id != 0, "zero position lock ID");
        let period = [b"\x02\xff".as_slice(), &raw].concat();
        if let Some(value) = store.get("lockup", &period)? {
            let record = PeriodLock::decode(value.as_slice())?;
            ensure!(record.id == lock_id, "inconsistent period lock ID");
            let end = record
                .end
                .as_deref()
                .map(super::super::time)
                .transpose()?
                .unwrap_or(Time::ZERO);
            ensure!(!end.is_zero() && end < now, "locked position");
        }
        let lock = format!("\x10{lock_id}").into_bytes();
        ensure!(
            store.get(STORE, &lock)?.as_deref() == Some(&id.to_be_bytes()[..]),
            "inconsistent lock position index"
        );
        Ok(Some(Self { position, lock }))
    }

    pub(super) fn remove(self, writes: &mut Changes) {
        writes.remove(STORE, self.position);
        writes.remove(STORE, self.lock);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::recorded::Recording;
    use osmosis_verify::chain::{Config, Follower};
    use osmosis_verify::state::State;

    #[test]
    fn removed_lock_and_both_position_links_match_signed_state() -> Result<()> {
        let rpc = Recording(serde_json::from_str(include_str!(
            "../../../../../osmosis-verify/tests/fixtures/position-lock-79266365.json"
        ))?);
        let hash = hex::decode("400894A59BBC60625B24E2075D460FCF8E134CE53DB3CC4DEAEA807A86989F6D")?;
        let mut follower = Follower::for_replay(&rpc, 79_266_365, &hash, Config::default())?;
        let clock = Time::from_unix(1_798_394_000, 0);
        let block = follower.advance(&rpc, clock)?;
        let next = follower.advance(&rpc, clock)?;
        let parent = State::new(&rpc, &block);
        let successor = State::new(&rpc, &next);
        let now = block.block().header.time;
        let id = 214_669;
        let owner = "osmo1t3ajryk6y5ljfk85yxhkut73f3ex0e42mk92jw";
        assert_eq!(super::super::owned(&parent, owner, id)?.pool, 1135);
        assert!(successor.get(STORE, b"\x08214669")?.is_none());
        let links = Links::released(&parent, id, now)?.context("missing retired lock")?;
        let mut changes = Changes::default();
        links.remove(&mut changes);
        assert_eq!(changes.iter().count(), 2);
        for key in [b"\x0d214669".as_slice(), b"\x101680691"] {
            assert!(parent.get(STORE, key)?.is_some());
            assert_eq!(
                changes.get(&parent, STORE, key)?,
                successor.get(STORE, key)?
            );
        }

        // Overlay a live period on the proven position. v33 uses a strict
        // comparison, and an unset Go time means unlocking has not begun.
        let lock_id = 1_680_691u64;
        let period = [b"\x02\xff".as_slice(), &lock_id.to_be_bytes()].concat();
        for (end, released) in [
            (None, false),
            // An explicit Go zero time is still locked. An explicitly
            // encoded empty Timestamp is the Unix epoch, which has passed.
            (
                Some(Time::from_unix(
                    cosmos_sdk_types::time::GO_ZERO_UNIX_SECONDS,
                    0,
                )),
                false,
            ),
            (Some(Time::from_unix(0, 0)), true),
            (Some(Time::from_unix(now.seconds, now.nanos + 1)), false),
            (Some(now), false),
            (Some(Time::from_unix(now.seconds, now.nanos - 1)), true),
        ] {
            let mut live = Changes::default();
            let record = PeriodLock {
                id: lock_id,
                end: end.map(|t| t.to_proto().encode_to_vec()),
            };
            live.set("lockup", period.clone(), record.encode_to_vec());
            let result = Links::released(&live.overlay(&parent), id, now);
            if released {
                assert!(result?.is_some());
            } else {
                assert!(result.is_err_and(|error| error.to_string().contains("locked position")));
            }
        }
        let mut wrong = Changes::default();
        wrong.set(
            STORE,
            b"\x101680691".to_vec(),
            (id + 1).to_be_bytes().to_vec(),
        );
        assert!(Links::released(&wrong.overlay(&parent), id, now).is_err());
        Ok(())
    }
}
