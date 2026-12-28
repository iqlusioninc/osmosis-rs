//! Small SDK format-3 snapshots, including both Osmosis code extensions.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{Context as _, Result};
use cosmos_sdk_snapshots::wire::proto::snapshot_item::Item;
use cosmos_sdk_snapshots::wire::proto::{
    Metadata, Snapshot, SnapshotExtensionMeta, SnapshotExtensionPayload, SnapshotItem,
};
use flate2::Compression;
use flate2::write::{GzEncoder, ZlibEncoder};
use multistore::{CommitId, Store as MultiStore, StoreKind};
use osmosis_state::{Local, OrderedStore as _, STORES_V33, Store as _, View as _, restore};
use prost::Message as _;
use sha2::{Digest as _, Sha256};

const CONTRACT: &[u8] = b"contract bytes";
const CLIENT: &[u8] = b"IBC client bytes";

fn sha(bytes: &[u8]) -> Vec<u8> {
    Sha256::digest(bytes).to_vec()
}

fn source() -> Result<(Vec<u8>, CommitId)> {
    let mut store = MultiStore::new();
    for name in STORES_V33 {
        store.mount_store(name, StoreKind::Iavl)?;
    }
    let bank = store.get_store_mut("bank")?.tree_mut();
    for i in 0u32..100 {
        bank.set(i.to_be_bytes().to_vec(), vec![42])?;
    }
    store.commit()?;
    store
        .get_store_mut("poolmanager")?
        .tree_mut()
        .set(vec![1], vec![8, 7])?;
    let clients = store.get_store_mut("08-wasm")?.tree_mut();
    clients.set([vec![0], sha(CLIENT)].concat(), Vec::new())?;
    let wasm = store.get_store_mut("wasm")?.tree_mut();
    for id in [1u64, 2] {
        let key = [&[1], &id.to_be_bytes()[..]].concat();
        wasm.set(key, [vec![10, 32], sha(CONTRACT)].concat())?;
    }
    let commit = store.commit()?;
    let mut items = Vec::new();
    cosmos_sdk_restore::export::write_items(&store, 2, &mut items)?;
    Ok((items, commit))
}

fn extension(items: &mut Vec<u8>, name: &str, bytes: &[u8]) -> Result<()> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(bytes)?;
    append_payload(items, name, gzip.finish()?)
}

fn append_payload(items: &mut Vec<u8>, name: &str, payload: Vec<u8>) -> Result<()> {
    for item in [
        Item::Extension(SnapshotExtensionMeta {
            name: name.into(),
            format: 1,
        }),
        Item::ExtensionPayload(SnapshotExtensionPayload { payload }),
    ] {
        SnapshotItem { item: Some(item) }.encode_length_delimited(items)?;
    }
    Ok(())
}

fn compressed(items: &[u8]) -> Result<Vec<u8>> {
    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::new(7));
    zlib.write_all(items)?;
    Ok(zlib.finish()?)
}

fn dump(path: &Path, stream: &[u8]) -> Result<Snapshot> {
    fs::create_dir(path)?;
    let mut chunk_hashes = Vec::new();
    for (index, chunk) in stream.chunks(93).enumerate() {
        fs::write(path.join(index.to_string()), chunk)?;
        chunk_hashes.push(sha(chunk));
    }
    assert!(chunk_hashes.len() > 1);
    let snapshot = Snapshot {
        height: 2,
        format: 3,
        chunks: u32::try_from(chunk_hashes.len())?,
        hash: sha(stream),
        metadata: Some(Metadata { chunk_hashes }),
    };
    fs::write(path.join("_snapshot"), snapshot.encode_to_vec())?;
    Ok(snapshot)
}

fn fixture() -> Result<(Vec<u8>, CommitId)> {
    let (mut items, commit) = source()?;
    extension(&mut items, "wasm", CONTRACT)?;
    extension(&mut items, "08-wasm", CLIENT)?;
    Ok((compressed(&items)?, commit))
}

