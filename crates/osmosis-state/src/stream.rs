//! Read the SDK format-3 item stream. Verify chunks before decoding them.

use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use flate2::{Decompress, FlushDecompress, Status};
use prost::Message as _;
use sha2::{Digest as _, Sha256};
use snapshots::proto::snapshot_item::Item;
use snapshots::proto::{Snapshot, SnapshotItem};
use snapshots::{CHUNK_SIZE, CURRENT_FORMAT, MAX_ITEM_SIZE};

// Local import limits. At 10 MB per chunk the descriptor supports over 160 GB.
const MAX_CHUNKS: usize = 16_384;
const MAX_DESCRIPTOR_BYTES: usize = 1 << 20;
const MAX_DECODED_BYTES: u64 = 256 << 30;

fn read_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    ensure!(
        meta.is_file(),
        "expected a regular file at {}",
        path.display()
    );
    let len = usize::try_from(meta.len())?;
    ensure!(
        (1..=limit).contains(&len),
        "invalid file size {len} for {}",
        path.display()
    );
    let mut bytes = Vec::with_capacity(len);
    File::open(path)?
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() == len, "snapshot file changed during read");
    Ok(bytes)
}

struct Chunks {
    dir: PathBuf,
    hashes: std::iter::Enumerate<std::vec::IntoIter<Vec<u8>>>,
    expected: Vec<u8>,
    digest: Sha256,
    chunk: Vec<u8>,
    pos: usize,
}

impl Chunks {
    fn open(dir: &Path, height: i64) -> Result<Self> {
        let bytes = read_file(&dir.join("_snapshot"), MAX_DESCRIPTOR_BYTES)?;
        let snapshot = Snapshot::decode(bytes.as_slice())?;
        ensure!(
            snapshot.height == u64::try_from(height)?,
            "wrong snapshot height"
        );
        ensure!(
            snapshot.format == CURRENT_FORMAT,
            "unsupported snapshot format {}",
            snapshot.format
        );
        let hashes = snapshot
            .metadata
            .context("missing snapshot metadata")?
            .chunk_hashes;
        ensure!(
            (1..=MAX_CHUNKS).contains(&hashes.len()),
            "invalid chunk count"
        );
        ensure!(
            usize::try_from(snapshot.chunks)? == hashes.len(),
            "wrong number of chunk hashes"
        );
        ensure!(snapshot.hash.len() == 32, "invalid snapshot digest");
        ensure!(hashes.iter().all(|h| h.len() == 32), "invalid chunk digest");
        Ok(Self {
            dir: dir.to_owned(),
            hashes: hashes.into_iter().enumerate(),
            expected: snapshot.hash,
            digest: Sha256::new(),
            chunk: Vec::new(),
            pos: 0,
        })
    }

    fn load(&mut self) -> Result<()> {
        if self.pos == self.chunk.len()
            && let Some((index, hash)) = self.hashes.next()
        {
            self.chunk = read_file(&self.dir.join(index.to_string()), CHUNK_SIZE)?;
            self.pos = 0;
            let digest: [u8; 32] = Sha256::digest(&self.chunk).into();
            ensure!(digest.as_slice() == hash, "wrong hash for chunk {index}");
            self.digest.update(&self.chunk);
        }
        Ok(())
    }

    fn finish(&mut self, checksum: [u8; 4]) -> Result<()> {
        // SDK writers that close the zlib writer twice append its Adler-32
        // a second time. Reject any other bytes past the stream.
        let mut extra = Vec::new();
        loop {
            self.load()?;
            let tail = &self.chunk[self.pos..];
            if tail.is_empty() {
                break;
            }
            ensure!(extra.len() + tail.len() <= 4, "extra data after snapshot");
            extra.extend_from_slice(tail);
            self.pos = self.chunk.len();
        }
        ensure!(
            extra.is_empty() || extra == checksum,
            "invalid trailing checksum"
        );
        let actual: [u8; 32] = std::mem::take(&mut self.digest).finalize().into();
        ensure!(actual.as_slice() == self.expected, "wrong snapshot hash");
        Ok(())
    }
}

struct Stream {
    chunks: Chunks,
    decoder: Decompress,
    checksum: [u8; 4],
    ended: bool,
}

impl Stream {
    fn decode(&mut self, out: &mut [u8]) -> Result<usize> {
        while !self.ended && !out.is_empty() {
            self.chunks.load()?;
            let data = &self.chunks.chunk[self.chunks.pos..];
            let before_in = self.decoder.total_in();
            let before_out = self.decoder.total_out();
            let status = self.decoder.decompress(data, out, FlushDecompress::None)?;
            ensure!(
                self.decoder.total_out() <= MAX_DECODED_BYTES,
                "snapshot too large"
            );
            let used = usize::try_from(self.decoder.total_in() - before_in)?;
            let produced = usize::try_from(self.decoder.total_out() - before_out)?;
            // Keep the last four compressed bytes across chunk boundaries.
            let tail = &data[used.saturating_sub(4)..used];
            self.checksum.rotate_left(tail.len());
            self.checksum[4 - tail.len()..].copy_from_slice(tail);
            self.chunks.pos += used;
            if status == Status::StreamEnd {
                self.ended = true;
                self.chunks.finish(self.checksum)?;
            } else {
                ensure!(used != 0 || produced != 0, "truncated snapshot stream");
            }
            if produced != 0 {
                return Ok(produced);
            }
        }
        Ok(0)
    }
}

impl Read for Stream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.decode(out).map_err(io::Error::other)
    }
}

pub(crate) struct Items {
    input: BufReader<Stream>,
    buffer: Vec<u8>,
}

impl Items {
    pub(crate) fn open(dir: &Path, height: i64) -> Result<Self> {
        let stream = Stream {
            chunks: Chunks::open(dir, height)?,
            decoder: Decompress::new(true),
            checksum: [0; 4],
            ended: false,
        };
        Ok(Self {
            input: BufReader::with_capacity(1 << 20, stream),
            buffer: Vec::new(),
        })
    }

    pub(crate) fn next(&mut self) -> Result<Option<Item>> {
        let mut len = 0u64;
        for shift in (0..64).step_by(7) {
            let mut byte = [0];
            if self.input.read(&mut byte)? == 0 {
                ensure!(shift == 0, "truncated item length");
                return Ok(None);
            }
            ensure!(shift < 63 || byte[0] <= 1, "item length overflow");
            len |= u64::from(byte[0] & 0x7f) << shift;
            if byte[0] < 0x80 {
                let len = usize::try_from(len)?;
                ensure!(
                    (1..=MAX_ITEM_SIZE).contains(&len),
                    "invalid snapshot item size {len}"
                );
                self.buffer.resize(len, 0);
                self.input.read_exact(&mut self.buffer)?;
                let item = SnapshotItem::decode(self.buffer.as_slice())?;
                return Ok(Some(item.item.context("unknown snapshot item")?));
            }
        }
        bail!("invalid item length")
    }
}
