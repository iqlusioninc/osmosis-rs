//! SDK authorization expiry runs before transaction authentication.

use anyhow::{Context as _, Result, ensure};
use celestia_proto::cosmos::authz::v1beta1::GrantQueueItem;
use cosmos_sdk_store::grants::{self, ExpiredAuthorization, Expiry};
use osmosis_state::{Changes, OrderedStore};

use super::decode;

const STORE: &str = "authz";
// Replay bounds are separate from the SDK row limit. Refuse an oversized
// candidate instead of committing only part of the required deletions.
const MAX_ROWS: usize = 4096;
const MAX_ITEM_BYTES: usize = 64 * 1024;
const MAX_KEY_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn prune(store: &impl OrderedStore, time: &[u8], changes: &mut Changes) -> Result<()> {
    let range = Expiry::Authz;
    let end = range.scan_end(time);
    let mut seek = vec![range.prefix()];
    let mut remaining = MAX_KEY_BYTES;
    let limit = grants::begin_block_limit(crate::SDK_VERSION);
    for count in 0..=MAX_ROWS {
        if limit == Some(count) {
            return Ok(());
        }
        // Seek into a gap, which also authenticates its right neighbor
        // for proof-backed replay. Every queue key carries two addresses.
        let Some(mut row) = store
            .first_in_range(STORE, &seek, &end, false)
            .context("read authz expiration queue")?
        else {
            return Ok(());
        };
        ensure!(row.key > seek && row.key < end, "invalid authz queue order");
        ensure!(
            count < MAX_ROWS && row.value.len() <= MAX_ITEM_BYTES,
            "authz expiration queue exceeds replay bounds"
        );
        let grant = ExpiredAuthorization::parse(&row.key).context("invalid authz queue key")?;
        let item: GrantQueueItem = decode(&row.value)?;
        grant.delete(item.msg_type_urls, |key| -> Result<()> {
            remaining = remaining
                .checked_sub(key.len())
                .context("authz deletion budget exceeded")?;
            changes.remove(STORE, key.to_vec());
            Ok(())
        })?;
        row.key.push(0);
        seek = row.key;
    }
    anyhow::bail!("authz queue did not terminate")
}

#[cfg(test)]
mod tests {
    use super::*;
    use osmosis_state::{Leaf, Neighbors, Store};
    use prost::Message;
    use std::collections::BTreeMap;

    #[derive(Default)]
    struct Queue(BTreeMap<Vec<u8>, Vec<u8>>);

    impl Store for Queue {
        fn get(&self, _: &str, _: &[u8]) -> Result<Option<Vec<u8>>> {
            anyhow::bail!("expiry must use ordered reads")
        }
    }

    impl OrderedStore for Queue {
        fn neighbors(&self, store: &str, key: &[u8]) -> Result<Neighbors> {
            assert_eq!(store, STORE);
            assert!(!self.0.contains_key(key));
            let right = self.0.range(key.to_vec()..).next().map(|(k, v)| Leaf {
                key: k.clone(),
                value: v.clone(),
            });
            Ok(Neighbors { left: None, right })
        }
    }

    const BEFORE: &[u8] = b"2026-12-27T16:00:00.000000000";
    const NOW: &[u8] = b"2026-12-27T16:00:00.000000001";

    #[test]
    fn drains_past_two_hundred_rows_but_keeps_the_exact_boundary() -> Result<()> {
        let mut queue = Queue::default();
        let mut expected = Changes::default();
        let urls = ["/delegate", "/send"];
        let value = GrantQueueItem {
            msg_type_urls: urls.map(str::to_owned).to_vec(),
        }
        .encode_to_vec();
        for target in 0..=201_u8 {
            let stamp = if target == 201 { NOW } else { BEFORE };
            let key = grants::authorization_expiry(stamp, &[1, 44], &[1, target]);
            queue.0.insert(key.clone(), value.clone());
            if target != 201 {
                expected.remove(STORE, key);
                for url in urls {
                    expected.remove(
                        STORE,
                        grants::authorization(&[1, 44], &[1, target], url.as_bytes()),
                    );
                }
            }
        }
        let mut changes = Changes::default();
        prune(&queue, NOW, &mut changes)?;
        assert!(changes.iter().eq(expected.iter()));
        assert_eq!(changes.iter().count(), 603);
        Ok(())
    }

    #[test]
    fn malformed_queued_grants_stop_replay() {
        let key = grants::authorization_expiry(BEFORE, &[1, 1], &[1, 2]);
        for (k, v) in [
            (key[..key.len() - 1].to_vec(), Vec::new()),
            (key.clone(), vec![0xff]),
            (key, vec![0; MAX_ITEM_BYTES + 1]),
        ] {
            let queue = Queue(BTreeMap::from([(k, v)]));
            let mut changes = Changes::default();
            assert!(prune(&queue, NOW, &mut changes).is_err());
            assert_eq!(changes.iter().count(), 0);
        }
    }
}
