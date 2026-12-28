//! The second update of the same height also prunes an expired record.

use super::*;
use crate::replay::{Responses, recorded::Recording};
use celestia_proto::cosmos::tx::v1beta1::{TxBody, TxRaw};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn the_second_relayer_prunes_again_without_rewriting_the_client() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/auction-79256285.json"
    ))?);
    let hash = hex::decode("BF5293A4440C27F97FDEC291D45BC8B1AD53B610108BC0B18CB685A287DB57AF")?;
    let mut chain = Follower::new(&rpc, 79_256_285, &hash, Config::default())?;
    let now = Time::from_unix(1_798_381_200, 0);
    let block = chain.advance(&rpc, now)?;
    let next = chain.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let header = &block.block().header;
    let mut changes = Changes::default();
    for (tx_index, msg_index) in [(1, 1), (2, 0)] {
        let raw: TxRaw = decode(&block.block().data.txs[tx_index].0)?;
        let body: TxBody = decode(&raw.body_bytes)?;
        let msg = &body.messages[msg_index];
        assert_eq!(msg.type_url, UPDATE);
        let update: Update = decode(&msg.value)?;
        let mut writes = Changes::default();
        let data = apply(
            &changes.overlay(&parent),
            header,
            &update.signer,
            &msg.value,
            &mut writes,
        )?;
        let responses: Responses = decode(&next.previous_results()[tx_index].data)?;
        assert_eq!(responses.responses[msg_index].value, data);
        assert_eq!(writes.iter().filter(|(_, _, v)| v.is_none()).count(), 4);
        if tx_index == 2 {
            assert_eq!(writes.iter().count(), 4);
            let state_key = host::full_consensus_state_key(
                &update.id,
                &Height {
                    revision_number: 1,
                    revision_height: 30_821_356,
                },
            );
            let mut existing = read(&changes.overlay(&parent), STORE, &state_key)?;
            *existing
                .last_mut()
                .context("empty existing consensus state")? ^= 1;
            let mut forged = Changes::default();
            forged.set(STORE, state_key, existing);
            let changed = changes.overlay(&parent);
            let mut rejected = Changes::default();
            let error = apply(
                &forged.overlay(&changed),
                header,
                &update.signer,
                &msg.value,
                &mut rejected,
            );
            assert!(
                error.is_err_and(|e| e.to_string().contains("conflicting IBC consensus state"))
            );
            assert_eq!(rejected.iter().count(), 0);
        }
        changes.extend(writes);
    }
    assert_eq!(changes.iter().count(), 13);
    let after = State::new(&rpc, &next);
    for (store, key, value) in changes.iter() {
        assert_eq!(after.get(store, key)?.as_deref(), value);
    }
    Ok(())
}