#[test]
fn export_preserves_every_root_and_both_wasm_inventories() -> Result<()> {
    let (stream, commit) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let first = tmp.path().join("first");
    let out = tmp.path().join("export");
    let reopened = tmp.path().join("reopened");
    dump(&first, &stream)?;
    let before = restore(&first, 2, &commit.hash, &state)?;
    let local = Local::open(&state)?;
    let cancel = AtomicBool::new(false);
    let snapshot = local.export(&state, &out, &cancel)?;
    assert_eq!(snapshot.height, 2);
    assert_eq!(snapshot.format, 3);
    assert_eq!(snapshot.chunks, 1);
    let descriptor = fs::read(out.join("_snapshot"))?;
    assert!(local.export(&state, &out, &cancel).is_err());
    assert_eq!(fs::read(out.join("_snapshot"))?, descriptor);
    let after = restore(&out, 2, &commit.hash, &reopened)?;
    assert_eq!(after.commit, commit);
    assert_eq!(after.codes, before.codes);
    assert_eq!(after.nodes, before.nodes);
    assert_eq!(Local::open(&reopened)?.roots()?, local.roots()?);
    for (name, bytes) in [("wasm", CONTRACT), ("08-wasm", CLIENT)] {
        let file = Path::new(name).join(hex::encode(sha(bytes)));
        assert_eq!(fs::read(reopened.join(file))?, bytes);
    }
    Ok(())
}

#[test]
fn failed_export_never_publishes_a_partial_dump() -> Result<()> {
    let (stream, commit) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let state = tmp.path().join("state");
    let first = tmp.path().join("first");
    let out = tmp.path().join("export");
    dump(&first, &stream)?;
    restore(&first, 2, &commit.hash, &state)?;
    let local = Local::open(&state)?;
    assert!(local.export(&state, &out, &AtomicBool::new(true)).is_err());
    assert!(!out.exists());
    fs::write(
        state.join("wasm").join(hex::encode(sha(CONTRACT))),
        b"wrong code",
    )?;
    assert!(local.export(&state, &out, &AtomicBool::new(false)).is_err());
    assert!(!out.exists());
    assert_eq!(local.commit_id()?, commit);
    Ok(())
}

#[test]
fn restores_and_reopens_v33_state() -> Result<()> {
    assert_eq!(
        osmosis_state::SDK_VERSION,
        cosmos_sdk_version::SdkVersion::OsmosisV0_50_14V30
    );
    assert_eq!(
        osmosis_state::SDK_VERSION.snapshot_format(),
        cosmos_sdk_snapshots::wire::CURRENT_FORMAT
    );
    let (mut stream, commit) = fixture()?;
    for repeated_checksum in [false, true] {
        if repeated_checksum {
            stream.extend_from_within(stream.len() - 4..);
        }
        let tmp = tempfile::tempdir()?;
        let (dir, dest) = (tmp.path().join("dump"), tmp.path().join("state"));
        dump(&dir, &stream)?;
        let restored = restore(&dir, 2, &commit.hash, &dest)?;
        assert_eq!(restored.commit, commit);
        assert_eq!(restored.nodes.len(), 39);
        assert_eq!(restored.nodes["bank"], 199);
        assert_eq!(restored.nodes["params"], 0);
        for (name, bytes) in [("wasm", CONTRACT), ("08-wasm", CLIENT)] {
            assert_eq!(restored.codes[name], 1);
            assert_eq!(
                fs::read(dest.join(name).join(hex::encode(sha(bytes))))?,
                bytes
            );
        }
        let checksum: [u8; 32] = Sha256::digest(CONTRACT).into();
        let read = |limit| osmosis_state::read_contract(&dest, &checksum, limit);
        assert!(read(CONTRACT.len() - 1).is_err());
        assert_eq!(read(CONTRACT.len())?, CONTRACT);
        let db = Local::open(&dest)?;
        assert_eq!(db.commit_id()?, commit);
        assert_eq!(db.roots()?.len(), 39);
        assert_eq!(db.get("poolmanager", &[1])?, Some(vec![8, 7]));
        for i in 0u32..100 {
            assert_eq!(db.get("bank", &i.to_be_bytes())?, Some(vec![42]));
        }
        assert_eq!(db.get("bank", &101u32.to_be_bytes())?, None);
        let between = [&42u32.to_be_bytes()[..], &[0]].concat();
        let neighbors = db.neighbors("bank", &between)?;
        assert_eq!(neighbors.left.context("left")?.key, 42u32.to_be_bytes());
        assert_eq!(neighbors.right.context("right")?.key, 43u32.to_be_bytes());
        assert!(db.neighbors("bank", &42u32.to_be_bytes()).is_err());
        assert!(restore(&dir, 2, &commit.hash, &dest).is_err());
        assert_eq!(db.get("bank", &0u32.to_be_bytes())?, Some(vec![42]));
    }
    Ok(())
}

