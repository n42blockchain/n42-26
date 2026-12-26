//! Bodies of journalled blocks, served by hash.
//!
//! A follower's execution layer makes a block canonical at its commit; from
//! the R2 vote on the body is in the block journal. A journalled block is
//! served by its hash only and is no part of a range.

use crate::block_journal::{BlockJournal, JournalRecord};
use crate::orchestrator::{BlockDataBroadcast, decode_execution_payload_owned, decompress_payload};
use alloy_primitives::B256;
use n42_network::PeerId;
use std::collections::{HashMap, VecDeque};
use std::io::{Error, ErrorKind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Requests in here at once, and those of one listed peer or of all others
/// together. Each may keep a thread waiting; one beyond is a miss at once.
const PLACES: usize = 16;
const PEER_PLACES: usize = 2;
/// Reads that a listed peer, or all others together, may have in a row: a
/// locked block and three below it. One more comes back in each
/// [`READ_EVERY`].
const PEER_READS: u32 = 4;
const READ_EVERY: Duration = Duration::from_secs(1);
/// Bodies read last that stay in memory.
const KEPT: usize = 2;
/// Damaged records remembered; each is logged once and not read again.
const DAMAGED: usize = 64;

/// The listed peer that asks, `None` for all others.
type Whose = Option<PeerId>;

#[derive(Default)]
struct State {
    /// The bodies read last, the newest first.
    kept: VecDeque<(B256, Arc<Vec<u8>>)>,
    /// When the reads of each have all come back.
    reads: HashMap<Whose, Instant>,
    /// Whose requests are in here.
    inside: Vec<Whose>,
    damaged: VecDeque<B256>,
}

impl State {
    /// What is known of `hash` without a read: its body, or that there is none
    /// to be had.
    fn known(&self, hash: B256) -> Option<Option<Arc<Vec<u8>>>> {
        let kept = self.kept.iter().find(|(held, _)| *held == hash);
        kept.map(|(_, body)| Some(Arc::clone(body)))
            .or_else(|| self.damaged.contains(&hash).then_some(None))
    }

    fn take_read(&mut self, whose: Whose) -> bool {
        let now = Instant::now();
        self.reads.retain(|_, back| *back > now);
        let back = self.reads.get(&whose).copied().unwrap_or(now) + READ_EVERY;
        let fits = back <= now + READ_EVERY * PEER_READS;
        if fits {
            self.reads.insert(whose, back);
        }
        fits
    }
}

pub struct JournalBodies {
    journal: Arc<BlockJournal>,
    /// Held for no wait.
    state: Mutex<State>,
    /// Held for a read: they run one after another.
    reading: Mutex<()>,
}

/// The place of a request; given back when dropped.
struct Place<'a>(&'a JournalBodies, Whose);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state();
        if let Some(at) = state.inside.iter().position(|whose| *whose == self.1) {
            state.inside.swap_remove(at);
        }
    }
}

