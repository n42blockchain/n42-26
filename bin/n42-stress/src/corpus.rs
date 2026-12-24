//! Reads the signed corpus of the common line "G" (form:
//! `/data/n42-build/perf/line-g/FORM.md`): files of frames, each file with its
//! own senders sending in turn, and no sender named anywhere.
//!
//! The node's batch wire carries a claimed sender beside each transaction, and
//! the node drops a transaction whose recovered sender differs. The claim is
//! made here from the first round of a file: transaction `i` is from sender
//! `i % senders`. Its nonce must then be `i / senders`, which is checked for
//! every transaction taken; the claim itself is checked by the node.

use alloy_consensus::{Transaction, TxEnvelope, transaction::SignerRecoverable};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::Address;
use rayon::prelude::*;
use std::{
    collections::VecDeque,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
};

const MAGIC: &[u8; 8] = b"TXFC0002";
/// Behind the magic: peers u32, broadcast u8, transactions u64, frames u64,
/// fingerprint of 32 bytes.
const FILE_HEAD: usize = 8 + 21 + 32;
/// Version, type, gateway address, sequence, count, payload length.
const FRAME_HEAD: usize = 36;
const FRAME_SIGNATURE: usize = 65;
/// Far above a frame of 500 transfers; bounds what a length field can ask for.
const MAX_FRAME: usize = 4 << 20;

/// The part of a corpus a run sends, as wire batches: batch
/// `round * files + file` is the `round`-th of its file.
#[derive(Debug)]
pub struct CorpusBatches {
    pub batches: Vec<Vec<u8>>,
    pub files: usize,
    pub rounds: usize,
}

/// Takes the first `txs_per_file` transactions of `corpus-0.bin` ..
/// `corpus-(files-1).bin` in `dir`, in batches of `batch_size`.
pub fn load(
    dir: &Path,
    files: usize,
    senders: usize,
    txs_per_file: usize,
    batch_size: usize,
    chain_id: u64,
) -> Result<CorpusBatches, String> {
    if files == 0 || senders == 0 || batch_size == 0 || txs_per_file < senders {
        return Err("files, senders and batch size must be nonzero, and a file's part at least one round of its senders".into());
    }
    if !txs_per_file.is_multiple_of(batch_size) {
        return Err(format!(
            "{txs_per_file} transactions per file are not whole batches of {batch_size}"
        ));
    }
    let rounds = txs_per_file / batch_size;
    let parts: Vec<(Vec<Vec<u8>>, Vec<Address>)> = (0..files)
        .into_par_iter()
        .map(|index| {
            let path = dir.join(format!("corpus-{index}.bin"));
            let read = || {
                let file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
                let raw = read_prefix(
                    std::io::BufReader::with_capacity(1 << 20, file),
                    txs_per_file,
                )?;
                encode(&raw, senders, batch_size, chain_id)
            };
            read().map_err(|error| format!("{}: {error}", path.display()))
        })
        .collect::<Result<_, _>>()?;
    let mut seen = std::collections::HashSet::new();
    if !parts
        .iter()
        .flat_map(|(_, senders)| senders)
        .all(|sender| seen.insert(*sender))
    {
        return Err("a sender stands in two files: their order would not be kept".into());
    }
    let mut by_file: Vec<_> = parts
        .into_iter()
        .map(|(batches, _)| batches.into_iter())
        .collect();
    let mut batches = Vec::with_capacity(rounds * files);
    for _ in 0..rounds {
        batches.extend(by_file.iter_mut().filter_map(Iterator::next));
    }
    debug_assert_eq!(batches.len(), rounds * files);
    Ok(CorpusBatches {
        batches,
        files,
        rounds,
    })
}

/// The first `wanted` transactions of a corpus file, as they stand in it.
fn read_prefix(file: impl Read, wanted: usize) -> Result<Vec<Vec<u8>>, String> {
    CorpusReader::new(file, wanted)?.next(wanted)
}