#[test]
fn wrong_height_root_or_chunk_never_publishes() -> Result<()> {
    let (stream, commit) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let (dir, dest) = (tmp.path().join("dump"), tmp.path().join("state"));
    let mut descriptor = dump(&dir, &stream)?;
    assert!(restore(&dir, 1, &commit.hash, &dest).is_err());
    assert!(restore(&dir, 2, &[0; 32], &dest).is_err());
    descriptor.hash[0] ^= 1;
    fs::write(dir.join("_snapshot"), descriptor.encode_to_vec())?;
    assert!(restore(&dir, 2, &commit.hash, &dest).is_err());
    descriptor.hash[0] ^= 1;
    fs::write(dir.join("_snapshot"), descriptor.encode_to_vec())?;
    let mut chunk = fs::read(dir.join("1"))?;
    chunk[0] ^= 1;
    fs::write(dir.join("1"), chunk)?;
    assert!(restore(&dir, 2, &commit.hash, &dest).is_err());
    fs::remove_file(dir.join("1"))?;
    assert!(restore(&dir, 2, &commit.hash, &dest).is_err());
    assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    assert!(!dest.exists());
    Ok(())
}

fn reject(stream: &[u8], hash: &[u8]) -> Result<String> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("dump");
    dump(&dir, stream)?;
    let error = restore(&dir, 2, hash, &tmp.path().join("state"))
        .err()
        .context("invalid snapshot accepted")?;
    assert_eq!(fs::read_dir(tmp.path())?.count(), 1);
    Ok(format!("{error:#}"))
}

#[test]
fn checks_code_against_both_committed_stores() -> Result<()> {
    let (mut items, commit) = source()?;
    extension(&mut items, "wasm", CONTRACT)?;
    assert!(reject(&compressed(&items)?, &commit.hash)?.contains("08-wasm code"));
    extension(&mut items, "08-wasm", b"another client")?;
    assert!(reject(&compressed(&items)?, &commit.hash)?.contains("08-wasm code"));
    let (mut items, _) = source()?;
    extension(&mut items, "08-wasm", CLIENT)?;
    extension(&mut items, "wasm", b"another contract")?;
    assert!(reject(&compressed(&items)?, &commit.hash)?.contains("wasm code"));
    extension(&mut items, "other", CLIENT)?;
    assert!(reject(&compressed(&items)?, &commit.hash)?.contains("unknown extension"));
    Ok(())
}

#[test]
fn each_extension_payload_is_one_gzip_member() -> Result<()> {
    let (mut items, commit) = source()?;
    extension(&mut items, "08-wasm", CLIENT)?;
    let mut zip = GzEncoder::new(Vec::new(), Compression::fast());
    zip.write_all(CONTRACT)?;
    let mut payload = zip.finish()?;
    payload.push(0);
    append_payload(&mut items, "wasm", payload)?;
    assert!(
        reject(&compressed(&items)?, &commit.hash)?.contains("extra bytes after gzip extension")
    );
    Ok(())
}