impl JournalBodies {
    pub fn new(journal: Arc<BlockJournal>) -> Self {
        Self {
            journal,
            state: Mutex::default(),
            reading: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn enter(&self, whose: Whose) -> Option<Place<'_>> {
        let mut state = self.state();
        let own = state.inside.iter().filter(|other| **other == whose);
        if own.count() >= PEER_PLACES || state.inside.len() >= PLACES {
            return None;
        }
        state.inside.push(whose);
        Some(Place(self, whose))
    }

    /// The body of `hash` if it is one of those read last. Needs no place and no
    /// read, and waits for nothing.
    pub fn held(&self, hash: B256) -> Option<Arc<Vec<u8>>> {
        self.state().known(hash).flatten()
    }

    /// The body of `hash` in its wire form, checked against `hash`. `None`
    /// when the journal does not hold it, or `whose` has no place or no read
    /// left. One that has a place blocks on the disk, on an append and on the
    /// reads before it.
    pub fn body(&self, whose: Whose, hash: B256) -> Option<Arc<Vec<u8>>> {
        let _place = self.enter(whose)?;
        if !self.journal.is_durable(&hash) {
            return None;
        }
        {
            let mut state = self.state();
            if let Some(known) = state.known(hash) {
                return known;
            }
            if !state.take_read(whose) {
                return None;
            }
        }
        let _turn = self.reading.lock().unwrap_or_else(PoisonError::into_inner);
        // The read before this one may have been for the same block.
        if let Some(known) = self.state().known(hash) {
            return known;
        }
        match self.read(hash) {
            Ok(body) => {
                let body = Arc::new(body?);
                let mut state = self.state();
                state.kept.truncate(KEPT - 1);
                state.kept.push_front((hash, Arc::clone(&body)));
                Some(body)
            }
            Err(error) => {
                tracing::warn!(target: "n42::cl::block_journal", %hash, %error,
                    "journalled block is not served: its record cannot be used");
                if error.kind() == ErrorKind::InvalidData {
                    let mut state = self.state();
                    state.damaged.truncate(DAMAGED - 1);
                    state.damaged.push_front(hash);
                }
                None
            }
        }
    }

    /// `InvalidData` for a damaged record, another kind when it could not be
    /// read this time.
    fn read(&self, hash: B256) -> Result<Option<Vec<u8>>, Error> {
        match self.journal.get(&hash)? {
            Some(record) => wire_body(record).map(Some),
            None => Ok(None),
        }
    }
}

/// The wire form of a journalled block, checked against its hash.
pub(crate) fn wire_body(record: JournalRecord) -> Result<Vec<u8>, Error> {
    fn damaged(error: impl ToString) -> Error {
        Error::new(ErrorKind::InvalidData, error.to_string())
    }
    let hash = record.block_hash;
    let data: BlockDataBroadcast = bincode::deserialize(&record.block_data).map_err(damaged)?;
    if n42_consensus::gov5_native_header_rlp(&hash).is_none()
        && let Some(raw) = data.native_header_rlp.or(record.native_header)
    {
        n42_consensus::remember_gov5_native_header(&raw);
    }
    let execution = decompress_payload(&data.payload_json)
        .and_then(decode_execution_payload_owned)
        .map_err(damaged)?;
    let body = n42_network::encode_gov5_block_rlp(&execution).map_err(damaged)?;
    let block = n42_network::decode_wire_block_rlp(&body).map_err(damaged)?;
    if block.block_hash != hash {
        return Err(damaged(format!("the body is that of {}", block.block_hash)));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block_journal::Durability;
    use crate::block_journal::tests::FixedPersisted;
    use alloy_consensus::{Block, BlockBody, Header, SignableTransaction, TxEip1559, TxEnvelope};
    use alloy_primitives::{Signature, TxKind};
    use alloy_rpc_types_engine::ExecutionData;

    /// A block with `count` transactions of `bytes` input each, as the network
    /// serves it and as the journal takes it.
    fn block(number: u64, count: u64, bytes: usize) -> (B256, Vec<u8>, Arc<Vec<u8>>) {
        let mut seed = number;
        let mut input = || {
            let word = || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 24) as u8
            };
            std::iter::repeat_with(word)
                .take(bytes)
                .collect::<Vec<u8>>()
        };
        let transactions: Vec<TxEnvelope> = (0..count)
            .map(|nonce| {
                let tx = TxEip1559 {
                    chain_id: 4400,
                    nonce,
                    to: TxKind::Call(Default::default()),
                    input: input().into(),
                    ..Default::default()
                };
                tx.into_signed(Signature::test_signature()).into()
            })
            .collect();
        let mut extra = b"N42H".to_vec();
        extra.extend_from_slice(&number.to_le_bytes());
        let block = Block::<TxEnvelope> {
            header: Header {
                ommers_hash: B256::ZERO,
                transactions_root: alloy_consensus::proofs::calculate_transaction_root(
                    &transactions,
                ),
                number,
                gas_limit: 2_000_000_000,
                base_fee_per_gas: Some(0),
                extra_data: extra.into(),
                ..Default::default()
            },
            body: BlockBody {
                transactions,
                ..Default::default()
            },
        };
        let hash = block.header.hash_slow();
        let execution = ExecutionData::from_block_unchecked(hash, &block);
        let body = n42_network::encode_gov5_block_rlp(&execution).unwrap();
        let data = crate::orchestrator::block_data_from_execution(hash, 1, 1, &execution).unwrap();
        (hash, body, Arc::new(data))
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        chain: Arc<FixedPersisted>,
        journal: Arc<BlockJournal>,
        bodies: JournalBodies,
    }

