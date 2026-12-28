//! Check a header trusted from height 5-31904920 when 5-31904924
//! is the latest stored state. Both records matter for verification.

use super::*;
use crate::replay::{Responses, recorded::Recording};
use celestia_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn verifies_the_trusted_set_and_the_later_consensus_time() -> Result<()> {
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
    let header = &block.block().header;
    let raw: TxRaw = decode(&block.block().data.txs[0].0)?;
    let body: TxBody = decode(&raw.body_bytes)?;
    let msg = &body.messages[0];
    assert_eq!(msg.type_url, UPDATE);
    let update: Update = decode(&msg.value)?;
    let run = |mutated: &Changes, writes: &mut Changes| {
        apply(
            &mutated.overlay(&parent),
            header,
            &update.signer,
            &msg.value,
            writes,
        )
    };
    let mut writes = Changes::default();
    let data = run(&Changes::default(), &mut writes)?;
    let responses: Responses = decode(&next.previous_results()[0].data)?;
    assert_eq!(responses.responses[0].value, data);
    assert_eq!(writes.iter().count(), 9);
    for (name, key, value) in writes.iter() {
        assert_eq!(after.get(name, key)?.as_deref(), value);
    }

    let key = |revision_height| {
        host::full_consensus_state_key(
            &update.id,
            &Height {
                revision_number: 5,
                revision_height,
            },
        )
    };
    let replace = |height, state: Consensus| {
        let mut changes = Changes::default();
        let wrapper = Any {
            type_url: CONSENSUS.into(),
            value: state.encode_to_vec(),
        };
        changes.set(STORE, key(height), wrapper.encode_to_vec());
        changes
    };
    let reject = |mutated: &Changes, expected: &str| -> Result<()> {
        let mut changes = Changes::default();
        let err = run(mutated, &mut changes)
            .err()
            .context("accepted inconsistent client data")?;
        assert!(err.to_string().contains(expected), "{err:#}");
        assert_eq!(changes.iter().count(), 0);
        Ok(())
    };
    let mut prior = Consensus::load(&parent, &key(31_904_920))?;
    prior.next_validators_hash[0] ^= 1;
    reject(&replace(31_904_920, prior), "trusted validator set")?;
    let mut missing = Changes::default();
    missing.remove(STORE, key(31_904_924));
    reject(&missing, "missing ibc key")?;
    let mut latest = Consensus::load(&parent, &key(31_904_924))?;
    latest.time = Consensus::load(&after, &key(31_904_925))?.time;
    reject(&replace(31_904_924, latest.clone()), "consensus time")?;
    latest.time.seconds += 1;
    reject(&replace(31_904_924, latest), "consensus time")?;
    Ok(())
}