#[test]
fn incomplete_or_extra_data_even_with_new_chunk_hashes() -> Result<()> {
    let (mut stream, commit) = fixture()?;
    reject(&stream[..stream.len() - 1], &commit.hash)?;
    stream.extend_from_slice(&[0, 1, 2, 3]);
    assert!(reject(&stream, &commit.hash)?.contains("trailing bytes"));
    stream.push(4);
    assert!(reject(&stream, &commit.hash)?.contains("more than 4 trailing bytes"));
    let (mut items, _) = source()?;
    items.extend_from_slice(&[0x80; 10]);
    assert!(reject(&compressed(&items)?, &commit.hash)?.contains("length prefix overflow"));
    Ok(())
}

#[test]
fn refuses_incomplete_or_existing_destination() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("existing");
    fs::create_dir(&dir)?;
    assert!(Local::open(&dir).is_err());
    assert!(restore(tmp.path(), 2, &[0; 32], &dir).is_err());
    assert_eq!(fs::read_dir(&dir)?.count(), 0);
    Ok(())
}

#[test]
fn rejects_inconsistent_iavl_inner_records() -> Result<()> {
    for edit in [InnerEdit::Separator, InnerEdit::Value] {
        reject_inner(edit)?;
    }
    Ok(())
}

enum InnerEdit {
    Separator,
    Value,
}

fn reject_inner(edit: InnerEdit) -> Result<()> {
    let (mut items, commit) = source()?;
    extension(&mut items, "wasm", CONTRACT)?;
    extension(&mut items, "08-wasm", CLIENT)?;
    let mut bytes = items.as_slice();
    let mut rewritten = Vec::new();
    let mut changed = false;
    while !bytes.is_empty() {
        let mut msg = SnapshotItem::decode_length_delimited(&mut bytes)?;
        if let Some(Item::Iavl(node)) = &mut msg.item
            && node.height > 0
            && !changed
        {
            match edit {
                InnerEdit::Separator => node.key = vec![255; 4],
                InnerEdit::Value => node.value = vec![1],
            }
            changed = true;
        }
        msg.encode_length_delimited(&mut rewritten)?;
    }
    assert!(changed);
    reject(&compressed(&rewritten)?, &commit.hash)?;
    Ok(())
}

#[test]
fn candidate_isolated_until_verified_and_survives_reopen() -> Result<()> {
    use osmosis_state::Changes;

    let (stream, commit) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let (dir, dest) = (tmp.path().join("dump"), tmp.path().join("state"));
    dump(&dir, &stream)?;
    restore(&dir, 2, &commit.hash, &dest)?;
    let mut db = Local::open(&dest)?;
    let mut changes = Changes::default();
    changes.set("poolmanager", vec![1], vec![99]);
    changes.set("poolmanager", vec![1], vec![42]);
    changes.remove("bank", 8u32.to_be_bytes().to_vec());
    changes.set("bank", 100u32.to_be_bytes().to_vec(), Vec::new());
    assert_eq!(changes.iter().count(), 3);
    assert_eq!(changes.get(&db, "poolmanager", &[1])?, Some(vec![42]));
    assert_eq!(changes.get(&db, "bank", &8u32.to_be_bytes())?, None);
    assert!(db.prepare(4, &commit.hash, &changes).is_err());
    assert!(db.prepare(3, &[0; 32], &changes).is_err());
    let candidate = db.prepare(3, &commit.hash, &changes)?;
    assert_eq!(candidate.view().get("bank", &8u32.to_be_bytes())?, None);
    let expected = candidate.hash()?;
    assert_ne!(expected, commit.hash);
    assert!(candidate.commit(&[0; 32]).is_err());
    assert_eq!(db.commit_id()?, commit);
    assert_eq!(db.get("bank", &8u32.to_be_bytes())?, Some(vec![42]));
    drop(db);
    let mut db = Local::open(&dest)?;
    assert_eq!(db.commit_id()?, commit);
    let new = db.prepare(3, &commit.hash, &changes)?.commit(&expected)?;
    drop(db);
    let db = Local::open(&dest)?;
    assert_eq!(db.commit_id()?, new);
    assert_eq!(new.version, 3);
    assert_eq!(new.hash, expected);
    assert_eq!(db.get("poolmanager", &[1])?, Some(vec![42]));
    assert_eq!(db.get("bank", &100u32.to_be_bytes())?, Some(vec![]));
    assert_eq!(db.get("bank", &8u32.to_be_bytes())?, None);
    Ok(())
}

