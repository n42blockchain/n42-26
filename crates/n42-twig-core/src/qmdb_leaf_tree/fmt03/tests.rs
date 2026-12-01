//! n42-rs's CP1 FMT_03 vectors (rs 76518b080,
//! `crates/n42/twig-core/testdata/cp1/`, byte-exact copies in
//! `testdata/cp1/`), and refusals of altered streams.

use super::*;
use crate::qmdb_leaf_tree::QmdbLeafFormIoError;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/cp1")
}

fn vectors() -> Vec<Value> {
    let text = std::fs::read_to_string(dir().join("cp1_fmt03_vectors.json")).unwrap();
    let json: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(json["twigSize"], TWIG_SIZE as u64);
    json["vectors"].as_array().unwrap().clone()
}

fn hash(value: &Value) -> Hash {
    hex::decode(value.as_str().unwrap().trim_start_matches("0x"))
        .unwrap()
        .try_into()
        .unwrap()
}

fn file(name: &str) -> Vec<u8> {
    std::fs::read(dir().join(name)).unwrap()
}

fn read(
    bytes: &[u8],
) -> Result<(QmdbLeafTree, QmdbLeafFormHeader, QmdbFmt03Counts), QmdbLeafFormIoError> {
    QmdbLeafTree::read_fmt03(bytes)
}

