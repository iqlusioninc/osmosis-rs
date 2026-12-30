//! Compare Rust execution with separate pre- and post-state proofs.

#[path = "support/authz.rs"]
mod authz;

use anyhow::{Context as _, Result, ensure};
use osmosis_app::{Store as _, bank, replay};
use osmosis_verify::chain::{Config, Follower, Time, Verified};
use osmosis_verify::source::Source;
use osmosis_verify::state::State;
use serde_json::Value;

const HEIGHT: i64 = 79_255_001;
const TRUSTED: &str = "F4E4400B99D87B4A9B3821EDDEB27558AAADCBA48A5C55EFC1300B204FAB229A";
const NOW: Time = Time {
    seconds: 1_798_380_060,
    nanos: 0,
};

struct Recording(Value);

impl Recording {
    fn with_queues(base: Value) -> Result<Self> {
        Self(base)
            .proofs(include_str!("fixtures/fee-share-inputs.json"))?
            .proofs(include_str!("fixtures/staking-queues.json"))?
            .validator_proofs()
    }

    fn validator_proofs(self) -> Result<Self> {
        self.proofs(include_str!("fixtures/validator-queues.json"))?
            .proofs(include_str!("fixtures/authz-queues.json"))?
            .proofs(include_str!("fixtures/epoch-queues.json"))?
            .proofs(include_str!("fixtures/governance-queues.json"))?
            .proofs(include_str!("fixtures/twap-prune.json"))?
            .proofs(include_str!("fixtures/validators-replay.json"))
    }

    fn proofs(mut self, bytes: &str) -> Result<Self> {
        let extra: serde_json::Map<String, Value> = serde_json::from_str(bytes)?;
        self.0
            .as_object_mut()
            .context("expected RPC recording")?
            .extend(extra);
        Ok(self)
    }

    fn load() -> Result<Self> {
        let mut base: Value = serde_json::from_str(include_str!("fixtures/osmosis-79255001.json"))?;
        let extra: serde_json::Map<String, Value> =
            serde_json::from_str(include_str!("fixtures/replay-79255001.json"))?;
        base.as_object_mut()
            .context("expected RPC recording")?
            .extend(extra);
        Self::with_queues(base)?
            .proofs(include_str!("fixtures/slashing-79255001.json"))?
            .proofs(include_str!("fixtures/pricing-79255001.json"))
    }

    fn pair(&self) -> Result<(Verified, Verified)> {
        let mut follower = Follower::new(self, HEIGHT, &hex::decode(TRUSTED)?, Config::default())?;
        Ok((follower.advance(self, NOW)?, follower.advance(self, NOW)?))
    }
}

impl Source for Recording {
    fn get(&self, path: &str) -> Result<Value> {
        self.0
            .get(path)
            .cloned()
            .with_context(|| format!("missing recording for {path}"))
    }
}

// An accidental read of the post-state in the execution path must fail.
struct Before<'a>(&'a Recording, i64);
impl Source for Before<'_> {
    fn get(&self, path: &str) -> Result<Value> {
        ensure!(
            path.starts_with("/abci_query?") && path.contains(&format!("&height={}&", self.1)),
            "untrusted execution input"
        );
        self.0.get(path)
    }
}

fn balance_index(key: &[u8]) -> Vec<u8> {
    assert_eq!(key[0], 2);
    let (owner, denom) = key[1..].split_at(1 + usize::from(key[1]));
    [&[3][..], denom, &[0], owner].concat()
}

