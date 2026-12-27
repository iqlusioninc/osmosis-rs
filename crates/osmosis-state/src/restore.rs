//! Import IAVL nodes and the two Osmosis snapshot extensions.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, anyhow, ensure};
use multistore::CommitId;
use prost::Message as _;
use sha2::{Digest as _, Sha256};
use snapshots::proto::snapshot_item::Item;

use crate::Local;

const CODE_EXTENSIONS: [&str; 2] = ["08-wasm", "wasm"];
const MAX_CODE_BYTES: usize = 64 << 20;
const MAX_DECODED_BYTES: u64 = 256 << 30;

/// Contents installed by a successful restore.
#[derive(Debug)]
pub struct Restored {
    /// The height and app hash authenticated by the caller.
    pub commit: CommitId,
    /// Counts include inner nodes and leaves.
    pub nodes: BTreeMap<String, u64>,
    /// Number of distinct binaries in each code extension.
    pub codes: BTreeMap<String, usize>,
}

/// Restore an unpacked SDK format-3 snapshot. Supply the app hash from a
/// verified height + 1 header. Only publish the database after checking
/// the entire snapshot, the app hash and the associated code files.
pub fn restore(snapshot: &Path, height: i64, app_hash: &[u8], state: &Path) -> Result<Restored> {
    ensure!(!state.try_exists()?, "{} already exists", state.display());
    ensure!(height > 0, "invalid snapshot height");
    ensure!(app_hash.len() == 32, "invalid app hash");
    let parent = state.parent().context("state directory needs a parent")?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let mut temp = tempfile::Builder::new();
    temp.prefix(".osmosis-restore-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        temp.permissions(fs::Permissions::from_mode(0o700));
    }
    let staging = temp.tempdir_in(parent)?;
    let result = restore_into(snapshot, height, app_hash, staging.path())?;
    // Reopen the staged database and recompute its mounted root before
    // it can appear at the requested path.
    let persisted = Local::open(staging.path())?.commit_id()?;
    ensure!(
        persisted == result.commit,
        "restored commit changed on reopen"
    );
    publish(staging.path(), state)?;
    drop(staging.keep());
    Ok(result)
}

// Preserve an output directory created while the import was running, even
// if it is still empty when we go to publish the verified state.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn publish(from: &Path, to: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)
        .with_context(|| format!("publish state in {}", to.display()))?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn publish(from: &Path, to: &Path) -> Result<()> {
    ensure!(
        !to.try_exists()?,
        "{} appeared during restore",
        to.display()
    );
    fs::rename(from, to)?;
    Ok(())
}

fn restore_into(snapshot: &Path, height: i64, app_hash: &[u8], dir: &Path) -> Result<Restored> {
    let mut items =
        snapshots::SnapshotItems::open_dump(snapshot, u64::try_from(height)?, MAX_DECODED_BYTES)?;
    let mut local = Local::create(dir)?;
    let mut restorer = local.store.restore(height)?;
    let mut nodes: BTreeMap<String, u64> = BTreeMap::new();
    let mut codes: BTreeMap<String, BTreeSet<[u8; 32]>> = BTreeMap::new();
    let mut current = None;

    while let Some(item) = items.next_item()? {
        match item {
            Item::Store(s) => {
                ensure!(codes.is_empty(), "store after an extension");
                restorer.start_store(&s.name)?;
                nodes.insert(s.name.clone(), 0);
                current = Some(s.name);
            }
            Item::Iavl(node) => {
                ensure!(codes.is_empty(), "IAVL node in a code extension");
                let count = current
                    .as_ref()
                    .and_then(|name| nodes.get_mut(name))
                    .context("node before store")?;
                restorer.add_node(iavl::ExportNode {
                    key: node.key,
                    value: node.value,
                    version: node.version,
                    height: i8::try_from(node.height)?,
                })?;
                *count += 1;
            }
            Item::Extension(ext) => {
                ensure!(
                    CODE_EXTENSIONS.contains(&ext.name.as_str()) && ext.format == 1,
                    "unknown snapshot extension {} format {}",
                    ext.name,
                    ext.format
                );
                ensure!(
                    !codes.contains_key(&ext.name),
                    "duplicate extension {}",
                    ext.name
                );
                fs::create_dir(dir.join(&ext.name))?;
                codes.insert(ext.name.clone(), BTreeSet::new());
                current = Some(ext.name);
            }
            Item::ExtensionPayload(payload) => {
                let name = current.as_ref().context("payload before extension")?;
                let seen = codes
                    .get_mut(name)
                    .context("extension payload in a store")?;
                let code = snapshots::decode_gzip_extension(&payload.payload, MAX_CODE_BYTES)?;
                let hash: [u8; 32] = Sha256::digest(&code).into();
                ensure!(seen.insert(hash), "duplicate {name} code");
                fs::write(dir.join(name).join(hex::encode(hash)), code)?;
            }
        }
    }
    let commit = restorer.finish()?;
    ensure!(
        commit.hash == app_hash,
        "snapshot app hash mismatch at {height}, got {}",
        hex::encode_upper(commit.hash)
    );
    let mut counts = BTreeMap::new();
    for name in CODE_EXTENSIONS {
        let found = codes.remove(name).unwrap_or_default();
        ensure!(
            found == code_hashes(&local, name)?,
            "{name} code does not match committed state"
        );
        counts.insert(name.to_owned(), found.len());
    }
    Ok(Restored {
        commit,
        nodes,
        codes: counts,
    })
}

/// Read the bytecode for a contract referenced by the authenticated store.
/// The caller can require a smaller limit than the snapshot import limit.
pub fn read_contract(dir: &Path, digest: &[u8; 32], limit: usize) -> Result<Vec<u8>> {
    let path = dir.join("wasm").join(hex::encode(digest));
    let code = snapshots::read_snapshot_file(&path, limit.min(MAX_CODE_BYTES))?;
    ensure!(
        <[u8; 32]>::from(Sha256::digest(&code)) == *digest,
        "contract checksum mismatch"
    );
    Ok(code)
}

fn code_hashes(local: &Local, name: &str) -> Result<BTreeSet<[u8; 32]>> {
    #[derive(Clone, PartialEq, prost::Message)]
    struct CodeInfo {
        #[prost(bytes, tag = "1")]
        code_hash: Vec<u8>,
    }
    // The wasmd CodeInfo maps a numeric ID to a checksum. IBC uses
    // the checksum itself as the key after the one-byte prefix.
    let prefix = u8::from(name == "wasm");
    let tree = local.store.get_store(name)?.tree();
    tree.iter(Some(&[prefix]), Some(&[prefix + 1]))
        .map(|entry| {
            let entry = entry?;
            let hash = if name == "wasm" {
                CodeInfo::decode(entry.value.as_slice())?.code_hash
            } else {
                entry.key[1..].to_vec()
            };
            hash.try_into()
                .map_err(|_| anyhow!("invalid {name} checksum"))
        })
        .collect()
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "android", target_vendor = "apple")
))]
mod publish_tests {
    use super::*;

    #[test]
    fn preserves_a_new_empty_destination() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("staging");
        let destination = tmp.path().join("state");
        fs::create_dir(&source)?;
        fs::write(source.join("marker"), [])?;
        fs::create_dir(&destination)?;
        assert!(publish(&source, &destination).is_err());
        assert!(source.join("marker").is_file());
        assert!(fs::read_dir(destination)?.next().is_none());
        Ok(())
    }
}
