// Copyright (c) 2017-2025 N42 Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Frames a node admitted at ingest, kept so a block can be sent as references
//! to frames instead of transaction bytes.
//!
//! A frame-referenced block is a transport form only: the block hash and the
//! transactions root still commit to the full ordered transaction list. The
//! leader names, for each run of transactions, the frame they came from and
//! their positions in it; a follower that holds those frames puts the same
//! bytes back. A follower that misses a frame takes the block's full copy.

use alloy_primitives::{Address, B256, Bytes, map::{B256HashMap, B256HashSet}};
use std::{
    collections::VecDeque,
    sync::{
        Arc, OnceLock, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicU64, Ordering},
    },
};

/// The bench-only switch that splits the transaction index (`=1`).
pub const STORE_PARTS: &str = "N42_STORE_PARTS";
const INDEX_PARTS: usize = 64;

fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(PoisonError::into_inner)
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(PoisonError::into_inner)
}

/// One admitted frame: its root and its transactions in frame order.
#[derive(Debug)]
pub struct StoredFrame {
    /// `frame_root` over `hashes`.
    pub root: B256,
    /// EIP-2718 bytes of each transaction, exactly as they arrived.
    pub transactions: Vec<Bytes>,
    /// Hash of each transaction.
    pub hashes: Vec<B256>,
    /// Authenticated sender of each transaction; empty when the frame was
    /// kept without them.
    pub senders: Vec<Address>,
}

#[derive(Default)]
struct Inner {
    frames: B256HashMap<Arc<StoredFrame>>,
    order: VecDeque<B256>,
    /// Frames a block builder has not yet found used up, in arrival order.
    unbuilt: VecDeque<B256>,
}

/// Where a transaction is filed: its frame's root, its position in the frame,
/// and the frame's number in the store's order of arrival.
type Filed = (B256, u32, u64);

/// A part of the transaction index.
type Index = B256HashMap<Filed>;

/// Where the store files the transactions of a frame it has just taken in.
#[derive(Debug)]
pub struct Located {
    /// For each transaction the frame and position it is filed under (what
    /// [`FrameStore::locate_all`] returns right after the insert).
    pub places: Vec<Option<(B256, u32)>>,
    /// The frame's number in the store's order of arrival, from 0.
    arrival: u64,
    /// How long the insert waited for the store's lock, and held it.
    pub waited: std::time::Duration,
    pub held: std::time::Duration,
}

/// A bounded store of admitted frames; the oldest frame leaves first.
///
/// Locks: `inner` before a part of the index, never the other way round; an
/// insert holds at most one part at a time and waits for nothing while it
/// holds it, so a reader may hold several.
///
/// With one part (the default) an insert keeps `inner` until the index is
/// done, so a reader sees all of it or nothing. With several, it lets go of
/// `inner` once the frame is in and the oldest is out, and then changes the
/// index part by part. In between a reader may find
/// - a held frame whose transactions are not filed yet: they are not located,
///   as before the frame came;
/// - a transaction filed under a frame that has left: the frame is not found,
///   as when it leaves between two calls of a reader.
///
/// Neither gives a wrong transaction: a place names a frame by the root over
/// its transactions' hashes, and a frame never changes.
pub struct FrameStore {
    /// Lookups share the lock; only admission and the builder's marks take it
    /// exclusively, so import threads resolving senders do not queue.
    inner: RwLock<Inner>,
    /// Transaction hash to its place, split by the hash.
    index: Vec<RwLock<Index>>,
    capacity: usize,
    /// Frames that have left, the oldest first: the frame with number `n` is
    /// held while this is at most `n`. Changed under the exclusive lock,
    /// before the frame's records go; read without it.
    left: AtomicU64,
}

impl std::fmt::Debug for FrameStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameStore")
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

/// Whether blocks travel as frame references (`N42_FRAME_REF_BLOCKS=1`). Off by
/// default. With it on, ingest keeps admitted frames and a leader sends
/// references for the transactions it finds in them. Every validator must run
/// a build that reads the form, and frames must reach every validator.
pub fn frame_ref_blocks_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("N42_FRAME_REF_BLOCKS").is_ok_and(|v| v == "1"))
}

impl FrameStore {
    /// A store of at most `capacity` frames (at least one).
    pub fn new(capacity: usize) -> Self {
        Self::with_parts(capacity, 1)
    }