fn check_writes(
    changes: &osmosis_state::Changes,
    after: &State<'_>,
    count: usize,
    index_count: usize,
    store_count: usize,
) -> Result<()> {
    let mut stores = std::collections::BTreeSet::new();
    let mut wrote_updates = false;
    let mut indices = std::collections::BTreeSet::new();
    let mut balances = std::collections::BTreeSet::new();
    for (name, key, changed) in changes.iter() {
        stores.insert(name);
        if name == "staking" && key == [0x61] {
            // A stable validator set yields an empty ValidatorUpdates.
            // As with bank indices, the IAVL test covers the empty leaf.
            assert_eq!(changed, Some(&[][..]));
            wrote_updates = true;
            continue;
        }
        if name == "staking" && key.first() == Some(&0x33) {
            // Neighboring reverse-index leaves have empty values. ICS-23
            // cannot authenticate those gaps. Check the index against the
            // proven primary record, then check both in the local IAVL replay.
            ensure!(
                key.len() == 43 && key[1] == 20 && key[22] == 20,
                "unexpected staking index"
            );
            let primary = cosmos_sdk_store::staking::unbonding(&key[22..], &key[1..22]);
            let present = after.get(name, &primary)?.is_some();
            assert_eq!(changed, present.then_some(&[][..]));
            continue;
        }
        if name == "bank" && key.first() == Some(&3) {
            // ICS-23 does not accept empty values as membership proofs.
            // Check each index against its corresponding proven balance.
            // A full local replay also commits these leaves to the app hash.
            assert!(changed.is_none_or(<[u8]>::is_empty));
            indices.insert((key.to_vec(), changed.is_some()));
            continue;
        }
        let expected = after
            .get(name, key)
            .with_context(|| format!("prove {name}/{}", hex::encode(key)))?;
        assert_eq!(
            changed,
            expected.as_deref(),
            "{name} key {}",
            hex::encode(key)
        );
        if name == "bank" {
            balances.insert((balance_index(key), changed.is_some()));
        }
    }
    assert_eq!(wrote_updates, stores.contains("staking"));
    assert_eq!(indices, balances);
    assert_eq!(indices.len(), index_count);
    assert_eq!(changes.iter().count(), count);
    assert_eq!(stores.len(), store_count);
    Ok(())
}

#[test]
fn matches_transaction_response_and_every_proposed_write() -> Result<()> {
    let rpc = Recording::load()?;
    let (block, next) = rpc.pair()?;
    let before = Before(&rpc, HEIGHT);
    let parent = State::new(&before, &block);
    let transition = replay::execute(&parent, block.block(), block.previous_validators())?;
    transition.check_results(next.previous_results())?;
    let mut altered = next.previous_results().to_vec();
    altered[0].data.push(0);
    assert!(transition.check_results(&altered).is_err());
    assert!(transition.check_results(&[]).is_err());
    let mut failed = next.previous_results().to_vec();
    failed[0].code = 1;
    assert!(transition.check_results(&failed).is_err());
    let mut wrong_limit = next.previous_results().to_vec();
    wrong_limit[0].gas_wanted += 1;
    assert!(transition.check_results(&wrong_limit).is_err());
    let after = State::new(&rpc, &next);
    check_writes(&transition.changes, &after, 31, 7, 10)
}

#[test]
fn begin_block_requires_a_proof_of_the_first_authz_expiration() -> Result<()> {
    let mut rpc = Recording::load()?;
    let (block, _) = rpc.pair()?;
    let path =
        format!("/abci_query?path=%22/store/authz/key%22&data=0x02&height={HEIGHT}&prove=true");
    rpc.0
        .as_object_mut()
        .context("expected recording")?
        .remove(&path);
    let parent = State::new(&rpc, &block);
    let error = replay::execute(&parent, block.block(), block.previous_validators())
        .err()
        .context("replay skipped the authz expiration queue")?;
    assert!(format!("{error:#}").contains("authz"));
    Ok(())
}

#[test]
fn invalid_signatures_and_unsupported_blocks_fail_closed() -> Result<()> {
    let rpc = Recording::load()?;
    let (block, _) = rpc.pair()?;
    let state = State::new(&rpc, &block);
    let mut altered = block.block().clone();
    let last = altered.data.txs[0].0.last_mut().context("transaction")?;
    *last ^= 1;
    let error = replay::execute(&state, &altered, block.previous_validators())
        .err()
        .context("accepted bad signature")?;
    assert!(error.to_string().contains("invalid direct signature"));
    let mut multiple = block.block().clone();
    multiple.data.txs.push(block.block().data.txs[0].clone());
    assert!(replay::execute(&state, &multiple, block.previous_validators()).is_err());
    let mut missing = block.block().clone();
    missing.last_commit = None;
    assert!(replay::execute(&state, &missing, block.previous_validators()).is_err());
    let mut wrong_height = block.block().clone();
    wrong_height.header.height += 1;
    assert!(replay::execute(&state, &wrong_height, block.previous_validators()).is_err());

    Ok(())
}

