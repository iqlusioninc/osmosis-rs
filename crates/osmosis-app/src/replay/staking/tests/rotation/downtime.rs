//! Compare the full transition with the v33 keepers for a zero downtime
//! fraction, including the validator set that signs the next two commits.
use super::*;
use crate::replay::record_votes;
use ctypes::{Block, Commit, CommitSig, Header, PubKey, ValidatorSet};

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Downtime {
    parent: Rows,
    cases: Vec<Votes>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Votes {
    history: Vec<String>,
    name: String,
    height: i64,
    votes: String,
    before: Rows,
    #[serde(rename = "Final")]
    expected: Rows,
    bonded: i64,
}

fn sample_votes() -> Result<Downtime> {
    Ok(serde_json::from_str(include_str!("downtime.json"))?)
}

fn operator_key(index: u8) -> Result<Vec<u8>> {
    Ok(address_key(
        keys::VALIDATORS,
        &length_prefixed(&[index; 20])?,
    ))
}

pub(super) fn member(index: u8, power: i64) -> ctypes::Validator {
    ctypes::Validator::new(PubKey::Ed25519([9 + index; 32]), power)
}

pub(super) fn block_at(
    height: i64,
    votes: &str,
    previous: &ValidatorSet,
    next: &ValidatorSet,
) -> Block {
    let signatures = votes
        .bytes()
        .zip(&previous.validators)
        .map(|(v, member)| {
            if v == b'm' {
                CommitSig::absent()
            } else {
                CommitSig {
                    validator_address: member.address.clone(),
                    block_id_flag: ctypes::BLOCK_ID_FLAG_COMMIT,
                    ..Default::default()
                }
            }
        })
        .collect();
    let header = Header {
        height,
        time: Time::from_unix(1_750_000_000, 123_456_789),
        next_validators_hash: next.hash(),
        ..Default::default()
    };
    Block::new(
        header,
        Default::default(),
        Default::default(),
        Some(Commit {
            height: height - 1,
            signatures,
            ..Default::default()
        }),
    )
}

const INITIAL: i64 = 100_000_000;

fn before(fixture: &Downtime, case: &Votes) -> Result<Changes> {
    let mut base = records(&fixture.parent)?;
    base.extend(records(&case.before)?);
    for pool in [BONDED_POOL, NOT_BONDED_POOL] {
        base.set("bank", balance(pool)?, INITIAL.to_string().into_bytes());
    }
    Ok(base)
}

#[test]
fn vote_window_jail_and_end_block_match_go() -> Result<()> {
    let fixture = sample_votes()?;
    let previous = ValidatorSet::new(&[member(1, 9), member(2, 8)])?;
    assert_eq!(fixture.cases.len(), 6);
    for case in &fixture.cases {
        let base = before(&fixture, case)?;
        let parent = base.overlay(&Empty);
        let block = block_at(case.height, &case.votes, &previous, &previous);
        let mut writes =
            record_votes(&parent, &block, &previous).with_context(|| case.name.clone())?;
        power::finish_block(&parent, &block.header, &mut writes)?;
        assert_eq!(delta(&parent, &writes)?, case.expected, "{}", case.name);
        let result = writes.overlay(&parent);
        for (pool, change) in [(BONDED_POOL, case.bonded), (NOT_BONDED_POOL, -case.bonded)] {
            assert_eq!(
                read(&result, "bank", &balance(pool)?)?,
                (INITIAL + change).to_string().as_bytes()
            );
        }
        if case.name == "single_jail" {
            let jailed: Validator = decode(&read(&result, STORE, &operator_key(1)?)?)?;
            assert!(jailed.jailed);
            assert_eq!(jailed.status, BondStatus::Unbonding as i32);
            // Consensus still reports the old signer during the update
            // delay. No further misses may be written for the jailed key.
            let next = ValidatorSet::new(&[member(2, 8), member(3, 7)])?;
            for lag in 1..=2 {
                let delayed = block_at(case.height + lag, "ms", &previous, &next);
                let ignored = record_votes(&result, &delayed, &previous)?;
                assert_eq!(ignored.iter().count(), 0);
            }
        }
    }
    Ok(())
}

#[test]
fn downtime_rejects_an_out_of_range_slash_fraction() -> Result<()> {
    use celestia_proto::cosmos::slashing::v1beta1::Params as SlashingParams;
    let fixture = sample_votes()?;
    let case = fixture
        .cases
        .iter()
        .find(|c| c.name == "single_jail")
        .context("missing single jail")?;
    let mut base = before(&fixture, case)?;
    let mut params: SlashingParams = decode(&read(&base.overlay(&Empty), "slashing", &[0])?)?;
    params.slash_fraction_downtime = b"1000000000000000001".to_vec();
    base.set("slashing", vec![0], params.encode_to_vec());
    let previous = ValidatorSet::new(&[member(1, 9), member(2, 8)])?;
    let block = block_at(case.height, &case.votes, &previous, &previous);
    let error = record_votes(&base.overlay(&Empty), &block, &previous)
        .err()
        .context("accepted out-of-range fraction")?;
    assert_eq!(error.to_string(), "invalid slash fraction");
    Ok(())
}

#[test]
fn jail_clears_old_chunks_and_stops_at_the_scan_limit() -> Result<()> {
    use cosmos_sdk_slashing::{Chunk, MissedBlocks};
    let fixture = sample_votes()?;
    let case = fixture
        .cases
        .iter()
        .find(|c| c.name == "single_jail")
        .context("missing single jail")?;
    let previous = ValidatorSet::new(&[member(1, 9), member(2, 8)])?;
    let block = block_at(case.height, &case.votes, &previous, &previous);
    let mut base = before(&fixture, case)?;
    let layout = MissedBlocks::for_sdk(crate::SDK_VERSION);
    let cons = &previous.validators[0].address;
    // Chunks from a larger previous window survive until the prefix
    // is cleared. They count towards the same per-validator read bound.
    for id in 2..1024 {
        base.set(
            "slashing",
            layout.key(cons, 1024 * id)?,
            Chunk::default().encode(),
        );
    }
    let parent = base.overlay(&Empty);
    let writes = record_votes(&parent, &block, &previous)?;
    let prefix = layout.validator_prefix(cons)?;
    let end = cosmos_sdk_store::prefix_end(&prefix).context("bitmap end")?;
    assert!(
        writes
            .overlay(&parent)
            .first_in_range("slashing", &prefix, &end, false)?
            .is_none()
    );

    let mut extra = Changes::default();
    extra.set(
        "slashing",
        layout.key(cons, 1024 * 1024)?,
        Chunk::default().encode(),
    );
    let error = record_votes(&extra.overlay(&parent), &block, &previous)
        .err()
        .context("accepted oversized scan")?;
    assert_eq!(error.to_string(), "too many missed vote chunks");
    Ok(())
}

// TrackHistoricalInfo observes the newly jailed operator before EndBlock
// replaces it in the power index. That history must still be readable at H+1.
#[test]
fn history_after_vote_penalties_matches_the_go_staking_keeper() -> Result<()> {
    use crate::replay::begin;
    use celestia_proto::cosmos::staking::v1beta1::HistoricalInfo;
    let fixture = sample_votes()?;
    let signers = ValidatorSet::new(&[member(1, 9), member(2, 8)])?;
    for case in &fixture.cases {
        let mut base = before(&fixture, case)?;
        let mut block = block_at(case.height, &case.votes, &signers, &signers);
        block.header.validators_hash = signers.hash();
        let mut earlier = block.header.clone();
        earlier.height -= 1;
        let old = base.overlay(&Empty);
        let previous = HistoricalInfo {
            header: Some(decode(&earlier.to_proto().encode_to_vec())?),
            valset: vec![
                decode(&read(&old, STORE, &operator_key(1)?)?)?,
                decode(&read(&old, STORE, &operator_key(2)?)?)?,
            ],
        };
        let history_key = |h| keys::historical_info(crate::SDK_VERSION.store_layout(), h);
        base.set(STORE, history_key(earlier.height), previous.encode_to_vec());
        let parent = base.overlay(&Empty);
        let mut writes = Changes::default();
        let staged = begin::prepare_history(&parent, &block.header, &mut writes, Some(&signers))?;
        let changes = crate::replay::votes::apply(
            &parent,
            &block,
            &signers,
            staged.active(),
            &mut crate::replay::BlockContext::new(&block.header),
        )?;
        writes.extend(changes);
        staged.persist(&mut writes)?;
        let raw = read(&writes.overlay(&parent), STORE, &history_key(case.height))?;
        let actual: HistoricalInfo = decode(&raw)?;
        let rows: Vec<_> = actual
            .valset
            .iter()
            .map(|val| hex::encode(val.encode_to_vec()))
            .collect();
        assert_eq!(rows, case.history, "{}", case.name);
        if case.name == "single_jail" {
            power::finish_block(&parent, &block.header, &mut writes)?;
            let after = writes.overlay(&parent);
            let next = ValidatorSet::new(&[member(2, 8), member(3, 7)])?;
            let mut following = block.header.clone();
            following.height += 1;
            following.next_validators_hash = next.hash();
            let mut pending = Changes::default();
            let h = begin::prepare_history(&after, &following, &mut pending, Some(&signers))?;
            assert_eq!(ValidatorSet::new(h.active())?.hash(), next.hash());
            h.persist(&mut pending)?;
            let raw = read(
                &pending.overlay(&after),
                STORE,
                &history_key(following.height),
            )?;
            let latest: HistoricalInfo = decode(&raw)?;
            assert_eq!(latest.valset.len(), 2);
            assert!(latest.valset.iter().all(|v| !v.jailed));
        }
    }
    Ok(())
}