/// Reads a corpus file's transactions in parts.
struct CorpusReader<R> {
    file: R,
    frame: Vec<u8>,
    /// Transactions of the frames read that no part has taken yet.
    ready: VecDeque<Vec<u8>>,
    taken: usize,
}

impl<R: Read> CorpusReader<R> {
    /// Checks the head of a file that is to give `wanted` transactions.
    fn new(mut file: R, wanted: usize) -> Result<Self, String> {
        let mut head = [0u8; FILE_HEAD];
        file.read_exact(&mut head)
            .map_err(|e| format!("file head: {e}"))?;
        if &head[..8] != MAGIC {
            return Err("not a TXFC0002 file".into());
        }
        let stated = u64::from_le_bytes(head[13..21].try_into().expect("8 bytes"));
        if stated < wanted as u64 {
            return Err(format!("holds {stated} transactions, {wanted} asked for"));
        }
        Ok(Self {
            file,
            frame: Vec::new(),
            ready: VecDeque::new(),
            taken: 0,
        })
    }

    /// The next `count` transactions.
    fn next(&mut self, count: usize) -> Result<Vec<Vec<u8>>, String> {
        while self.ready.len() < count {
            self.read_frame()?;
        }
        self.taken += count;
        Ok(self.ready.drain(..count).collect())
    }

    fn read_frame(&mut self) -> Result<(), String> {
        let read = self.taken + self.ready.len();
        let mut lengths = [0u8; 8];
        self.file
            .read_exact(&mut lengths)
            .map_err(|e| format!("after {read} transactions: {e}"))?;
        let length = u32::from_le_bytes(lengths[..4].try_into().expect("4 bytes")) as usize;
        let count = u32::from_le_bytes(lengths[4..].try_into().expect("4 bytes")) as usize;
        if !(FRAME_HEAD + FRAME_SIGNATURE..=MAX_FRAME).contains(&length) {
            return Err(format!("a frame of {length} bytes"));
        }
        self.frame.resize(length, 0);
        self.file
            .read_exact(&mut self.frame)
            .map_err(|e| format!("after {read} transactions: {e}"))?;
        let frame = &self.frame;
        if frame[..2] != [1, 0] {
            return Err(format!("frame version {} type {}", frame[0], frame[1]));
        }
        let head_count = u16::from_le_bytes(frame[30..32].try_into().expect("2 bytes")) as usize;
        let payload = u32::from_le_bytes(frame[32..36].try_into().expect("4 bytes")) as usize;
        if head_count != count || FRAME_HEAD + payload + FRAME_SIGNATURE != length {
            return Err("a frame's head does not fit its length or count".into());
        }
        let mut rest = &frame[FRAME_HEAD..FRAME_HEAD + payload];
        for _ in 0..count {
            let (len, tail) = rest
                .split_first_chunk::<2>()
                .ok_or("a transaction past its frame")?;
            let len = u16::from_le_bytes(*len) as usize;
            let (tx, tail) = tail
                .split_at_checked(len)
                .ok_or("a transaction past its frame")?;
            self.ready.push_back(tx.to_vec());
            rest = tail;
        }
        if !rest.is_empty() {
            return Err("bytes behind a frame's transactions".into());
        }
        Ok(())
    }
}

fn decode(raw: &[u8]) -> Result<TxEnvelope, String> {
    let mut rest = raw;
    let tx = TxEnvelope::decode_2718(&mut rest).map_err(|e| e.to_string())?;
    if rest.is_empty() {
        Ok(tx)
    } else {
        Err("bytes behind a transaction".into())
    }
}

/// The wire batches of one file's transactions, and its senders.
fn encode(
    raw: &[Vec<u8>],
    senders: usize,
    batch_size: usize,
    chain_id: u64,
) -> Result<(Vec<Vec<u8>>, Vec<Address>), String> {
    let first = first_round(raw, senders)?;
    raw.par_iter()
        .enumerate()
        .try_for_each(|(at, tx)| check(tx, at, senders, chain_id))?;
    let batches = raw
        .chunks(batch_size)
        .enumerate()
        .map(|(batch, transactions)| wire_batch(transactions, batch * batch_size, &first))
        .collect();
    Ok((batches, first))
}