    fn fixture(dir: tempfile::TempDir) -> Fixture {
        let (journal, _) = BlockJournal::open(dir.path().join("blocks.journal")).unwrap();
        let journal = Arc::new(journal);
        let chain = Arc::new(FixedPersisted::default());
        chain.0.lock().unwrap().push(B256::ZERO);
        journal.set_persisted_chain(chain.clone());
        Fixture {
            _dir: dir,
            chain,
            bodies: JournalBodies::new(Arc::clone(&journal)),
            journal,
        }
    }

    /// Stages and appends a block of height 1.
    fn append(journal: &BlockJournal, hash: B256, data: &Arc<Vec<u8>>) {
        journal.note_lineage(hash, B256::ZERO, 1);
        journal.stage_data(hash, 1, Arc::clone(data));
        let durable = journal.ensure_durable(hash).unwrap();
        assert!(matches!(durable, Durability::Durable(_)));
    }

    /// A peer has four reads in a row, then one a second; the two bodies read
    /// last cost none. Each listed peer counts apart, all others together.
    #[test]
    fn a_peer_has_four_reads_in_a_row_then_one_a_second() {
        let own = fixture(tempfile::tempdir().unwrap());
        let blocks: Vec<_> = (1..=6).map(|number| block(number, 2, 100)).collect();
        let [one, two] = [(); 2].map(|()| Some(PeerId::random()));
        assert!(own.bodies.body(one, blocks[0].0).is_none());
        assert!(own.bodies.state().reads.is_empty(), "nothing to read");
        for (hash, _, data) in &blocks {
            append(&own.journal, *hash, data);
        }
        let body = |whose, at: usize| own.bodies.body(whose, blocks[at].0);
        for whose in [one, None] {
            // Nothing is saved up in a pause.
            let long_ago = Instant::now() - Duration::from_secs(60);
            own.bodies.state().reads.insert(whose, long_ago);
            for (at, (_, rlp, _)) in blocks.iter().enumerate().take(4) {
                assert_eq!(*body(whose, at).unwrap(), *rlp, "{at}");
            }
            let used_up = Instant::now() + READ_EVERY * PEER_READS;
            assert!(own.bodies.state().reads[&whose] <= used_up);
            assert!(own.bodies.state().reads[&whose] > Instant::now());
            own.bodies.state().reads.insert(whose, used_up);
            assert!(body(whose, 4).is_none(), "no fifth read");
            for at in [2, 3] {
                assert_eq!(*body(whose, at).unwrap(), blocks[at].1, "from memory");
                assert_eq!(*own.bodies.held(blocks[at].0).unwrap(), blocks[at].1);
            }
            assert_eq!(own.bodies.state().kept.len(), KEPT);
            assert!(own.bodies.held(blocks[0].0).is_none());
            own.bodies.state().kept.clear();
        }
        assert_eq!(*body(two, 4).unwrap(), blocks[4].1, "each listed one apart");
        *own.bodies.state().reads.get_mut(&one).unwrap() -= READ_EVERY;
        assert_eq!(*body(one, 5).unwrap(), blocks[5].1, "one came back");
        assert!(body(one, 0).is_none());

        // The execution layer persisted the block: the journal drops it.
        assert!(body(two, 5).is_some());
        own.chain.0.lock().unwrap().push(blocks[5].0);
        own.journal.maybe_compact().unwrap();
        assert!(body(two, 5).is_none());
        assert!(own.bodies.state().inside.is_empty());
    }