#[test]
fn two_sequential_legacy_swaps_then_an_empty_block() -> Result<()> {
    let mut base: Value = serde_json::from_str(include_str!("fixtures/osmosis-79256000.json"))?;
    let extra: serde_json::Map<String, Value> =
        serde_json::from_str(include_str!("fixtures/replay-79256000.json"))?;
    base.as_object_mut()
        .context("expected recording")?
        .extend(extra);
    let source = Recording::with_queues(base)?
        .proofs(include_str!("fixtures/slashing-79256000.json"))?
        .proofs(include_str!("fixtures/slashing-79256001.json"))?
        .proofs(include_str!("fixtures/pricing-79256000.json"))?;
    let hash = hex::decode("D49153E2734C40806855958E4AD94D1D2E9863355794B268CBF12BF42BA3E8EA")?;
    let mut follower = Follower::new(&source, 79_256_000, &hash, Config::default())?;
    let now = Time::from_unix(1_798_380_900, 0);
    let swaps = follower.advance(&source, now)?;
    let empty = follower.advance(&source, now)?;
    let next = follower.advance(&source, now)?;
    assert_eq!(empty.txs, 0);
    let before = State::new(&source, &empty);
    let parent = State::new(&source, &swaps);
    assert_eq!(swaps.txs, 2);
    let pair = replay::execute(&parent, swaps.block(), swaps.previous_validators())?;
    pair.check_results(empty.previous_results())?;
    check_writes(&pair.changes, &before, 33, 8, 10)?;
    let mut reversed = swaps.block().clone();
    reversed.data.txs.reverse();
    let error = replay::execute(&parent, &reversed, swaps.previous_validators())
        .err()
        .context("transaction sequence accepted")?;
    assert!(error.to_string().contains("sequence mismatch"));
    let after = State::new(&source, &next);
    let transition = replay::execute(&before, empty.block(), empty.previous_validators())?;
    transition.check_results(next.previous_results())?;
    check_writes(&transition.changes, &after, 5, 0, 3)
}