/// The senders of a file, recovered from its first round.
fn first_round(raw: &[Vec<u8>], senders: usize) -> Result<Vec<Address>, String> {
    raw[..senders]
        .iter()
        .map(|tx| decode(tx)?.recover_signer().map_err(|e| e.to_string()))
        .collect()
}

/// Transaction `at` of a file is for `chain_id` and has its sender's turn.
fn check(tx: &[u8], at: usize, senders: usize, chain_id: u64) -> Result<(), String> {
    let tx = decode(tx).map_err(|e| format!("transaction {at}: {e}"))?;
    if tx.chain_id() != Some(chain_id) {
        return Err(format!(
            "transaction {at} is for chain {:?}, not {chain_id}",
            tx.chain_id()
        ));
    }
    if tx.nonce() != (at / senders) as u64 {
        return Err(format!(
            "transaction {at} has nonce {}, not {}: the senders are not in turn",
            tx.nonce(),
            at / senders
        ));
    }
    Ok(())
}

/// `transactions`, the first of them number `at` of its file, as a wire batch.
fn wire_batch(transactions: &[Vec<u8>], at: usize, first: &[Address]) -> Vec<u8> {
    let bytes: usize = transactions.iter().map(|tx| 2 + tx.len() + 20).sum();
    let mut out = Vec::with_capacity(4 + bytes);
    out.extend_from_slice(&(transactions.len() as u32).to_le_bytes());
    for (offset, tx) in transactions.iter().enumerate() {
        out.extend_from_slice(&(tx.len() as u16).to_le_bytes());
        out.extend_from_slice(tx);
        out.extend_from_slice(first[(at + offset) % first.len()].as_slice());
    }
    out
}

/// A file read once from its start whose pages do not stay in the page cache:
/// a corpus of some 50 GB would otherwise take the host's free memory.
struct Uncached {
    file: std::fs::File,
    read: u64,
    released: u64,
}

impl Uncached {
    const PART: u64 = 16 << 20;

    fn new(file: std::fs::File) -> Self {
        Self {
            file,
            read: 0,
            released: 0,
        }
    }
}

impl Read for Uncached {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let count = self.file.read(out)?;
        self.read += count as u64;
        if self.read - self.released >= Self::PART {
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: a plain call on an open descriptor. Only advice, so
                // its result changes nothing for the reader.
                unsafe {
                    libc::posix_fadvise(
                        self.file.as_raw_fd(),
                        0,
                        self.read as libc::off_t,
                        libc::POSIX_FADV_DONTNEED,
                    );
                }
            }
            self.released = self.read;
        }
        Ok(count)
    }
}

/// What of one file is in memory.
#[derive(Default)]
struct Window {
    /// Batches from round `base` on; `None` once the node has taken it.
    batches: VecDeque<Option<Arc<Vec<u8>>>>,
    base: usize,
}

struct StreamFile {
    window: Mutex<Window>,
    changed: Condvar,
}

/// The corpus read while it is sent: of every file at most `ahead` batches
/// from the oldest one the node has not taken are in memory. The same batches,
/// checked the same way, as [`load`] gives.
pub struct CorpusStream {
    files: Vec<StreamFile>,
    pub rounds: usize,
}

