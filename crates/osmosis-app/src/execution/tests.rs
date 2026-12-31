use std::sync::Arc;

use ctypes::proto::types::BlockParams;
use kvdb::MemBackend;
use multistore::{Store as MultiStore, StoreKind};
use osmosis_state::STORES_V33;

use super::*;

fn seed() -> Result<Local> {
    let db = Arc::new(MemBackend::new());
    let mut stores = MultiStore::open(db.clone(), Default::default());
    for name in STORES_V33 {
        stores.mount_store(name, StoreKind::Iavl)?;
    }
    stores.get_store_mut(clock::STORE)?.tree_mut().set(
        clock::LAST.to_vec(),
        b"1970-01-01T00:00:01.000000000".to_vec(),
    )?;
    let params = ConsensusParams {
        block: Some(BlockParams {
            max_bytes: 1024,
            max_gas: 100,
        }),
        ..ConsensusParams::default()
    };
    stores
        .get_store_mut("consensus")?
        .tree_mut()
        .set(CONSENSUS_PARAMS.to_vec(), params.encode_to_vec())?;
    stores.commit()?;
    Local::load(db)
}

#[test]
fn rejects_a_non_local_chain() -> Result<()> {
    assert!(Osmosis::new(seed()?, "osmosis-1".to_owned()).is_err());
    let app = Osmosis::new(seed()?, CHAIN_ID.to_owned())?;
    assert_eq!(app.last_block()?.0, INITIAL_HEIGHT - 1);
    Ok(())
}

#[test]
fn proposal_and_check_tx_rejections_keep_the_parent_state() -> Result<()> {
    let app = Osmosis::new(seed()?, CHAIN_ID.to_owned())?;
    let parent = app.last_block()?;
    let next_time = Time::from_unix(2, 0);
    assert!(app.validate_proposal(INITIAL_HEIGHT, next_time, &[])?);
    assert!(!app.validate_proposal(INITIAL_HEIGHT, Time::from_unix(1, 0), &[])?);
    assert!(!app.validate_proposal(INITIAL_HEIGHT + 1, next_time, &[])?);
    let malformed_tx = vec![0xff];
    assert_ne!(app.check_tx(&malformed_tx)?.code, 0);
    assert!(!app.validate_proposal(INITIAL_HEIGHT, next_time, &[malformed_tx])?);
    assert_eq!(app.last_block()?, parent);
    assert!(app.validate_proposal(INITIAL_HEIGHT, next_time, &[])?);
    Ok(())
}

#[test]
fn rejects_an_inconsistent_finalization_parent() -> Result<()> {
    let mut app = Osmosis::new(seed()?, CHAIN_ID.to_owned())?;
    let parent = app.last_block()?;
    let validators = ValidatorSet::new(&[])?;
    let mut header = app.next_header(Time::from_unix(2, 0))?;
    header.app_hash.clear();
    let block = Block::new(header, Default::default(), Default::default(), None);
    assert!(
        app.finalize_block(&block, &validators, &validators)
            .is_err()
    );
    assert!(app.commit().is_err());
    assert_eq!(app.last_block()?, parent);
    Ok(())
}

#[test]
fn commit_persists_the_pending_transition_once() -> Result<()> {
    let mut app = Osmosis::new(seed()?, CHAIN_ID.to_owned())?;
    let (seed_height, parent_hash) = app.last_block()?;
    let mut changes = Changes::default();
    changes.set(
        clock::STORE,
        clock::LAST.to_vec(),
        b"1970-01-01T00:00:02.000000000".to_vec(),
    );
    let app_hash = app
        .state
        .prepare(INITIAL_HEIGHT, &parent_hash, &changes)?
        .hash()?;
    app.pending = Some(Pending {
        height: INITIAL_HEIGHT,
        parent_hash: parent_hash.clone(),
        app_hash,
        changes,
    });

    assert_eq!(app.last_block()?, (seed_height, parent_hash));
    assert_eq!(app.commit()?, 0);
    assert_eq!(app.last_block()?, (INITIAL_HEIGHT, app_hash.to_vec()));
    assert!(app.commit().is_err());
    Ok(())
}

#[test]
fn block_gas_follows_the_imported_limit() -> Result<()> {
    let app = Osmosis::new(seed()?, CHAIN_ID.to_owned())?;
    let params = app.consensus_params()?;
    check_block_gas(&params, [40, 60].into_iter())?;
    assert!(check_block_gas(&params, [40, 61].into_iter()).is_err());
    let mut receipt = ExecTxResult {
        gas_wanted: 101,
        gas_used: 80,
        ..ExecTxResult::default()
    };
    assert!(check_finalized_gas(&params, std::slice::from_ref(&receipt)).is_err());
    receipt.gas_wanted = 100;
    check_finalized_gas(&params, std::slice::from_ref(&receipt))?;
    receipt.gas_used = 101;
    assert!(check_finalized_gas(&params, &[receipt]).is_err());
    Ok(())
}