#[test]
fn bank_transfer_sets_the_first_key_and_credits_an_empty_balance() -> Result<()> {
    let rpc = Recording::with_queues(serde_json::from_str(include_str!(
        "fixtures/bank-79255336.json"
    ))?)?
    .proofs(include_str!("fixtures/slashing-79255336.json"))?;
    let hash = hex::decode("51F2AB8F1BA13CB83925EF8E3B2D07FCE0928AC6DBC159A949AC9395F5C5B9E3")?;
    let mut follower = Follower::new(&rpc, 79_255_336, &hash, Config::default())?;
    let now = Time::from_unix(1_798_380_600, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let after = State::new(&rpc, &next);
    // The neighboring empty bank index prevents ICS-23 from verifying
    // the absence of the override. Replay must propagate that failure.
    let cause = parent
        .get("bank", b"\x04uosmo")
        .err()
        .context("unverified override")?;
    let failed = replay::execute(&parent, block.block(), block.previous_validators())
        .err()
        .context("ignored unavailable bank policy")?;
    assert_eq!(
        failed.root_cause().to_string(),
        cause.root_cause().to_string()
    );
    let mut policy = osmosis_state::Changes::default();
    policy.remove("bank", b"\x04uosmo".to_vec());
    let transition = replay::execute(
        &policy.overlay(&parent),
        block.block(),
        block.previous_validators(),
    )?;
    transition.check_results(next.previous_results())?;
    check_writes(&transition.changes, &after, 14, 3, 6)?;
    let recipient = hex::decode("02142584d335c1e3504aff2ef6c3dc9709e92d5d97e3756f736d6f")?;
    assert_eq!(parent.get("bank", &recipient)?, None);
    assert_eq!(after.get("bank", &recipient)?, Some(b"20000000".to_vec()));
    let owner = "osmo1ykzdxdwpudgy4lew7mpae9cfayk4m9lrzz3kqc";
    assert!(bank::balance(&parent, owner, "uosmo")?.is_zero());
    assert_eq!(
        bank::balance(&after, owner, "uosmo")?.to_string(),
        "20000000"
    );
    let account = "osmo1x4jptdyfg37cjxzjc9tgq7lfs26n3pzjj0l44j";
    assert!(
        bank::spendable_balance(&parent, owner, "uosmo")?
            .spendable
            .is_zero()
    );
    for (state, expected) in [(&parent, "25000000"), (&after, "4990900")] {
        let funds = bank::spendable_balance(state, account, "uosmo")?;
        assert_eq!(funds.total.to_string(), expected);
        assert_eq!(funds.spendable, funds.total);
    }
    let sender = hex::decode("01356415b489447d891852c156807be982b5388452")?;
    let before = parent.get("acc", &sender)?.context("sender account")?;
    let updated = after
        .get("acc", &sender)?
        .context("updated sender account")?;
    let pubkey = b"/cosmos.crypto.secp256k1.PubKey";
    assert!(!before.windows(pubkey.len()).any(|w| w == pubkey));
    assert!(updated.windows(pubkey.len()).any(|w| w == pubkey));

    let path = format!(
        "/abci_query?path=%22/store/bank/key%22&data=0x{}&height=79255336&prove=true",
        hex::encode(recipient)
    );
    let mut bad = rpc;
    let ops = &mut bad.0[&path]["response"]["proofOps"]["ops"];
    assert!(ops.is_array());
    *ops = Value::Null;
    assert!(bank::balance(&State::new(&bad, &block), owner, "uosmo").is_err());
    // A valid bank proof cannot replace a missing account proof.
    let path = format!(
        "/abci_query?path=%22/store/acc/key%22&data=0x{}&height=79255337&prove=true",
        hex::encode(sender)
    );
    let ops = &mut bad.0[&path]["response"]["proofOps"]["ops"];
    assert!(ops.is_array());
    *ops = Value::Null;
    let view = State::new(&bad, &next);
    assert_eq!(
        bank::balance(&view, account, "uosmo")?.to_string(),
        "4990900"
    );
    assert!(bank::spendable_balance(&view, account, "uosmo").is_err());
    Ok(())
}

#[test]
fn four_consecutive_swaps_use_one_parent_and_their_own_writes() -> Result<()> {
    const START: i64 = 79_255_657;
    let rpc = Recording::with_queues(serde_json::from_str(include_str!(
        "fixtures/native-79255657.json"
    ))?)?
    .proofs(include_str!("fixtures/slashing-79255657.json"))?
    .proofs(include_str!("fixtures/pricing-79255657.json"))?;
    let hash = hex::decode("4CAEABC6E3A4FF611C8BAFB8370DEA2C51383311A203B63B76BF0E3E91409944")?;
    let mut follower = Follower::new(&rpc, START, &hash, Config::default())?;
    let mut blocks = Vec::new();
    for _ in 0..5 {
        blocks.push(follower.advance(&rpc, Time::from_unix(1_798_380_900, 0))?);
    }

    // Execution has no access to the proof responses after START. The
    // second swap on pool 9 must use the reserves from the first one.
    let restricted = Before(&rpc, START);
    let parent = State::new(&restricted, &blocks[0]);
    let mut writes = osmosis_state::Changes::default();
    for pair in blocks.windows(2) {
        let block = &pair[0];
        let successor = &pair[1];
        assert_eq!(block.txs, 1);
        let result = replay::execute(
            &writes.overlay(&parent),
            block.block(),
            block.previous_validators(),
        )
        .with_context(|| format!("replaying {}", block.height()))?;
        result.check_results(successor.previous_results())?;
        let observed = State::new(&rpc, successor);
        let (count, indices) = if block.height() == START + 2 {
            (31, 7)
        } else {
            (28, 6)
        };
        check_writes(&result.changes, &observed, count, indices, 10)?;
        writes.extend(result.changes);
    }
    Ok(())
}

#[test]
fn one_vote_expires_as_another_validator_misses_a_block() -> Result<()> {
    let rpc = Recording::load()?;
    let mut follower = Follower::new(&rpc, HEIGHT, &hex::decode(TRUSTED)?, Config::default())?;
    let initial = follower.advance(&rpc, NOW)?;
    let prior = Before(&rpc, HEIGHT);
    let parent = State::new(&prior, &initial);
    let first = replay::execute(&parent, initial.block(), initial.previous_validators())?;
    let missed = follower.advance(&rpc, NOW)?;
    let successor = follower.advance(&rpc, NOW)?;
    let writes = replay::record_votes(
        &first.changes.overlay(&parent),
        missed.block(),
        missed.previous_validators(),
    )?;
    let after = State::new(&rpc, &successor);
    check_writes(&writes, &after, 4, 0, 1)?;
    for (index, chunk, offset, old, new) in [(1, 47_u64, 74, 16, 0), (6, 58, 29, 0, 32)] {
        let address = &missed.previous_validators().validators[index].address;
        let key = [&[0x10, 20][..], address, &chunk.to_le_bytes()].concat();
        let mut bitmap = parent
            .get("slashing", &key)?
            .context("missing prestate bitmap")?;
        assert_eq!(bitmap.len(), 136);
        assert_eq!(bitmap[offset], old);
        bitmap[offset] = new;
        assert_eq!(writes.get(&parent, "slashing", &key)?, Some(bitmap));
    }

    let mut wrong = missed.previous_validators().clone();
    wrong.validators.swap(6, 7);
    assert!(replay::record_votes(&parent, missed.block(), &wrong).is_err());
    wrong.validators.pop();
    assert!(replay::record_votes(&parent, missed.block(), &wrong).is_err());
    Ok(())
}

#[test]
fn tendermint_clients_advance_and_prune_expired_consensus_states() -> Result<()> {
    // Gitopia has revision zero. The other two clients have revision one
    // and different trusting periods, validator sets and trust fractions.
    let cases = [
        (
            79_255_004,
            "C1C2E21915DA6464ABA3BBB88949C0E7528E33DB68EA48DC2926024E2EBF2A53",
            include_str!("fixtures/ibc-79255004.json"),
            "clients/07-tendermint-2787/consensusStates/0-68407586",
        ),
        (
            79_255_006,
            "388109C544A0727ACF4E42CA082789A41060D4D8A318372057E47878FF82B53F",
            include_str!("fixtures/ibc-79255006.json"),
            "clients/07-tendermint-3589/consensusStates/1-8487148",
        ),
        (
            79_255_025,
            "9E37CEF07B6FFE3D739E42BF936A15DCAE62EA7AF9E4434BC4CD4FF05C228B9F",
            include_str!("fixtures/ibc-79255025.json"),
            "clients/07-tendermint-3499/consensusStates/1-9248586",
        ),
    ];
    for (height, anchor, data, trusted) in cases {
        let rpc = Recording::with_queues(serde_json::from_str(data)?)?;
        let mut follower = Follower::new(&rpc, height, &hex::decode(anchor)?, Config::default())?;
        let block = follower.advance(&rpc, NOW)?;
        let next = follower.advance(&rpc, NOW)?;
        let restricted = Before(&rpc, height);
        let parent = State::new(&restricted, &block);
        let result = replay::execute(&parent, block.block(), block.previous_validators())
            .with_context(|| format!("applying client update above {height}"))?;
        result.check_results(next.previous_results())?;
        let observed = State::new(&rpc, &next);
        let (count, stores) = if height == 79_255_004 {
            (23, 8)
        } else {
            (21, 7)
        };
        check_writes(&result.changes, &observed, count, 2, stores)?;
        let deleted = result
            .changes
            .iter()
            .filter(|(m, _, v)| *m == "ibc" && v.is_none())
            .count();
        assert_eq!(deleted, 4);

        // The last field of the stored consensus state is the hash of
        // the next validator set. A changed hash must stop verification.
        let mut prior = parent
            .get("ibc", trusted.as_bytes())?
            .context("trusted consensus state")?;
        *prior.last_mut().context("empty consensus state")? ^= 1;
        let mut wrong = osmosis_state::Changes::default();
        wrong.set("ibc", trusted.as_bytes().to_vec(), prior);
        let error = replay::execute(
            &wrong.overlay(&parent),
            block.block(),
            block.previous_validators(),
        )
        .err()
        .context("accepted incorrect trusted validators")?;
        assert!(
            error.to_string().contains("trusted validator set"),
            "{error:#}"
        );
    }
    Ok(())
}

#[test]
fn exact_output_matches_the_gamm_response_and_net_volume() -> Result<()> {
    let rpc = Recording::with_queues(serde_json::from_str(include_str!(
        "fixtures/exact-out-79255042.json"
    ))?)?
    .proofs(include_str!("fixtures/pricing-79255042.json"))?;
    let anchor = hex::decode("46453CC34C5C37719C87F441D60FA27425BC9647AB048B91256BB723EC0D036F")?;
    let mut follower = Follower::new(&rpc, 79_255_042, &anchor, Config::default())?;
    let block = follower.advance(&rpc, NOW)?;
    let next = follower.advance(&rpc, NOW)?;
    let restricted = Before(&rpc, 79_255_042);
    let state = State::new(&restricted, &block);
    let result = replay::execute(&state, block.block(), block.previous_validators())?;
    result.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    check_writes(&result.changes, &after, 33, 8, 10)
}

#[test]
fn completes_the_due_unbonding_from_verified_queue_proofs() -> Result<()> {
    const PARENT: i64 = 79_255_448;
    let rpc = Recording(serde_json::from_str(include_str!(
        "fixtures/unbonding-79255448.json"
    ))?)
    .validator_proofs()?;
    let hash = hex::decode("664953C7DAD92907F87585252C449AE05764F5997EBBD270A3F77E3D8188D61D")?;
    let mut follower = Follower::new(&rpc, PARENT, &hash, Config::default())?;
    let now = Time::from_unix(1_798_380_900, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let restricted = Before(&rpc, PARENT);
    let parent = State::new(&restricted, &block);
    let result = replay::execute(&parent, block.block(), block.previous_validators())
        .context("execute unbonding")?;
    result.check_results(next.previous_results())?;
    let after = State::new(&rpc, &next);
    check_writes(&result.changes, &after, 13, 2, 4)?;
    let owner = "osmo1g32lq8few2695px392lfm2z76dux7t2ym0hj56";
    let paid = bank::balance(&after, owner, "uosmo")?
        .checked_sub(&bank::balance(&parent, owner, "uosmo")?)?;
    assert_eq!(paid.to_string(), "70000000");
    Ok(())
}

#[test]
fn distributes_fees_over_the_previous_validator_set() -> Result<()> {
    let rpc = Recording::with_queues(serde_json::from_str(include_str!(
        "fixtures/rewards-79270449.json"
    ))?)?;
    let height = 79_270_449;
    let hash = hex::decode("FAC64C97AEC5F74E3D45693F2F289E210291ECDC4D61D8F64082A314227B11DC")?;
    let now = Time::from_unix(1_798_393_380, 0);
    let mut follower = Follower::new(&rpc, height, &hash, Config::default())?;
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    assert_eq!(block.previous_validators().validators.len(), 30);
    let before = Before(&rpc, height);
    let state = authz::NativeQueue::new(
        &before,
        &block,
        include_str!("fixtures/authz-79270449.json"),
    )?;
    let transition = replay::execute(&state, block.block(), block.previous_validators())?;
    transition.check_results(next.previous_results())?;
    let changes = &transition.changes;
    let after = State::new(&rpc, &next);
    // All 30 allocations update outstanding rewards, accrued commission
    // and current rewards. The proposer and community pool are separate.
    assert_eq!(
        changes
            .iter()
            .filter(|(s, _, _)| *s == "distribution")
            .count(),
        92
    );
    check_writes(changes, &after, 100, 2, 4)
}

#[test]
fn withdraws_from_two_validators_in_message_order() -> Result<()> {
    let rpc = Recording::with_queues(serde_json::from_str(include_str!(
        "fixtures/withdraw-79271441.json"
    ))?)?;
    let height = 79_271_441;
    let hash = hex::decode("0C9E7F7F4D267916BE04EA0C4FDA96CD2DF61A9702605FB0C661E94B51F2863C")?;
    let now = Time::from_unix(1_798_394_220, 0);
    let mut follower = Follower::new(&rpc, height, &hash, Config::default())?;
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let before = Before(&rpc, height);
    let state = authz::NativeQueue::new(
        &before,
        &block,
        include_str!("fixtures/authz-79271441.json"),
    )?;
    let transition = replay::execute(&state, block.block(), block.previous_validators())?;
    // The signed results contain 70,220 and 59,044 uosmo in that order.
    // Prove both the credited bank balance net of fees and the two closed
    // reward periods against the state committed by the following header.
    transition.check_results(next.previous_results())?;
    let changes = &transition.changes;
    let after = State::new(&rpc, &next);
    assert_eq!(
        changes
            .iter()
            .filter(|(s, _, v)| *s == "distribution" && v.is_none())
            .count(),
        2
    );
    check_writes(changes, &after, 27, 3, 6)
}

fn return_headers() -> Result<(Recording, Verified, Verified)> {
    let rpc = Recording::with_queues(serde_json::from_str(include_str!(
        "fixtures/limits-79255110.json"
    ))?)?;
    let anchor = hex::decode("95EE6B28C8EE82D05E12DEB5B5709AA43F7ACF140BA0BC8D63FA6FDEAE80CF83")?;
    let mut follower = Follower::new(&rpc, 79_255_110, &anchor, Config::default())?;
    let now = Time::from_unix(1_798_380_300, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    Ok((rpc, block, next))
}

#[test]
fn authenticate_the_return_transfer_fixture_on_both_sides_of_the_block() -> Result<()> {
    type Record = (String, String, Option<String>);
    let (rpc, block, next) = return_headers()?;
    let fixture: std::collections::BTreeMap<String, Vec<Record>> = serde_json::from_str(
        include_str!("../../osmosis-app/tests/fixtures/return-79255111.json"),
    )?;
    for (label, header, count) in [("parent", &block, 26), ("expected", &next, 8)] {
        let state = State::new(&rpc, header);
        let entries = fixture.get(label).context("missing transfer records")?;
        assert_eq!(entries.len(), count);
        let mut absent_indices = std::collections::BTreeSet::new();
        let mut absent_balances = std::collections::BTreeSet::new();
        for (store, encoded, value) in entries {
            let key = hex::decode(encoded)?;
            let expected = value.as_ref().map(hex::decode).transpose()?;
            if store == "bank" && key.first() == Some(&3) {
                // Neighboring bank indices have empty values, which ICS-23
                // rejects even in a proof of absence. As in check_writes,
                // derive the expected indices from the proven balances.
                assert!(expected.is_none());
                absent_indices.insert(key);
                continue;
            }
            let actual = state
                .get(store, &key)
                .with_context(|| format!("{label}: {store}/{encoded}"))?;
            assert_eq!(actual, expected, "{label}: {store}/{encoded}");
            if store == "bank" && key.first() == Some(&2) {
                assert!(actual.is_none());
                absent_balances.insert(balance_index(&key));
            }
        }
        assert_eq!(absent_indices.len(), 2);
        assert_eq!(absent_indices, absent_balances);
    }
    Ok(())
}

#[test]
fn protorev_limits_follow_proven_ticks_and_require_valid_reserves() -> Result<()> {
    use osmosis_app::concentrated::max_input_for_ticks;
    let (mut rpc, block, _) = return_headers()?;
    let state = State::new(&rpc, &block);
    let tia = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4";
    // Independent integer arithmetic over the recorded boundary prices and
    // liquidity changes. The first and fifth ticks test both directions.
    for (denom, steps, input, output) in [
        ("uosmo", 1, 5_787_137_855, 127_799_546),
        ("uosmo", 5, 57_236_978_114, 877_118_620),
        (tia, 1, 83_879_804, 3_498_058_767),
        (tia, 5, 461_923_895, 16_955_524_239),
    ] {
        let (required, available) = max_input_for_ticks(&state, 1464, denom, steps)?;
        assert_eq!(required.to_u64(), Some(input));
        assert_eq!(available.to_u64(), Some(output));
    }
    assert!(max_input_for_ticks(&state, 1464, "uosmo", 0).is_err());
    assert!(max_input_for_ticks(&state, 1464, "uosmo", 11).is_err());
    assert!(max_input_for_ticks(&state, 1464, "uosmo", 6).is_err());
    assert!(max_input_for_ticks(&state, 1464, "uion", 1).is_err());

    let suffix = format!("{}&height=79255110&prove=true", hex::encode(tia));
    let (_, record) = rpc
        .0
        .as_object_mut()
        .context("missing RPC recording")?
        .iter_mut()
        .find(|(k, _)| k.contains("/bank/") && k.contains("0x02208b2f") && k.ends_with(&suffix))
        .context("missing reserve")?;
    record["response"]["value"] = Value::String("MQ==".into());
    assert!(max_input_for_ticks(&State::new(&rpc, &block), 1464, "uosmo", 1).is_err());
    Ok(())
}

#[test]
fn protocol_search_uses_the_proven_parent_before_the_user_swap() -> Result<()> {
    use osmosis_app::{
        fees::Int,
        pools::Hop,
        protorev::{self, Search},
    };
    let (mut rpc, block, _) = return_headers()?;
    let state = State::new(&rpc, &block);
    let tia = "ibc/498A0751C798A0D9A389AA3691123DADA57DAA4FE165D5C75894505B876BA6E4";
    let milk = "factory/osmo1f5vfcph2dvfeqcqkhetwv75fda69z7e5c2dldm3kvgj23crkv6wqcn47a0/umilkTIA";
    let mut hops = [(1464, tia), (1339, milk), (1460, "uosmo")].map(|(pool_id, token)| Hop {
        pool_id,
        token_out: token.into(),
    });
    let step = Int::from_u64(1_000_000);
    // Independent integer delta and equal-weight constant product calculations
    // on the parent reserves. The transaction later changes pool 1339.
    let Search::Trade {
        input,
        profit,
        quotes,
    } = protorev::search(&state, &hops, &step, 5)?
    else {
        anyhow::bail!("expected a profitable route")
    };
    assert_eq!(input, Int::from_u64(3_000_000));
    assert_eq!(profit, Int::from_u64(1_016));
    assert_eq!(quotes.len(), 3);
    assert!(quotes.iter().all(|q| q.input().fee.is_zero()));
    assert_eq!(quotes[2].output(), &Int::from_u64(3_001_016));
    assert!(matches!(
        protorev::search(&state, &hops, &Int::from_u64(8_000_000), 5)?,
        Search::Unprofitable
    ));
    assert!(protorev::search(&state, &hops, &Int::zero(), 5).is_err());
    assert!(protorev::search(&state, &hops, &step, 11).is_err());
    hops.swap(1, 2);
    assert!(protorev::search(&state, &hops, &step, 5).is_err());
    hops.swap(1, 2);
    let before = rpc.0.as_object_mut().context("missing RPC recording")?;
    let count = before.len();
    before.retain(|k, _| !(k.contains("/gamm/") && k.contains("0x02000000000000053b&")));
    assert_eq!(before.len() + 1, count);
    assert!(protorev::search(&State::new(&rpc, &block), &hops, &step, 5).is_err());
    Ok(())
}

#[test]
fn recomputes_and_commits_the_mainnet_app_hash() -> Result<()> {
    use kvdb::{KvBackend as _, MemBackend, WriteBatch};
    use osmosis_state::Local;
    use std::{collections::BTreeMap, sync::Arc};

    // Sparse, trusted local fixture. It contains parent records only.
    // Missing child nodes are errors, never supplied by post-state proofs.
    let data: BTreeMap<String, String> =
        serde_json::from_str(include_str!("fixtures/parent-79255001.json"))?;
    let mut batch = WriteBatch::new();
    for (k, v) in data {
        batch.put(hex::decode(k)?, hex::decode(v)?);
    }
    let db = Arc::new(MemBackend::new());
    db.write(batch)?;
    let (block, next) = Recording::load()?.pair()?;
    let mut parent = Local::load(db.clone())?;
    let before = parent.commit_id()?;
    assert_eq!(before.version, HEIGHT);
    assert_eq!(before.hash, block.app_hash());
    let transition = replay::execute(&parent, block.block(), block.previous_validators())?;
    transition.check_results(next.previous_results())?;
    let mut changes = transition.changes;

    // Rewriting the same bytes changes the version of each IAVL leaf.
    // Dropping either write must invalidate the transition.
    for (store, prefix) in [("staking", &[0x61][..]), ("acc", &b"accountNumber"[..])] {
        let mut incomplete = osmosis_state::Changes::default();
        for (s, k, value) in changes.iter() {
            if s == store && k.starts_with(prefix) {
                continue;
            }
            match value {
                Some(bytes) => incomplete.set(s, k.to_vec(), bytes.to_vec()),
                None => incomplete.remove(s, k.to_vec()),
            }
        }
        assert_eq!(incomplete.iter().count() + 1, changes.iter().count());
        let missing = parent.prepare(block.height(), block.app_hash(), &incomplete)?;
        assert_ne!(missing.hash()?, next.app_hash(), "omitted {store} write");
    }

    // Empty bank-index values are part of the hash too. Changing one
    // must prevent persistence even if every balance is correct.
    let key = changes
        .iter()
        .find(|(s, key, _)| *s == "bank" && key.first() == Some(&3))
        .context("empty bank index")?
        .1
        .to_vec();
    changes.set("bank", key.clone(), vec![1]);
    let damaged = parent.prepare(block.height(), block.app_hash(), &changes)?;
    assert_ne!(damaged.hash()?, next.app_hash());
    assert!(damaged.commit(next.app_hash()).is_err());
    assert_eq!(parent.commit_id()?, before);
    changes.set("bank", key, Vec::new());
    let candidate = parent.prepare(block.height(), block.app_hash(), &changes)?;
    assert_eq!(candidate.hash()?, next.app_hash());
    let id = candidate.commit(next.app_hash())?;
    assert_eq!(id.version, HEIGHT + 1);
    assert_eq!(id.hash, next.app_hash());
    assert_eq!(Local::load(db)?.commit_id()?, id);
    Ok(())
}