impl CorpusStream {
    /// Opens the files and returns once the first `ahead` batches of each are
    /// read. One thread a file reads on; a fault in a file ends the process,
    /// for what was sent until then is no leg.
    pub fn open(
        dir: &Path,
        files: usize,
        senders: usize,
        txs_per_file: usize,
        batch_size: usize,
        chain_id: u64,
        ahead: usize,
    ) -> Result<Arc<Self>, String> {
        if files == 0
            || senders == 0
            || batch_size < senders
            || ahead == 0
            || !txs_per_file.is_multiple_of(batch_size)
            || txs_per_file == 0
        {
            return Err("files, senders and the part ahead must be nonzero, a batch at least one round of a file's senders, a file's part whole batches".into());
        }
        let rounds = txs_per_file / batch_size;
        let stream = Arc::new(Self {
            files: (0..files)
                .map(|_| StreamFile {
                    window: Mutex::default(),
                    changed: Condvar::new(),
                })
                .collect(),
            rounds,
        });
        let opened: Vec<_> = (0..files)
            .into_par_iter()
            .map(|index| {
                let path = dir.join(format!("corpus-{index}.bin"));
                let open = || {
                    let file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
                    let mut reader = CorpusReader::new(
                        std::io::BufReader::with_capacity(1 << 20, Uncached::new(file)),
                        txs_per_file,
                    )?;
                    let raw = reader.next(batch_size)?;
                    let first = first_round(&raw, senders)?;
                    let batch = checked_batch(&raw, 0, &first, chain_id)?;
                    stream.put(index, batch, ahead);
                    Ok((reader, first))
                };
                open()
                    .map(|(reader, first)| (path.clone(), reader, first))
                    .map_err(|error: String| format!("{}: {error}", path.display()))
            })
            .collect::<Result<_, String>>()?;
        let mut seen = std::collections::HashSet::new();
        if !opened
            .iter()
            .flat_map(|(_, _, first)| first)
            .all(|sender| seen.insert(*sender))
        {
            return Err("a sender stands in two files: their order would not be kept".into());
        }
        for (index, (path, mut reader, first)) in opened.into_iter().enumerate() {
            let stream = Arc::clone(&stream);
            std::thread::spawn(move || {
                for round in 1..rounds {
                    let batch = reader
                        .next(batch_size)
                        .and_then(|raw| checked_batch(&raw, round * batch_size, &first, chain_id));
                    match batch {
                        Ok(batch) => stream.put(index, batch, ahead),
                        Err(error) => fault(&path, &error),
                    }
                }
            });
        }
        for file in &stream.files {
            let window = file.window.lock().expect("no reader panics");
            drop(
                file.changed
                    .wait_while(window, |w| w.batches.len() < ahead.min(rounds))
                    .expect("no reader panics"),
            );
        }
        Ok(stream)
    }

    /// Appends the next batch of `file` once there is room for it.
    fn put(&self, file: usize, batch: Vec<u8>, ahead: usize) {
        let file = &self.files[file];
        let window = file.window.lock().expect("no sender panics");
        let mut window = file
            .changed
            .wait_while(window, |w| w.batches.len() >= ahead)
            .expect("no sender panics");
        window.batches.push_back(Some(Arc::new(batch)));
        file.changed.notify_all();
    }

    /// Batch `round * files + file`, once it is read. Not to be asked for again
    /// after [`Self::taken`].
    pub fn get(&self, index: usize) -> Arc<Vec<u8>> {
        let (round, file) = (
            index / self.files.len(),
            &self.files[index % self.files.len()],
        );
        let window = file.window.lock().expect("no reader panics");
        let window = file
            .changed
            .wait_while(window, |w| round >= w.base + w.batches.len())
            .expect("no reader panics");
        window.batches[round - window.base]
            .clone()
            .expect("asked for before it was taken")
    }

    /// The node has taken batch `index`: its memory is given back.
    pub fn taken(&self, index: usize) {
        let (round, file) = (
            index / self.files.len(),
            &self.files[index % self.files.len()],
        );
        let mut window = file.window.lock().expect("no reader panics");
        let at = round - window.base;
        window.batches[at] = None;
        while matches!(window.batches.front(), Some(None)) {
            window.batches.pop_front();
            window.base += 1;
        }
        file.changed.notify_all();
    }

    #[cfg(test)]
    fn held(&self, file: usize) -> usize {
        self.files[file].window.lock().unwrap().batches.len()
    }
}

fn checked_batch(
    raw: &[Vec<u8>],
    at: usize,
    first: &[Address],
    chain_id: u64,
) -> Result<Vec<u8>, String> {
    for (offset, tx) in raw.iter().enumerate() {
        check(tx, at + offset, first.len(), chain_id)?;
    }
    Ok(wire_batch(raw, at, first))
}

