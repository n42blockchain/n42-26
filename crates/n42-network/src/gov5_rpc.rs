use alloy_primitives::B256;
use futures::prelude::*;
use libp2p::{PeerId, StreamProtocol, request_response};
use std::collections::HashMap;
use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

/// Gov5's reliable leader-to-peer block push protocol.
pub const GOV5_BLOCK_PUSH_PROTOCOL: &str = "/rpc/block_push/1/ssz_snappy";

/// Gov5's fetch-on-miss protocol for a single block hash.
pub const GOV5_BLOCK_BY_HASH_PROTOCOL: &str = "/rpc/block_by_hash/1/ssz_snappy";

/// Gov5's periodic chain-status handshake.
pub const GOV5_STATUS_PROTOCOL: &str = "/rpc/status/1/ssz_snappy";

/// Gov5's canonical-chain catch-up protocol.
pub const GOV5_BODIES_BY_RANGE_PROTOCOL: &str = "/rpc/bodies_by_range/1/ssz_snappy";

/// Gov5's one-way Rotor/leader-direct HotStuff stream.
pub const GOV5_HOTSTUFF_DIRECT_PROTOCOL: &str = "/rpc/hotstuff_direct/1";

/// Decoded bound for by-hash and push block chunks; the N42 sync standard
/// (W1) sets every block chunk to 64 MiB, the range chunk bound.
pub(crate) const MAX_GOV5_BLOCK_SIZE: usize = 64 * 1024 * 1024;
pub(crate) const MAX_SNAPPY_FRAME_SIZE: usize =
    MAX_GOV5_BLOCK_SIZE + (MAX_GOV5_BLOCK_SIZE / 6) + 1024;
const MAX_GOV5_HOTSTUFF_SIZE: usize = 16 * 1024;

/// Gov5's `maxRequestBlocks` / `rangeLimit`.
pub const MAX_GOV5_RANGE_BLOCKS: u64 = 1024;
/// Gov5 uses a dedicated 64 MiB decoded limit for block response chunks.
pub const MAX_GOV5_RANGE_BLOCK_SIZE: usize = 64 * 1024 * 1024;
pub(crate) const MAX_GOV5_RANGE_WIRE_SIZE: usize =
    MAX_GOV5_RANGE_BLOCK_SIZE + (MAX_GOV5_RANGE_BLOCK_SIZE / 6) + 1024;
/// Decoded-bytes budget for one whole bodies-by-range response. Each chunk is
/// bounded at 64 MiB and a response at 1024 chunks, so per-chunk limits alone
/// let a peer make one response materialize 64 GiB. Reuse the finalized-range
/// materialization cap so both catch-up paths hold the same amount in memory.
pub const MAX_GOV5_RANGE_RESPONSE_BYTES: usize =
    crate::finalized_range::MAX_MATERIALIZED_FINALIZED_RANGE_BYTES;
const GOV5_RANGE_REQUEST_SSZ_LEN: usize = 52;
/// Requests by hash that read the canonical store, and after it the block
/// journal, at the same time: in all, and of one listed peer or of all others
/// together. Each keeps a thread.
pub(crate) const BY_HASH_READS: usize = 16;
pub(crate) const PEER_BY_HASH_READS: usize = 4;
/// Reads by hash and of parts of ranges at the same time, whatever their size: in
/// all, of a listed peer and of all others together, so two are for listed peers
/// at any time. A read holds a block about four times, one of the journal five
/// times.
pub(crate) const STORE_READS: usize = 3;
const PEER_STORE_READS: usize = 2;
const OTHER_STORE_READS: usize = 1;
/// How long a listed peer's request waits for a place, its turn and room for its
/// answer, without a thread; then it is a miss. Peers wait 10 s for an answer.
const BY_HASH_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Bytes of blocks, as read, that the answers by hash and the ranges of a listed
/// peer may take in a second, and at once; those of all others together too.
const ANSWER_BYTES_PER_SECOND: f64 = (64 * MIB) as f64;
/// What a request by hash is told that finds no place, turn, room or bytes here.
pub const SERVER_BUSY: &str = "server busy";

/// Memory that an answer of `bytes` takes while it is encoded: the body and its
/// encoded copy, longer by eight bytes for each 64 KiB and by the encoder's
/// 11 KiB, rounded up. Afterwards the copy alone.
const fn answer_bytes(bytes: usize) -> usize {
    2 * bytes + bytes / 1024 + 32 * 1024
}

/// Bytes of blocks after which a range answer ends, the default of
/// `bodies_by_range/2`; its first [`RANGE_WHOLE_BLOCKS`] go out whatever their
/// size. The reader stops there too.
const RANGE_ANSWER_BYTES: u64 = crate::sync_v11::RANGE_V2_DEFAULT_BYTES;
/// Two, because an asker may take a block as final only by the certificate in a
/// later block of the same answer, or start at the block it has: an answer of
/// one block would not move it on. In `/2` the bytes the asker names bound the
/// second one too.
const RANGE_WHOLE_BLOCKS: u64 = 2;
/// Bytes of blocks after which a part of a range answer ends, with the block that
/// brings it there. So a turn is short, and reads by hash pass between parts.
const RANGE_PART_BYTES: u64 = 8 * 1024 * 1024;
/// Room for one part of a range answer on its way: blocks read together, at most
/// [`RANGE_ANSWER_BYTES`] or a single one, in frames, and the encoder's reserve
/// for each. Two blocks of the largest size go out as two parts, one after the
/// other.
const RANGE_PART_ROOM: usize = MAX_GOV5_RANGE_BLOCK_SIZE
    + MAX_GOV5_RANGE_BLOCK_SIZE / 1024
    + GOV5_RANGE_BATCH_BLOCKS as usize * 12 * 1024;
/// Listed peers beside this node that have a whole share of their own.
const RANGE_LISTED_PEERS: usize = 6;
/// How long a listed peer's range waits for room: as long as its stream lasts.
const RANGE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// What each may still read at [`ANSWER_BYTES_PER_SECOND`], and since when that
/// stands. It goes below zero by what was read beyond it, so that one block of
/// any size passes; then nothing is read until it is above zero again.
#[derive(Debug, Default)]
struct AnswerRate(std::sync::Mutex<HashMap<Option<PeerId>, (f64, Instant)>>);

impl AnswerRate {
    /// Takes `bytes` that `whose` answer has read, or has in hand.
    fn note(&self, whose: Option<PeerId>, bytes: usize) {
        let _ = self.take(whose, bytes, true);
    }

    /// Takes `bytes` if some are left, or in any case if they are `read`. Else
    /// how long there are none.
    fn take(&self, whose: Option<PeerId>, bytes: usize, read: bool) -> Result<(), Duration> {
        let now = Instant::now();
        let rate = ANSWER_BYTES_PER_SECOND;
        let filled = |(left, at): &(f64, Instant)| {
            (left + now.saturating_duration_since(*at).as_secs_f64() * rate).min(rate)
        };
        let mut of = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // One that is full again is as one that never asked.
        of.retain(|_, held| filled(held) < rate);
        let left = of.get(&whose).map_or(rate, filled);
        if left <= 0.0 && !read {
            return Err(Duration::from_secs_f64(-left / rate) + Duration::from_millis(1));
        }
        of.insert(whose, (left - bytes as f64, now));
        Ok(())
    }

    /// Takes `bytes` as soon as some are left. `false`, at once, when that is
    /// not before `until`.
    async fn wait(&self, whose: Option<PeerId>, bytes: usize, until: Instant) -> bool {
        while let Err(none_for) = self.take(whose, bytes, false) {
            let again = Instant::now() + none_for;
            if again > until {
                metrics::counter!("n42_gov5_answer_rate_refused_total").increment(1);
                return false;
            }
            tokio::time::sleep_until(again).await;
        }
        true
    }
}

/// Something counted, in all and of each that has or waits for a part: of a
/// listed peer, or of all others together (`None`).
#[derive(Debug)]
struct Shares {
    all: Arc<Semaphore>,
    listed: usize,
    others: usize,
    /// All others wait for their part too.
    others_wait: bool,
    of: std::sync::Mutex<HashMap<Option<PeerId>, Arc<Semaphore>>>,
}

/// A part of the peer's share and of all; given back when dropped.
type Share = (OwnedSemaphorePermit, OwnedSemaphorePermit);

impl Shares {
    fn new(all: usize, listed: usize, others: usize) -> Self {
        Self {
            all: Arc::new(Semaphore::new(all)),
            listed,
            others,
            others_wait: false,
            of: Default::default(),
        }
    }

    fn reads() -> Self {
        Self::new(BY_HASH_READS, PEER_BY_HASH_READS, PEER_BY_HASH_READS)
    }

    fn store_reads() -> Self {
        Self {
            others_wait: true,
            ..Self::new(STORE_READS, PEER_STORE_READS, OTHER_STORE_READS)
        }
    }

    /// The bytes of the answers by hash on their way. A listed peer has room for
    /// two of the `largest`, all others together for one. The total is the
    /// others' share and those of three listed peers: when two of seven members
    /// read slowly, a whole share is left.
    fn answers(largest: usize) -> Self {
        Self::new(7 * largest, 2 * largest, largest)
    }

    /// The bytes of the parts of range answers. A listed peer has room for two
    /// parts, all others together too, and the total holds every share whole: no
    /// one waits for room that another peer holds.
    fn ranges() -> Self {
        let share = 2 * RANGE_PART_ROOM;
        Self {
            others_wait: true,
            ..Self::new((RANGE_LISTED_PEERS + 1) * share, share, share)
        }
    }

    /// The share of a listed peer, or of all others together.
    fn own(&self, whose: Option<PeerId>) -> Arc<Semaphore> {
        let mut of = self.of.lock().unwrap_or_else(|e| e.into_inner());
        of.retain(|_, share| Arc::strong_count(share) > 1);
        let share = whose.map_or(self.others, |_| self.listed);
        let of = of.entry(whose);
        Arc::clone(of.or_insert_with(|| Arc::new(Semaphore::new(share))))
    }

    /// A part at once, or none.
    fn try_take(&self, whose: Option<PeerId>, count: usize) -> Option<Share> {
        let count = u32::try_from(count).ok()?;
        Some((
            self.own(whose).try_acquire_many_owned(count).ok()?,
            Arc::clone(&self.all).try_acquire_many_owned(count).ok()?,
        ))
    }

    /// A listed peer (`whose`) waits for its part until `until`; any other does
    /// if `others_wait`, else it has it at once or not at all.
    async fn take(&self, whose: Option<PeerId>, count: usize, until: Instant) -> Option<Share> {
        // Codec unit tests drive the future without a runtime.
        let waits = whose.is_some() || self.others_wait;
        if !waits || tokio::runtime::Handle::try_current().is_err() {
            return self.try_take(whose, count);
        }
        let count = u32::try_from(count).ok()?;
        let (own, all) = (self.own(whose), Arc::clone(&self.all));
        let wait = async {
            Some((
                own.acquire_many_owned(count).await.ok()?,
                all.acquire_many_owned(count).await.ok()?,
            ))
        };
        tokio::time::timeout_at(until, wait).await.ok()?
    }
}

type Gov5BestBlockNumber = dyn Fn() -> Result<u64, String> + Send + Sync;
type Gov5BlockRlpByHash = dyn Fn(B256) -> Result<Option<Vec<u8>>, String> + Send + Sync;
type Gov5KeptBody = dyn Fn(Option<PeerId>, B256) -> Option<Arc<Vec<u8>>> + Send + Sync;
type Gov5HeldBody = dyn Fn(B256) -> Option<Arc<Vec<u8>>> + Send + Sync;
type Gov5BlockRlpByNumber = dyn Fn(u64) -> Result<Option<Vec<u8>>, String> + Send + Sync;
/// Hands over blocks in order until it is told to stop or one is missing.
type Gov5RangeReader = dyn Fn(std::ops::RangeInclusive<u64>, &mut dyn FnMut(Vec<u8>) -> bool) -> Result<(), String>
    + Send
    + Sync;
type Gov5BlockRlpsByRange =
    dyn Fn(std::ops::RangeInclusive<u64>) -> Result<Vec<Vec<u8>>, String> + Send + Sync;
type Gov5CanonicalNumberOf = dyn Fn(B256) -> Result<Option<u64>, String> + Send + Sync;

/// The committed tip a serving node reports through
/// [`Gov5CanonicalBlockReader::note_committed`], and the highest committed
/// block already seen canonical in storage.
#[derive(Debug, Default)]
struct Gov5CommittedTip {
    latest: Option<B256>,
    confirmed: Option<(u64, B256)>,
}
/// Blocks read, validated and encoded per blocking batch. One batch is one consistent storage
/// view on the node side, so the view never spans socket writes.
pub(crate) const GOV5_RANGE_BATCH_BLOCKS: u64 = 32;

/// A persistent canonical-chain reader installed by the node layer.
///
/// Keeping this as a narrow callback boundary avoids making the transport
/// crate depend on Reth's concrete provider type. Implementations must read
/// canonical storage by number; the recent in-memory Gov5 body cache is not a
/// valid source for this protocol.
#[derive(Clone)]
pub struct Gov5CanonicalBlockReader {
    best_block_number: Arc<Gov5BestBlockNumber>,
    block_rlp_by_hash: Option<Arc<Gov5BlockRlpByHash>>,
    /// Bodies held apart from the canonical chain, for by-hash replies only.
    kept_body: Option<Arc<Gov5KeptBody>>,
    held_body: Option<Arc<Gov5HeldBody>>,
    by_hash_reads: Arc<Shares>,
    store_reads: Arc<Shares>,
    answer_rate: Arc<AnswerRate>,
    block_rlp_by_number: Arc<Gov5BlockRlpByNumber>,
    /// Contiguous blocks from the start of the range up to the first missing
    /// one, all read from one consistent view.
    range_reader: Arc<Gov5RangeReader>,
    range_room: Arc<Shares>,
    /// The listed peer whose share the range answers of this copy count in.
    range_for: Option<Box<PeerId>>,
    /// What the answer took from its peer's quota.
    range_charge: Option<Arc<crate::service::RangeCharge>>,
    range_bytes: u64,
    part_bytes: u64,
    /// Exact header encodings (the first item of the block wire form) for a
    /// range, stopping at the first missing one. When unset, headers are cut
    /// out of the block RLPs.
    header_rlps_by_range: Option<Arc<Gov5BlockRlpsByRange>>,
    /// The canonical number of a block hash (`None` when the hash is not
    /// canonical). When set, [`Self::committed_head`] follows the committed
    /// tip instead of the storage head.
    canonical_number_of: Option<Arc<Gov5CanonicalNumberOf>>,
    committed: Arc<std::sync::Mutex<Gov5CommittedTip>>,
}

impl fmt::Debug for Gov5CanonicalBlockReader {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Gov5CanonicalBlockReader")
            .finish_non_exhaustive()
    }
}

impl Gov5CanonicalBlockReader {
    pub fn new<B, R>(best_block_number: B, block_rlp_by_number: R) -> Self
    where
        B: Fn() -> Result<u64, String> + Send + Sync + 'static,
        R: Fn(u64) -> Result<Option<Vec<u8>>, String> + Send + Sync + 'static,
    {
        let block_rlp_by_number: Arc<Gov5BlockRlpByNumber> = Arc::new(block_rlp_by_number);
        let per_block = Arc::clone(&block_rlp_by_number);
        Self {
            best_block_number: Arc::new(best_block_number),
            block_rlp_by_hash: None,
            kept_body: None,
            held_body: None,
            by_hash_reads: Arc::new(Shares::reads()),
            store_reads: Arc::new(Shares::store_reads()),
            answer_rate: Arc::default(),
            block_rlp_by_number,
            header_rlps_by_range: None,
            canonical_number_of: None,
            committed: Arc::default(),
            range_room: Arc::new(Shares::ranges()),
            range_for: None,
            range_charge: None,
            range_bytes: RANGE_ANSWER_BYTES,
            part_bytes: RANGE_PART_BYTES,
            range_reader: Arc::new(move |numbers, take| {
                for number in numbers {
                    let Some(rlp) = per_block(number)? else { break };
                    if !take(rlp) {
                        break;
                    }
                }
                Ok(())
            }),
        }
    }

    /// A reader whose primary source serves whole ranges from one consistent
    /// view, handing over block by block until it is told to stop or one is
    /// missing; single-block reads go through the same source.
    pub fn new_ranged<B, R>(best_block_number: B, range_reader: R) -> Self
    where
        B: Fn() -> Result<u64, String> + Send + Sync + 'static,
        R: Fn(std::ops::RangeInclusive<u64>, &mut dyn FnMut(Vec<u8>) -> bool) -> Result<(), String>
            + Send
            + Sync
            + 'static,
    {
        let range_reader: Arc<Gov5RangeReader> = Arc::new(range_reader);
        let per_range = Arc::clone(&range_reader);
        Self {
            best_block_number: Arc::new(best_block_number),
            block_rlp_by_hash: None,
            kept_body: None,
            held_body: None,
            by_hash_reads: Arc::new(Shares::reads()),
            store_reads: Arc::new(Shares::store_reads()),
            answer_rate: Arc::default(),
            block_rlp_by_number: Arc::new(move |number| {
                let mut block = None;
                per_range(number..=number, &mut |rlp| {
                    block = Some(rlp);
                    false
                })?;
                Ok(block)
            }),
            range_reader,
            range_room: Arc::new(Shares::ranges()),
            range_for: None,
            range_charge: None,
            range_bytes: RANGE_ANSWER_BYTES,
            part_bytes: RANGE_PART_BYTES,
            header_rlps_by_range: None,
            canonical_number_of: None,
            committed: Arc::default(),
        }
    }

    /// Installs a header-only source used by `HEADERS_ONLY` range replies and
    /// by `commit_qc/1`, so they do not read whole bodies. It must serve the
    /// same canonical chain as the block source, in the exact wire encoding.
    pub fn with_header_reader<R>(mut self, reader: R) -> Self
    where
        R: Fn(std::ops::RangeInclusive<u64>) -> Result<Vec<Vec<u8>>, String>
            + Send
            + Sync
            + 'static,
    {
        self.header_rlps_by_range = Some(Arc::new(reader));
        self
    }

    /// Canonical header encodings for `numbers`, in order, stopping at the
    /// first missing one.
    pub fn header_rlps_by_range(
        &self,
        numbers: std::ops::RangeInclusive<u64>,
    ) -> Result<Vec<Vec<u8>>, String> {
        if let Some(reader) = &self.header_rlps_by_range {
            return reader(numbers);
        }
        let (mut headers, mut whole) = (Vec::new(), true);
        (self.range_reader)(numbers, &mut |block| {
            match crate::sync_v11::header_rlp_of_block(&block) {
                Some(header) => headers.push(header.to_vec()),
                None => whole = false,
            }
            whole
        })?;
        whole
            .then_some(headers)
            .ok_or_else(|| "stored block has no decodable header".to_owned())
    }

    /// Bounds every served range by the committed tip instead of the storage
    /// head. The storage head can be an uncommitted block (a leader builds
    /// on its locked, prepare-certified block), so a participant installs
    /// this; `canonical_number_of` returns a hash's number only when that
    /// block is canonical. Until a committed block has been reported with
    /// [`Self::note_committed`] and seen canonical, nothing is served.
    pub fn with_committed_resolver<R>(mut self, canonical_number_of: R) -> Self
    where
        R: Fn(B256) -> Result<Option<u64>, String> + Send + Sync + 'static,
    {
        self.canonical_number_of = Some(Arc::new(canonical_number_of));
        self
    }

    /// The consensus layer committed `hash`. Shared by every clone.
    pub fn note_committed(&self, hash: B256) {
        self.committed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .latest = Some(hash);
    }