#[test]
fn every_cp1_vector_rebuilds_to_its_root() {
    let vectors = vectors();
    assert_eq!(vectors.len(), 4);
    for v in vectors {
        let name = v["file"].as_str().unwrap();
        let bytes = file(name);
        assert_eq!(bytes.len() as u64, v["bytes"].as_u64().unwrap(), "{name}");
        assert_eq!(
            hex::encode(Sha256::digest(&bytes)),
            v["sha256"].as_str().unwrap(),
            "{name}"
        );
        let (mut tree, header, counts) = read(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(header.root, hash(&v["root"]), "{name}");
        assert_eq!(tree.root(), header.root, "{name}");
        assert_eq!(header.chain_id, v["chainId"].as_u64().unwrap(), "{name}");
        assert_eq!(header.genesis_hash, hash(&v["genesisHash"]), "{name}");
        assert_eq!(
            header.block_number,
            v["blockNumber"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(header.block_hash, hash(&v["blockHash"]), "{name}");
        assert_eq!(header.next_slot, v["nextSlot"].as_u64().unwrap(), "{name}");
        assert_eq!(tree.next_slot(), header.next_slot, "{name}");
        assert_eq!(tree.len() as u64, v["live"].as_u64().unwrap(), "{name}");
        let records = &v["records"];
        assert_eq!(counts.live, records["live"].as_u64().unwrap(), "{name}");
        assert_eq!(
            counts.tombstones,
            records["tombstone"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(
            counts.dead_twigs,
            records["deadTwig"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(counts.dead_with_payload, 0, "{name}");
        assert_eq!(
            counts.tombstones + counts.dead_twigs,
            v["tombstonesHeader"].as_u64().unwrap(),
            "{name}"
        );
        // The tree keeps working after the import: a write moves the root and
        // its leaf form reads back to the same tree.
        let form = tree.leaf_form();
        let mut again = QmdbLeafTree::from_leaf_form(&form).unwrap();
        assert_eq!(again.root(), header.root, "{name}");
        tree.set([0xee; 32], vec![1, 2, 3]);
        assert_ne!(tree.root(), header.root, "{name}");
    }
}

/// Byte offsets of each record's `[slot u64][kind u8]` prefix.
fn records(bytes: &[u8]) -> Vec<(usize, u64, u8)> {
    let mut at = 8 + 8 + 32 + 8 + 32 + 32 + 8 + 8 + 8;
    let end = bytes.len() - 32;
    let mut out = Vec::new();
    while at < end {
        let slot = u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let kind = bytes[at + 8];
        out.push((at, slot, kind));
        at += 9 + match kind {
            0 | 1 => {
                let len = u32::from_le_bytes(bytes[at + 41..at + 45].try_into().unwrap());
                36 + len as usize
            }
            2 => 32,
            3 => 34,
            _ => unreachable!(),
        };
    }
    assert_eq!(at, end);
    out
}

/// Replaces the Blake3 trailer, so only the semantic checks remain.
fn reseal(mut bytes: Vec<u8>) -> Vec<u8> {
    let end = bytes.len() - 32;
    let digest = blake3::hash(&bytes[..end]);
    bytes[end..].copy_from_slice(digest.as_bytes());
    bytes
}

fn refused(bytes: &[u8]) -> String {
    match read(bytes) {
        Ok(_) => panic!("accepted"),
        Err(error) => error.to_string(),
    }
}

const TOMBSTONES_AT: usize = 8 + 8 + 32 + 8 + 32 + 32 + 8 + 8;

#[test]
fn altered_streams_are_refused() {
    let base = file("cp1_fmt03_tombstones_across_boundary.n42qmdb");
    let recs = records(&base);

    // Any flipped byte without a new trailer.
    let mut flipped = base.clone();
    flipped[recs[5].0 + 20] ^= 1;
    assert!(matches!(
        read(&flipped),
        Err(QmdbLeafFormIoError::DigestMismatch)
    ));

    // A wrong tombstone leaf hash: the root differs.
    let (at, _, kind) = *recs.iter().find(|r| r.2 == 2).unwrap();
    assert_eq!(kind, 2);
    let mut bytes = base.clone();
    bytes[at + 9] ^= 1;
    assert!(refused(&reseal(bytes)).contains("root"));

    // A wrong live value byte: the root differs.
    let (at, _, _) = *recs.iter().find(|r| r.2 == 1).unwrap();
    let mut bytes = base.clone();
    bytes[at + 9 + 36] ^= 1;
    assert!(refused(&reseal(bytes)).contains("root"));

    // A live slot relabelled as a tombstone-with-payload (kind 0): bits and
    // live count change, so the root differs.
    let mut bytes = base.clone();
    bytes[at + 8] = 0;
    assert!(refused(&reseal(bytes)).contains("root"));

    // An unknown kind.
    let mut bytes = base.clone();
    bytes[at + 8] = 4;
    assert!(refused(&reseal(bytes)).contains("record kind 4"));

    // A slot number out of order.
    let mut bytes = base.clone();
    bytes[recs[7].0] ^= 1;
    assert!(refused(&reseal(bytes)).contains("not contiguous"));

    // The header's tombstone count, one too high and one too low.
    for delta in [1i64, -1] {
        let mut bytes = base.clone();
        let count = u64::from_le_bytes(bytes[TOMBSTONES_AT..TOMBSTONES_AT + 8].try_into().unwrap());
        let changed = (count as i64 + delta) as u64;
        bytes[TOMBSTONES_AT..TOMBSTONES_AT + 8].copy_from_slice(&changed.to_le_bytes());
        assert!(refused(&reseal(bytes)).contains("tombstone"), "{delta}");
    }

    // A trailing byte after the digest, and a truncated stream.
    let mut bytes = base.clone();
    bytes.push(0);
    assert!(refused(&bytes).contains("trailing"));
    assert!(matches!(
        read(&base[..base.len() - 1]),
        Err(QmdbLeafFormIoError::Io(_))
    ));

    // Other magics: leaf-form and v1 are refused.
    for version in [1u8, 2] {
        let mut bytes = base.clone();
        bytes[7] = version;
        assert!(matches!(
            read(&reseal(bytes)),
            Err(QmdbLeafFormIoError::WrongMagic)
        ));
    }
}

#[test]
fn a_kind_3_record_must_be_one_whole_twig() {
    let base = file("cp1_fmt03_hollow_twig.n42qmdb");
    let recs = records(&base);
    let (at, slot, kind) = recs[0];
    assert_eq!((slot, kind), (0, 3));

    // A count other than 2048.
    let mut bytes = base.clone();
    bytes[at + 9..at + 11].copy_from_slice(&2047u16.to_le_bytes());
    assert!(refused(&reseal(bytes)).contains("not one whole twig"));

    // A wrong dead-twig leaf root: the root differs.
    let mut bytes = base.clone();
    bytes[at + 11] ^= 1;
    assert!(refused(&reseal(bytes)).contains("root"));

    // A kind-3 record off a twig start: rewrite the open twig's first record
    // (slot 2048) as a dead twig at slot 2049 is not expressible without
    // breaking contiguity, so rewrite slot 2048 as a dead twig that would
    // run past the log (the open twig has 52 slots).
    let (at2, slot2, _) = recs[1];
    assert_eq!(slot2, 2048);
    let mut bytes = base[..at2].to_vec();
    bytes.extend_from_slice(&2048u64.to_le_bytes());
    bytes.push(3);
    bytes.extend_from_slice(&2048u16.to_le_bytes());
    bytes.extend_from_slice(&[0u8; 32]);
    bytes.extend_from_slice(&[0u8; 32]);
    assert!(refused(&reseal(bytes)).contains("not one whole twig"));
}

#[test]
fn an_open_twig_with_no_live_slot_is_tombstones() {
    let bytes = file("cp1_fmt03_open_twig_all_dead.n42qmdb");
    let recs = records(&bytes);
    assert_eq!(recs.len(), 10);
    assert!(recs.iter().all(|r| r.2 == 2));
    let (tree, _, counts) = read(&bytes).unwrap();
    assert!(tree.is_empty());
    assert_eq!(counts.tombstones, 10);
}

/// A synthetic FMT_03 stream, produced lazily: every eighth full twig is a
/// kind-3 record, one slot in sixteen of the others is live (a 40-byte
/// value), the rest are tombstones. Chain 94 at 14.57M blocks has about
/// 140M slots and 8-9M live keys, the same ratio.
struct Synthetic {
    slots: u64,
    root: Hash,
    next: u64,
    header_done: bool,
    finished: bool,
    hasher: blake3::Hasher,
    buf: Vec<u8>,
    pos: usize,
}

impl Synthetic {
    fn new(slots: u64, root: Hash) -> Self {
        Self {
            slots,
            root,
            next: 0,
            header_done: false,
            finished: false,
            hasher: blake3::Hasher::new(),
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn dead_twig(&self, twig: u64) -> bool {
        twig % 8 == 7 && (twig + 1) * TWIG_SIZE as u64 <= self.slots
    }

    fn tombstones(&self) -> u64 {
        let mut count = 0;
        for slot in 0..self.slots {
            let twig = slot / TWIG_SIZE as u64;
            if self.dead_twig(twig) {
                count += u64::from(slot % TWIG_SIZE as u64 == 0);
            } else if slot % 16 != 0 {
                count += 1;
            }
        }
        count
    }

    fn refill(&mut self) {
        self.buf.clear();
        self.pos = 0;
        if !self.header_done {
            self.header_done = true;
            self.buf.extend_from_slice(FMT03_MAGIC);
            self.buf.extend_from_slice(&1143u64.to_le_bytes());
            self.buf.extend_from_slice(&[0x11; 32]);
            self.buf.extend_from_slice(&42u64.to_le_bytes());
            self.buf.extend_from_slice(&[0x22; 32]);
            self.buf.extend_from_slice(&self.root);
            self.buf.extend_from_slice(&self.slots.to_le_bytes());
            self.buf.extend_from_slice(&self.slots.to_le_bytes());
            let tombstones = self.tombstones();
            self.buf.extend_from_slice(&tombstones.to_le_bytes());
        }
        while self.buf.len() < 1 << 16 && self.next < self.slots {
            let slot = self.next;
            self.buf.extend_from_slice(&slot.to_le_bytes());
            if slot.is_multiple_of(TWIG_SIZE as u64) && self.dead_twig(slot / TWIG_SIZE as u64) {
                self.buf.push(3);
                self.buf
                    .extend_from_slice(&(TWIG_SIZE as u16).to_le_bytes());
                self.buf
                    .extend_from_slice(blake3::hash(&slot.to_le_bytes()).as_bytes());
                self.next += TWIG_SIZE as u64;
            } else if slot.is_multiple_of(16) {
                self.buf.push(1);
                self.buf.extend_from_slice(
                    blake3::hash(&[&b"key"[..], &slot.to_le_bytes()].concat()).as_bytes(),
                );
                self.buf.extend_from_slice(&40u32.to_le_bytes());
                self.buf.extend_from_slice(&[slot as u8; 40]);
                self.next += 1;
            } else {
                self.buf.push(2);
                self.buf.extend_from_slice(
                    blake3::hash(&[&b"dead"[..], &slot.to_le_bytes()].concat()).as_bytes(),
                );
                self.next += 1;
            }
        }
        self.hasher.update(&self.buf);
        if self.next >= self.slots && !self.finished && self.buf.len() < 1 << 16 {
            self.finished = true;
            let digest = self.hasher.finalize();
            self.buf.extend_from_slice(digest.as_bytes());
        }
    }
}

impl std::io::Read for Synthetic {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos == self.buf.len() {
            if self.finished {
                return Ok(0);
            }
            self.refill();
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn a_synthetic_stream_round_trips() {
    let slots = 3 * TWIG_SIZE as u64 * 8 + 777;
    let (mut tree, _, counts) =
        QmdbLeafTree::read_fmt03_checked(Synthetic::new(slots, [0; 32]), false).unwrap();
    let root = tree.root();
    let (_, header, again) = QmdbLeafTree::read_fmt03(Synthetic::new(slots, root)).unwrap();
    assert_eq!((header.root, again), (root, counts));
    assert_eq!(counts.dead_twigs, 3);
    assert!(QmdbLeafTree::read_fmt03(Synthetic::new(slots, [7; 32])).is_err());
}

/// `N42_FMT03_BENCH_SLOTS=140000000 cargo test --release -p n42-twig-core
/// fmt03_import_scale -- --ignored --nocapture`
#[test]
#[ignore = "scale measurement"]
fn fmt03_import_scale() {
    let slots: u64 = std::env::var("N42_FMT03_BENCH_SLOTS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000_000);
    let before = memory_stats::memory_stats().map_or(0, |m| m.physical_mem);
    let started = std::time::Instant::now();
    let (mut tree, _, counts) =
        QmdbLeafTree::read_fmt03_checked(Synthetic::new(slots, [0; 32]), false).unwrap();
    let root = tree.root();
    let elapsed = started.elapsed();
    let after = memory_stats::memory_stats().map_or(0, |m| m.physical_mem);
    println!(
        "fmt03 import: {slots} slots, {} live, {} tombstones, {} dead twigs, {} twigs, \
         {:.1} s, rss +{} MiB, root {}",
        counts.live,
        counts.tombstones,
        counts.dead_twigs,
        tree.twig_count(),
        elapsed.as_secs_f64(),
        (after.saturating_sub(before)) >> 20,
        hex::encode(root)
    );
}
