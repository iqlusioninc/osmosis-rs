//! Deliver an authenticated historical header with a newer client tip in
//! the block cache. The original recording supplies the trusted validator set.

use super::*;
use crate::replay::recorded::Recording;
use celestia_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
use osmosis_state::{Leaf, Neighbors};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

// The recording proves individual consensus records. The two iteration
// entries are supplied by the overlay, as in a pair of same-block updates.
struct Points<'a, S>(&'a S);

impl<S: Store> Store for Points<'_, S> {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.0.get(name, key)
    }
}

impl<S: Store> OrderedStore for Points<'_, S> {
    fn first_in_range(&self, name: &str, _: &[u8], _: &[u8], _: bool) -> Result<Option<Leaf>> {
        ensure!(name == STORE, "unexpected scan");
        Ok(None)
    }

    fn neighbors(&self, _: &str, _: &[u8]) -> Result<Neighbors> {
        anyhow::bail!("unexpected neighbor query")
    }
}

#[test]
fn verified_header_fills_only_a_consistent_gap() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/advance-79256563.json"
    ))?);
    let hash = hex::decode("9937ADFF62B12BE64636D1BBD5695B0B4DFE7F05C70CBD932450D8CFA8C1A087")?;
    let mut chain = Follower::new(&rpc, 79_256_563, &hash, Config::default())?;
    let now = Time::from_unix(1_798_388_000, 0);
    let block = chain.advance(&rpc, now)?;
    let next = chain.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    let raw: TxRaw = decode(&block.block().data.txs[0].0)?;
    let body: TxBody = decode(&raw.body_bytes)?;
    let msg = &body.messages[0];
    let update: Update = decode(&msg.value)?;
    let points = Points(&parent);
    let run = |cache: &Changes, writes: &mut Changes| {
        apply(
            &cache.overlay(&points),
            &block.block().header,
            &update.signer,
            &msg.value,
            writes,
        )
    };
    let client_key = host::full_client_state_key(&update.id);
    let mut wrapper: Any = decode(&read(&parent, STORE, &client_key)?)?;
    let mut client: Client = decode(&wrapper.value)?;
    let prev = wire_height(&client.latest);
    let candidate = WireHeight::new(5, 31_904_925);
    client.latest.revision_height = 31_904_926;
    let tip = wire_height(&client.latest);
    wrapper.value = client.encode_to_vec();
    let index = |h| tm_store::client_key(&update.id, &tm_store::iteration_key(h));
    let key = |h| host::full_consensus_state_key(&update.id, h);
    let signed = Consensus::load(&after, &key(candidate))?;
    let mut later = signed.clone();
    later.time.seconds += 1;
    let put = |cache: &mut Changes, h, state: &Consensus| {
        let record = Any {
            type_url: CONSENSUS.into(),
            value: state.encode_to_vec(),
        };
        cache.set(STORE, key(h), record.encode_to_vec());
    };
    let gap = || {
        let mut cache = Changes::default();
        cache.set(STORE, client_key.clone(), wrapper.encode_to_vec());
        put(&mut cache, tip, &later);
        for h in [prev, tip] {
            cache.set(STORE, index(h), tm_store::consensus_state_key(h));
        }
        cache
    };
    let mut cache = gap();
    let mut writes = Changes::default();
    run(&cache, &mut writes)?;
    assert_eq!(writes.iter().count(), 5);
    for (name, k, v) in writes.iter() {
        if k == client_key.as_slice() {
            assert_eq!(v, Some(wrapper.encode_to_vec().as_slice()));
        } else {
            assert_eq!(v, after.get(name, k)?.as_deref());
        }
    }
    cache.extend(writes);
    let mut duplicate = Changes::default();
    run(&cache, &mut duplicate)?;
    assert_eq!(duplicate.iter().count(), 0);

    let reject = |cache: &Changes, expected: &str| -> Result<()> {
        let mut writes = Changes::default();
        let error = run(cache, &mut writes)
            .err()
            .context("accepted inconsistent history")?;
        assert!(error.to_string().contains(expected), "{error:#}");
        assert_eq!(writes.iter().count(), 0);
        Ok(())
    };
    let mut conflict = signed.clone();
    conflict.next_validators_hash[0] ^= 1;
    put(&mut cache, candidate, &conflict);
    reject(&cache, "conflicting IBC consensus state")?;
    for h in [prev, tip] {
        let mut equal = gap();
        put(&mut equal, h, &signed);
        reject(&equal, "consensus time")?;
        let mut absent = gap();
        absent.remove(STORE, index(h));
        reject(&absent, "consensus index")?;
        let mut misdirected = gap();
        misdirected.set(STORE, index(h), tm_store::consensus_state_key(candidate));
        reject(&misdirected, "consensus index value")?;
    }
    Ok(())
}