fn fault(path: &PathBuf, error: &str) -> ! {
    eprintln!("CORPUS FAULT, the run is void: {}: {error}", path.display());
    std::process::exit(3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{SignableTransaction, TxLegacy};
    use alloy_eips::eip2718::Encodable2718;
    use alloy_primitives::{Bytes, TxKind, U256};
    use alloy_signer::SignerSync;
    use alloy_signer_local::PrivateKeySigner;

    const CHAIN: u64 = 1220;

    fn key(n: u8) -> PrivateKeySigner {
        PrivateKeySigner::from_bytes(&alloy_primitives::B256::repeat_byte(n)).expect("a key")
    }

    fn transfer(key: &PrivateKeySigner, nonce: u64) -> Vec<u8> {
        let tx = TxLegacy {
            chain_id: Some(CHAIN),
            nonce,
            gas_price: 1_000_000_000,
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(9)),
            value: U256::from(1),
            input: Bytes::new(),
        };
        let signature = key.sign_hash_sync(&tx.signature_hash()).expect("signs");
        TxEnvelope::from(tx.into_signed(signature)).encoded_2718()
    }

    fn file(transactions: &[Vec<u8>], per_frame: usize) -> Vec<u8> {
        let mut out = MAGIC.to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        out.push(0);
        out.extend_from_slice(&(transactions.len() as u64).to_le_bytes());
        out.extend_from_slice(&(transactions.len().div_ceil(per_frame) as u64).to_le_bytes());
        out.extend_from_slice(&[0; 32]);
        for (sequence, frame) in transactions.chunks(per_frame).enumerate() {
            let payload: Vec<u8> = frame
                .iter()
                .flat_map(|tx| [&(tx.len() as u16).to_le_bytes()[..], tx].concat())
                .collect();
            let length = FRAME_HEAD + payload.len() + FRAME_SIGNATURE;
            out.extend_from_slice(&(length as u32).to_le_bytes());
            out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
            out.extend_from_slice(&[1, 0]);
            out.extend_from_slice(&[0; 20]);
            out.extend_from_slice(&(sequence as u64).to_le_bytes());
            out.extend_from_slice(&(frame.len() as u16).to_le_bytes());
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(&payload);
            out.extend_from_slice(&[0; FRAME_SIGNATURE]);
        }
        out
    }

    /// `rounds` nonces of the senders `keys`, in turn.
    fn in_turn(keys: &[u8], rounds: u64) -> Vec<Vec<u8>> {
        (0..rounds)
            .flat_map(|nonce| keys.iter().map(move |k| transfer(&key(*k), nonce)))
            .collect()
    }

    fn directory(files: &[Vec<u8>]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("a directory");
        for (index, bytes) in files.iter().enumerate() {
            std::fs::write(dir.path().join(format!("corpus-{index}.bin")), bytes).expect("writes");
        }
        dir
    }

    #[test]
    fn batches_keep_each_files_order_and_name_the_recovered_senders() {
        let (a, b) = (in_turn(&[1, 2, 3], 5), in_turn(&[4, 5, 6], 5));
        let dir = directory(&[file(&a, 4), file(&b, 4)]);
        // 12 of 15 transactions: a prefix that ends inside a round of frames.
        let corpus = load(dir.path(), 2, 3, 12, 4, CHAIN).expect("loads");
        assert_eq!(
            (corpus.files, corpus.rounds, corpus.batches.len()),
            (2, 3, 6)
        );
        for (index, transactions) in [&a, &b].into_iter().enumerate() {
            let mut at = 0;
            for round in 0..corpus.rounds {
                let mut wire = &corpus.batches[round * corpus.files + index][..];
                assert_eq!(u32::from_le_bytes(wire[..4].try_into().unwrap()), 4);
                wire = &wire[4..];
                while !wire.is_empty() {
                    let len = u16::from_le_bytes(wire[..2].try_into().unwrap()) as usize;
                    let (tx, sender) = (&wire[2..2 + len], &wire[2 + len..22 + len]);
                    assert_eq!(tx, transactions[at]);
                    assert_eq!(
                        decode(tx).unwrap().recover_signer().unwrap().as_slice(),
                        sender
                    );
                    wire = &wire[22 + len..];
                    at += 1;
                }
            }
            assert_eq!(at, 12);
        }
    }

    #[test]
    fn a_stream_gives_the_batches_of_a_load_and_holds_no_more_than_its_part_ahead() {
        let (a, b) = (in_turn(&[1, 2, 3], 8), in_turn(&[4, 5, 6], 8));
        let dir = directory(&[file(&a, 5), file(&b, 5)]);
        let whole = load(dir.path(), 2, 3, 24, 4, CHAIN).expect("loads");
        let stream = CorpusStream::open(dir.path(), 2, 3, 24, 4, CHAIN, 2).expect("opens");
        assert_eq!(stream.rounds, whole.rounds);
        for index in 0..whole.batches.len() {
            assert_eq!(*stream.get(index), whole.batches[index], "batch {index}");
            // Refused by the node and sent again: still there.
            assert_eq!(*stream.get(index), whole.batches[index]);
            assert!((0..2).all(|file| stream.held(file) <= 2));
            stream.taken(index);
        }
        assert_eq!((stream.held(0), stream.held(1)), (0, 0));
    }

    #[test]
    fn a_stream_refuses_a_bad_first_part_and_a_sender_in_two_files() {
        let good = in_turn(&[1, 2, 3], 4);
        let refused = |files: &[Vec<u8>], chain: u64| {
            CorpusStream::open(directory(files).path(), files.len(), 3, 12, 4, chain, 1)
                .err()
                .expect("refused")
        };
        assert!(refused(&[file(&good, 4)], 9442).contains("not 9442"));
        assert!(refused(&[file(&good, 4), file(&good, 4)], CHAIN).contains("two files"));
    }

    #[test]
    fn a_corpus_out_of_turn_or_for_another_chain_is_refused() {
        let good = in_turn(&[1, 2, 3], 4);
        let mut swapped = good.clone();
        swapped.swap(4, 8);
        let refused = |files: &[Vec<u8>], chain: u64| {
            load(directory(files).path(), files.len(), 3, 12, 4, chain).expect_err("refused")
        };
        assert!(refused(&[file(&swapped, 4)], CHAIN).contains("not in turn"));
        assert!(refused(&[file(&good, 4)], 9442).contains("not 9442"));
        assert!(refused(&[file(&good, 4), file(&good, 4)], CHAIN).contains("two files"));
    }

    #[test]
    fn a_damaged_or_short_file_is_refused() {
        let whole = file(&in_turn(&[1, 2, 3], 4), 4);
        let refused =
            |bytes: &[u8], wanted: usize| read_prefix(bytes, wanted).expect_err("refused");
        assert!(refused(&whole, 13).contains("holds 12"));
        assert!(refused(&whole[..whole.len() - 1], 12).contains("after 8"));
        let mut other = whole.clone();
        other[7] = b'1';
        assert!(refused(&other, 12).contains("TXFC0002"));
        // The first frame's own count.
        let mut miscounted = whole.clone();
        miscounted[FILE_HEAD + 8 + 30] = 3;
        assert!(refused(&miscounted, 12).contains("does not fit"));
    }

    /// The real form, from the generator's own sample (chain 9442).
    #[test]
    #[ignore = "needs /data/n42-build/perf/line-g/sample-1000.bin"]
    fn the_generators_sample_is_read_whole() {
        let path = "/data/n42-build/perf/line-g/sample-1000";
        let raw = read_prefix(std::fs::File::open(format!("{path}.bin")).unwrap(), 1_000).unwrap();
        let hex = std::fs::read_to_string(format!("{path}.hex")).unwrap();
        let expected: Vec<Vec<u8>> = hex
            .split_whitespace()
            .map(|line| alloy_primitives::hex::decode(line).unwrap())
            .collect();
        assert_eq!(raw, expected);
        for tx in &raw {
            let tx = decode(tx).unwrap();
            assert_eq!(tx.chain_id(), Some(9442));
            tx.recover_signer().expect("a sender");
        }
    }
}