    /// The highest block this node may serve as committed: the reported
    /// committed tip once it is canonical in storage, else the last committed
    /// block that was (re-checked to still be canonical). It never runs ahead
    /// of a committed block and never moves down. Without a resolver (an
    /// observer, whose forkchoice only follows verified Decides) it is the
    /// storage head.
    pub fn committed_head(&self) -> Result<u64, String> {
        let Some(resolve) = &self.canonical_number_of else {
            return self.best_block_number();
        };
        let (latest, confirmed) = {
            let tip = self
                .committed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (tip.latest, tip.confirmed)
        };
        if let Some(hash) = latest
            && let Some(number) = resolve(hash)?
            && confirmed.is_none_or(|(held, _)| number >= held)
        {
            self.committed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .confirmed = Some((number, hash));
            return Ok(number);
        }
        if let Some((number, hash)) = confirmed
            && resolve(hash)? == Some(number)
        {
            return Ok(number);
        }
        Err("no committed block is canonical yet".to_owned())
    }

    pub fn with_hash_reader<R>(mut self, reader: R) -> Self
    where
        R: Fn(B256) -> Result<Option<Vec<u8>>, String> + Send + Sync + 'static,
    {
        self.block_rlp_by_hash = Some(Arc::new(reader));
        self
    }

    pub fn block_rlp_by_hash(&self, hash: B256) -> Result<Option<Vec<u8>>, String> {
        let Some(reader) = &self.block_rlp_by_hash else { return Ok(None) };
        let Some(rlp) = reader(hash)? else { return Ok(None) };
        // No peer takes a larger one.
        if rlp.len() > MAX_GOV5_BLOCK_SIZE { return Ok(None) }
        // Either header layout: gov5's native one or Profile 1's (PR 8).
        let block = crate::gov5_block::decode_wire_block_rlp(&rlp).map_err(|e| e.to_string())?;
        if block.block_hash != hash { return Err("stored block differs from requested hash".into()) }
        Ok(Some(rlp))
    }

    /// Installs the source asked by hash after the canonical chain. It
    /// returns bodies checked against the hash asked for, and is told the listed
    /// peer that asks, `None` for any other.
    pub fn with_kept_body<R>(mut self, reader: R) -> Self
    where
        R: Fn(Option<PeerId>, B256) -> Option<Arc<Vec<u8>>> + Send + Sync + 'static,
    {
        self.kept_body = Some(Arc::new(reader));
        self
    }

    /// Installs the bodies that are in memory. They are asked for first, on the
    /// network's task, and take neither a place nor a turn; the source must not
    /// wait, and returns bodies checked against the hash.
    pub fn with_held_body<R>(mut self, held: R) -> Self
    where
        R: Fn(B256) -> Option<Arc<Vec<u8>>> + Send + Sync + 'static,
    {
        self.held_body = Some(Arc::new(held));
        self
    }

    fn held_body(&self, hash: B256) -> Option<Arc<Vec<u8>>> {
        let held = self.held_body.as_ref().and_then(|held| held(hash));
        held.filter(|rlp| rlp.len() <= MAX_GOV5_BLOCK_SIZE)
    }

    /// The body that answers `whose` request for `hash`: the canonical block,
    /// else the one kept apart.
    pub fn block_rlp_for(&self, whose: Option<PeerId>, hash: B256) -> Result<Option<Arc<Vec<u8>>>, String> {
        if let Some(rlp) = self.block_rlp_by_hash(hash)? {
            return Ok(Some(Arc::new(rlp)));
        }
        let kept = self.kept_body.as_ref().and_then(|kept| kept(whose, hash));
        Ok(kept.filter(|rlp| rlp.len() <= MAX_GOV5_BLOCK_SIZE))
    }

    pub fn best_block_number(&self) -> Result<u64, String> {
        (self.best_block_number)()
    }

    pub fn block_rlp_by_number(&self, number: u64) -> Result<Option<Vec<u8>>, String> {
        (self.block_rlp_by_number)(number)
    }

    /// Canonical blocks for `numbers`, in order, stopping at the first block
    /// that is not (yet) persisted, at `limit` bytes and with the one that brings
    /// a part to its own bytes; the first one is read whatever its size.
    pub(crate) fn block_rlps_by_range(
        &self,
        numbers: std::ops::RangeInclusive<u64>,
        limit: u64,
    ) -> Result<(Vec<Vec<u8>>, PartEnd), String> {
        let (mut rlps, mut bytes, mut end) = (Vec::new(), 0u64, PartEnd::Blocks);
        let whose = self.range_for.as_deref().copied();
        (self.range_reader)(numbers, &mut |rlp| {
            self.answer_rate.note(whose, rlp.len());
            let with = bytes.saturating_add(rlp.len() as u64);
            if with >= limit {
                end = PartEnd::Answer;
            } else if with >= self.part_bytes {
                end = PartEnd::Part;
            }
            if rlps.is_empty() || with <= limit {
                bytes = with;
                rlps.push(rlp);
            }
            end == PartEnd::Blocks
        })?;
        Ok((rlps, end))
    }

    /// This reader, its range answers counted in the share of `whose`.
    pub fn answering(mut self, whose: Option<PeerId>) -> Self {
        self.range_for = whose.map(Box::new);
        self
    }

    /// This reader for one range answer that counts in `charge`, which lasts
    /// until the answer and its reads have dropped every copy of the reader.
    pub(crate) fn charged(mut self, charge: crate::service::RangeCharge) -> Self {
        self.range_charge = Some(Arc::new(charge));
        self
    }

    /// Counts the blocks of the answer up to a part that is ready.
    pub(crate) fn note_sent(&self, sent: &RangeSent) {
        if let Some(charge) = &self.range_charge {
            charge.note_sent(sent.blocks);
        }
    }

    /// Room for the next part of a range answer that has sent `sent`, and a turn
    /// to read it, once its bytes a second allow one. A listed peer waits as long
    /// as its stream lasts. Any other waits 5 s; for the bytes and the room after
    /// the first two blocks it does not wait.
    pub(crate) async fn room_for_part(&self, sent: &RangeSent) -> Option<PartRoom> {
        let whose = self.range_for.as_deref().copied();
        let wait = whose.map_or(BY_HASH_WAIT, |_| RANGE_WAIT);
        let waits = whose.is_some() || sent.blocks < RANGE_WHOLE_BLOCKS;
        let until = Instant::now() + if waits { wait } else { Default::default() };
        if !self.answer_rate.wait(whose, 0, until).await {
            return None;
        }
        let bytes = self.range_room.take(whose, RANGE_PART_ROOM, until);
        let bytes = bytes.await?;
        let turn = self.store_reads.take(whose, 1, Instant::now() + wait);
        let turn = Some(turn.await?);
        Some(PartRoom { bytes, turn })
    }

    /// What the next part may read after `sent`; `asked` are the bytes the
    /// asker named.
    pub(crate) fn part_limit(&self, sent: &RangeSent, asked: u64) -> u64 {
        self.range_bytes.min(asked).saturating_sub(sent.bytes)
    }

    /// Whether a block of `len` bytes still goes into the answer.
    pub(crate) fn admits(&self, sent: &RangeSent, len: usize, asked: u64) -> bool {
        let bytes = sent.bytes.saturating_add(len as u64);
        let whole = sent.blocks < RANGE_WHOLE_BLOCKS;
        sent.blocks == 0 || (bytes <= asked && (whole || bytes <= self.range_bytes))
    }

    /// Whether an answer ends where its bytes ended a part.
    pub(crate) fn ends_cut(&self, sent: &RangeSent, asked: u64) -> bool {
        sent.blocks >= RANGE_WHOLE_BLOCKS || sent.bytes >= asked
    }

    #[cfg(test)]
    pub(crate) fn with_range_bytes(mut self, bytes: u64) -> Self {
        self.range_bytes = bytes;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_part_bytes(mut self, bytes: u64) -> Self {
        self.part_bytes = bytes;
        self
    }
}

/// What ended the read of a part.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PartEnd {
    /// The last block asked for, or one that is not here.
    Blocks,
    /// The bytes of a part; the answer goes on with the next one.
    Part,
    /// The bytes left of the answer.
    Answer,
}

/// What a range answer has sent, or has ready to be written.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RangeSent {
    pub(crate) blocks: u64,
    pub(crate) bytes: u64,
    /// The hash the next block must link to.
    pub(crate) last_hash: Option<B256>,
}

impl RangeSent {
    pub(crate) fn add(&mut self, bytes: usize, hash: B256) {
        self.blocks += 1;
        self.bytes = self.bytes.saturating_add(bytes as u64);
        self.last_hash = Some(hash);
    }
}

/// Room of one part of a range answer and its turn to be read. Both go with the
/// read, so they are held until that ends, also when the stream is gone before.
pub(crate) struct PartRoom {
    bytes: Share,
    turn: Option<Share>,
}

impl PartRoom {
    /// The part is read and encoded: gives back its turn, and all room but the
    /// bytes that `frames` hold.
    pub(crate) fn keep(&mut self, frames: &[Vec<u8>]) {
        self.turn = None;
        let held: usize = frames.iter().map(Vec::capacity).sum();
        let done = self.bytes.0.num_permits().saturating_sub(held);
        drop((self.bytes.0.split(done), self.bytes.1.split(done)));
    }
}

/// One served batch: wire frames ready to write, what the answer has sent with
/// it, and whether serving stops after it.
struct Gov5RangeBatch {
    frames: Vec<Vec<u8>>,
    sent: RangeSent,
    stop: bool,
}

/// Read, validate and encode one batch of the requested range. Runs on a
/// blocking thread when a Tokio runtime is present so the storage reads, the
/// RLP decode and the Snappy framing stay off the swarm task.
fn build_gov5_range_batch(
    reader: &Gov5CanonicalBlockReader,
    numbers: std::ops::RangeInclusive<u64>,
    fork_digest: [u8; 4],
    mut sent: RangeSent,
) -> io::Result<Gov5RangeBatch> {
    let start = *numbers.start();
    let expected = numbers
        .end()
        .checked_sub(start)
        .and_then(|span| span.checked_add(1))
        .unwrap_or(0) as usize;
    let mut frames = Vec::new();
    // N42 sync standard (W2): once a block has been served (in this batch
    // or an earlier one), an early stop closes the stream cleanly; an error
    // chunk is only written before the first block.
    let error_unless_served = |frames: &mut Vec<Vec<u8>>, sent: &RangeSent, message: &str| {
        if sent.blocks == 0 {
            frames.push(encode_range_error(2, message)?);
        }
        io::Result::Ok(())
    };
    let limit = reader.part_limit(&sent, u64::MAX);
    let (rlps, end) = match reader.block_rlps_by_range(numbers, limit) {
        Ok(read) => read,
        Err(error) => {
            error_unless_served(&mut frames, &sent, &error)?;
            return Ok(Gov5RangeBatch {
                frames,
                sent,
                stop: true,
            });
        }
    };
    let short = rlps.len() < expected;
    let mut stop = false;
    for (offset, rlp) in rlps.into_iter().take(expected).enumerate() {
        let number = start + offset as u64;
        if rlp.len() > MAX_GOV5_RANGE_BLOCK_SIZE {
            error_unless_served(&mut frames, &sent, "block exceeds 64 MiB chunk limit")?;
            stop = true;
            break;
        }
        // Either header layout: gov5's native one or Profile 1's (PR 8).
        let (found, parent, hash) = match crate::gov5_block::decode_wire_block_rlp(&rlp) {
            Ok(block) => (
                block.header.number,
                block.header.parent_hash,
                block.block_hash,
            ),
            Err(error) => {
                error_unless_served(
                    &mut frames,
                    &sent,
                    &format!("invalid canonical block: {error}"),
                )?;
                stop = true;
                break;
            }
        };
        if found != number {
            error_unless_served(&mut frames, &sent, "canonical block number mismatch")?;
            stop = true;
            break;
        }
        // Match gov5: a broken by-number canonical sequence is truncated at the
        // linked prefix rather than poisoning the requester with a disjoint
        // block. A block over the bytes of an answer ends it as cleanly.
        if sent.last_hash.is_some_and(|previous| parent != previous)
            || !reader.admits(&sent, rlp.len(), u64::MAX)
        {
            stop = true;
            break;
        }
        let (head, body) = chunked_block(&rlp, fork_digest)?;
        frames.extend([head, body]);
        sent.add(rlp.len(), hash);
    }
    if !stop && end == PartEnd::Answer {
        stop = reader.ends_cut(&sent, u64::MAX);
    } else if !stop && short && end == PartEnd::Blocks {
        error_unless_served(&mut frames, &sent, "block not found")?;
        stop = true;
    }
    Ok(Gov5RangeBatch { frames, sent, stop })
}

fn gov5_range_batch(start: u64, end: u64) -> std::ops::RangeInclusive<u64> {
    start..=end.min(start.saturating_add(GOV5_RANGE_BATCH_BLOCKS - 1))
}

/// Gov5's SSZ `{StartBlockNumber: H256, Count: uint64, Step: uint64}` request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gov5BodiesByRangeRequest {
    pub start: u64,
    pub count: u64,
    pub step: u64,
}

impl Gov5BodiesByRangeRequest {
    pub fn validate(self) -> io::Result<()> {
        if self.count == 0 || self.count > MAX_GOV5_RANGE_BLOCKS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Gov5 bodies-by-range count must be in 1..=1024",
            ));
        }
        if self.step == 0 || self.step > MAX_GOV5_RANGE_BLOCKS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Gov5 bodies-by-range step must be in 1..=1024",
            ));
        }
        let span = self.step.checked_mul(self.count - 1).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Gov5 bodies-by-range step*count overflows u64",
            )
        })?;
        if span > MAX_GOV5_RANGE_BLOCKS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Gov5 bodies-by-range span exceeds 1024 blocks",
            ));
        }
        self.start.checked_add(span).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Gov5 bodies-by-range end block overflows u64",
            )
        })?;
        Ok(())
    }

    fn to_ssz(self) -> [u8; GOV5_RANGE_REQUEST_SSZ_LEN] {
        let mut encoded = [0u8; GOV5_RANGE_REQUEST_SSZ_LEN];
        encoded[..4].copy_from_slice(&20u32.to_le_bytes());
        encoded[4..12].copy_from_slice(&self.count.to_le_bytes());
        encoded[12..20].copy_from_slice(&self.step.to_le_bytes());
        // H256 is four uint64 words in SSZ. For a u64 block number only the
        // low word is non-zero; its SSZ representation is little-endian.
        encoded[44..52].copy_from_slice(&self.start.to_le_bytes());
        encoded
    }

    fn from_ssz(encoded: &[u8]) -> io::Result<Self> {
        if encoded.len() != GOV5_RANGE_REQUEST_SSZ_LEN
            || encoded[..4] != 20u32.to_le_bytes()
            || encoded[20..44].iter().any(|byte| *byte != 0)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Gov5 bodies-by-range SSZ layout",
            ));
        }
        Ok(Self {
            start: u64::from_le_bytes(encoded[44..52].try_into().unwrap()),
            count: u64::from_le_bytes(encoded[4..12].try_into().unwrap()),
            step: u64::from_le_bytes(encoded[12..20].try_into().unwrap()),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Gov5RangeBlockChunk {
    pub fork_digest: [u8; 4],
    pub rlp: Vec<u8>,
}

/// A range reply read from the wire or streamed from persistent storage.
#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // one for each range answer, moved a few times
pub enum Gov5BodiesByRangeResponse {
    Blocks(Vec<Gov5RangeBlockChunk>),
    Error {
        code: u8,
        message: String,
    },
    Stream {
        request: Gov5BodiesByRangeRequest,
        fork_digest: [u8; 4],
        reader: Gov5CanonicalBlockReader,
    },
}

impl fmt::Debug for Gov5BodiesByRangeResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blocks(blocks) => formatter.debug_tuple("Blocks").field(blocks).finish(),
            Self::Error { code, message } => formatter
                .debug_struct("Error")
                .field("code", code)
                .field("message", message)
                .finish(),
            Self::Stream {
                request,
                fork_digest,
                ..
            } => formatter
                .debug_struct("Stream")
                .field("request", request)
                .field("fork_digest", fork_digest)
                .finish_non_exhaustive(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Gov5HotstuffDirectRequest {
    /// Exact raw-Snappy canonical Gov5 consensus gossip payload.
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct Gov5HotstuffDirectResponse;

#[derive(Clone, Debug, Default)]
pub struct Gov5HotstuffDirectCodec;

impl request_response::Codec for Gov5HotstuffDirectCodec {
    type Protocol = StreamProtocol;
    type Request = Gov5HotstuffDirectRequest;
    type Response = Gov5HotstuffDirectResponse;

    async fn read_request<T>(&mut self, _: &StreamProtocol, io: &mut T) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        Ok(Gov5HotstuffDirectRequest {
            data: read_bounded(io, MAX_GOV5_HOTSTUFF_SIZE).await?,
        })
    }

    async fn read_response<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        let response = read_bounded(io, 0).await?;
        if !response.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Gov5 HotStuff direct response is not empty",
            ));
        }
        Ok(Gov5HotstuffDirectResponse)
    }

    async fn write_request<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
        request: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        if request.data.len() > MAX_GOV5_HOTSTUFF_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Gov5 HotStuff direct request exceeds size limit",
            ));
        }
        io.write_all(&request.data).await?;
        io.close().await
    }

    async fn write_response<T>(
        &mut self,
        _: &StreamProtocol,
        io: &mut T,
        _: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.close().await
    }
}

#[derive(Clone, Debug)]
pub struct Gov5BlockPushRequest {
    pub rlp: Vec<u8>,
    pub fork_digest: [u8; 4],
}

#[derive(Clone, Debug, Default)]
pub struct Gov5BlockPushResponse;

#[derive(Clone, Debug)]
pub struct Gov5BlockByHashRequest {
    pub block_hash: B256,
}

#[derive(Clone, Debug, Default)]
pub struct Gov5BlockByHashResponse {
    pub rlp: Arc<Vec<u8>>,
    pub fork_digest: [u8; 4],
    /// The listed peer that is answered, `None` for any other. This and the
    /// next are never serialized on the wire.
    pub whose: Option<PeerId>,
    /// Where the block is read when `rlp` is empty, and its bytes are counted.
    pub fallback: Option<(Gov5CanonicalBlockReader, B256)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gov5Status {
    pub genesis_hash: B256,
    pub current_height: u64,
}

async fn read_bounded<T: AsyncRead + Unpin>(io: &mut T, max: usize) -> io::Result<Vec<u8>> {
    let mut encoded = Vec::new();
    io.take((max + 1) as u64).read_to_end(&mut encoded).await?;
    if encoded.len() > max {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gov5 RPC response exceeds encoded size limit",
        ));
    }
    Ok(encoded)
}

pub(crate) fn decode_uvarint(input: &[u8]) -> io::Result<(usize, usize)> {
    let mut value = 0u64;
    for (index, byte) in input.iter().copied().take(10).enumerate() {
        if index == 9 && byte > 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gov5 RPC length varint overflows u64",
            ));
        }
        value |= u64::from(byte & 0x7f) << (index * 7);
        if byte & 0x80 == 0 {
            let value = usize::try_from(value).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "gov5 RPC length exceeds usize")
            })?;
            return Ok((value, index + 1));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid gov5 RPC length varint",
    ))
}

pub(crate) fn encode_uvarint(mut value: usize, output: &mut Vec<u8>) {
    while value >= 0x80 {
        output.push((value as u8) | 0x80);
        value >>= 7;
    }
    output.push(value as u8);
}

fn encode_status_ssz(status: Gov5Status) -> [u8; 72] {
    let mut encoded = [0u8; 72];
    encoded[..4].copy_from_slice(&8u32.to_le_bytes());
    encoded[4..8].copy_from_slice(&40u32.to_le_bytes());
    for (source, target) in status
        .genesis_hash
        .as_slice()
        .as_chunks::<8>()
        .0
        .iter()
        .zip(encoded[8..40].as_chunks_mut::<8>().0)
    {
        target.copy_from_slice(&u64::from_be_bytes(*source).to_le_bytes());
    }
    encoded[64..72].copy_from_slice(&status.current_height.to_le_bytes());
    encoded
}