    /// [`Self::new`] with the transaction index in `parts` parts.
    fn with_parts(capacity: usize, parts: usize) -> Self {
        Self {
            inner: RwLock::new(Inner::default()),
            index: (0..parts).map(|_| RwLock::default()).collect(),
            capacity: capacity.max(1),
            left: AtomicU64::new(0),
        }
    }

    /// The process-wide store, sized by `N42_FRAME_STORE_FRAMES` (default
    /// 4,096 frames: about 600 MB of 1,000-transfer frames when full).
    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<FrameStore> = OnceLock::new();
        GLOBAL.get_or_init(|| {
            let capacity = std::env::var("N42_FRAME_STORE_FRAMES")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(4_096);
            let split = std::env::var(STORE_PARTS).is_ok_and(|v| v == "1");
            let store = Self::with_parts(capacity, if split { INDEX_PARTS } else { 1 });
            // `N42_FRAME_STORE_RESERVE_TXS` (default 0: grown as filled): room
            // made up front in the transaction index. Growing it doubles the
            // table under the write lock, which stops the ingest for as long
            // (about a second at 30M transactions).
            let reserve = std::env::var("N42_FRAME_STORE_RESERVE_TXS")
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            if reserve > 0 {
                for part in &store.index {
                    write(part).reserve(reserve.div_ceil(store.index.len()));
                }
                store.lock().frames.reserve(capacity);
            }
            store
        })
    }

    fn lock(&self) -> RwLockWriteGuard<'_, Inner> {
        write(&self.inner)
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        read(&self.inner)
    }

    fn part_of(&self, hash: &B256) -> usize {
        hash[31] as usize % self.index.len()
    }

    /// Every part of the index, for a reader of many transactions.
    fn index(&self) -> Vec<RwLockReadGuard<'_, Index>> {
        self.index.iter().map(read).collect()
    }

    /// Calls `change` for each hash with its position and the part of the
    /// index it belongs to, one part locked at a time.
    fn change_index(&self, hashes: &[B256], mut change: impl FnMut(&mut Index, usize, &B256)) {
        let mut order: Vec<(usize, usize)> =
            hashes.iter().enumerate().map(|(at, hash)| (self.part_of(hash), at)).collect();
        order.sort_unstable();
        for run in order.chunk_by(|a, b| a.0 == b.0) {
            let mut part = write(&self.index[run[0].0]);
            for (_, at) in run {
                change(&mut part, *at, &hashes[*at]);
            }
        }
    }

    /// Takes the transactions filed under frame number `arrival` out of the
    /// index.
    fn unfile(&self, hashes: &[B256], arrival: u64) {
        self.change_index(hashes, |part, _, hash| {
            if part.get(hash).is_some_and(|filed| filed.2 == arrival) {
                part.remove(hash);
            }
        });
    }

    /// Whether frame number `arrival` is no longer held.
    fn has_left(&self, arrival: u64) -> bool {
        self.left.load(Ordering::Acquire) > arrival
    }

    /// Keeps a frame. `transactions` and `hashes` must be the same length and
    /// order; a frame already held, or an inconsistent one, is ignored. A
    /// transaction keeps the first frame that named it.
    pub fn insert(&self, root: B256, transactions: Vec<Bytes>, hashes: Vec<B256>) -> bool {
        self.insert_with_senders(root, transactions, hashes, Vec::new())
    }

    /// [`Self::insert`], also keeping the sender admission authenticated for
    /// each transaction (`senders` empty, or one per transaction).
    pub fn insert_with_senders(
        &self,
        root: B256,
        transactions: Vec<Bytes>,
        hashes: Vec<B256>,
        senders: Vec<Address>,
    ) -> bool {
        self.insert_located(root, transactions, hashes, senders).is_some()
    }

    /// [`Self::insert_with_senders`], returning where the store files each
    /// transaction from now on, or `None` when the frame was not kept.
    pub fn insert_located(
        &self,
        root: B256,
        transactions: Vec<Bytes>,
        hashes: Vec<B256>,
        senders: Vec<Address>,
    ) -> Option<Located> {
        if transactions.len() != hashes.len() || transactions.is_empty() {
            return None;
        }
        if !senders.is_empty() && senders.len() != hashes.len() {
            return None;
        }
        let asked = std::time::Instant::now();
        let mut inner = self.lock();
        let locked = std::time::Instant::now();
        if inner.frames.contains_key(&root) {
            return None;
        }
        let mut gone = Vec::new();
        while inner.order.len() >= self.capacity {
            let Some(oldest) = inner.order.pop_front() else {
                break;
            };
            let number = self.left.fetch_add(1, Ordering::Release);
            // `unbuilt` keeps arrival order and `oldest` arrived first, so
            // it can only stand at the front (no scan per insert).
            if inner.unbuilt.front() == Some(&oldest) {
                inner.unbuilt.pop_front();
            }
            if let Some(frame) = inner.frames.remove(&oldest) {
                gone.push((frame, number));
            }
        }
        let arrival = self.left.load(Ordering::Relaxed) + inner.order.len() as u64;
        let frame = Arc::new(StoredFrame { root, transactions, hashes, senders });
        inner.order.push_back(root);
        inner.unbuilt.push_back(root);
        inner.frames.insert(root, frame.clone());
        let whole = if self.index.len() == 1 {
            Some(inner)
        } else {
            drop(inner);
            None
        };
        for (frame, number) in &gone {
            self.unfile(&frame.hashes, *number);
        }
        let mut places = vec![None; frame.hashes.len()];
        self.change_index(&frame.hashes, |part, at, hash| {
            let here = (root, at as u32, arrival);
            let filed = part.entry(*hash).or_insert(here);
            // Its frame has left and another insert has yet to take it out.
            if self.has_left(filed.2) {
                *filed = here;
            }
            places[at] = Some((filed.0, filed.1));
        });
        // This frame may have been pushed out before it was all filed. The
        // insert that did so counts it as left before it takes a part, so
        // either it finds an entry made above or this sees the count.
        if self.has_left(arrival) {
            self.unfile(&frame.hashes, arrival);
        }
        drop(whole);
        Some(Located { places, arrival, waited: locked - asked, held: locked.elapsed() })
    }

    /// Whether the places are still the ones a lookup would return for the
    /// frame's own transactions: the frame has not left since its insert. A
    /// transaction filed under another frame at the insert is never filed
    /// under this one while this one stays. Takes no lock.
    pub fn still_filed(&self, located: &Located) -> bool {
        !self.has_left(located.arrival)
    }

    /// The sender admission authenticated for this transaction, if a held
    /// frame carries it.
    pub fn sender_of(&self, hash: &B256) -> Option<Address> {
        let inner = self.read();
        let (root, position, _) = *read(&self.index[self.part_of(hash)]).get(hash)?;
        inner.frames.get(&root)?.senders.get(position as usize).copied()
    }

    /// [`Self::sender_of`] for a whole block under one read lock: one
    /// acquisition instead of one per transaction (24 import threads taking a
    /// shared lock per transaction contend on its counter), split over
    /// `threads` scoped threads for a large block.
    pub fn senders_of_all(&self, hashes: &[B256], threads: usize) -> Vec<Option<Address>> {
        const SPLIT_AT: usize = 8_192;
        let inner = self.read();
        let inner = &*inner;
        let index = self.index();
        let index: Vec<&Index> = index.iter().map(|part| &**part).collect();
        let one = |hash: &B256| {
            let (root, position, _) = index[self.part_of(hash)].get(hash)?;
            inner
                .frames
                .get(root)?
                .senders
                .get(*position as usize)
                .copied()
        };
        if hashes.len() < SPLIT_AT || threads <= 1 {
            return hashes.iter().map(one).collect();
        }
        let chunk = hashes.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let parts: Vec<_> = hashes
                .chunks(chunk)
                .map(|part| scope.spawn(move || part.iter().map(one).collect::<Vec<_>>()))
                .collect();
            let mut senders = Vec::with_capacity(hashes.len());
            for part in parts {
                senders.extend(part.join().expect("frame sender lookup thread panicked"));
            }
            senders
        })
    }

    /// The frame with this root, if held.
    pub fn get(&self, root: &B256) -> Option<Arc<StoredFrame>> {
        self.read().frames.get(root).cloned()
    }

    /// For each transaction hash, the frame holding it and its position.
    /// One lock for the whole list.
    pub fn locate_all(&self, hashes: &[B256]) -> Vec<Option<(B256, u32)>> {
        /// Below this many hashes one thread is quicker than a split.
        const SPLIT_AT: usize = 8_192;
        /// Threads for a large lookup (a full block: 95k-200k hashes, each
        /// one a cache miss in a map of millions, ~20 ms on one thread).
        const THREADS: usize = 8;
        let _inner = self.read();
        let index = self.index();
        let index: Vec<&Index> = index.iter().map(|part| &**part).collect();
        let one = |hash: &B256| {
            index[self.part_of(hash)].get(hash).map(|&(root, position, _)| (root, position))
        };
        if hashes.len() < SPLIT_AT {
            return hashes.iter().map(one).collect();
        }
        let chunk = hashes.len().div_ceil(THREADS);
        std::thread::scope(|scope| {
            let parts: Vec<_> = hashes
                .chunks(chunk)
                .map(|part| scope.spawn(move || part.iter().map(one).collect::<Vec<_>>()))
                .collect();
            let mut located = Vec::with_capacity(hashes.len());
            for part in parts {
                located.extend(part.join().expect("frame lookup thread panicked"));
            }
            located
        })
    }

    /// The frames with these roots, `None` for each one not held.
    pub fn get_all(&self, roots: &[B256]) -> Vec<Option<Arc<StoredFrame>>> {
        let inner = self.read();
        roots.iter().map(|root| inner.frames.get(root).cloned()).collect()
    }

    /// The first `limit` frames, in arrival order, that no builder has
    /// retired yet.
    pub fn unbuilt(&self, limit: usize) -> Vec<Arc<StoredFrame>> {
        let inner = self.read();
        inner
            .unbuilt
            .iter()
            .take(limit)
            .filter_map(|root| inner.frames.get(root).cloned())
            .collect()
    }

    /// Takes frames out of the builders' walk; they stay available by root
    /// and by transaction until they age out. A builder retires a frame once
    /// none of its transactions is left to include.
    pub fn retire(&self, roots: &[B256]) {
        if roots.is_empty() {
            return;
        }
        // One set lookup per frame: a scan of `roots` per frame took tens of
        // milliseconds under the write lock with a backlog of thousands of
        // frames, and stopped the ingest for that long.
        let retired: B256HashSet = roots.iter().copied().collect();
        let mut inner = self.lock();
        // Used-up frames are mostly the oldest the walk has: off the front.
        let mut left = retired.len();
        while left > 0 && inner.unbuilt.front().is_some_and(|root| retired.contains(root)) {
            inner.unbuilt.pop_front();
            left -= 1;
        }
        if left > 0 {
            inner.unbuilt.retain(|root| !retired.contains(root));
        }
    }

    /// Number of frames held.
    pub fn len(&self) -> usize {
        self.read().order.len()
    }

    /// Whether no frame is held.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(seed: u8, count: u8) -> (B256, Vec<Bytes>, Vec<B256>) {
        let transactions: Vec<Bytes> = (0..count)
            .map(|i| Bytes::from(vec![seed, i, 0x50]))
            .collect();
        let hashes: Vec<B256> = transactions
            .iter()
            .map(alloy_primitives::keccak256)
            .collect();
        (crate::frame_root(&hashes), transactions, hashes)
    }

    #[test]
    fn a_large_lookup_split_across_threads_keeps_the_order() {
        let store = FrameStore::new(64);
        let mut asked = Vec::new();
        let mut expected = Vec::new();
        for frame_index in 0u32..12 {
            let hashes: Vec<B256> = (0u32..1_000)
                .map(|i| alloy_primitives::keccak256((frame_index * 1_000 + i).to_be_bytes()))
                .collect();
            let root = crate::frame_root(&hashes);
            let transactions = hashes
                .iter()
                .map(|h| Bytes::copy_from_slice(h.as_slice()))
                .collect();
            assert!(store.insert(root, transactions, hashes.clone()));
            for (position, hash) in hashes.iter().enumerate() {
                asked.push(*hash);
                expected.push(Some((root, position as u32)));
            }
        }
        // Unknown hashes in between answer None in place.
        asked.insert(5_000, B256::repeat_byte(0xee));
        expected.insert(5_000, None);
        assert!(asked.len() > 8_192);
        assert_eq!(store.locate_all(&asked), expected);
    }

    /// The per-block lookup answers what `sender_of` answers for each hash,
    /// in order, split or not; unknown hashes answer None in place.
    #[test]
    fn senders_of_all_matches_sender_of_in_order() {
        let store = FrameStore::new(64);
        let mut asked = Vec::new();
        for frame_index in 0u32..12 {
            let hashes: Vec<B256> = (0u32..1_000)
                .map(|i| alloy_primitives::keccak256((frame_index * 1_000 + i).to_be_bytes()))
                .collect();
            let senders = hashes
                .iter()
                .map(|h| Address::from_slice(&h[12..]))
                .collect();
            let transactions = hashes
                .iter()
                .map(|h| Bytes::copy_from_slice(h.as_slice()))
                .collect();
            assert!(store.insert_with_senders(
                crate::frame_root(&hashes),
                transactions,
                hashes.clone(),
                senders
            ));
            asked.extend(hashes);
        }
        asked.insert(7_000, B256::repeat_byte(0xee));
        let expected: Vec<_> = asked.iter().map(|h| store.sender_of(h)).collect();
        assert_eq!(expected[7_000], None);
        assert!(expected.iter().filter(|s| s.is_some()).count() == 12_000);
        for threads in [1, 3, 16] {
            assert_eq!(store.senders_of_all(&asked, threads), expected);
        }
        assert_eq!(store.senders_of_all(&asked[..100], 16), expected[..100]);
    }

    #[test]
    fn a_frame_kept_with_senders_answers_for_each_transaction() {
        let store = FrameStore::new(4);
        let hashes = vec![B256::repeat_byte(0xa1), B256::repeat_byte(0xa2)];
        let senders = vec![Address::repeat_byte(1), Address::repeat_byte(2)];
        let bytes = vec![Bytes::from_static(b"a"), Bytes::from_static(b"b")];
        assert!(!store.insert_with_senders(
            B256::repeat_byte(0xf0),
            bytes.clone(),
            hashes.clone(),
            senders[..1].to_vec(),
        ));
        assert!(store.insert_with_senders(B256::repeat_byte(0xf1), bytes, hashes.clone(), senders));
        assert_eq!(store.sender_of(&hashes[1]), Some(Address::repeat_byte(2)));
        assert_eq!(store.sender_of(&B256::repeat_byte(0xa3)), None);

        // A frame kept without senders has no answer.
        let plain = B256::repeat_byte(0xb1);
        store.insert(B256::repeat_byte(0xf2), vec![Bytes::from_static(b"c")], vec![plain]);
        assert_eq!(store.sender_of(&plain), None);
    }

    #[test]
    fn frames_are_found_by_root_and_by_transaction_and_leave_oldest_first() {
        let store = FrameStore::new(2);
        let (root_a, txs_a, hashes_a) = frame(1, 3);
        let (root_b, txs_b, hashes_b) = frame(2, 2);
        let (root_c, txs_c, hashes_c) = frame(3, 1);
        assert!(store.insert(root_a, txs_a.clone(), hashes_a.clone()));
        assert!(!store.insert(root_a, txs_a.clone(), hashes_a.clone()));
        assert!(!store.insert(B256::ZERO, txs_a.clone(), hashes_b.clone()));
        assert!(store.insert(root_b, txs_b, hashes_b.clone()));
        assert_eq!(
            store.locate_all(&[hashes_a[2], hashes_b[0], B256::ZERO]),
            vec![Some((root_a, 2)), Some((root_b, 0)), None]
        );
        assert_eq!(store.get(&root_a).unwrap().transactions, txs_a);

        // The third frame pushes the first out, with its transaction index.
        assert!(store.insert(root_c, txs_c, hashes_c));
        assert_eq!(store.len(), 2);
        assert!(store.get(&root_a).is_none());
        assert_eq!(store.locate_all(&[hashes_a[0], hashes_b[1]]), vec![None, Some((root_b, 1))]);
        assert!(store.get_all(&[root_a, root_c])[1].is_some());

        // Builders walk frames in arrival order until they retire them.
        let walk = |store: &FrameStore| -> Vec<B256> {
            store.unbuilt(8).iter().map(|frame| frame.root).collect()
        };
        assert_eq!(walk(&store), vec![root_b, root_c]);
        assert_eq!(store.unbuilt(1).len(), 1);
        store.retire(&[root_b]);
        assert_eq!(walk(&store), vec![root_c]);
        assert!(store.get(&root_b).is_some());
    }

    #[test]
    fn retired_frames_leave_the_walk_wherever_they_stand() {
        let store = FrameStore::new(16);
        let roots: Vec<B256> = (1..=6u8).map(B256::repeat_byte).collect();
        for root in &roots {
            let hash = B256::repeat_byte(root[0] | 0x80);
            assert!(store.insert(*root, vec![Bytes::copy_from_slice(&hash[..])], vec![hash]));
        }
        let walk = |store: &FrameStore| -> Vec<B256> {
            store.unbuilt(16).iter().map(|frame| frame.root).collect()
        };
        // From the front, from the middle, twice, and one not held.
        store.retire(&[roots[1], roots[0], roots[4], roots[0], B256::ZERO]);
        assert_eq!(walk(&store), vec![roots[2], roots[3], roots[5]]);
        store.retire(&[roots[5]]);
        assert_eq!(walk(&store), vec![roots[2], roots[3]]);
        store.retire(&[]);
        assert_eq!(walk(&store), vec![roots[2], roots[3]]);
    }

    /// Frames of transactions `ids`; the bytes and the sender follow from the hash.
    fn of_ids(ids: &[u32]) -> (B256, Vec<Bytes>, Vec<B256>, Vec<Address>) {
        let hashes: Vec<B256> =
            ids.iter().map(|id| alloy_primitives::keccak256(id.to_be_bytes())).collect();
        let bytes = hashes.iter().map(|h| Bytes::copy_from_slice(&h[..])).collect();
        let senders = hashes.iter().map(|h| Address::from_slice(&h[12..])).collect();
        (crate::frame_root(&hashes), bytes, hashes, senders)
    }

    /// Every entry of the index is of a held frame, at that place.
    fn assert_index_is_of_held_frames(store: &FrameStore) {
        let inner = store.read();
        for (hash, (root, position, arrival)) in store.index().iter().flat_map(|part| part.iter()) {
            assert!(!store.has_left(*arrival));
            assert_eq!(inner.frames[root].hashes[*position as usize], *hash);
        }
    }

    /// Both forms of the index answer as a plain model, whatever comes: frames
    /// that share transactions, come twice, come back after they left.
    #[test]
    fn a_split_index_and_a_whole_one_answer_as_a_model() {
        let mut x = 7u32;
        let mut below = |n: u32| {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (x >> 8) % n
        };
        let (whole, split) = (FrameStore::with_parts(5, 1), FrameStore::with_parts(5, 64));
        let all = of_ids(&(0..60).collect::<Vec<_>>()).2;
        // The held frames, oldest first, and the first of them to name each hash
        // while no other held frame had it.
        let mut held = VecDeque::<B256>::new();
        let mut filed = std::collections::HashMap::<B256, (B256, u32)>::new();
        for _ in 0..3_000 {
            let (start, count) = (below(50), 1 + below(10));
            let (root, bytes, hashes, senders) = of_ids(&(start..start + count).collect::<Vec<_>>());
            let insert = |store: &FrameStore| {
                store
                    .insert_located(root, bytes.clone(), hashes.clone(), senders.clone())
                    .map(|located| (located.places, located.arrival))
            };
            let answer = insert(&whole);
            assert_eq!(answer, insert(&split));
            assert_eq!(answer.is_none(), held.contains(&root));
            if let Some((places, _)) = answer {
                if held.len() == 5 {
                    let oldest = held.pop_front().unwrap();
                    filed.retain(|_, (root, _)| *root != oldest);
                }
                for (at, hash) in hashes.iter().enumerate() {
                    let place = *filed.entry(*hash).or_insert((root, at as u32));
                    assert_eq!(places[at], Some(place));
                }
                held.push_back(root);
            }
            let located: Vec<_> = all.iter().map(|hash| filed.get(hash).copied()).collect();
            for store in [&whole, &split] {
                assert_eq!(store.locate_all(&all), located);
                for (hash, sender) in all.iter().zip(store.senders_of_all(&all, 1)) {
                    let own = Address::from_slice(&hash[12..]);
                    assert_eq!(sender, filed.contains_key(hash).then_some(own));
                }
            }
        }
        assert_index_is_of_held_frames(&split);
    }

    /// A frame has been counted as left, its transactions are still in the
    /// index: one of them that comes with a new frame is filed there, and
    /// stays there once the old entries are taken out.
    #[test]
    fn a_transaction_of_a_frame_just_leaving_is_filed_under_the_new_one() {
        let store = FrameStore::with_parts(4, 64);
        let (old, bytes, hashes, senders) = of_ids(&[1, 2]);
        assert!(store.insert_with_senders(old, bytes, hashes.clone(), senders));
        {
            let mut inner = store.lock();
            inner.order.pop_front();
            inner.unbuilt.pop_front();
            inner.frames.remove(&old);
            store.left.fetch_add(1, Ordering::Release);
        }
        let (new, bytes, both, senders) = of_ids(&[2, 3]);
        let places = store.insert_located(new, bytes, both.clone(), senders).unwrap().places;
        assert_eq!(places, vec![Some((new, 0)), Some((new, 1))]);
        assert_eq!(store.sender_of(&hashes[0]), None);
        store.unfile(&hashes, 0);
        assert_eq!(store.locate_all(&both), places);
        assert_index_is_of_held_frames(&store);
    }

    /// Many writers on a full store of a few frames, with transactions two
    /// writers name at once, and readers beside them: a hash is never
    /// answered with another transaction, and nothing stays filed under a
    /// frame that has left.
    #[test]
    fn a_hash_never_gives_another_transaction_while_frames_come_and_go() {
        for (parts, capacity) in [(1, 3), (64, 3), (64, 40), (2, 1)] {
            let store = FrameStore::with_parts(capacity, parts);
            let done = AtomicU64::new(0);
            let found = AtomicU64::new(0);
            const WRITERS: u32 = 8;
            const ROUNDS: u32 = 400;
            std::thread::scope(|scope| {
                for writer in 0..WRITERS {
                    let (store, done) = (&store, &done);
                    scope.spawn(move || {
                        for round in 0..ROUNDS {
                            // 20 of its own, 5 every writer names in this round, and the
                            // whole frame of the round before once more.
                            let own = |round: u32| {
                                let first = (writer * ROUNDS + round) * 100;
                                let shared = 100_000_000 + round * 100;
                                (first..first + 20).chain(shared..shared + 5).collect::<Vec<_>>()
                            };
                            for ids in [own(round), own(round.saturating_sub(1))] {
                                let (root, bytes, hashes, senders) = of_ids(&ids);
                                let of = hashes.clone();
                                if let Some(at) = store.insert_located(root, bytes, hashes, senders) {
                                    for (hash, place) in of.iter().zip(at.places) {
                                        let (root, position) = place.expect("filed");
                                        if let Some(frame) = store.get(&root) {
                                            assert_eq!(frame.hashes[position as usize], *hash);
                                        }
                                    }
                                }
                            }
                        }
                        done.fetch_add(1, Ordering::Release);
                    });
                }
                for reader in 0..4u32 {
                    let (store, done, found) = (&store, &done, &found);
                    scope.spawn(move || {
                        let mut round = reader;
                        while done.load(Ordering::Acquire) < u64::from(WRITERS) {
                            round += 1;
                            let mut asked = Vec::new();
                            for frame in store.unbuilt(capacity) {
                                asked.extend(frame.hashes.iter().copied());
                            }
                            let shared = 100_000_000 + round % ROUNDS * 100;
                            asked.extend(of_ids(&(shared..shared + 5).collect::<Vec<_>>()).2);
                            for (hash, place) in asked.iter().zip(store.locate_all(&asked)) {
                                let frame = place.and_then(|(root, at)| Some((store.get(&root)?, at)));
                                if let Some((frame, at)) = frame {
                                    assert_eq!(frame.hashes[at as usize], *hash);
                                    assert_eq!(frame.transactions[at as usize][..], hash[..]);
                                    found.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            for (hash, sender) in asked.iter().zip(store.senders_of_all(&asked, 1)) {
                                let own = Address::from_slice(&hash[12..]);
                                assert!(sender.is_none_or(|sender| sender == own));
                                assert!(store.sender_of(hash).is_none_or(|sender| sender == own));
                            }
                        }
                    });
                }
            });
            assert!(found.into_inner() > 0);
            assert_eq!(store.len(), capacity);
            assert_index_is_of_held_frames(&store);
        }
    }
}