#[test]
fn neighbor_reads_see_local_insertions_and_reject_present_keys() -> Result<()> {
    use osmosis_state::Changes;
    let (stream, commit) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let (dir, dest) = (tmp.path().join("dump"), tmp.path().join("state"));
    dump(&dir, &stream)?;
    restore(&dir, 2, &commit.hash, &dest)?;
    let parent = Local::open(&dest)?;
    let mut pending = Changes::default();
    let probe = [&10u32.to_be_bytes()[..], &[0]].concat();
    pending.set("bank", 12u32.to_be_bytes().to_vec(), vec![77]);
    assert_eq!(
        pending.overlay(&parent).neighbors("bank", &probe)?,
        parent.neighbors("bank", &probe)?
    );
    pending.set("bank", 10u32.to_be_bytes().to_vec(), vec![91]);
    pending.set("bank", 11u32.to_be_bytes().to_vec(), vec![]);
    {
        let view = pending.overlay(&parent);
        let neighbors = view.neighbors("bank", &probe)?;
        assert_eq!(neighbors.left.map(|row| row.value), Some(vec![91]));
        assert_eq!(neighbors.right.map(|row| row.value), Some(vec![]));
        let mut child = Changes::default();
        child.set("bank", 10u32.to_be_bytes().to_vec(), vec![92]);
        let refreshed = child.overlay(&view).neighbors("bank", &probe)?;
        assert_eq!(refreshed.left.map(|row| row.value), Some(vec![92]));
        child.set("bank", probe.clone(), vec![1]);
        assert!(child.overlay(&view).neighbors("bank", &probe).is_err());
        let mut child = Changes::default();
        let inside = [probe.as_slice(), &[1]].concat();
        child.set("bank", inside.clone(), vec![2]);
        let gap = child.overlay(&view).neighbors("bank", &probe)?;
        assert_eq!(gap.right.context("inserted neighbor")?.key, inside);
    }
    pending.remove("bank", 11u32.to_be_bytes().to_vec());
    let next = pending.overlay(&parent).neighbors("bank", &probe)?;
    let right = next.right.context("next undeleted neighbor")?;
    assert_eq!(right.key, 12u32.to_be_bytes());
    assert_eq!(right.value, vec![77]);
    assert_eq!(
        pending.overlay(&parent).get("bank", &11u32.to_be_bytes())?,
        None
    );
    let mut newer = Changes::default();
    newer.set("bank", 12u32.to_be_bytes().to_vec(), vec![200]);
    pending.extend(newer);
    assert_eq!(
        pending.overlay(&parent).get("bank", &12u32.to_be_bytes())?,
        Some(vec![200])
    );
    Ok(())
}

#[test]
fn local_scans_merge_overwrites_insertions_and_deletions_in_both_orders() -> Result<()> {
    use osmosis_state::Changes;
    let (stream, commit) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let (dir, dest) = (tmp.path().join("dump"), tmp.path().join("state"));
    dump(&dir, &stream)?;
    restore(&dir, 2, &commit.hash, &dest)?;
    let local = Local::open(&dest)?;
    let lo = 10u32.to_be_bytes();
    let hi = 14u32.to_be_bytes();
    let key = [&lo[..], &[0]].concat();
    let mut pending = Changes::default();
    pending.remove("bank", lo.to_vec());
    pending.set("bank", key.clone(), vec![8]);
    pending.set("bank", 12u32.to_be_bytes().to_vec(), vec![9]);
    pending.remove("bank", 13u32.to_be_bytes().to_vec());
    let view = pending.overlay(&local);
    let first = view
        .first_in_range("bank", &lo, &hi, false)?
        .context("first")?;
    assert_eq!(first.key, key);
    assert_eq!(first.value, vec![8]);
    let last = view
        .first_in_range("bank", &lo, &hi, true)?
        .context("last")?;
    assert_eq!(last.key, 12u32.to_be_bytes());
    assert_eq!(last.value, vec![9]);
    let mut more = Changes::default();
    more.remove("bank", key);
    let latest = more.overlay(&view);
    assert_eq!(
        latest
            .first_in_range("bank", &lo, &hi, false)?
            .context("nested")?
            .key,
        11u32.to_be_bytes()
    );
    assert_eq!(latest.first_in_range("bank", &hi, &lo, true)?, None);
    assert_eq!(latest.first_in_range("bank", &lo, &lo, false)?, None);
    assert_eq!(
        latest.first_in_range("bank", &lo, &11u32.to_be_bytes(), false)?,
        None
    );
    Ok(())
}