fn decode_status_ssz(encoded: &[u8]) -> io::Result<Gov5Status> {
    if encoded.len() != 72
        || encoded[..4] != 8u32.to_le_bytes()
        || encoded[4..8] != 40u32.to_le_bytes()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid gov5 Status SSZ layout",
        ));
    }
    let mut genesis_hash = [0u8; 32];
    for (source, target) in encoded[8..40]
        .as_chunks::<8>()
        .0
        .iter()
        .zip(genesis_hash.as_chunks_mut::<8>().0)
    {
        target.copy_from_slice(&u64::from_le_bytes(*source).to_be_bytes());
    }
    if encoded[40..64].iter().any(|byte| *byte != 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gov5 Status height exceeds u64",
        ));
    }
    Ok(Gov5Status {
        genesis_hash: B256::from(genesis_hash),
        current_height: u64::from_le_bytes(encoded[64..72].try_into().unwrap()),
    })
}

fn encode_status(status: Gov5Status, response: bool) -> io::Result<Vec<u8>> {
    let payload = encode_status_ssz(status);
    let compressed = crate::snappy_pool::frame_encode(&payload)?;
    let mut encoded = Vec::with_capacity(1 + 10 + compressed.len());
    if response {
        encoded.push(0);
    }
    encode_uvarint(payload.len(), &mut encoded);
    encoded.extend_from_slice(&compressed);
    Ok(encoded)
}

fn decode_status(encoded: &[u8], response: bool) -> io::Result<Gov5Status> {
    let payload = if response {
        let (&status, payload) = encoded.split_first().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "gov5 Status response is empty",
            )
        })?;
        if status != 0 {
            return Err(io::Error::other(format!(
                "gov5 peer returned Status code {status}"
            )));
        }
        payload
    } else {
        encoded
    };
    let (declared_len, prefix_len) = decode_uvarint(payload)?;
    if declared_len != 72 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gov5 Status declared length is not 72",
        ));
    }
    let compressed = payload.get(prefix_len..).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "gov5 Status payload is missing",
        )
    })?;
    let decoded = crate::snappy_pool::frame_decode(compressed, declared_len)?;
    if decoded.len() != declared_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gov5 Status decoded length mismatch",
        ));
    }
    decode_status_ssz(&decoded)
}

async fn read_status<T>(io: &mut T, response: bool) -> io::Result<Gov5Status>
where
    T: AsyncRead + Unpin,
{
    tracing::debug!(response, "reading gov5 Status stream");
    let mut encoded = Vec::with_capacity(if response { 64 } else { 63 });
    if response {
        let mut status = [0u8; 1];
        io.read_exact(&mut status).await?;
        if status[0] != 0 {
            return Err(io::Error::other(format!(
                "gov5 peer returned Status code {}",
                status[0]
            )));
        }
        encoded.push(status[0]);
    }

    let mut prefix = Vec::with_capacity(2);
    let declared_len = loop {
        if prefix.len() == 10 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gov5 Status length prefix is too long",
            ));
        }
        let mut byte = [0u8; 1];
        io.read_exact(&mut byte).await?;
        prefix.push(byte[0]);
        if byte[0] & 0x80 == 0 {
            break decode_uvarint(&prefix)?.0;
        }
    };
    if declared_len != 72 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gov5 Status declared length is not 72",
        ));
    }
    encoded.extend_from_slice(&prefix);

    // Treat the framed payload, rather than connection EOF, as the message
    // boundary on the bidirectional libp2p stream. Read complete Snappy chunks
    // until they produce the fixed-size Status payload.
    let mut framed = Vec::with_capacity(64);
    for _ in 0..8 {
        let mut header = [0u8; 4];
        io.read_exact(&mut header).await?;
        let chunk_len =
            usize::from(header[1]) | (usize::from(header[2]) << 8) | (usize::from(header[3]) << 16);
        if chunk_len > 256 || framed.len() + 4 + chunk_len > 256 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gov5 Status Snappy frame is too large",
            ));
        }
        framed.extend_from_slice(&header);
        let start = framed.len();
        framed.resize(start + chunk_len, 0);
        io.read_exact(&mut framed[start..]).await?;

        // Chunks are complete at this point, so a partial frame decodes to
        // its prefix; the stream is done once that prefix is the declaration.
        let decoded = crate::snappy_pool::frame_decode(framed.as_slice(), declared_len)?;
        if decoded.len() == declared_len {
            encoded.extend_from_slice(&framed);
            let status = decode_status(&encoded, response)?;
            tracing::debug!(
                response,
                height = status.current_height,
                "decoded gov5 Status stream"
            );
            return Ok(status);
        }
        if decoded.len() > declared_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "gov5 Status decoded length exceeds declaration",
            ));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "gov5 Status has too many Snappy chunks",
    ))
}

fn decode_chunked_block(encoded: &[u8]) -> io::Result<Vec<u8>> {
    if encoded.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "gov5 RPC response is missing status",
        ));
    }
    if encoded[0] == crate::sync_v11::result_code::SERVER_ERROR {
        return Err(io::Error::other(SERVER_BUSY));
    }
    if encoded[0] != 0 {
        return Err(io::Error::other(format!(
            "gov5 peer returned status {}",
            encoded[0]
        )));
    }
    if encoded.len() < 5 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "gov5 RPC response is missing fork digest",
        ));
    }

    let (declared_len, prefix_len) = decode_uvarint(&encoded[5..])?;
    if declared_len > MAX_GOV5_BLOCK_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "gov5 RPC block exceeds decoded size limit",
        ));
    }
    let frame = encoded
        .get(5 + prefix_len..)
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "missing gov5 Snappy frame"))?;
    // Cap the decompressed stream at the declaration, as the Status paths do.
    // The wire frame is bounded, but Snappy expansion is not: a small frame of
    // minimal chunks can expand far beyond the block cap, and decoding it would
    // exhaust memory before the length check below ever runs. The pooled frame
    // decoder refuses the first chunk that would cross the declaration.
    let decoded = crate::snappy_pool::frame_decode(frame, declared_len)?;
    if decoded.len() != declared_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "gov5 RPC block length mismatch: declared {declared_len}, decoded {}",
                decoded.len()
            ),
        ));
    }
    Ok(decoded)
}

/// What goes before the block, and the block in Snappy frames.
pub(crate) fn chunked_block(rlp: &[u8], fork_digest: [u8; 4]) -> io::Result<(Vec<u8>, Vec<u8>)> {
    if rlp.len() > MAX_GOV5_BLOCK_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "gov5 RPC block exceeds encoded size limit",
        ));
    }

    let compressed = crate::snappy_pool::frame_encode(rlp)?;
    let mut head = Vec::with_capacity(5 + 10);
    head.push(0);
    head.extend_from_slice(&fork_digest);
    encode_uvarint(rlp.len(), &mut head);
    Ok((head, compressed))
}

fn encode_chunked_block(rlp: &[u8], fork_digest: [u8; 4]) -> io::Result<Vec<u8>> {
    let (mut encoded, compressed) = chunked_block(rlp, fork_digest)?;
    encoded.reserve_exact(compressed.len());
    encoded.extend_from_slice(&compressed);
    Ok(encoded)
}

/// The most bytes of an answer to a block-by-hash request.
pub const MAX_BLOCK_REPLY_BYTES: usize = MAX_SNAPPY_FRAME_SIZE;

/// The answer to a block-by-hash request for the block `rlp`, as it stands on the wire.
pub fn encode_block_reply(rlp: &[u8], genesis_hash: B256) -> io::Result<Vec<u8>> {
    encode_chunked_block(rlp, fork_digest_of(genesis_hash))
}

/// The block in an answer to a block-by-hash request on the chain of `genesis_hash`.
pub fn decode_block_reply(encoded: &[u8], genesis_hash: B256) -> io::Result<Vec<u8>> {
    let rlp = decode_chunked_block(encoded)?;
    if encoded[1..5] != fork_digest_of(genesis_hash) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the fork digest is another chain's",
        ));
    }
    Ok(rlp)
}

fn fork_digest_of(genesis_hash: B256) -> [u8; 4] {
    let [a, b, c, d, ..] = genesis_hash.0;
    [a, b, c, d]
}

pub(crate) fn encode_framed_payload(payload: &[u8], max_decoded: usize) -> io::Result<Vec<u8>> {
    if payload.len() > max_decoded {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Gov5 framed payload exceeds decoded size limit",
        ));
    }
    let compressed = crate::snappy_pool::frame_encode(payload)?;
    let mut encoded = Vec::with_capacity(10 + compressed.len());
    encode_uvarint(payload.len(), &mut encoded);
    encoded.extend_from_slice(&compressed);
    Ok(encoded)
}

/// Error text of a framed payload refused at its declared length.
pub(crate) const FRAMED_PAYLOAD_OVER_LIMIT: &str = "Gov5 framed payload exceeds decoded size limit";

pub(crate) async fn read_framed_payload<T>(
    io: &mut T,
    max_wire: usize,
    max_decoded: usize,
) -> io::Result<Vec<u8>>
where
    T: AsyncRead + Unpin + Send,
{
    read_framed_payload_within(io, max_wire, 0, max_decoded).await
}

/// [`read_framed_payload`] whose declared length must also be at least
/// `min_decoded`; both bounds are checked on the varint, before any
/// decompression.
pub(crate) async fn read_framed_payload_within<T>(
    io: &mut T,
    max_wire: usize,
    min_decoded: usize,
    max_decoded: usize,
) -> io::Result<Vec<u8>>
where
    T: AsyncRead + Unpin + Send,
{
    let mut encoded = Vec::with_capacity(128);
    let declared_len = loop {
        if encoded.len() == 10 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Gov5 framed payload length varint is too long",
            ));
        }
        let mut byte = [0u8; 1];
        io.read_exact(&mut byte).await?;
        encoded.push(byte[0]);
        if byte[0] & 0x80 == 0 {
            break decode_uvarint(&encoded)?.0;
        }
    };
    if declared_len > max_decoded {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            FRAMED_PAYLOAD_OVER_LIMIT,
        ));
    }
    if declared_len < min_decoded {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Gov5 framed payload is below its decoded size floor",
        ));
    }

    let prefix_len = encoded.len();
    let mut produced = 0usize;
    let mut saw_stream_identifier = false;
    while produced < declared_len || !saw_stream_identifier {
        let mut header = [0u8; 4];
        io.read_exact(&mut header).await?;
        let chunk_len =
            usize::from(header[1]) | (usize::from(header[2]) << 8) | (usize::from(header[3]) << 16);
        let next_len = encoded
            .len()
            .checked_add(4)
            .and_then(|length| length.checked_add(chunk_len))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Gov5 Snappy frame size overflows",
                )
            })?;
        if next_len > max_wire {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Gov5 Snappy frame exceeds wire size limit",
            ));
        }
        encoded.extend_from_slice(&header);
        let body_start = encoded.len();
        encoded.resize(next_len, 0);
        io.read_exact(&mut encoded[body_start..]).await?;
        let body = &encoded[body_start..];

        let decoded = match header[0] {
            0xff => {
                saw_stream_identifier = true;
                0
            }
            0x00 => {
                let compressed = body.get(4..).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "compressed Gov5 Snappy chunk is missing its checksum",
                    )
                })?;
                snap::raw::decompress_len(compressed).map_err(io::Error::other)?
            }
            0x01 => body.len().checked_sub(4).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "uncompressed Gov5 Snappy chunk is missing its checksum",
                )
            })?,
            0x80..=0xfe => 0,
            kind => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("reserved Gov5 Snappy chunk type {kind:#x}"),
                ));
            }
        };
        produced = produced.checked_add(decoded).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Gov5 Snappy decoded length overflows",
            )
        })?;
        if produced > declared_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Gov5 Snappy payload exceeds its declared length",
            ));
        }
    }

    let decoded = crate::snappy_pool::frame_decode(&encoded[prefix_len..], declared_len)?;
    if decoded.len() != declared_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Gov5 Snappy payload does not match its declared length",
        ));
    }
    Ok(decoded)
}

pub(crate) fn encode_range_chunk(chunk: &Gov5RangeBlockChunk) -> io::Result<Vec<u8>> {
    let mut encoded = Vec::with_capacity(5 + chunk.rlp.len());
    encoded.push(0);
    encoded.extend_from_slice(&chunk.fork_digest);
    encoded.extend_from_slice(&encode_framed_payload(
        &chunk.rlp,
        MAX_GOV5_RANGE_BLOCK_SIZE,
    )?);
    Ok(encoded)
}

pub(crate) fn encode_range_error(code: u8, message: &str) -> io::Result<Vec<u8>> {
    let mut encoded = vec![code];
    encoded.extend_from_slice(&encode_framed_payload(
        message.as_bytes(),
        MAX_GOV5_BLOCK_SIZE,
    )?);
    Ok(encoded)
}

/// Read one bodies-by-range response within `response_budget` decoded bytes.
///
/// Sync standard section 4.3: once at least one block has been read the reply
/// is never discarded. An error chunk after the prefix, a chunk that would
/// cross the budget, or a stream that breaks mid-chunk all end the reply with
/// the blocks received so far; the requester re-requests from the next number.
/// Only a reply that fails before its first block is reported as an error.
async fn read_range_response<T>(
    io: &mut T,
    response_budget: usize,
) -> io::Result<Gov5BodiesByRangeResponse>
where
    T: AsyncRead + Unpin + Send,
{
    let mut blocks = Vec::new();
    match read_range_chunks(io, response_budget, &mut blocks).await {
        Ok(Some((code, message))) if blocks.is_empty() => {
            Ok(Gov5BodiesByRangeResponse::Error { code, message })
        }
        Ok(_) => Ok(Gov5BodiesByRangeResponse::Blocks(blocks)),
        Err(error) if blocks.is_empty() => Err(error),
        Err(error) => {
            tracing::debug!(
                target: "n42::interop::range",
                kept = blocks.len(),
                %error,
                "Gov5 range reply ended early; keeping the received prefix"
            );
            Ok(Gov5BodiesByRangeResponse::Blocks(blocks))
        }
    }
}

/// Reads block chunks into `blocks` until EOF (`Ok(None)`), an error chunk
/// (`Ok(Some((code, message)))`), or a failure. A chunk that would cross the
/// budget fails from its declared length, before it is decoded.
async fn read_range_chunks<T>(
    io: &mut T,
    response_budget: usize,
    blocks: &mut Vec<Gov5RangeBlockChunk>,
) -> io::Result<Option<(u8, String)>>
where
    T: AsyncRead + Unpin + Send,
{
    let mut decoded_total = 0usize;
    loop {
        let mut status = [0u8; 1];
        match io.read(&mut status).await? {
            0 => return Ok(None),
            1 if status[0] == 0 => {}
            1 => {
                // A peer may send a bare code with no message (n42-26's
                // block-by-hash miss); any non-zero code is the end either way.
                let message = read_framed_payload(io, MAX_SNAPPY_FRAME_SIZE, MAX_GOV5_BLOCK_SIZE)
                    .await
                    .map(|message| String::from_utf8_lossy(&message).into_owned())
                    .unwrap_or_default();
                return Ok(Some((status[0], message)));
            }
            _ => unreachable!("one-byte read buffer"),
        }
        if blocks.len() >= MAX_GOV5_RANGE_BLOCKS as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Gov5 peer served more than 1024 range blocks",
            ));
        }
        let mut fork_digest = [0u8; 4];
        io.read_exact(&mut fork_digest).await?;
        let remaining = response_budget.saturating_sub(decoded_total);
        let rlp = read_framed_payload(
            io,
            MAX_GOV5_RANGE_WIRE_SIZE,
            MAX_GOV5_RANGE_BLOCK_SIZE.min(remaining),
        )
        .await
        .map_err(|error| {
            // Only the declared-length refusal is a budget refusal; a corrupt
            // or over-sized single chunk keeps its own message.
            if error.kind() == io::ErrorKind::InvalidData
                && remaining < MAX_GOV5_RANGE_BLOCK_SIZE
                && error.to_string() == FRAMED_PAYLOAD_OVER_LIMIT
            {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "Gov5 range response exceeds the {response_budget}-byte decoded budget: {error}"
                    ),
                )
            } else {
                error
            }
        })?;
        decoded_total = decoded_total.saturating_add(rlp.len());
        blocks.push(Gov5RangeBlockChunk { fork_digest, rlp });
    }
}

#[derive(Clone, Debug, Default)]
pub struct Gov5BodiesByRangeCodec;

impl request_response::Codec for Gov5BodiesByRangeCodec {
    type Protocol = StreamProtocol;
    type Request = Gov5BodiesByRangeRequest;
    type Response = Gov5BodiesByRangeResponse;

    async fn read_request<T>(&mut self, _: &Self::Protocol, io: &mut T) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        let encoded = read_framed_payload(io, 1024, GOV5_RANGE_REQUEST_SSZ_LEN).await?;
        Gov5BodiesByRangeRequest::from_ssz(&encoded)
    }

    async fn read_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_range_response(io, MAX_GOV5_RANGE_RESPONSE_BYTES).await
    }

    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        request: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        request.validate()?;
        io.write_all(&encode_framed_payload(
            &request.to_ssz(),
            GOV5_RANGE_REQUEST_SSZ_LEN,
        )?)
        .await?;
        io.close().await
    }

    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        response: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        match response {
            Gov5BodiesByRangeResponse::Blocks(blocks) => {
                if blocks.len() > MAX_GOV5_RANGE_BLOCKS as usize {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Gov5 range response contains more than 1024 blocks",
                    ));
                }
                for block in blocks {
                    io.write_all(&encode_range_chunk(&block)?).await?;
                }
            }
            Gov5BodiesByRangeResponse::Error { code, message } => {
                io.write_all(&encode_range_error(code, &message)?).await?;
            }
            Gov5BodiesByRangeResponse::Stream {
                request,
                fork_digest,
                reader,
            } => {
                request.validate()?;
                // This deliberately matches gov5: validate the requested
                // step/span first, then normalize any step > 1 to a
                // contiguous response. Current gov5 clients always send 1.
                let requested_end = request
                    .start
                    .checked_add(request.count - 1)
                    .expect("validated range cannot overflow");
                // Committed blocks only: the storage head may be a block
                // built on a prepare-certified parent.
                let head_reader = reader.clone();
                let head = match tokio::runtime::Handle::try_current() {
                    Ok(handle) => handle
                        .spawn_blocking(move || head_reader.committed_head())
                        .await
                        .map_err(io::Error::other)?,
                    Err(_) => head_reader.committed_head(),
                };
                let end = match head {
                    Ok(head) if request.start <= head => requested_end.min(head),
                    // As before for a start above the storage head: no
                    // chunks (the requester sees an empty range).
                    Ok(_) => return io.close().await,
                    Err(error) => {
                        io.write_all(&encode_range_error(2, &error)?).await?;
                        return io.close().await;
                    }
                };
                let mut sent = RangeSent::default();
                loop {
                    let next = request.start + sent.blocks;
                    let Some(mut room) = reader.room_for_part(&sent).await else {
                        if sent.blocks == 0 {
                            io.write_all(&encode_range_error(1, "no room for a range now")?)
                                .await?;
                        }
                        break;
                    };
                    let batch_reader = reader.clone();
                    let (batch, _room) = crate::sync_v11::run_blocking(move || {
                        let numbers = gov5_range_batch(next, end);
                        let batch =
                            build_gov5_range_batch(&batch_reader, numbers, fork_digest, sent)?;
                        batch_reader.note_sent(&batch.sent);
                        room.keep(&batch.frames);
                        io::Result::Ok((batch, room))
                    })
                    .await??;
                    for frame in &batch.frames {
                        io.write_all(frame).await?;
                    }
                    sent = batch.sent;
                    if batch.stop || sent.blocks > end - request.start {
                        break;
                    }
                }
            }
        }
        io.close().await
    }
}