    /// While a read does not end, 100 requests keep 16 threads at most, of one
    /// peer 2; the others are misses at once. Another check on the same threads
    /// runs meanwhile.
    #[test]
    fn askers_leave_the_threads_to_other_checks() {
        let own = Arc::new(fixture(tempfile::tempdir().unwrap()));
        let (hash, body, data) = block(1, 2, 100);
        append(&own.journal, hash, &data);
        for (peers, waiting) in [(1, PEER_PLACES), (50, PLACES)] {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .max_blocking_threads(PLACES + 1)
                .enable_time()
                .build()
                .unwrap();
            let peers: Vec<_> = (0..peers).map(|_| PeerId::random()).collect();
            let slow = own.bodies.reading.lock().unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            runtime.block_on(async {
                for at in 0..100 {
                    let (own, tx) = (Arc::clone(&own), tx.clone());
                    let whose = Some(peers[at % peers.len()]);
                    tokio::task::spawn_blocking(move || {
                        let _ = tx.send(own.bodies.body(whose, hash));
                    });
                }
                let long = Duration::from_secs(20);
                for _ in waiting..100 {
                    let came = tokio::time::timeout(long, rx.recv()).await;
                    assert!(came.expect("a miss at once").unwrap().is_none());
                }
                let vote = tokio::task::spawn_blocking(|| ());
                tokio::time::timeout(long, vote).await.unwrap().unwrap();
            });
            assert_eq!(own.bodies.state().inside.len(), waiting);
            drop(slow);
            runtime.block_on(async {
                for _ in 0..waiting {
                    assert_eq!(*rx.recv().await.unwrap().unwrap(), body);
                }
            });
            drop(runtime);
            assert!(own.bodies.state().inside.is_empty());
            *own.bodies.state() = State::default();
        }
    }

    #[test]
    fn a_damaged_record_or_another_blocks_body_is_not_served() {
        let own = fixture(tempfile::tempdir().unwrap());
        let ((hash, ..), (_, _, other)) = (block(4, 2, 100), block(5, 2, 100));
        append(&own.journal, hash, &other);
        for _ in 0..2 {
            assert!(own.bodies.body(None, hash).is_none());
        }
        let state = own.bodies.state();
        assert_eq!(state.damaged, [hash], "noted once");
        assert!(
            state.reads[&None::<PeerId>] <= Instant::now() + READ_EVERY,
            "read once"
        );
    }

    /// Prints how long an append takes, alone and while six peers ask for
    /// bodies of 64 MiB, and the longest wait for the journal's lock.
    #[test]
    #[ignore = "measurement"]
    fn appends_beside_six_readers() {
        let dir = std::env::var("N42_MEASURE_DIR").unwrap_or_else(|_| "/tmp".into());
        let own = fixture(tempfile::tempdir_in(dir).unwrap());
        let large: Vec<_> = (10..16).map(|n| block(n, 520, 128 << 10)).collect();
        for (hash, body, data) in &large {
            println!("body {} MiB", body.len() >> 20);
            append(&own.journal, *hash, data);
        }
        let mut number = 100;
        for (kind, count, bytes, rounds) in [("small", 2, 100, 200), ("64 MiB", 520, 128 << 10, 8)]
        {
            for readers in [0, 6, 0, 6] {
                let stop = std::sync::atomic::AtomicBool::new(false);
                let served = std::sync::atomic::AtomicUsize::new(0);
                use std::sync::atomic::Ordering::Relaxed;
                let (mut took, mut waits) = (Vec::new(), Vec::new());
                std::thread::scope(|scope| {
                    for at in 0..readers {
                        let (own, large, stop, served) = (&own, &large, &stop, &served);
                        scope.spawn(move || {
                            for round in at.. {
                                if stop.load(Relaxed) {
                                    break;
                                }
                                // Without the limit per peer: as many reads as
                                // one after another allows.
                                let hash = large[round % 6].0;
                                if own.bodies.body(Some(PeerId::random()), hash).is_some() {
                                    served.fetch_add(1, Relaxed);
                                }
                            }
                        });
                    }
                    for _ in 0..rounds {
                        number += 1;
                        let (hash, _, data) = block(number, count, bytes);
                        own.journal.note_lineage(hash, B256::ZERO, 1);
                        own.journal.stage_data(hash, 1, data);
                        let start = Instant::now();
                        own.journal.is_durable(&hash);
                        waits.push(start.elapsed());
                        let start = Instant::now();
                        own.journal.ensure_durable(hash).unwrap();
                        took.push(start.elapsed());
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    stop.store(true, Relaxed);
                });
                took.sort();
                println!(
                    "{kind} appends, {readers} readers: median {:?}, longest {:?}; longest wait \
                     for the lock {:?}; bodies served {}",
                    took[took.len() / 2],
                    took.last().unwrap(),
                    waits.iter().max().unwrap(),
                    served.load(Relaxed),
                );
            }
        }
    }
}