#[test]
fn capability_index_tracks_its_own_candidate() -> Result<()> {
    use celestia_proto::capability::v1::{CapabilityOwners, Owner};
    use cosmos_sdk_capability::{STORE_KEY, owners_key};
    use osmosis_state::Changes;

    let (stream, commit) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let (dir, dest) = (tmp.path().join("dump"), tmp.path().join("state"));
    dump(&dir, &stream)?;
    restore(&dir, 2, &commit.hash, &dest)?;
    let mut db = Local::open(&dest)?;
    let name = "ports/transfer/channels/channel-6994";
    let owner_bytes = CapabilityOwners {
        owners: ["ibc", "transfer"]
            .map(|module| Owner {
                module: module.to_owned(),
                name: name.to_owned(),
            })
            .into(),
    }
    .encode_to_vec();
    let mut changes = Changes::default();
    let key = owners_key(110_000);
    changes.set(STORE_KEY, key.clone(), owner_bytes.clone());
    assert_eq!(db.transfer_capability_hint(name)?, None);
    let candidate = db.prepare(3, &commit.hash, &changes)?;
    assert_eq!(
        candidate.view().transfer_capability_hint(name)?,
        Some(110_000)
    );
    let expected = candidate.hash()?;
    candidate.commit(&expected)?;

    let mut unrelated = Changes::default();
    unrelated.set("bank", vec![1], vec![2]);
    assert_eq!(
        unrelated.overlay(&db).transfer_capability_hint(name)?,
        Some(110_000)
    );
    let mut next = Changes::default();
    next.remove(STORE_KEY, key);
    assert_eq!(next.overlay(&db).transfer_capability_hint(name)?, None);
    let candidate = db.prepare(4, &expected, &next)?;
    assert_eq!(candidate.view().transfer_capability_hint(name)?, None);
    drop(candidate);
    assert_eq!(db.transfer_capability_hint(name)?, Some(110_000));

    let mut ambiguous = Changes::default();
    ambiguous.set(STORE_KEY, owners_key(110_001), owner_bytes);
    let candidate = db.prepare(4, &expected, &ambiguous)?;
    assert!(candidate.view().transfer_capability_hint(name).is_err());
    assert!(candidate.view().transfer_capability_hint(name).is_err());
    drop(candidate);
    assert_eq!(db.transfer_capability_hint(name)?, Some(110_000));
    Ok(())
}