#[derive(Clone, Debug, Default)]
pub struct Gov5BlockPushCodec;

impl request_response::Codec for Gov5BlockPushCodec {
    type Protocol = StreamProtocol;
    type Request = Gov5BlockPushRequest;
    type Response = Gov5BlockPushResponse;

    async fn read_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        let encoded = read_bounded(io, MAX_SNAPPY_FRAME_SIZE).await?;
        let fork_digest = encoded
            .get(1..5)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "gov5 block push is missing fork digest",
                )
            })?;
        Ok(Gov5BlockPushRequest {
            rlp: decode_chunked_block(&encoded)?,
            fork_digest,
        })
    }

    async fn read_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        _io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        Ok(Gov5BlockPushResponse)
    }

    async fn write_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        request: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        // Gov5 treats block-push as a one-way stream carrying its normal
        // chunked-block response shape.
        io.write_all(&encode_chunked_block(&request.rlp, request.fork_digest)?)
            .await
    }

    async fn write_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        _io: &mut T,
        _response: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        Ok(())
    }
}

const MIB: usize = 1 << 20;
/// MiB, packed and unpacked, of the answers by hash being read at the same time:
/// room for three of the largest. An answer without room fails, and the next peer
/// is asked. One of less than a MiB takes none.
const BY_HASH_READING_MIB: usize = 512;

/// Its clones, one for each connection, share the room for the answers.
#[derive(Clone, Debug)]
pub struct Gov5BlockByHashCodec {
    answers: Arc<Shares>,
    reading: Arc<Semaphore>,
}

impl Default for Gov5BlockByHashCodec {
    fn default() -> Self {
        let answers = Shares::answers(answer_bytes(MAX_GOV5_BLOCK_SIZE));
        Self {
            answers: Arc::new(answers),
            reading: Arc::new(Semaphore::new(BY_HASH_READING_MIB)),
        }
    }
}

impl Gov5BlockByHashCodec {
    /// Reads the answer of a peer within the room for all of them.
    async fn read_answer<T: AsyncRead + Unpin>(&self, io: &mut T) -> io::Result<Vec<u8>> {
        let mut held = Vec::new();
        let mut take = |mib: usize| {
            let room = self.reading.try_acquire_many(mib as u32);
            held.push(room.map_err(|_| io::Error::other("no room for the gov5 RPC response"))?);
            io::Result::Ok(())
        };
        let mut encoded = Vec::new();
        loop {
            let mut next = (&mut *io).take(MIB as u64);
            let read = next.read_to_end(&mut encoded).await?;
            if encoded.len() > MAX_SNAPPY_FRAME_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "gov5 RPC response exceeds encoded size limit",
                ));
            }
            if read < MIB {
                break;
            }
            take(1)?;
        }
        if let Some(Ok((declared, _))) = encoded.get(5..).map(decode_uvarint)
            && declared >= MIB
        {
            take(declared.min(MAX_GOV5_BLOCK_SIZE).div_ceil(MIB))?;
        }
        decode_chunked_block(&encoded)
    }

    /// Reads the body of `hash`; gives its place and the room for its answer with
    /// it. `Err(false)` is a miss, `Err(true)` that there was none of these in
    /// time. Without bytes left it waits before it has any. Place and turn go with
    /// the read, which goes on when nobody waits for it any more. The turn ends
    /// there, whenever the stream goes on, and so does a body that finds no room at
    /// once: it is read once more when it has some.
    async fn read(
        &self,
        reader: &Gov5CanonicalBlockReader,
        whose: Option<PeerId>,
        hash: B256,
        until: Instant,
    ) -> io::Result<Result<(Arc<Vec<u8>>, Share, Share), bool>> {
        let mut place = loop {
            if !reader.answer_rate.wait(whose, 0, until).await {
                return Ok(Err(true));
            }
            let Some(place) = reader.by_hash_reads.take(whose, 1, until).await else {
                metrics::counter!("n42_gov5_block_by_hash_no_place_total").increment(1);
                return Ok(Err(true));
            };
            // Of many that waited, only as many as have places read at once.
            if reader.answer_rate.take(whose, 0, false).is_ok() {
                break place;
            }
        };
        let mut wanted = None;
        for _ in 0..2 {
            let mut room = None;
            if let Some(count) = wanted {
                room = self.answers.take(whose, count, until).await;
                if room.is_none() {
                    break;
                }
            }
            let Some(turn) = reader.store_reads.take(whose, 1, until).await else {
                metrics::counter!("n42_gov5_block_by_hash_no_turn_total").increment(1);
                return Ok(Err(true));
            };
            // Another one isn't read for while the room of all of them is full.
            if whose.is_none() && self.answers.try_take(whose, answer_bytes(0)).is_none() {
                break;
            }
            let (bodies, answers) = (reader.clone(), Arc::clone(&self.answers));
            let read = move || -> Result<_, String> {
                // Dropped last, after a body without room.
                let _turn = turn;
                let Some(body) = bodies.block_rlp_for(whose, hash)? else {
                    return Ok(None);
                };
                bodies.answer_rate.note(whose, body.len());
                let count = answer_bytes(body.len());
                let room = match room {
                    Some(room) => (room.0.num_permits() >= count).then_some(room),
                    None => answers.try_take(whose, count),
                };
                Ok(Some(match room {
                    Some(room) => Ok((body, place, room)),
                    None => Err((place, count)),
                }))
            };
            let read = crate::sync_v11::run_blocking(read).await?;
            match read.map_err(|error| lookup_failed(hash, error))? {
                None => return Ok(Err(false)),
                Some(Ok(read)) => return Ok(Ok(read)),
                Some(Err((taken, count))) => (place, wanted) = (taken, Some(count)),
            }
        }
        metrics::counter!("n42_gov5_block_by_hash_no_room_total").increment(1);
        Ok(Err(true))
    }
}

/// Tells of a failed lookup, at most once a second as a warning.
fn lookup_failed(hash: B256, error: String) -> io::Error {
    match lookup_failure_warn_gate() {
        Some(suppressed) => tracing::warn!(
            ?hash,
            %error,
            suppressed,
            "persistent Gov5 block-by-hash lookup failed"
        ),
        None => tracing::debug!(
            ?hash,
            %error,
            "persistent Gov5 block-by-hash lookup failed"
        ),
    }
    io::Error::other(error)
}

impl request_response::Codec for Gov5BlockByHashCodec {
    type Protocol = StreamProtocol;
    type Request = Gov5BlockByHashRequest;
    type Response = Gov5BlockByHashResponse;

    async fn read_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut block_hash = [0u8; 32];
        io.read_exact(&mut block_hash).await?;
        Ok(Gov5BlockByHashRequest {
            block_hash: B256::from(block_hash),
        })
    }

    async fn read_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        Ok(Gov5BlockByHashResponse {
            rlp: self.read_answer(io).await?.into(),
            ..Default::default()
        })
    }

    async fn write_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        request: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(request.block_hash.as_slice()).await
    }

    async fn write_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        response: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let Gov5BlockByHashResponse {
            mut rlp,
            fork_digest,
            whose,
            fallback,
        } = response;
        let until = Instant::now() + BY_HASH_WAIT;
        if rlp.is_empty()
            && let Some((reader, hash)) = &fallback
        {
            rlp = reader.held_body(*hash).unwrap_or_default();
        }
        let read = if rlp.is_empty() {
            match fallback {
                Some((reader, hash)) => self.read(&reader, whose, hash, until).await?,
                None => Err(false),
            }
            .map(|(rlp, place, room)| (rlp, Some(place), room))
        } else if let Some((reader, _)) = &fallback
            && !reader.answer_rate.wait(whose, rlp.len(), until).await
        {
            Err(true)
        } else {
            let room = self.answers.take(whose, answer_bytes(rlp.len()), until);
            let room = room.await;
            if room.is_none() {
                metrics::counter!("n42_gov5_block_by_hash_no_room_total").increment(1);
            }
            room.map(|room| (rlp, None, room)).ok_or(true)
        };
        let (rlp, place, mut bytes) = match read {
            Ok(read) => read,
            // Gov5's first response byte is its RPC status. A non-zero status
            // makes a cache miss fail closed instead of looking like a valid
            // zero-length block. Another one tells that the block may be here.
            Err(false) => return io.write_all(&[1]).await,
            Err(true) => {
                let code = crate::sync_v11::result_code::SERVER_ERROR;
                return io.write_all(&encode_range_error(code, SERVER_BUSY)?).await;
            }
        };
        // Preserve the configured fork digest for Go and Rust requesters.
        let (head, body) = chunked_block(&rlp, fork_digest)?;
        drop((rlp, place));
        // Counted as the copy until it is written, or its stream is given up.
        let counted = bytes.0.num_permits();
        let done = counted.saturating_sub(head.len() + body.capacity());
        drop((bytes.0.split(done), bytes.1.split(done)));
        io.write_all(&head).await?;
        io.write_all(&body).await
    }
}

/// Rate limit for the serving-side lookup failure warning: at most one per
/// second process-wide. Returns the number of warnings suppressed since the
/// last one when this call may warn, `None` otherwise.
fn lookup_failure_warn_gate() -> Option<u64> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_WARN_MS: AtomicU64 = AtomicU64::new(0);
    static SUPPRESSED: AtomicU64 = AtomicU64::new(0);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let last = LAST_WARN_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(last) >= 1_000
        && LAST_WARN_MS
            .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        Some(SUPPRESSED.swap(0, Ordering::Relaxed))
    } else {
        SUPPRESSED.fetch_add(1, Ordering::Relaxed);
        None
    }
}

#[derive(Clone, Debug, Default)]
pub struct Gov5StatusCodec;

impl request_response::Codec for Gov5StatusCodec {
    type Protocol = StreamProtocol;
    type Request = Gov5Status;
    type Response = Gov5Status;

    async fn read_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_status(io, false).await
    }

    async fn read_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        read_status(io, true).await
    }

    async fn write_request<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        request: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        tracing::debug!(
            height = request.current_height,
            "writing gov5 Status request"
        );
        io.write_all(&encode_status(request, false)?).await
    }

    async fn write_response<T>(
        &mut self,
        _protocol: &Self::Protocol,
        io: &mut T,
        response: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        tracing::debug!(
            height = response.current_height,
            "writing gov5 Status response"
        );
        io.write_all(&encode_status(response, true)?).await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloy_consensus::{Header, TxEnvelope, proofs::calculate_transaction_root};
    use alloy_primitives::{Bytes, U256, keccak256};
    use alloy_rlp::{Encodable, Header as RlpHeader};
    use libp2p::request_response::Codec;
    use snap::read::FrameDecoder;
    use snap::write::FrameEncoder;
    use std::io::{Read, Write};
    use std::{pin::Pin, task::Poll};

    struct NoEof {
        inner: futures::io::Cursor<Vec<u8>>,
    }

    impl AsyncRead for NoEof {
        fn poll_read(
            mut self: Pin<&mut Self>,
            context: &mut std::task::Context<'_>,
            buffer: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            if self.inner.position() == self.inner.get_ref().len() as u64 {
                Poll::Pending
            } else {
                Pin::new(&mut self.inner).poll_read(context, buffer)
            }
        }
    }

    fn chunk(payload: &[u8]) -> Vec<u8> {
        let mut encoded = vec![0, 1, 2, 3, 4, payload.len() as u8];
        let mut frame = FrameEncoder::new(Vec::new());
        frame.write_all(payload).unwrap();
        encoded.extend(frame.into_inner().unwrap());
        encoded
    }

    pub(crate) fn range_block(number: u64, parent_hash: B256) -> (B256, Vec<u8>) {
        let mut extra_data = Vec::from(&b"N42H"[..]);
        extra_data.extend_from_slice(&number.to_le_bytes());
        let header = Header {
            parent_hash,
            number,
            ommers_hash: B256::ZERO,
            transactions_root: calculate_transaction_root::<TxEnvelope>(&[]),
            difficulty: U256::ZERO,
            base_fee_per_gas: Some(0),
            extra_data: Bytes::from(extra_data),
            ..Default::default()
        };
        let mut header_rlp = Vec::new();
        header.encode(&mut header_rlp);
        let transactions = Vec::<Bytes>::new();
        let verifiers = Vec::<Bytes>::new();
        let rewards = Vec::<Bytes>::new();
        let payload_length =
            header_rlp.len() + transactions.length() + verifiers.length() + rewards.length();
        let mut encoded = Vec::new();
        RlpHeader {
            list: true,
            payload_length,
        }
        .encode(&mut encoded);
        encoded.extend_from_slice(&header_rlp);
        transactions.encode(&mut encoded);
        verifiers.encode(&mut encoded);
        rewards.encode(&mut encoded);
        (keccak256(header_rlp), encoded)
    }

    #[test]
    fn status_codec_roundtrips_exact_gov5_ssz_shape() {
        let status = Gov5Status {
            genesis_hash: B256::from([0xabu8; 32]),
            current_height: 0x0102_0304_0506_0708,
        };
        let request = encode_status(status, false).unwrap();
        let response = encode_status(status, true).unwrap();
        assert_eq!(decode_status(&request, false).unwrap(), status);
        assert_eq!(decode_status(&response, true).unwrap(), status);

        // Keep github.com/golang/snappy's exact framed output as a bidirectional
        // fixture so this exercises the cross-language stream boundary.
        let gov5_request = alloy_primitives::hex::decode(
            "48ff060000734e61507059002000006832d6a248200800000028000000ab7a010000005a01001c0807060504030201",
        )
        .unwrap();
        assert_eq!(request, gov5_request);
        assert_eq!(decode_status(&gov5_request, false).unwrap(), status);

        let (_, prefix_len) = decode_uvarint(&request).unwrap();
        let mut raw = Vec::new();
        FrameDecoder::new(&request[prefix_len..])
            .read_to_end(&mut raw)
            .unwrap();
        assert_eq!(&raw[..4], &8u32.to_le_bytes());
        assert_eq!(&raw[4..8], &40u32.to_le_bytes());
        assert_eq!(&raw[64..72], &status.current_height.to_le_bytes());
    }

    #[test]
    fn status_codec_rejects_wrong_genesis_layout_and_error_status() {
        let status = Gov5Status {
            genesis_hash: B256::ZERO,
            current_height: 49,
        };
        let mut response = encode_status(status, true).unwrap();
        response[0] = 2;
        assert!(decode_status(&response, true).is_err());

        let mut ssz = encode_status_ssz(status);
        ssz[..4].copy_from_slice(&9u32.to_le_bytes());
        assert!(decode_status_ssz(&ssz).is_err());
    }

    #[test]
    fn status_reader_uses_frame_boundary_without_waiting_for_eof() {
        let status = Gov5Status {
            genesis_hash: B256::from([0x42; 32]),
            current_height: 151,
        };
        let mut stream = NoEof {
            inner: futures::io::Cursor::new(encode_status(status, false).unwrap()),
        };
        assert_eq!(
            futures::executor::block_on(read_status(&mut stream, false)).unwrap(),
            status
        );
    }

    #[test]
    fn decodes_gov5_chunked_block() {
        assert_eq!(
            decode_chunked_block(&chunk(b"block-rlp")).unwrap(),
            b"block-rlp"
        );
    }

    #[test]
    fn gov5_chunked_block_encoding_roundtrips() {
        let encoded = encode_chunked_block(b"block-rlp", [1, 2, 3, 4]).unwrap();
        assert_eq!(&encoded[..5], &[0, 1, 2, 3, 4]);
        assert_eq!(decode_chunked_block(&encoded).unwrap(), b"block-rlp");
    }

    #[tokio::test]
    async fn block_by_hash_reads_persistent_storage_without_cache() {
        let (hash, rlp) = range_block(42, B256::ZERO);
        let stored = rlp.clone();
        let caller = std::thread::current().id();
        let reader = Gov5CanonicalBlockReader::new(|| Ok(42), |_| Ok(None))
            .with_hash_reader(move |wanted| {
                assert_ne!(std::thread::current().id(), caller, "storage must run off the swarm task");
                Ok((wanted == hash).then(|| stored.clone()))
            });
        let mut wire = futures::io::Cursor::new(Vec::new());
        Gov5BlockByHashCodec::default().write_response(
            &StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL), &mut wire,
            Gov5BlockByHashResponse { fallback: Some((reader, hash)), fork_digest: [1,2,3,4], ..Default::default() }
        ).await.unwrap();
        let wire = wire.into_inner();
        assert_eq!(&wire[1..5], &[1,2,3,4]);
        assert_eq!(decode_chunked_block(&wire).unwrap(), rlp);
    }

    #[test]
    fn stored_block_reader_rejects_wrong_hash_oversize_and_read_errors() {
        let (hash, rlp) = range_block(42, B256::ZERO);
        let reader = Gov5CanonicalBlockReader::new(|| Ok(42), |_| Ok(None))
            .with_hash_reader(move |_| Ok(Some(rlp.clone())));
        assert!(reader.block_rlp_by_hash(hash).unwrap().is_some());
        assert!(reader.block_rlp_by_hash(B256::repeat_byte(0x55)).is_err());
        let oversized = Gov5CanonicalBlockReader::new(|| Ok(0), |_| Ok(None))
            .with_hash_reader(|_| Ok(Some(vec![0; MAX_GOV5_BLOCK_SIZE+1])));
        assert!(oversized.block_rlp_by_hash(hash).unwrap().is_none());
        let failed = Gov5CanonicalBlockReader::new(|| Ok(0), |_| Ok(None))
            .with_hash_reader(|_| Err("storage read failed".into()));
        assert!(failed.block_rlp_by_hash(hash).is_err());
        let absent = Gov5CanonicalBlockReader::new(|| Ok(0), |_| Ok(None));
        assert!(absent.block_rlp_by_hash(hash).unwrap().is_none());
    }

    /// Asks as the connection of `whose` does, and gives what is written to it.
    async fn ask_by_hash(
        reader: Gov5CanonicalBlockReader,
        whose: Option<PeerId>,
        hash: B256,
    ) -> io::Result<Vec<u8>> {
        ask_with(Gov5BlockByHashCodec::default(), reader, whose, hash).await
    }

    async fn ask_with(
        mut codec: Gov5BlockByHashCodec,
        reader: Gov5CanonicalBlockReader,
        whose: Option<PeerId>,
        hash: B256,
    ) -> io::Result<Vec<u8>> {
        let mut wire = futures::io::Cursor::new(Vec::new());
        let response = Gov5BlockByHashResponse {
            whose,
            fallback: Some((reader, hash)),
            ..Default::default()
        };
        let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
        codec.write_response(&protocol, &mut wire, response).await?;
        Ok(wire.into_inner())
    }

    const IN_TIME: std::time::Duration = std::time::Duration::from_secs(20);

    async fn until(done: impl Fn() -> bool) {
        tokio::time::timeout(IN_TIME, async {
            while !done() {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("in time");
    }

    /// 64 requests of a listed peer at once are all served, and never more than
    /// two of them are read at a time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_listed_peers_requests_by_hash_wait_for_a_place() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (hash, rlp) = range_block(1, B256::ZERO);
        let (now, most) = (AtomicUsize::new(0), Arc::new(AtomicUsize::new(0)));
        let (seen, stored) = (Arc::clone(&most), rlp.clone());
        let reader =
            Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None)).with_hash_reader(move |_| {
                seen.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(10));
                now.fetch_sub(1, SeqCst);
                Ok(Some(stored.clone()))
            });
        let peer = Some(PeerId::random());
        let asks: Vec<_> = (0..64)
            .map(|_| tokio::spawn(ask_by_hash(reader.clone(), peer, hash)))
            .collect();
        for answer in asks {
            let answer = tokio::time::timeout(IN_TIME, answer).await.unwrap();
            let answer = answer.unwrap().unwrap();
            assert_eq!(decode_chunked_block(&answer).unwrap(), rlp);
        }
        assert_eq!(most.load(SeqCst), PEER_STORE_READS);
    }

    /// Four places of a listed peer, four of all others together, 16 in all.
    #[test]
    fn a_peer_has_four_places_for_reads_by_hash() {
        let reads = Shares::reads();
        let mut held = Vec::new();
        for whose in [None, Some(PeerId::random()), Some(PeerId::random())] {
            held.extend((0..4).map(|_| reads.try_take(whose, 1).unwrap()));
            assert!(reads.try_take(whose, 1).is_none(), "a fifth of {whose:?}");
        }
        let last = Some(PeerId::random());
        held.extend((0..4).map(|_| reads.try_take(last, 1).unwrap()));
        let one_more = reads.try_take(Some(PeerId::random()), 1);
        assert!(one_more.is_none(), "a 17th");
    }

    /// Requests by hash have four places a peer and 16 in all, and three of them
    /// read at the same time. One beyond the places reads nothing: of an unlisted
    /// peer it is a miss at once, of a listed one after its wait. A place and a
    /// turn come back after a block, a miss, an error and a panic; when the
    /// connection is gone, with the end of the read. A request that waited goes
    /// with its connection. A body in memory needs neither.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reads_by_hash_have_places() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (hash, rlp) = range_block(1, B256::ZERO);
        let (missing, broken, panics) = (B256::ZERO, B256::repeat_byte(1), B256::repeat_byte(2));
        let started = Arc::new(AtomicUsize::new(0));
        // Held by the test, the reads wait; let go also when the test fails.
        let gate = Arc::new(std::sync::RwLock::new(()));
        let (at, opened, stored) = (Arc::clone(&started), Arc::clone(&gate), rlp.clone());
        let (in_memory, held) = (B256::repeat_byte(4), Arc::new(rlp.clone()));
        let reader = Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None))
            .with_held_body(move |wanted| (wanted == in_memory).then(|| Arc::clone(&held)))
            .with_hash_reader(move |wanted| {
                at.fetch_add(1, SeqCst);
                drop(opened.read());
                assert_ne!(wanted, panics);
                if wanted == broken {
                    return Err("storage read failed".to_owned());
                }
                Ok((wanted == hash).then(|| stored.clone()))
            });
        let (places, turns) = (
            Arc::clone(&reader.by_hash_reads),
            Arc::clone(&reader.store_reads),
        );
        let free = || {
            (
                places.all.available_permits(),
                turns.all.available_permits(),
            )
        };
        let peers: Vec<_> = (0..3)
            .map(|_| Some(PeerId::random()))
            .chain([None])
            .collect();
        let (shut, wait) = std::sync::mpsc::channel::<()>();
        let (held, is_held) = tokio::sync::oneshot::channel();
        let holder = std::thread::spawn(move || {
            let _held = gate.write();
            let _ = held.send(());
            let _ = wait.recv();
        });
        is_held.await.unwrap();

        let ask = |whose, wanted| tokio::spawn(ask_by_hash(reader.clone(), whose, wanted));
        let asks: Vec<_> = peers
            .iter()
            .flat_map(|whose| [*whose; PEER_BY_HASH_READS])
            .map(|whose| ask(whose, hash))
            .collect();
        until(|| free() == (0, 0)).await;
        let other = Some(PeerId::random());
        let waits = ask(other, hash);
        let known = |whose| places.of.lock().unwrap().get(&whose).map(Arc::strong_count);
        until(|| known(other).is_some_and(|count| count > 1)).await;
        waits.abort();
        until(|| known(other) == Some(1)).await;

        let start = std::time::Instant::now();
        let beyond = ask(None, hash).await.unwrap();
        assert_eq!(beyond.unwrap(), busy());
        let held = ask(None, in_memory).await.unwrap().unwrap();
        assert_eq!(decode_chunked_block(&held).unwrap(), rlp);
        assert!(start.elapsed() < BY_HASH_WAIT / 2, "at once");
        // One whose own places are taken, and one for whom there is none in all.
        // Both may get a place when others give up, and then no turn.
        let (own, all) = tokio::join!(ask(peers[0], hash), ask(other, hash));
        let (own, all) = (own.unwrap().unwrap(), all.unwrap().unwrap());
        assert_eq!((own, all), (busy(), busy()));
        assert!(start.elapsed() >= BY_HASH_WAIT);
        let given_up = std::time::Duration::from_secs(10);
        assert!(start.elapsed() < given_up, "while the asker still waits");

        // Three read on, also when their connections are gone; the others were
        // misses.
        until(|| free() == (BY_HASH_READS - STORE_READS, 0)).await;
        asks.iter().for_each(|gone| gone.abort());
        let mut misses = 0;
        for answer in asks {
            if let Ok(answer) = answer.await {
                assert_eq!(answer.unwrap(), busy());
                misses += 1;
            }
        }
        assert_eq!(misses, BY_HASH_READS - STORE_READS);
        assert_eq!(free(), (BY_HASH_READS - STORE_READS, 0));
        assert_eq!(started.load(SeqCst), STORE_READS);
        drop(shut);
        holder.join().unwrap();
        until(|| free() == (BY_HASH_READS, STORE_READS)).await;

        for wanted in [missing, broken, panics, hash] {
            let answer = ask(other, wanted).await.unwrap();
            match wanted {
                _ if wanted == hash => {
                    assert_eq!(decode_chunked_block(&answer.unwrap()).unwrap(), rlp);
                }
                _ if wanted == missing => assert_eq!(answer.unwrap(), [1]),
                _ => assert!(answer.is_err()),
            }
            until(|| free() == (BY_HASH_READS, STORE_READS)).await;
        }
        assert_eq!(places.of.lock().unwrap().len(), 1, "of the last one only");
    }

    /// Unlisted peers whose reads do not end have one turn, however much they
    /// ask, and answers that wait for room have none: a listed peer has its
    /// block in its usual time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unlisted_reads_by_hash_leave_listed_peers_their_turns() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (hash, rlp) = range_block(1, B256::ZERO);
        let slow = B256::repeat_byte(3);
        let reads = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        // The slow reads end with the test at the latest, when the sender goes.
        let (opens, opened) = std::sync::mpsc::channel::<()>();
        let opened = std::sync::Mutex::new(opened);
        let (at, stored) = (Arc::clone(&reads), rlp.clone());
        let reader =
            Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None)).with_hash_reader(move |wanted| {
                at[usize::from(wanted == slow)].fetch_add(1, SeqCst);
                if wanted == slow {
                    let _ = opened.lock().unwrap().recv();
                }
                Ok((wanted == hash).then(|| stored.clone()))
            });
        let turns = Arc::clone(&reader.store_reads);
        let start = std::time::Instant::now();
        let codec = Gov5BlockByHashCodec::default();
        let room = codec.answers.all.available_permits() as u32;
        let _room = codec.answers.all.try_acquire_many(room).unwrap();
        for _ in 0..STORE_READS {
            let peer = Some(PeerId::random());
            tokio::spawn(ask_with(codec.clone(), reader.clone(), peer, hash));
        }
        until(|| reads[0].load(SeqCst) == STORE_READS).await;
        until(|| turns.all.available_permits() == STORE_READS).await;
        assert!(start.elapsed() < BY_HASH_WAIT / 2, "while they wait");

        for _ in 0..PEER_BY_HASH_READS {
            tokio::spawn(ask_by_hash(reader.clone(), None, slow));
        }
        until(|| {
            let of = turns.of.lock().unwrap();
            of.get(&None)
                .is_some_and(|own| own.available_permits() == 0)
        })
        .await;
        let start = std::time::Instant::now();
        let listed = Some(PeerId::random());
        for _ in 0..8 {
            let answer = ask_by_hash(reader.clone(), listed, hash).await.unwrap();
            assert_eq!(decode_chunked_block(&answer).unwrap(), rlp);
        }
        assert!(start.elapsed() < BY_HASH_WAIT / 2, "in its usual time");
        assert_eq!(reads[1].load(SeqCst), OTHER_STORE_READS);
        drop(opens);
    }

    /// A body that finds no room is not kept: it is read once more when there is
    /// some, and no further time. Without room in time, or for an unlisted peer,
    /// it is a miss; while an unlisted peer's share is full, nothing is read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_body_without_room_is_read_once_more() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (hash, rlp) = range_block(1, B256::ZERO);
        let reads = Arc::new(AtomicUsize::new(0));
        let (count, stored) = (Arc::clone(&reads), rlp.clone());
        let reader =
            Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None)).with_hash_reader(move |_| {
                count.fetch_add(1, SeqCst);
                Ok(Some(stored.clone()))
            });
        let codec = Gov5BlockByHashCodec::default();
        let answers = Arc::clone(&codec.answers);
        let (places, turns) = (
            Arc::clone(&reader.by_hash_reads),
            Arc::clone(&reader.store_reads),
        );
        let all = answers.all.available_permits();
        let ask = |whose| ask_with(codec.clone(), reader.clone(), whose, hash);
        let mut held = answers
            .all
            .try_acquire_many((all - answer_bytes(0)) as u32)
            .unwrap();
        assert_eq!(ask(None).await.unwrap(), busy());
        assert_eq!(reads.load(SeqCst), 1, "room, but not for this one");
        let rest = answers.all.try_acquire_many(answer_bytes(0) as u32);
        held.merge(rest.unwrap());
        assert_eq!(ask(None).await.unwrap(), busy());
        assert_eq!(reads.load(SeqCst), 1, "none at all");

        let peer = Some(PeerId::random());
        let waits = tokio::spawn(ask(peer));
        until(|| reads.load(SeqCst) == 2).await;
        until(|| turns.all.available_permits() == STORE_READS).await;
        assert_eq!(places.all.available_permits(), BY_HASH_READS - 1);
        assert!(!waits.is_finished());
        drop(held);
        let answer = waits.await.unwrap().unwrap();
        assert_eq!(decode_chunked_block(&answer).unwrap(), rlp);
        assert_eq!(reads.load(SeqCst), 3);

        let _held = answers.all.try_acquire_many(all as u32).unwrap();
        let start = std::time::Instant::now();
        assert_eq!(ask(peer).await.unwrap(), busy());
        assert!(start.elapsed() >= BY_HASH_WAIT);
        assert_eq!(reads.load(SeqCst), 4);
        assert_eq!(places.all.available_permits(), BY_HASH_READS);
        assert_eq!(turns.all.available_permits(), STORE_READS);
    }

    /// The turn ends with the read, and a body without room too, while nobody
    /// polls the stream; a body with room is counted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_by_hash_ends_with_its_read() {
        use futures::FutureExt as _;
        let (hash, rlp) = range_block(1, B256::ZERO);
        for has_room in [true, false] {
            let body = Arc::new(rlp.clone());
            // The read ends when the sender goes.
            let (opens, opened) = std::sync::mpsc::channel::<()>();
            let opened = std::sync::Mutex::new(opened);
            let kept = Arc::clone(&body);
            let reader = Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None)).with_kept_body(
                move |_, _| {
                    let _ = opened.lock().unwrap().recv();
                    Some(Arc::clone(&kept))
                },
            );
            let turns = Arc::clone(&reader.store_reads);
            let mut codec = Gov5BlockByHashCodec::default();
            let answers = Arc::clone(&codec.answers);
            let all = answers.all.available_permits() as u32;
            let _held = (!has_room).then(|| answers.all.try_acquire_many(all).unwrap());
            let free = answers.all.available_permits();
            let response = Gov5BlockByHashResponse {
                whose: Some(PeerId::random()),
                fallback: Some((reader, hash)),
                ..Default::default()
            };
            let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
            let mut wire = futures::io::Cursor::new(Vec::new());
            let answer = codec.write_response(&protocol, &mut wire, response);
            let mut answer = std::pin::pin!(answer);
            // Polled this once.
            assert!(answer.as_mut().now_or_never().is_none());
            assert_eq!(turns.all.available_permits(), STORE_READS - 1);
            drop(opens);
            until(|| turns.all.available_permits() == STORE_READS).await;
            let taken = usize::from(has_room) * answer_bytes(body.len());
            assert_eq!(answers.all.available_permits(), free - taken);
            // One here and one with the reader.
            assert_eq!(Arc::strong_count(&body), 2 + usize::from(has_room));
        }
    }

    /// The answer to a request that found no place, turn, room or bytes.
    fn busy() -> Vec<u8> {
        encode_range_error(2, SERVER_BUSY).unwrap()
    }

    /// Steady asking gets the bytes of a second at once and then as many a
    /// second; one block of any size passes, and is paid for before the next.
    #[tokio::test]
    async fn answers_have_a_rate() {
        let rate = AnswerRate::default();
        let (peer, other) = (Some(PeerId::random()), Some(PeerId::random()));
        let (start, soon) = (Instant::now(), Duration::from_secs(60));
        for _ in 0..12 {
            assert!(rate.wait(peer, 16 * MIB, start + soon).await);
        }
        // 192 MiB: the last one began when the 176 before it were paid for.
        let took = start.elapsed().as_secs_f64();
        assert!((1.75..2.5).contains(&took), "{took}");

        let start = Instant::now();
        assert!(rate.wait(other, 3 * 64 * MIB, start).await, "one passes");
        assert!(!rate.wait(other, 0, start + Duration::from_secs(1)).await);
        assert!(start.elapsed() < Duration::from_millis(500), "told at once");
        assert!(rate.wait(None, 1, start).await, "the others have their own");
        assert!(rate.wait(other, 0, start + soon).await);
        assert!((2.0..2.7).contains(&start.elapsed().as_secs_f64()));

        let rate = AnswerRate::default();
        rate.note(peer, 1);
        tokio::time::sleep(Duration::from_millis(20)).await;
        rate.note(other, 1);
        let of = rate.0.lock().unwrap();
        assert!(of.len() == 1 && of.contains_key(&other), "a full one goes");
    }

    /// Blocks by hash and ranges take from the same bytes. While a peer has none
    /// left its requests hold no place, turn or room, and a part that it reads
    /// goes on; another peer is answered. Too long a wait is told as busy, by
    /// each source of a body, and not as a miss.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_peer_without_bytes_waits_before_it_takes_anything() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (hash, rlp) = range_block(1, B256::ZERO);
        let (memory, missing) = (B256::repeat_byte(4), B256::repeat_byte(5));
        let reads = Arc::new(AtomicUsize::new(0));
        let (count, stored, by_number) = (Arc::clone(&reads), rlp.clone(), rlp.clone());
        let held = Arc::new(rlp.clone());
        let reader = Gov5CanonicalBlockReader::new(|| Ok(1), move |_| Ok(Some(by_number.clone())))
            .with_held_body(move |wanted| (wanted == memory).then(|| Arc::clone(&held)))
            .with_hash_reader(move |wanted| {
                count.fetch_add(1, SeqCst);
                Ok((wanted == hash).then(|| stored.clone()))
            });
        let peer = Some(PeerId::random());
        let second = ANSWER_BYTES_PER_SECOND as usize;
        let left = || {
            let of = reader.answer_rate.0.lock().unwrap();
            of.get(&peer).map_or(second as f64, |(left, _)| *left)
        };
        let free = || {
            let of = [
                &reader.by_hash_reads,
                &reader.store_reads,
                &reader.range_room,
            ];
            of.map(|shares| shares.all.available_permits())
        };
        let all = free();

        // Both roads count the block as it was read.
        reader.answer_rate.note(peer, second / 2);
        let before = left();
        let range = reader.clone().answering(peer);
        range.block_rlps_by_range(1..=1, u64::MAX).unwrap();
        let after = left();
        assert!(after < before + second as f64 / 4.0);
        let refilled = |since: std::time::Instant| since.elapsed().as_secs_f64() * second as f64;
        reader
            .answer_rate
            .0
            .lock()
            .unwrap()
            .insert(peer, (-1e9, Instant::now() + IN_TIME));
        range.block_rlps_by_range(1..=1, u64::MAX).unwrap();
        assert_eq!(left(), -1e9 - rlp.len() as f64, "a range");
        reader.answer_rate.0.lock().unwrap().clear();
        let since = std::time::Instant::now();
        let answer = ask_by_hash(reader.clone(), peer, hash).await.unwrap();
        assert_eq!(decode_chunked_block(&answer).unwrap(), rlp);
        let taken = second as f64 - left();
        assert!(
            taken > 0.0 && taken <= rlp.len() as f64 + refilled(since),
            "by hash"
        );

        // A part is being read when the bytes end, and requests come.
        let mut part = range.room_for_part(&RangeSent::default()).await.unwrap();
        let in_part = free();
        reads.store(0, SeqCst);
        let start = std::time::Instant::now();
        reader.answer_rate.note(peer, 3 * second);
        let asks: Vec<_> = (0..8)
            .map(|_| tokio::spawn(ask_by_hash(reader.clone(), peer, hash)))
            .collect();
        let next = tokio::spawn({
            let range = range.clone();
            async move { range.room_for_part(&RangeSent::default()).await.is_some() }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            (free(), reads.load(SeqCst)),
            (in_part, 0),
            "they hold nothing"
        );
        part.keep(&[]);
        drop(part);
        let other = ask_by_hash(reader.clone(), Some(PeerId::random()), hash);
        assert_eq!(decode_chunked_block(&other.await.unwrap()).unwrap(), rlp);
        assert!(start.elapsed() < Duration::from_secs(1), "another peer's");
        for ask in asks {
            let answer = ask.await.unwrap().unwrap();
            assert_eq!(decode_chunked_block(&answer).unwrap(), rlp);
        }
        assert!(next.await.unwrap());
        assert!(
            start.elapsed() >= Duration::from_millis(1900),
            "as it was paid"
        );
        until(|| free() == all).await;

        let ask = |wanted| ask_by_hash(reader.clone(), peer, wanted);
        assert_eq!(ask(missing).await.unwrap(), [1], "not here");
        reader.answer_rate.note(peer, 8 * second);
        let start = std::time::Instant::now();
        for wanted in [hash, memory, missing] {
            let answer = ask(wanted).await.unwrap();
            assert_eq!(answer, busy());
            let told = decode_chunked_block(&answer).unwrap_err().to_string();
            assert!(told.contains(SERVER_BUSY));
        }
        assert!(start.elapsed() < Duration::from_secs(1), "at once");
        let others = reader.clone();
        others.answer_rate.note(None, 8 * second);
        assert!(others.room_for_part(&RangeSent::default()).await.is_none());
    }

    /// A stored body above the largest size is a miss, after one read.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stored_body_over_the_largest_size_is_a_miss() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let reads = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        let reader =
            Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None)).with_hash_reader(move |_| {
                count.fetch_add(1, SeqCst);
                Ok(Some(vec![0; MAX_GOV5_BLOCK_SIZE + 1]))
            });
        for (read, whose) in [(1, None), (2, Some(PeerId::random()))] {
            let answer = ask_by_hash(reader.clone(), whose, B256::ZERO).await;
            assert_eq!(answer.unwrap(), [1]);
            assert_eq!(reads.load(SeqCst), read);
        }
    }

    /// With every place, all room and all turns in use, each request of a listed
    /// peer has its block in time and everything comes back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn requests_by_hash_end_when_everything_is_in_use() {
        let (hash, rlp) = range_block(1, B256::ZERO);
        let stored = rlp.clone();
        let reader =
            Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None)).with_hash_reader(move |_| {
                std::thread::sleep(std::time::Duration::from_millis(2));
                Ok(Some(stored.clone()))
            });
        // Room for two answers of a listed peer and one of all others.
        let codec = Gov5BlockByHashCodec {
            answers: Arc::new(Shares::answers(answer_bytes(rlp.len()))),
            ..Default::default()
        };
        let counts = [
            Arc::clone(&reader.by_hash_reads),
            Arc::clone(&codec.answers),
            Arc::clone(&reader.store_reads),
        ];
        let free = || {
            counts
                .each_ref()
                .map(|shares| shares.all.available_permits())
        };
        let all = free();
        let held: Vec<_> = counts
            .iter()
            .zip(all)
            .map(|(shares, all)| shares.all.try_acquire_many(all as u32).unwrap())
            .collect();
        let peers: Vec<_> = (0..6).map(|_| Some(PeerId::random())).collect();
        let mut asks = Vec::new();
        for at in 0..96 {
            let whose = peers.get(at % 7).copied().flatten();
            let ask = ask_with(codec.clone(), reader.clone(), whose, hash);
            asks.push((whose, tokio::spawn(ask)));
        }
        until(|| counts[0].of.lock().unwrap().len() >= peers.len()).await;
        // One after the other, so that each of them is what is waited for.
        for held in held {
            drop(held);
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        for (whose, ask) in asks {
            let answer = tokio::time::timeout(IN_TIME, ask).await.unwrap();
            let answer = answer.unwrap().unwrap();
            // An unlisted one may find no room, and is told so at once.
            if whose.is_some() || answer != busy() {
                assert_eq!(decode_chunked_block(&answer).unwrap(), rlp);
            }
        }
        until(|| free() == all).await;
    }

    /// A peer that takes a refusal, and nothing of a body.
    struct TakesNoBody;

    impl AsyncWrite for TakesNoBody {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            if data.len() <= busy().len() {
                Poll::Ready(Ok(data.len()))
            } else {
                Poll::Pending
            }
        }
        fn poll_flush(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_close(
            self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    /// Bytes that cannot be compressed.
    fn noise(len: usize) -> Arc<Vec<u8>> {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let words = std::iter::repeat_with(|| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed.to_le_bytes()
        });
        Arc::new(words.flatten().take(len).collect())
    }

    /// Unlisted peers that take nothing of their answers, and two listed ones
    /// that do the same, fill their shares and no more: another listed peer has
    /// its block in time. What they held comes back with their connections.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_readers_leave_a_listed_peer_its_share() {
        let rlp = noise(100_000);
        let answers = Arc::new(Shares::answers(answer_bytes(rlp.len())));
        let all = answers.all.available_permits();
        let (head, body) = chunked_block(&rlp, [0; 4]).unwrap();
        let one = head.len() + body.capacity();
        let answer = |whose| {
            let mut codec = Gov5BlockByHashCodec {
                answers: Arc::clone(&answers),
                ..Default::default()
            };
            let response = Gov5BlockByHashResponse {
                rlp: Arc::clone(&rlp),
                whose,
                ..Default::default()
            };
            async move {
                let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
                let mut wire = futures::io::Cursor::new(Vec::new());
                let written = codec.write_response(&protocol, &mut wire, response);
                written.await.map(|()| wire.into_inner())
            }
        };
        let slow = |whose| {
            let mut codec = Gov5BlockByHashCodec {
                answers: Arc::clone(&answers),
                ..Default::default()
            };
            let response = Gov5BlockByHashResponse {
                rlp: Arc::clone(&rlp),
                whose,
                ..Default::default()
            };
            tokio::spawn(async move {
                let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
                let _ = codec
                    .write_response(&protocol, &mut TakesNoBody, response)
                    .await;
            })
        };
        // Those that are not written hold their encoded bytes, the others ended.
        let settled = |asks: &[tokio::task::JoinHandle<()>]| {
            let open = asks.iter().filter(|ask| !ask.is_finished()).count();
            Some(answers.all.available_permits()) == all.checked_sub(open * one)
        };
        let mut asks: Vec<_> = (0..20).map(|_| slow(None)).collect();
        until(|| settled(&asks) && asks.iter().any(|ask| ask.is_finished())).await;
        for whose in [PeerId::random(), PeerId::random()] {
            asks.extend((0..8).map(|_| slow(Some(whose))));
        }
        // Three encoded bodies of each: a fourth has no room to be encoded.
        until(|| answers.all.available_permits() == all - 7 * one).await;

        let start = Instant::now();
        let served = answer(Some(PeerId::random())).await.unwrap();
        assert_eq!(decode_chunked_block(&served).unwrap(), *rlp);
        assert!(start.elapsed() < BY_HASH_WAIT / 2, "in time");
        assert_eq!(answer(None).await.unwrap(), busy(), "at once");

        asks.iter().for_each(|ask| ask.abort());
        until(|| answers.all.available_permits() == all).await;
        let served = answer(None).await.unwrap();
        assert_eq!(decode_chunked_block(&served).unwrap(), *rlp);
        assert_eq!(answers.all.available_permits(), all);
    }

    /// A block of the largest size has room in every share.
    #[test]
    fn a_largest_answer_has_room() {
        let rlp = noise(MAX_GOV5_BLOCK_SIZE);
        let (head, body) = chunked_block(&rlp, [0; 4]).unwrap();
        let counted = answer_bytes(rlp.len());
        assert!(rlp.len() + head.len() + body.capacity() <= counted);
        let answers = Gov5BlockByHashCodec::default().answers;
        assert!(counted <= answers.others.min(answers.listed));
        assert!(answers.others + answers.listed <= answers.all.available_permits());
    }

    /// Answers being read count packed and unpacked, in the room that all share;
    /// without room one fails, but not one of less than a MiB.
    #[tokio::test]
    async fn answers_being_read_share_their_room() {
        use futures::{FutureExt, io::Cursor};
        let codec = Gov5BlockByHashCodec {
            reading: Arc::new(Semaphore::new(6)),
            ..Default::default()
        };
        let reading = codec.reading.clone();
        let wire = |rlp: &[u8]| encode_chunked_block(rlp, [0; 4]).unwrap();
        // Two MiB packed in whole, three unpacked.
        let block = noise(5 * MIB / 2);
        let whole = wire(&block);
        let (small, packed) = (wire(&noise(MIB - 1024)), wire(&vec![0; 7 * MIB]));
        assert!(packed.len() < MIB);
        let read = codec.read_answer(&mut Cursor::new(&whole)).await.unwrap();
        assert_eq!(read, *block);
        assert_eq!(reading.available_permits(), 6, "given back");
        let refused = codec.read_answer(&mut Cursor::new(&packed)).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("no room"), "by what it declares");

        // A clone of another connection, whose peer stops in the middle.
        let silence = stream::pending::<io::Result<Vec<u8>>>().into_async_read();
        let mut stops = Cursor::new(&whole[..2 * MIB + 9]).chain(silence);
        let other = codec.clone();
        let mut slow = Box::pin(other.read_answer(&mut stops));
        assert!(slow.as_mut().now_or_never().is_none());
        assert_eq!(reading.available_permits(), 4);
        assert!(codec.read_answer(&mut Cursor::new(&whole)).await.is_err());
        assert!(codec.read_answer(&mut Cursor::new(&small)).await.is_ok());
        drop(slow);
        assert_eq!(reading.available_permits(), 6);

        // One of the largest size fits beside two others.
        let largest = (MAX_SNAPPY_FRAME_SIZE + MAX_GOV5_BLOCK_SIZE).div_ceil(MIB);
        assert!(3 * largest <= BY_HASH_READING_MIB);
    }

    /// Asks as any client does and then reads nothing.
    #[derive(Clone, Default)]
    struct ReadsNothing;

    impl request_response::Codec for ReadsNothing {
        type Protocol = StreamProtocol;
        type Request = ();
        type Response = ();
        async fn read_request<T>(&mut self, _: &StreamProtocol, _: &mut T) -> io::Result<()>
        where
            T: AsyncRead + Unpin + Send,
        {
            Ok(())
        }
        async fn read_response<T>(&mut self, _: &StreamProtocol, _: &mut T) -> io::Result<()>
        where
            T: AsyncRead + Unpin + Send,
        {
            std::future::pending().await
        }
        async fn write_request<T>(
            &mut self,
            _: &StreamProtocol,
            io: &mut T,
            (): (),
        ) -> io::Result<()>
        where
            T: AsyncWrite + Unpin + Send,
        {
            io.write_all(&[7; 32]).await
        }
        async fn write_response<T>(
            &mut self,
            _: &StreamProtocol,
            _: &mut T,
            (): (),
        ) -> io::Result<()>
        where
            T: AsyncWrite + Unpin + Send,
        {
            Ok(())
        }
    }

    /// Over a real connection, with the limits of the node: the bytes of an
    /// answer that is not read come back after 30 s, the connection stays.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_bytes_of_a_slow_reader_come_back() {
        use libp2p::{SwarmBuilder, swarm::SwarmEvent};
        use request_response::{
            Behaviour, Config, Event, InboundFailure, Message, ProtocolSupport,
        };
        let minutes = std::time::Duration::from_secs(300);
        let codec = Gov5BlockByHashCodec::default();
        let answers = Arc::clone(&codec.answers);
        let all = answers.all.available_permits();
        let mut server = SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_quic()
            .with_behaviour(|_| crate::transport::block_by_hash_behaviour(codec))
            .unwrap()
            .with_swarm_config(|config| config.with_idle_connection_timeout(minutes))
            .build();
        let mut client = SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_quic()
            .with_behaviour(|_| {
                let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
                Behaviour::<ReadsNothing>::new(
                    [(protocol, ProtocolSupport::Outbound)],
                    Config::default().with_request_timeout(minutes),
                )
            })
            .unwrap()
            .with_swarm_config(|config| config.with_idle_connection_timeout(minutes))
            .build();
        let member = *server.local_peer_id();
        server
            .listen_on("/ip4/127.0.0.1/udp/0/quic-v1".parse().unwrap())
            .unwrap();
        // More than the windows of a stream hold.
        let rlp = noise(48 << 20);
        let (mut asked, mut held) = (None, false);
        tokio::time::timeout(std::time::Duration::from_secs(90), async {
            loop {
                tokio::select! {
                    event = server.select_next_some() => match event {
                        SwarmEvent::NewListenAddr { address, .. } => client.dial(address).unwrap(),
                        SwarmEvent::ConnectionClosed { .. } => panic!("the connection stays"),
                        SwarmEvent::Behaviour(Event::Message {
                            message: Message::Request { request, channel, .. },
                            ..
                        }) => {
                            assert_eq!(request.block_hash, B256::repeat_byte(7));
                            asked = Some(Instant::now());
                            let response = Gov5BlockByHashResponse {
                                rlp: Arc::clone(&rlp),
                                ..Default::default()
                            };
                            let by_hash = server.behaviour_mut();
                            assert!(by_hash.send_response(channel, response).is_ok());
                        }
                        SwarmEvent::Behaviour(Event::InboundFailure { error, .. }) => {
                            assert!(matches!(error, InboundFailure::Timeout), "{error}");
                            break;
                        }
                        SwarmEvent::Behaviour(Event::ResponseSent { .. }) => panic!("not read"),
                        _ => {}
                    },
                    event = client.select_next_some() => {
                        if let SwarmEvent::ConnectionEstablished { .. } = event {
                            client.behaviour_mut().send_request(&member, ());
                        }
                    }
                    () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                        held |= answers.all.available_permits() < all;
                    }
                }
            }
        })
        .await
        .expect("the answer is given up");
        assert!(held, "counted while it was on its way");
        let took = asked.unwrap().elapsed();
        assert!(took > std::time::Duration::from_secs(25), "{took:?}");
        until(|| answers.all.available_permits() == all).await;
    }

    /// A body kept apart answers its hash, and no range, number or header.
    #[test]
    fn a_kept_body_answers_by_hash_only() {
        let (hash, rlp) = range_block(1, B256::ZERO);
        let kept = Arc::new(rlp.clone());
        let reader = Gov5CanonicalBlockReader::new(|| Ok(1), |_| Ok(None))
            .with_kept_body(move |_, wanted| (wanted == hash).then(|| Arc::clone(&kept)));
        let peer = Some(PeerId::random());
        assert_eq!(*reader.block_rlp_for(peer, hash).unwrap().unwrap(), rlp);
        assert!(reader.block_rlp_for(peer, B256::ZERO).unwrap().is_none());
        let (blocks, end) = reader.block_rlps_by_range(0..=2, u64::MAX).unwrap();
        assert!(blocks.is_empty() && end == PartEnd::Blocks);
        assert!(reader.header_rlps_by_range(0..=2).unwrap().is_empty());
        assert!(reader.block_rlp_by_number(1).unwrap().is_none());
    }

    #[test]
    fn block_by_hash_response_roundtrips_and_cache_miss_fails_closed() {
        let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
        let mut writer = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(Gov5BlockByHashCodec::default().write_response(
            &protocol,
            &mut writer,
            Gov5BlockByHashResponse {
                rlp: b"block-rlp".to_vec().into(),
                ..Default::default()
            },
        ))
        .unwrap();
        assert_eq!(
            decode_chunked_block(&writer.into_inner()).unwrap(),
            b"block-rlp"
        );

        let mut miss = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(Gov5BlockByHashCodec::default().write_response(
            &protocol,
            &mut miss,
            Gov5BlockByHashResponse::default(),
        ))
        .unwrap();
        assert!(decode_chunked_block(&miss.into_inner()).is_err());
    }

    #[test]
    fn block_by_hash_roundtrips_a_large_block_without_weakening_the_bound() {
        let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut large = vec![0u8; 24 * 1024 * 1024];
        for byte in &mut large {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            *byte = seed as u8;
        }
        let mut wire = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(Gov5BlockByHashCodec::default().write_response(
            &protocol,
            &mut wire,
            Gov5BlockByHashResponse { rlp: large.clone().into(), ..Default::default() },
        ))
        .unwrap();
        let decoded = futures::executor::block_on(
            Gov5BlockByHashCodec::default()
                .read_response(&protocol, &mut futures::io::Cursor::new(wire.into_inner())),
        )
        .unwrap();
        assert_eq!(*decoded.rlp, large);
    }

    #[test]
    fn block_by_hash_rejects_payloads_above_64_mib() {
        let oversized = vec![0u8; 64 * 1024 * 1024 + 1];
        let error = encode_chunked_block(&oversized, [1, 2, 3, 4]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        let mut encoded = vec![0, 1, 2, 3, 4];
        encode_uvarint(oversized.len(), &mut encoded);
        let error = decode_chunked_block(&encoded).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn hotstuff_direct_codec_preserves_exact_one_way_payload() {
        let protocol = StreamProtocol::new(GOV5_HOTSTUFF_DIRECT_PROTOCOL);
        let payload = vec![0xff, 0x06, 0, 0, 0, 0x42, 0x24];
        let mut writer = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(Gov5HotstuffDirectCodec.write_request(
            &protocol,
            &mut writer,
            Gov5HotstuffDirectRequest {
                data: payload.clone(),
            },
        ))
        .unwrap();
        assert_eq!(writer.into_inner(), payload);

        let mut reader = futures::io::Cursor::new(payload.clone());
        let decoded = futures::executor::block_on(
            Gov5HotstuffDirectCodec.read_request(&protocol, &mut reader),
        )
        .unwrap();
        assert_eq!(decoded.data, payload);
    }

    #[test]
    fn rejects_declared_length_mismatch() {
        let mut encoded = chunk(b"block-rlp");
        encoded[5] += 1;
        assert!(decode_chunked_block(&encoded).is_err());
    }

    /// A peer controls both the declared length and the Snappy frame, and the
    /// two need not agree. Repetitive input compresses about 21x here, so
    /// decoding to the end of the frame — rather than to the declaration — lets
    /// one wire-legal response allocate far beyond its declared block length;
    /// every concurrent request multiplies that. Stop at the
    /// declaration instead.
    #[test]
    fn rejects_snappy_expansion_beyond_the_declared_length() {
        const DECODED_BYTES: usize = 16 * 1024 * 1024;
        let mut frame = FrameEncoder::new(Vec::new());
        frame.write_all(&vec![0u8; DECODED_BYTES]).unwrap();
        let compressed = frame.into_inner().unwrap();
        assert!(
            compressed.len() < MAX_GOV5_BLOCK_SIZE,
            "the bomb must fit inside a wire-legal frame to be a real attack: {} bytes",
            compressed.len()
        );

        let mut encoded = vec![0, 1, 2, 3, 4];
        encode_uvarint(9, &mut encoded);
        encoded.extend_from_slice(&compressed);

        let error = decode_chunked_block(&encoded).expect_err("expansion must be rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn bodies_by_range_request_matches_gov5_ssz_and_framing() {
        let request = Gov5BodiesByRangeRequest {
            start: 7,
            count: 1024,
            step: 1,
        };
        let ssz = request.to_ssz();
        assert_eq!(&ssz[..4], &20u32.to_le_bytes());
        assert_eq!(&ssz[4..12], &1024u64.to_le_bytes());
        assert_eq!(&ssz[12..20], &1u64.to_le_bytes());
        assert_eq!(&ssz[20..44], &[0u8; 24]);
        assert_eq!(&ssz[44..52], &7u64.to_le_bytes());

        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(
            Gov5BodiesByRangeCodec.write_request(&protocol, &mut wire, request),
        )
        .unwrap();
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        assert_eq!(
            futures::executor::block_on(Gov5BodiesByRangeCodec.read_request(&protocol, &mut wire))
                .unwrap(),
            request
        );
    }

    #[test]
    fn bodies_by_range_rejects_invalid_count_step_and_overflow() {
        for request in [
            Gov5BodiesByRangeRequest {
                start: 0,
                count: 0,
                step: 1,
            },
            Gov5BodiesByRangeRequest {
                start: 0,
                count: MAX_GOV5_RANGE_BLOCKS + 1,
                step: 1,
            },
            Gov5BodiesByRangeRequest {
                start: 0,
                count: 1,
                step: 0,
            },
            Gov5BodiesByRangeRequest {
                start: 0,
                count: 1,
                step: MAX_GOV5_RANGE_BLOCKS + 1,
            },
            Gov5BodiesByRangeRequest {
                start: 0,
                count: 514,
                step: 2,
            },
            Gov5BodiesByRangeRequest {
                start: u64::MAX,
                count: 2,
                step: 1,
            },
        ] {
            assert!(request.validate().is_err(), "accepted {request:?}");
        }
    }

    #[test]
    fn bodies_by_range_matches_gov5_step_normalization() {
        let request = Gov5BodiesByRangeRequest {
            start: 10,
            count: 2,
            step: 2,
        };
        request.validate().unwrap();

        let (hash_10, block_10) = range_block(10, B256::repeat_byte(9));
        let (_, block_11) = range_block(11, hash_10);
        let expected = [block_10, block_11];
        let stored: Arc<HashMap<u64, Vec<u8>>> =
            Arc::new([(10, expected[0].clone()), (11, expected[1].clone())].into());
        let blocks = Arc::clone(&stored);
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(11),
            move |number| Ok(blocks.get(&number).cloned()),
        );
        let response = Gov5BodiesByRangeResponse::Stream {
            request,
            fork_digest: [1, 2, 3, 4],
            reader,
        };
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(
            Gov5BodiesByRangeCodec.write_response(&protocol, &mut wire, response),
        )
        .unwrap();
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        let Gov5BodiesByRangeResponse::Blocks(decoded) =
            futures::executor::block_on(Gov5BodiesByRangeCodec.read_response(&protocol, &mut wire))
                .unwrap()
        else {
            panic!("expected block response");
        };
        assert_eq!(
            decoded
                .into_iter()
                .map(|chunk| chunk.rlp)
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn bodies_by_range_streams_persistent_blocks_and_checks_continuity() {
        let (_, block_10) = range_block(10, B256::repeat_byte(9));
        let (hash_10, _) = range_block(10, B256::repeat_byte(9));
        let (_, block_11) = range_block(11, hash_10);
        let (hash_11, _) = range_block(11, hash_10);
        let (_, block_12) = range_block(12, hash_11);
        let expected = vec![block_10, block_11, block_12];
        let stored: Arc<HashMap<u64, Vec<u8>>> = Arc::new(
            expected
                .iter()
                .cloned()
                .enumerate()
                .map(|(offset, block)| (10 + offset as u64, block))
                .collect(),
        );
        let blocks = Arc::clone(&stored);
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(12),
            move |number| Ok(blocks.get(&number).cloned()),
        );
        let response = Gov5BodiesByRangeResponse::Stream {
            request: Gov5BodiesByRangeRequest {
                start: 10,
                count: 3,
                step: 1,
            },
            fork_digest: [1, 2, 3, 4],
            reader,
        };
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(
            Gov5BodiesByRangeCodec.write_response(&protocol, &mut wire, response),
        )
        .unwrap();
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        let decoded =
            futures::executor::block_on(Gov5BodiesByRangeCodec.read_response(&protocol, &mut wire))
                .unwrap();
        let Gov5BodiesByRangeResponse::Blocks(decoded) = decoded else {
            panic!("expected block response");
        };
        assert_eq!(decoded.len(), 3);
        assert_eq!(
            decoded
                .into_iter()
                .map(|chunk| chunk.rlp)
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn bodies_by_range_truncates_a_disjoint_canonical_sequence() {
        let (_, block_10) = range_block(10, B256::repeat_byte(9));
        let (_, disjoint_block_11) = range_block(11, B256::repeat_byte(7));
        let stored: Arc<HashMap<u64, Vec<u8>>> =
            Arc::new([(10, block_10.clone()), (11, disjoint_block_11)].into());
        let blocks = Arc::clone(&stored);
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(11),
            move |number| Ok(blocks.get(&number).cloned()),
        );
        let response = Gov5BodiesByRangeResponse::Stream {
            request: Gov5BodiesByRangeRequest {
                start: 10,
                count: 2,
                step: 1,
            },
            fork_digest: [1, 2, 3, 4],
            reader,
        };
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(
            Gov5BodiesByRangeCodec.write_response(&protocol, &mut wire, response),
        )
        .unwrap();
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        let Gov5BodiesByRangeResponse::Blocks(decoded) =
            futures::executor::block_on(Gov5BodiesByRangeCodec.read_response(&protocol, &mut wire))
                .unwrap()
        else {
            panic!("expected block response");
        };
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].rlp, block_10);
    }

    /// Per-chunk limits alone let a peer push 1024 x 64 MiB through one
    /// response. The whole response has a decoded budget; the chunk that
    /// would cross it is refused from its declared length.
    #[test]
    fn bodies_by_range_response_is_bounded_as_a_whole() {
        let mut parent = B256::repeat_byte(9);
        let mut blocks = Vec::new();
        for number in 1..=4u64 {
            let (hash, block) = range_block(number, parent);
            blocks.push(Gov5RangeBlockChunk {
                fork_digest: [1, 2, 3, 4],
                rlp: block,
            });
            parent = hash;
        }
        let total: usize = blocks.iter().map(|chunk| chunk.rlp.len()).sum();
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(Gov5BodiesByRangeCodec.write_response(
            &protocol,
            &mut wire,
            Gov5BodiesByRangeResponse::Blocks(blocks.clone()),
        ))
        .unwrap();
        let wire = wire.into_inner();

        let mut exact = futures::io::Cursor::new(wire.clone());
        let Gov5BodiesByRangeResponse::Blocks(decoded) =
            futures::executor::block_on(read_range_response(&mut exact, total)).unwrap()
        else {
            panic!("expected block response");
        };
        assert_eq!(decoded.len(), 4, "a response exactly on budget is accepted");

        // One byte short: the chunk that would cross the budget is refused
        // from its declared length and the reply ends with the prefix.
        let mut short = futures::io::Cursor::new(wire.clone());
        let Gov5BodiesByRangeResponse::Blocks(prefix) =
            futures::executor::block_on(read_range_response(&mut short, total - 1)).unwrap()
        else {
            panic!("expected the received prefix");
        };
        assert_eq!(prefix, blocks[..3].to_vec());

        // A budget below the first block refuses the reply as a whole.
        let mut tiny = futures::io::Cursor::new(wire.clone());
        let error = futures::executor::block_on(read_range_response(&mut tiny, 1))
            .expect_err("a first block over budget must be refused");
        assert!(
            error.to_string().contains("decoded budget"),
            "unexpected error: {error}"
        );

        let mut production = futures::io::Cursor::new(wire);
        assert!(
            futures::executor::block_on(
                Gov5BodiesByRangeCodec.read_response(&protocol, &mut production)
            )
            .is_ok(),
            "the production budget ({MAX_GOV5_RANGE_RESPONSE_BYTES} bytes) admits a small response"
        );
        assert_eq!(
            MAX_GOV5_RANGE_RESPONSE_BYTES,
            crate::finalized_range::MAX_MATERIALIZED_FINALIZED_RANGE_BYTES
        );
    }

    /// Under a Tokio runtime batches are built on blocking threads, each after the
    /// one before it is written; a ranged reader is asked for whole batches
    /// and a missing block on a batch boundary ends the stream cleanly (EOF)
    /// after the linked prefix, with no error chunk (N42 sync standard W2).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bodies_by_range_reads_batches_on_blocking_threads() {
        let missing = 2 * GOV5_RANGE_BATCH_BLOCKS + 1;
        let mut parent = B256::repeat_byte(9);
        let mut stored = HashMap::new();
        for number in 1..=3 * GOV5_RANGE_BATCH_BLOCKS {
            let (hash, block) = range_block(number, parent);
            if number != missing {
                stored.insert(number, block);
            }
            parent = hash;
        }
        let stored = Arc::new(stored);
        let reader_blocks = Arc::clone(&stored);
        let range_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed_calls = Arc::clone(&range_calls);
        let reader = Gov5CanonicalBlockReader::new_ranged(
            || Ok(3 * GOV5_RANGE_BATCH_BLOCKS),
            move |numbers, take| {
                observed_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(
                    numbers.end() - numbers.start() < GOV5_RANGE_BATCH_BLOCKS,
                    "a batch never exceeds {GOV5_RANGE_BATCH_BLOCKS} blocks: {numbers:?}"
                );
                hand_over(numbers, |number| reader_blocks.get(&number).cloned(), take)
            },
        );
        assert_eq!(
            reader.block_rlp_by_number(1).unwrap(),
            stored.get(&1).cloned()
        );
        assert_eq!(reader.block_rlp_by_number(missing).unwrap(), None);

        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let response = Gov5BodiesByRangeResponse::Stream {
            request: Gov5BodiesByRangeRequest {
                start: 1,
                count: 3 * GOV5_RANGE_BATCH_BLOCKS,
                step: 1,
            },
            fork_digest: [1, 2, 3, 4],
            reader,
        };
        let mut wire = futures::io::Cursor::new(Vec::new());
        Gov5BodiesByRangeCodec
            .write_response(&protocol, &mut wire, response)
            .await
            .unwrap();
        assert!(
            range_calls.load(std::sync::atomic::Ordering::SeqCst) >= 3,
            "three batches were requested"
        );

        // The linked prefix comes back as blocks and the stream then ends.
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        let mut blocks = Vec::new();
        loop {
            let mut status = [0u8; 1];
            match wire.read(&mut status).await.unwrap() {
                0 => break,
                1 if status[0] == 0 => {}
                1 => panic!("no error chunk after a served prefix, got code {}", status[0]),
                _ => unreachable!(),
            }
            let mut fork_digest = [0u8; 4];
            wire.read_exact(&mut fork_digest).await.unwrap();
            blocks.push(
                read_framed_payload(
                    &mut wire,
                    MAX_GOV5_RANGE_WIRE_SIZE,
                    MAX_GOV5_RANGE_BLOCK_SIZE,
                )
                .await
                .unwrap(),
            );
        }
        assert_eq!(blocks.len() as u64, missing - 1);
        assert_eq!(blocks[0], stored[&1]);
        assert_eq!(blocks.last().unwrap(), &stored[&(missing - 1)]);
    }

    /// Before the first block a missing block is still reported with the
    /// gov5 "block not found" error chunk; after one it is a clean stop.
    /// Sync standard section 4.3: a requester keeps the blocks it received
    /// before an error chunk, a bare code byte or a broken stream, and still
    /// sees an error-only reply as a refusal.
    #[test]
    fn range_client_keeps_the_prefix_before_an_early_end() {
        let mut parent = B256::repeat_byte(9);
        let mut chunks = Vec::new();
        for number in 1..=2u64 {
            let (hash, rlp) = range_block(number, parent);
            chunks.push(Gov5RangeBlockChunk {
                fork_digest: [1, 2, 3, 4],
                rlp,
            });
            parent = hash;
        }
        let mut prefix_wire = Vec::new();
        for chunk in &chunks {
            prefix_wire.extend(encode_range_chunk(chunk).unwrap());
        }
        let read = |wire: Vec<u8>| {
            futures::executor::block_on(read_range_response(
                &mut futures::io::Cursor::new(wire),
                MAX_GOV5_RANGE_RESPONSE_BYTES,
            ))
        };

        let mut error_after = prefix_wire.clone();
        error_after.extend(encode_range_error(2, "block not found").unwrap());
        let Gov5BodiesByRangeResponse::Blocks(kept) = read(error_after).unwrap() else {
            panic!("error chunk after a prefix must keep the prefix");
        };
        assert_eq!(kept, chunks);

        let mut bare_after = prefix_wire.clone();
        bare_after.push(1);
        let Gov5BodiesByRangeResponse::Blocks(kept) = read(bare_after).unwrap() else {
            panic!("bare code after a prefix must keep the prefix");
        };
        assert_eq!(kept, chunks);

        let third = encode_range_chunk(&chunks[0]).unwrap();
        let mut broken = prefix_wire.clone();
        broken.extend_from_slice(&third[..third.len() / 2]);
        let Gov5BodiesByRangeResponse::Blocks(kept) = read(broken).unwrap() else {
            panic!("a stream broken mid-chunk must keep the prefix");
        };
        assert_eq!(kept, chunks);

        let refusal = read(encode_range_error(1, "busy").unwrap()).unwrap();
        assert!(matches!(
            refusal,
            Gov5BodiesByRangeResponse::Error { code: 1, ref message } if message == "busy"
        ));
        assert!(matches!(
            read(vec![2]).unwrap(),
            Gov5BodiesByRangeResponse::Error { code: 2, .. }
        ));
        assert!(
            read(prefix_wire[..3].to_vec()).is_err(),
            "nothing usable before the first block"
        );
    }

    /// PR 8: a Profile-1 chain is served by range and by hash (24-element
    /// headers); the server's check reads either layout.
    #[test]
    fn range_and_hash_serve_profile1_blocks() {
        let v1: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json"),
            )
            .unwrap(),
        )
        .unwrap();
        let raw = alloy_primitives::hex::decode(v1["headers"][0]["rlp"].as_str().unwrap()).unwrap();
        let mut header = n42_chainspec::profile1::Profile1Header::decode(&raw).unwrap();
        header.header.transactions_root = alloy_consensus::EMPTY_ROOT_HASH;
        header.header.withdrawals_root = Some(n42_consensus::gov5_native_rewards_root(&[]));
        let rlp = crate::gov5_block::encode_profile1_block_rlp(&header, &[], &[]);
        assert!(crate::gov5_block::decode_gov5_block_rlp(&rlp).is_err(), "not gov5's layout");
        let decoded = crate::gov5_block::decode_profile1_block_rlp(&rlp).unwrap();
        let number = decoded.header.number;
        let served = rlp.clone();
        let by_hash = rlp.clone();
        let reader = Gov5CanonicalBlockReader::new_ranged(
            move || Ok(number),
            move |numbers, take| {
                hand_over(numbers, |n| (n == number).then(|| served.clone()), take)
            },
        )
        .with_hash_reader(move |_| Ok(Some(by_hash.clone())));
        let batch =
            build_gov5_range_batch(&reader, number..=number, [1, 2, 3, 4], RangeSent::default())
                .unwrap();
        assert_eq!(batch.sent.blocks, 1);
        assert_eq!(batch.frames[0][0], 0, "the block is served, not an error chunk");
        assert_eq!(batch.sent.last_hash, Some(decoded.block_hash));
        assert_eq!(reader.block_rlp_by_hash(decoded.block_hash).unwrap(), Some(rlp));
    }

    /// A source of [`Gov5CanonicalBlockReader::new_ranged`].
    fn hand_over(
        numbers: std::ops::RangeInclusive<u64>,
        block: impl Fn(u64) -> Option<Vec<u8>>,
        take: &mut dyn FnMut(Vec<u8>) -> bool,
    ) -> Result<(), String> {
        for rlp in numbers.map_while(block) {
            if !take(rlp) {
                break;
            }
        }
        Ok(())
    }

    /// Six linked blocks of the same size, from 1, and a reader of them that
    /// counts what it reads.
    fn six_blocks() -> (
        Vec<Vec<u8>>,
        Arc<std::sync::atomic::AtomicUsize>,
        Gov5CanonicalBlockReader,
    ) {
        let mut parent = B256::repeat_byte(9);
        let mut blocks = Vec::new();
        for number in 1..=6 {
            let (hash, block) = range_block(number, parent);
            parent = hash;
            blocks.push(block);
        }
        assert!(blocks.iter().all(|block| block.len() == blocks[0].len()));
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (stored, count) = (blocks.clone(), Arc::clone(&reads));
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(6),
            move |number| {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(stored.get(number as usize - 1).cloned())
            },
        );
        (blocks, reads, reader)
    }

    fn range_stream(reader: &Gov5CanonicalBlockReader, count: u64) -> Gov5BodiesByRangeResponse {
        Gov5BodiesByRangeResponse::Stream {
            request: Gov5BodiesByRangeRequest {
                start: 1,
                count,
                step: 1,
            },
            fork_digest: [1, 2, 3, 4],
            reader: reader.clone(),
        }
    }

    /// The answer as this node's own asker reads it.
    async fn range_answer(
        reader: Gov5CanonicalBlockReader,
        count: u64,
    ) -> Gov5BodiesByRangeResponse {
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        let response = range_stream(&reader, count);
        Gov5BodiesByRangeCodec
            .write_response(&protocol, &mut wire, response)
            .await
            .unwrap();
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        Gov5BodiesByRangeCodec
            .read_response(&protocol, &mut wire)
            .await
            .unwrap()
    }

    /// A range answer ends at its bytes, never before the second block, and no
    /// more is read than the block that does not fit.
    #[test]
    fn a_range_answer_ends_at_its_bytes_after_two_blocks() {
        let (blocks, reads, reader) = six_blocks();
        let one = blocks[0].len() as u64;
        for (bytes, count, sent, read) in [
            (1, 6, 2, 2),
            (one, 6, 2, 2),
            (2 * one - 1, 6, 2, 3),
            (3 * one, 6, 3, 3),
            (4 * one - 1, 6, 3, 4),
            (RANGE_ANSWER_BYTES, 6, 6, 6),
            (1, 1, 1, 1),
        ] {
            reads.store(0, std::sync::atomic::Ordering::SeqCst);
            let reader = reader.clone().with_range_bytes(bytes);
            let answer = futures::executor::block_on(range_answer(reader, count));
            let Gov5BodiesByRangeResponse::Blocks(answer) = answer else {
                panic!("blocks for {bytes} bytes");
            };
            let answer: Vec<_> = answer.into_iter().map(|chunk| chunk.rlp).collect();
            assert_eq!(answer, blocks[..sent], "{bytes} bytes");
            let reads = reads.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(reads, read, "read for {bytes} bytes");
        }
    }

    /// A part ends with the block that brings it to its bytes, and the answer goes
    /// on with the next one until its own bytes or the last block, over `/1` and
    /// `/2`. No block is read twice.
    #[test]
    fn a_range_answer_goes_on_after_the_bytes_of_a_part() {
        use crate::sync_v11::{
            Gov5BodiesByRangeV2Codec, RangeEnd, RangeV2Request, RangeV2Response, end_reason,
            range_v2_response,
        };
        let (blocks, _, _) = six_blocks();
        let one = blocks[0].len() as u64;
        let (cut, complete) = (end_reason::BYTE_BUDGET, end_reason::COMPLETE);
        let most = RANGE_ANSWER_BYTES;
        // The bytes of a part and of the answer; the first block of each part,
        // the blocks read and those sent.
        for (part, bytes, starts, read, sent, reason) in [
            (1, most, vec![1, 2, 3, 4, 5, 6], 6, 6, complete),
            (one, most, vec![1, 2, 3, 4, 5, 6], 6, 6, complete),
            (one + 1, most, vec![1, 3, 5], 6, 6, complete),
            (4 * one, most, vec![1, 5], 6, 6, complete),
            (one + 1, 3 * one, vec![1, 3], 3, 3, cut),
            (one + 1, 4 * one - 1, vec![1, 3], 4, 3, cut),
            (one, 1, vec![1, 2], 2, 2, cut),
        ] {
            let case = format!("{part} bytes a part, {bytes} in all");
            let started = Arc::new(std::sync::Mutex::new(Vec::new()));
            let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (at, count, stored) = (Arc::clone(&started), Arc::clone(&reads), blocks.clone());
            let reader = Gov5CanonicalBlockReader::new_ranged(
                || Ok(6),
                move |numbers, take| {
                    at.lock().unwrap().push(*numbers.start());
                    let block = |number: u64| {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        stored.get(number as usize - 1).cloned()
                    };
                    hand_over(numbers, block, take)
                },
            )
            .with_part_bytes(part)
            .with_range_bytes(bytes);
            let seen = || {
                let starts = std::mem::take(&mut *started.lock().unwrap());
                (starts, reads.swap(0, std::sync::atomic::Ordering::SeqCst))
            };

            let answer = futures::executor::block_on(range_answer(reader.clone(), 6));
            let Gov5BodiesByRangeResponse::Blocks(answer) = answer else {
                panic!("{case}: blocks");
            };
            let answer: Vec<_> = answer.into_iter().map(|chunk| chunk.rlp).collect();
            assert_eq!(answer, blocks[..sent], "{case}");
            assert_eq!(seen(), (starts.clone(), read), "{case}");

            let request = RangeV2Request {
                start: 1,
                count: 6,
                max_bytes: 0,
                flags: 0,
            };
            let protocol = StreamProtocol::new(crate::sync_v11::GOV5_BODIES_BY_RANGE_V2_PROTOCOL);
            let mut codec = Gov5BodiesByRangeV2Codec;
            let mut wire = futures::io::Cursor::new(Vec::new());
            let response = range_v2_response(request, [0; 4], reader);
            let written = codec.write_response(&protocol, &mut wire, response);
            futures::executor::block_on(written).unwrap();
            let mut wire = futures::io::Cursor::new(wire.into_inner());
            let reply = codec.read_response(&protocol, &mut wire);
            let RangeV2Response::Reply(reply) = futures::executor::block_on(reply).unwrap() else {
                panic!("{case}: a reply");
            };
            let end = RangeEnd {
                next: 1 + sent as u64,
                served_bytes: sent as u64 * one,
                reason,
            };
            assert_eq!(reply.end, Some(end), "{case}");
            assert_eq!(seen(), (starts, read), "{case}, version 2");
        }
    }

    /// While all room, or every turn, is taken for more than 5 s, a listed peer
    /// waits and then has all its blocks, over `/1` and `/2`: it is never told of
    /// an end or refused where a block exists. The others are refused after 5 s,
    /// and don't wait for the room of a later part.
    #[tokio::test]
    async fn a_range_of_a_listed_peer_waits_for_room() {
        use crate::sync_v11::{
            Gov5BodiesByRangeV2Codec, RangeV2Request, RangeV2Response, end_reason,
            range_v2_response,
        };
        let (_, _, reader) = six_blocks();
        // One block a part, so that the first two are two parts.
        let reader = reader.with_range_bytes(1);
        let (room, turns) = (&reader.range_room, &reader.store_reads);
        let all = room.all.available_permits();
        assert!(room.listed >= 2 * RANGE_PART_ROOM && room.others >= RANGE_PART_ROOM);
        assert!(all <= 903 << 20, "the figure of the devlog");
        let second = |reader| async move {
            let request = RangeV2Request {
                start: 1,
                count: 2,
                max_bytes: 0,
                flags: 0,
            };
            let protocol = StreamProtocol::new(crate::sync_v11::GOV5_BODIES_BY_RANGE_V2_PROTOCOL);
            let mut wire = futures::io::Cursor::new(Vec::new());
            let response = range_v2_response(request, [0; 4], reader);
            let mut codec = Gov5BodiesByRangeV2Codec;
            let written = codec.write_response(&protocol, &mut wire, response);
            written.await.unwrap();
            let mut wire = futures::io::Cursor::new(wire.into_inner());
            codec.read_response(&protocol, &mut wire).await.unwrap()
        };
        for shares in [room, turns] {
            let count = shares.all.available_permits() as u32;
            let held = shares.all.try_acquire_many(count).unwrap();
            let listed = || reader.clone().answering(Some(PeerId::random()));
            let waits = (
                tokio::spawn(range_answer(listed(), 2)),
                tokio::spawn(second(listed())),
            );
            let later = tokio::spawn({
                let listed = listed();
                let sent = RangeSent {
                    blocks: RANGE_WHOLE_BLOCKS,
                    ..Default::default()
                };
                async move { listed.room_for_part(&sent).await.is_some() }
            });
            assert!(matches!(
                range_answer(reader.clone(), 2).await,
                Gov5BodiesByRangeResponse::Error { code: 1, .. }
            ));
            assert!(!waits.0.is_finished() && !waits.1.is_finished() && !later.is_finished());
            drop(held);
            let answer = tokio::time::timeout(IN_TIME, waits.0).await.unwrap();
            assert!(matches!(
                answer.unwrap(),
                Gov5BodiesByRangeResponse::Blocks(blocks) if blocks.len() == 2
            ));
            let answer = tokio::time::timeout(IN_TIME, waits.1).await.unwrap();
            let RangeV2Response::Reply(reply) = answer.unwrap() else {
                panic!("a reply");
            };
            let end = reply.end.unwrap();
            assert_eq!((end.next, end.reason), (3, end_reason::COMPLETE));
            assert!(later.await.unwrap(), "a later part has waited too");
        }
        assert_eq!(room.all.available_permits(), all);

        let _held = room.all.try_acquire_many(all as u32).unwrap();
        let sent = RangeSent {
            blocks: RANGE_WHOLE_BLOCKS,
            ..Default::default()
        };
        let later = reader.room_for_part(&sent);
        let later = tokio::time::timeout(std::time::Duration::from_secs(1), later);
        assert!(later.await.unwrap().is_none(), "at once");
    }

    /// A part that is being read counts until the read ends, also when its
    /// stream is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_part_counts_until_its_read_ends() {
        let (blocks, _, _) = six_blocks();
        let (opens, opened) = std::sync::mpsc::channel::<()>();
        let opened = std::sync::Mutex::new(opened);
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let at = Arc::clone(&started);
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(6),
            move |number| {
                at.store(true, std::sync::atomic::Ordering::SeqCst);
                // Ends with the test at the latest, when the sender goes.
                let _ = opened.lock().unwrap().recv();
                Ok(blocks.get(number as usize - 1).cloned())
            },
        );
        let room = Arc::clone(&reader.range_room);
        let all = room.all.available_permits();
        let stream = tokio::spawn(range_answer(reader, 6));
        until(|| started.load(std::sync::atomic::Ordering::SeqCst)).await;
        stream.abort();
        assert!(stream.await.is_err());
        assert_eq!(room.all.available_permits(), all - RANGE_PART_ROOM);
        drop(opens);
        until(|| room.all.available_permits() == all).await;
    }

    /// Three parts are read at the same time, one of them for all unlisted peers:
    /// beside their reads and one of a listed peer that do not end, another
    /// listed peer has its blocks in their usual time.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unlisted_reads_of_ranges_leave_listed_peers_their_turns() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        let (blocks, _, _) = six_blocks();
        // The slow reads end with the test at the latest, when the sender goes.
        let (opens, opened) = std::sync::mpsc::channel::<()>();
        let opened = std::sync::Mutex::new(opened);
        let slow = Arc::new(AtomicBool::new(true));
        let started = Arc::new(AtomicUsize::new(0));
        let (is_slow, at, stored) = (Arc::clone(&slow), Arc::clone(&started), blocks.clone());
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(6),
            move |number| {
                if is_slow.load(SeqCst) {
                    at.fetch_add(1, SeqCst);
                    let _ = opened.lock().unwrap().recv();
                }
                Ok(stored.get(number as usize - 1).cloned())
            },
        );
        let (room, turns) = (
            Arc::clone(&reader.range_room),
            Arc::clone(&reader.store_reads),
        );
        let all = room.all.available_permits();
        let ask = |whose| tokio::spawn(range_answer(reader.clone().answering(whose), 6));
        ask(Some(PeerId::random()));
        until(|| started.load(SeqCst) == 1).await;
        for _ in 0..8 {
            ask(None);
        }
        // As many as have room; each of them has a turn or waits for one.
        let parts = 1 + room.others / RANGE_PART_ROOM;
        until(|| room.all.available_permits() == all - parts * RANGE_PART_ROOM).await;
        until(|| {
            let of = turns.of.lock().unwrap();
            of.get(&None)
                .is_some_and(|own| Arc::strong_count(own) > room.others / RANGE_PART_ROOM)
        })
        .await;
        until(|| started.load(SeqCst) == 1 + OTHER_STORE_READS).await;

        slow.store(false, SeqCst);
        let start = std::time::Instant::now();
        let answer = ask(Some(PeerId::random())).await.unwrap();
        let Gov5BodiesByRangeResponse::Blocks(answer) = answer else {
            panic!("blocks");
        };
        assert_eq!(answer.len(), blocks.len());
        assert!(start.elapsed() < BY_HASH_WAIT / 2, "in their usual time");
        assert_eq!(started.load(SeqCst), 1 + OTHER_STORE_READS);

        slow.store(true, SeqCst);
        for _ in 0..3 {
            ask(Some(PeerId::random()));
        }
        // All three have room beside the two reads.
        let parts = 1 + OTHER_STORE_READS + 3;
        until(|| room.all.available_permits() <= all - parts * RANGE_PART_ROOM).await;
        until(|| started.load(SeqCst) == STORE_READS).await;
        assert_eq!(turns.all.available_permits(), 0);
        drop(opens);
    }

    /// While five other listed peers and the unlisted ones read ranges without a
    /// pause, a listed peer's block by hash waits for no more turns than were
    /// asked for before it: two of each listed one and one of the others.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_read_by_hash_has_its_turn_beside_ranges() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        let (blocks, _, _) = six_blocks();
        let (hash, rlp) = range_block(1, B256::ZERO);
        let started = Arc::new(AtomicUsize::new(0));
        let (at, by_hash) = (Arc::clone(&started), rlp.clone());
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(6),
            move |number| {
                at.fetch_add(1, SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(50));
                Ok(blocks.get(number as usize - 1).cloned())
            },
        )
        .with_hash_reader(move |_| Ok(Some(by_hash.clone())))
        // One block a part.
        .with_range_bytes(1);
        let turns = Arc::clone(&reader.store_reads);
        let mut asks = tokio::task::JoinSet::new();
        for whose in (0..5).map(|_| Some(PeerId::random())).chain([None]) {
            for _ in 0..2 {
                let reader = reader.clone().answering(whose);
                asks.spawn(async move {
                    loop {
                        range_answer(reader.clone(), 6).await;
                    }
                });
            }
        }
        until(|| turns.all.available_permits() == 0 && started.load(SeqCst) > 6).await;
        let before = started.load(SeqCst);
        let start = std::time::Instant::now();
        let listed = Some(PeerId::random());
        let answer = ask_by_hash(reader.clone(), listed, hash).await.unwrap();
        assert_eq!(decode_chunked_block(&answer).unwrap(), rlp);
        // Eight that wait before it, and those that start while it is asked and
        // answered.
        let others = started.load(SeqCst) - before;
        assert!(others <= 8 + 2 * STORE_READS, "{others} reads before it");
        assert!(start.elapsed() < BY_HASH_WAIT / 2, "in time");
        asks.shutdown().await;
    }

    /// A listed peer has two of the largest blocks on their way while all other
    /// peers hold as much as they can get.
    #[tokio::test]
    async fn a_listed_peer_gets_two_largest_blocks_beside_all_others() {
        let (_, _, reader) = six_blocks();
        let room = &reader.range_room;
        let now = Instant::now();
        let mut held = Vec::new();
        let others = (1..RANGE_LISTED_PEERS).map(|_| Some(PeerId::random()));
        for whose in others.chain([None]) {
            let share = whose.map_or(room.others, |_| room.listed);
            let share = room.take(whose, share, now).await;
            held.push(share.expect("the total holds every share whole"));
        }
        let peer = Some(PeerId::random());
        let two = room.take(peer, 2 * RANGE_PART_ROOM, now).await;
        assert!(two.is_some(), "room for two of the largest");
        drop(two);

        // One block a part, as for blocks of the largest size.
        let reader = reader.clone().with_range_bytes(1).answering(peer);
        let answer = tokio::time::timeout(IN_TIME, range_answer(reader, 6)).await;
        let Ok(Gov5BodiesByRangeResponse::Blocks(blocks)) = answer else {
            panic!("blocks in time");
        };
        assert_eq!(blocks.len(), 2);
        drop(held);
    }

    /// When the room is gone after the first block, an unlisted peer gets that
    /// one after 5 s: `/2` with an exact END, `/1` with a clean end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_without_room_for_a_second_block_ends_exactly() {
        use crate::sync_v11::{
            Gov5BodiesByRangeV2Codec, RangeEnd, RangeV2Request, RangeV2Response, RangeV2Verdict,
            check_range_v2_reply, end_reason, range_v2_response,
        };
        let (blocks, _, _) = six_blocks();
        let one = blocks[0].len() as u64;
        // While the first block is read, someone queues for all the room there is.
        let reader = || {
            let stored = blocks.clone();
            let room = Arc::new(std::sync::OnceLock::<Arc<Shares>>::new());
            let queued = Arc::clone(&room);
            let reader = Gov5CanonicalBlockReader::new(
                || Ok(6),
                move |number| {
                    let all = Arc::clone(&queued.get().unwrap().all);
                    if number == 1 {
                        let total = (2 * (RANGE_LISTED_PEERS + 1) * RANGE_PART_ROOM) as u32;
                        let waits = Arc::clone(&all).acquire_many_owned(total);
                        tokio::runtime::Handle::current().spawn(async move {
                            let _held = waits.await;
                            std::future::pending::<()>().await;
                        });
                        while all.available_permits() > 0 {
                            std::thread::yield_now();
                        }
                    }
                    Ok(stored.get(number as usize - 1).cloned())
                },
            )
            .with_range_bytes(1);
            assert!(room.set(Arc::clone(&reader.range_room)).is_ok());
            reader
        };
        let Gov5BodiesByRangeResponse::Blocks(sent) = range_answer(reader(), 6).await else {
            panic!("a block and a clean end");
        };
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].rlp, blocks[0]);

        let request = RangeV2Request {
            start: 1,
            count: 6,
            max_bytes: 0,
            flags: 0,
        };
        let digest = [1, 2, 3, 4];
        let protocol = StreamProtocol::new(crate::sync_v11::GOV5_BODIES_BY_RANGE_V2_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        let response = range_v2_response(request, digest, reader());
        let mut codec = Gov5BodiesByRangeV2Codec;
        let written = codec.write_response(&protocol, &mut wire, response);
        written.await.unwrap();
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        let read = codec.read_response(&protocol, &mut wire).await.unwrap();
        let RangeV2Response::Reply(reply) = read else {
            panic!("a reply");
        };
        let end = RangeEnd {
            next: 2,
            served_bytes: one,
            reason: end_reason::RATE_LIMITED,
        };
        assert_eq!(reply.end, Some(end));
        assert!(matches!(
            check_range_v2_reply(&request, reply, digest),
            RangeV2Verdict::Payloads(sent) if sent == blocks[..1]
        ));
    }

    /// The largest part fits its room, and a listed peer's share both blocks.
    #[test]
    fn the_largest_part_of_a_range_has_room() {
        let largest = MAX_GOV5_RANGE_BLOCK_SIZE;
        assert!(RANGE_ANSWER_BYTES as usize <= largest);
        let parts = GOV5_RANGE_BATCH_BLOCKS as usize;
        let (head, body) = chunked_block(&noise(1 << 16), [0; 4]).unwrap();
        let reserve = head.capacity() + body.capacity() - (1 << 16);
        let headers = 8 * (largest >> 16);
        assert!(largest + parts * reserve + headers <= RANGE_PART_ROOM);
    }

    #[test]
    fn range_batch_reports_errors_only_before_the_first_block() {
        let (_, block) = range_block(1, B256::repeat_byte(9));
        let reader = Gov5CanonicalBlockReader::new_ranged(
            || Ok(5),
            move |numbers, take| hand_over(numbers, |n| (n == 1).then(|| block.clone()), take),
        );
        let first =
            build_gov5_range_batch(&reader, 2..=3, [1, 2, 3, 4], RangeSent::default()).unwrap();
        assert!(first.stop);
        assert_eq!(first.frames.len(), 1);
        assert_eq!(first.frames[0][0], 2, "error chunk before any block");

        let prefix =
            build_gov5_range_batch(&reader, 1..=3, [1, 2, 3, 4], RangeSent::default()).unwrap();
        assert!(prefix.stop);
        assert_eq!((prefix.sent.blocks, prefix.frames.len()), (1, 2));
        assert_eq!(prefix.frames[0][0], 0, "only the served block, no error chunk");

        let later = build_gov5_range_batch(&reader, 2..=3, [1, 2, 3, 4], prefix.sent).unwrap();
        assert!(later.stop);
        assert!(later.frames.is_empty(), "a later batch after a prefix ends cleanly");
    }

    /// Each batch is read from its own consistent view, so a reorg between
    /// two batches can hand the second batch a block that is canonical now
    /// but does not descend from the last block served. The parent-linkage
    /// check truncates the stream at the batch boundary with a clean end,
    /// exactly as a mid-batch break would.
    #[test]
    fn bodies_by_range_truncates_a_reorg_at_a_batch_boundary() {
        let first_batch = GOV5_RANGE_BATCH_BLOCKS;
        let total = 2 * GOV5_RANGE_BATCH_BLOCKS;
        let mut parent = B256::repeat_byte(9);
        let mut old_chain = HashMap::new();
        for number in 1..=first_batch {
            let (hash, block) = range_block(number, parent);
            old_chain.insert(number, block);
            parent = hash;
        }
        // The view the second batch sees: numbers 1..=32 still resolve, but
        // 33 onward belong to a chain that forked below the served tip.
        let mut new_chain = old_chain.clone();
        let mut parent = B256::repeat_byte(0x77);
        for number in first_batch + 1..=total {
            let (hash, block) = range_block(number, parent);
            new_chain.insert(number, block);
            parent = hash;
        }
        let views = Arc::new(std::sync::Mutex::new(vec![
            Arc::new(new_chain),
            Arc::new(old_chain.clone()),
        ]));
        let reader_views = Arc::clone(&views);
        let reader = Gov5CanonicalBlockReader::new_ranged(
            move || Ok(total),
            move |numbers, take| {
                // Each batch takes the next view: the first batch the old
                // chain, the second the reorged one.
                let view = reader_views
                    .lock()
                    .unwrap()
                    .pop()
                    .expect("no more than two batches are read");
                hand_over(numbers, |number| view.get(&number).cloned(), take)
            },
        );
        let response = Gov5BodiesByRangeResponse::Stream {
            request: Gov5BodiesByRangeRequest {
                start: 1,
                count: total,
                step: 1,
            },
            fork_digest: [1, 2, 3, 4],
            reader,
        };
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(
            Gov5BodiesByRangeCodec.write_response(&protocol, &mut wire, response),
        )
        .unwrap();
        assert!(
            views.lock().unwrap().is_empty(),
            "both batches must have been read"
        );
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        let Gov5BodiesByRangeResponse::Blocks(decoded) =
            futures::executor::block_on(Gov5BodiesByRangeCodec.read_response(&protocol, &mut wire))
                .unwrap()
        else {
            panic!("expected block response, not an error frame");
        };
        assert_eq!(
            decoded.len() as u64,
            first_batch,
            "only the linked prefix is served"
        );
        for (offset, chunk) in decoded.iter().enumerate() {
            assert_eq!(chunk.rlp, old_chain[&(offset as u64 + 1)]);
        }
    }

    #[test]
    fn bodies_by_range_serves_three_full_persistent_batches() {
        let mut parent = B256::repeat_byte(9);
        let mut stored = HashMap::with_capacity(3 * MAX_GOV5_RANGE_BLOCKS as usize);
        for number in 1..=3 * MAX_GOV5_RANGE_BLOCKS {
            let (hash, block) = range_block(number, parent);
            stored.insert(number, block);
            parent = hash;
        }
        let stored = Arc::new(stored);
        let reader_blocks = Arc::clone(&stored);
        let reader = Gov5CanonicalBlockReader::new(
            || Ok(3 * MAX_GOV5_RANGE_BLOCKS),
            move |number| Ok(reader_blocks.get(&number).cloned()),
        );
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);

        for batch in 0..3 {
            let start = 1 + batch * MAX_GOV5_RANGE_BLOCKS;
            let response = Gov5BodiesByRangeResponse::Stream {
                request: Gov5BodiesByRangeRequest {
                    start,
                    count: MAX_GOV5_RANGE_BLOCKS,
                    step: 1,
                },
                fork_digest: [1, 2, 3, 4],
                reader: reader.clone(),
            };
            let mut wire = futures::io::Cursor::new(Vec::new());
            futures::executor::block_on(
                Gov5BodiesByRangeCodec.write_response(&protocol, &mut wire, response),
            )
            .unwrap();
            let mut wire = futures::io::Cursor::new(wire.into_inner());
            let Gov5BodiesByRangeResponse::Blocks(decoded) = futures::executor::block_on(
                Gov5BodiesByRangeCodec.read_response(&protocol, &mut wire),
            )
            .unwrap() else {
                panic!("expected block response");
            };
            assert_eq!(decoded.len(), MAX_GOV5_RANGE_BLOCKS as usize);
            assert_eq!(decoded[0].rlp, stored[&start]);
            assert_eq!(
                decoded.last().unwrap().rlp,
                stored[&(start + MAX_GOV5_RANGE_BLOCKS - 1)]
            );
        }
    }

    #[test]
    fn bodies_by_range_supports_blocks_above_the_old_one_mib_limit() {
        let payload = vec![0x42; 2 * 1024 * 1024];
        let response = Gov5BodiesByRangeResponse::Blocks(vec![Gov5RangeBlockChunk {
            fork_digest: [9, 8, 7, 6],
            rlp: payload.clone(),
        }]);
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let mut wire = futures::io::Cursor::new(Vec::new());
        futures::executor::block_on(
            Gov5BodiesByRangeCodec.write_response(&protocol, &mut wire, response),
        )
        .unwrap();
        let mut wire = futures::io::Cursor::new(wire.into_inner());
        let decoded =
            futures::executor::block_on(Gov5BodiesByRangeCodec.read_response(&protocol, &mut wire))
                .unwrap();
        let Gov5BodiesByRangeResponse::Blocks(decoded) = decoded else {
            panic!("expected block response");
        };
        assert_eq!(decoded[0].rlp, payload);
    }
}