#[test]
fn historical_replay_uses_the_selected_roots_and_leaves_the_tip_intact() -> Result<()> {
    use osmosis_state::Changes;

    let (stream, parent) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let dump_dir = tmp.path().join("dump");
    let dest = tmp.path().join("state");
    dump(&dump_dir, &stream)?;
    restore(&dump_dir, 2, &parent.hash, &dest)?;
    let mut local = Local::open(&dest)?;
    let key = 8u32.to_be_bytes();
    let mut writes = Changes::default();
    writes.remove("bank", key.to_vec());
    writes.set("poolmanager", vec![7], vec![8]);
    let next = local.prepare(3, &parent.hash, &writes)?;
    let expected = next.hash()?;
    let roots = next.view().roots()?;
    let tip = next.commit(&expected)?;
    drop(local);

    let mut local = Local::open(&dest)?;
    assert!(local.retained(0, &parent.hash).is_err());
    assert!(local.retained(1, &parent.hash).is_err());
    assert!(local.retained(2, &tip.hash).is_err());
    assert!(local.retained(4, &tip.hash).is_err());
    assert!(local.prepare(3, &parent.hash, &writes).is_err());
    {
        let mut old = local.retained(2, &parent.hash)?;
        assert_eq!(old.view().get("bank", &key)?, Some(vec![42]));
        let preview = old.preview(&writes)?;
        assert_eq!(preview.hash()?, expected);
        assert_eq!(preview.view().roots()?, roots);
        assert_eq!(preview.view().get("bank", &key)?, None);
        drop(preview);
        let no_writes = old.preview(&Changes::default())?;
        assert_eq!(no_writes.hash()?, parent.hash);
        assert_eq!(local.commit_id()?, tip);
    }
    assert_eq!(local.get("bank", &key)?, None);
    assert_eq!(local.roots()?, roots);
    drop(local);
    assert_eq!(Local::open(&dest)?.commit_id()?, tip);
    Ok(())
}

// A local transition can delete a tick and insert a new one before a
// later message reads the same pool. Compare the stacked views with
// the IAVL tree obtained by applying the merged changes.
#[test]
fn neighbor_reads_match_the_working_tree_across_deletions() -> Result<()> {
    use osmosis_state::{Changes, OrderedStore, Store};
    let (stream, commit) = fixture()?;
    let tmp = tempfile::tempdir()?;
    let (dir, dest) = (tmp.path().join("dump"), tmp.path().join("state"));
    dump(&dir, &stream)?;
    restore(&dir, 2, &commit.hash, &dest)?;
    let parent = Local::open(&dest)?;
    let mut combined = Changes::default();
    let mut outer = Changes::default();
    let mut inner = Changes::default();
    for edits in [&mut outer, &mut combined] {
        for i in [9u32, 10, 11, 13, 14] {
            edits.remove("bank", i.to_be_bytes().into());
        }
        edits.set("bank", 8u32.to_be_bytes().into(), vec![81]);
        edits.set("bank", vec![255; 5], vec![1]);
    }
    let probe = [&10u32.to_be_bytes()[..], &[0]].concat();
    for edits in [&mut inner, &mut combined] {
        edits.remove("bank", 12u32.to_be_bytes().into());
        edits.remove("bank", vec![255; 5]);
        edits.set("bank", [probe.as_slice(), &[0]].concat(), vec![]);
        edits.set("bank", vec![255; 7], vec![2]);
    }
    let base = outer.overlay(&parent);
    let view = inner.overlay(&base);
    let probes = [
        probe,
        11u32.to_be_bytes().into(),
        12u32.to_be_bytes().into(),
        vec![0],
        vec![255; 5],
        vec![255; 8],
    ];
    let mut actual = Vec::new();
    for key in &probes {
        actual.push(view.neighbors("bank", key)?);
    }
    let mut parent = parent;
    let candidate = parent.prepare(3, &commit.hash, &combined)?;
    for (key, gap) in probes.into_iter().zip(actual) {
        assert_eq!(gap, candidate.view().neighbors("bank", &key)?, "{key:?}");
    }

    // An absence proof alone cannot provide the record beyond a
    // removed neighbor. Keep the verified point-proof path strict.
    struct GapOnly<'a>(&'a Local);
    impl Store for GapOnly<'_> {
        fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            self.0.get(name, key)
        }
    }
    impl OrderedStore for GapOnly<'_> {
        fn neighbors(&self, name: &str, key: &[u8]) -> Result<osmosis_state::Neighbors> {
            self.0.neighbors(name, key)
        }
    }
    drop(candidate);
    let gap = GapOnly(&parent);
    let key = [&10u32.to_be_bytes()[..], &[0]].concat();
    assert!(outer.overlay(&gap).neighbors("bank", &key).is_err());
    Ok(())
}
