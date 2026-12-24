//! Resident memory and rate of this node's answers with blocks, by range and by
//! hash, through the real codecs and their limits. The blocks are Profile-1
//! blocks that go through the same steps as in the node's reader. Not in here:
//! the store and its mapped pages, connections with their windows, the service,
//! its caches, and everything else a node holds. Run each measurement alone:
//!
//! `cargo test --release -p n42-node --test answers_memory -- --ignored --nocapture --exact <name>`

use alloy_consensus::{Block, BlockBody, Header, proofs::calculate_transaction_root};
use alloy_eips::{eip2718::Decodable2718, eip4895::Withdrawals};
use alloy_primitives::{B256, Bytes, keccak256};
use alloy_rlp::Encodable;
use alloy_rpc_types_engine::ExecutionData;
use futures::AsyncWrite;
use libp2p::{PeerId, StreamProtocol, request_response::Codec};
use n42_chainspec::profile1::Profile1Header;
use n42_network::{
    GOV5_BODIES_BY_RANGE_PROTOCOL, GOV5_BODIES_BY_RANGE_V2_PROTOCOL, Gov5BodiesByRangeRequest,
    Gov5CanonicalBlockReader,
    gov5_rpc::{
        GOV5_BLOCK_BY_HASH_PROTOCOL, Gov5BlockByHashCodec, Gov5BlockByHashResponse,
        Gov5BodiesByRangeCodec, Gov5BodiesByRangeResponse,
    },
    sync_v11::{Gov5BodiesByRangeV2Codec, RangeV2Request, range_v2_response},
};
use n42_tx_types::N42TxEnvelope;
use std::{
    io,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

#[cfg(unix)]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const MIB: u64 = 1 << 20;
/// As long as a stream of an answer lasts.
const STREAM: Duration = Duration::from_secs(30);
const DIGEST: [u8; 4] = [1, 2, 3, 4];

fn resident() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    let pages: u64 = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
    pages * 4096
}

/// Linked blocks that share their transactions, which are kept once.
struct Chain {
    headers: Vec<(Header, Vec<u8>, B256)>,
    transactions: Vec<Vec<u8>>,
}

impl Chain {
    /// `blocks` blocks from 1 with `count` transactions of `data` bytes each,
    /// which cannot be compressed.
    fn new(blocks: u64, count: usize, data: usize) -> Arc<Self> {
        let mut state = 1_u64;
        let mut transaction = |_| {
            let words = std::iter::repeat_with(|| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()
            });
            let noise: Vec<u8> = words.flatten().take(data).collect();
            let mut payload = vec![0x80; 5];
            Bytes::from(noise).encode(&mut payload);
            payload.extend([0x1b, 0x01, 0x01]);
            let mut raw = Vec::new();
            let list = alloy_rlp::Header {
                list: true,
                payload_length: payload.len(),
            };
            list.encode(&mut raw);
            raw.extend(payload);
            raw
        };
        let transactions: Vec<Vec<u8>> = (0..count).map(&mut transaction).collect();
        let root = calculate_transaction_root(&decoded(&transactions));

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../n42-chainspec/testdata/profile1/V1/header_profile_v1.json");
        let vectors: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let raw = vectors["headers"][0]["rlp"].as_str().unwrap();
        let raw = alloy_primitives::hex::decode(raw).unwrap();
        let mut header = Profile1Header::decode(&raw).unwrap();
        header.header.transactions_root = root;
        header.header.withdrawals_root = Some(n42_consensus::gov5_native_rewards_root(&[]));
        let headers = (1..=blocks).map(|number| {
            header.header.number = number;
            let raw = header.encode();
            let hash = keccak256(&raw);
            let stored = (header.header.clone(), raw, hash);
            header.header.parent_hash = hash;
            stored
        });
        Arc::new(Self {
            headers: headers.collect(),
            transactions,
        })
    }

    /// The steps of the node's reader, on a block that is decoded anew.
    fn read(&self, number: u64) -> Option<Vec<u8>> {
        let (header, raw, hash) = self.headers.get(number.checked_sub(1)? as usize)?;
        let block = Block {
            header: header.clone(),
            body: BlockBody {
                transactions: decoded(&self.transactions),
                ommers: Vec::<Header>::new(),
                withdrawals: Some(Withdrawals::default()),
            },
        };
        n42_consensus::remember_gov5_native_header(raw);
        let execution = ExecutionData::from_block_unchecked(*hash, &block);
        drop(block);
        Some(n42_network::encode_gov5_block_rlp(&execution).unwrap())
    }

    fn reader(self: &Arc<Self>) -> Gov5CanonicalBlockReader {
        let (by_number, by_hash) = (Arc::clone(self), Arc::clone(self));
        let head = self.headers.len() as u64;
        Gov5CanonicalBlockReader::new(move || Ok(head), move |number| Ok(by_number.read(number)))
            .with_hash_reader(move |wanted| Ok(by_hash.read_hash(wanted)))
    }

    fn read_hash(&self, wanted: B256) -> Option<Vec<u8>> {
        let at = self.headers.iter().position(|(_, _, hash)| *hash == wanted);
        self.read(at? as u64 + 1)
    }
}

fn decoded(transactions: &[Vec<u8>]) -> Vec<N42TxEnvelope> {
    let decode = |raw: &Vec<u8>| N42TxEnvelope::decode_2718(&mut raw.as_slice()).unwrap();
    transactions.iter().map(decode).collect()
}

/// Takes `chunk` bytes at a time, one chunk every `every`; keeps nothing.
struct Taker {
    chunk: usize,
    every: Duration,
    pause: Pin<Box<tokio::time::Sleep>>,
    taken: Arc<AtomicU64>,
}

impl Taker {
    fn new(chunk: usize, every: Duration, taken: &Arc<AtomicU64>) -> Self {
        Self {
            chunk,
            every,
            pause: Box::pin(tokio::time::sleep(Duration::ZERO)),
            taken: Arc::clone(taken),
        }
    }
}

impl AsyncWrite for Taker {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if !self.every.is_zero() {
            ready!(self.pause.as_mut().poll(cx));
            let next = tokio::time::Instant::now() + self.every;
            self.pause.as_mut().reset(next);
        }
        let count = bytes.len().min(self.chunk);
        self.taken.fetch_add(count as u64, Relaxed);
        Poll::Ready(Ok(count))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// One range answer over version 1 or 2, from block 1.
async fn range(reader: Gov5CanonicalBlockReader, count: u64, second: bool, mut to: Taker) {
    if second {
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_V2_PROTOCOL);
        let request = RangeV2Request {
            start: 1,
            count,
            max_bytes: 0,
            flags: 0,
        };
        let response = range_v2_response(request, DIGEST, reader);
        let _ = Gov5BodiesByRangeV2Codec
            .write_response(&protocol, &mut to, response)
            .await;
    } else {
        let protocol = StreamProtocol::new(GOV5_BODIES_BY_RANGE_PROTOCOL);
        let response = Gov5BodiesByRangeResponse::Stream {
            request: Gov5BodiesByRangeRequest {
                start: 1,
                count,
                step: 1,
            },
            fork_digest: DIGEST,
            reader,
        };
        let _ = Gov5BodiesByRangeCodec
            .write_response(&protocol, &mut to, response)
            .await;
    }
}

/// Six listed peers with two ranges and 16 requests by hash each, all others
/// with eight ranges and 16 requests by hash: blocks of 64 MiB, taken at about
/// 3 MiB/s a stream, asked for again as soon as an answer ends.
async fn peak(ranges: bool, by_hash: bool) {
    const TIME: Duration = Duration::from_secs(120);
    let chain = Chain::new(8, 1, (64 << 20) - 4096);
    let size = chain.read(1).unwrap().len() as u64;
    assert!((63 * MIB..=64 * MIB).contains(&size), "{size}");
    let (reader, codec) = (chain.reader(), Gov5BlockByHashCodec::default());
    tokio::time::sleep(Duration::from_secs(15)).await;
    let before = resident();

    let (highest, done) = (
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let (high, end) = (Arc::clone(&highest), Arc::clone(&done));
    let samples = std::thread::spawn(move || {
        while !end.load(Relaxed) {
            high.fetch_max(resident(), Relaxed);
            std::thread::sleep(Duration::from_millis(5));
        }
    });

    let until = Instant::now() + TIME;
    let taken = Arc::new(AtomicU64::new(0));
    let slowly = |taken: &Arc<AtomicU64>| Taker::new(1 << 16, Duration::from_millis(20), taken);
    let mut asks = tokio::task::JoinSet::new();
    let listed = (0..6).map(|_| Some(PeerId::random()));
    for whose in listed.chain([None]) {
        let streams = if ranges { whose.map_or(8, |_| 2) } else { 0 };
        for stream in 0..streams {
            let (reader, taken) = (reader.clone().answering(whose), Arc::clone(&taken));
            asks.spawn(async move {
                while Instant::now() < until {
                    let answer = range(reader.clone(), 8, stream % 2 == 1, slowly(&taken));
                    let _ = tokio::time::timeout(STREAM, answer).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
        }
        let requests = if by_hash { 16 } else { 0 };
        for at in 0..requests {
            let (reader, taken) = (reader.clone(), Arc::clone(&taken));
            let (mut codec, hash) = (codec.clone(), chain.headers[at % 8].2);
            asks.spawn(async move {
                let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
                while Instant::now() < until {
                    let response = Gov5BlockByHashResponse {
                        fork_digest: DIGEST,
                        whose,
                        fallback: Some((reader.clone(), hash)),
                        ..Default::default()
                    };
                    let mut to = slowly(&taken);
                    let answer = codec.write_response(&protocol, &mut to, response);
                    let _ = tokio::time::timeout(STREAM, answer).await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
        }
    }
    while let Some(ask) = asks.join_next().await {
        ask.unwrap();
    }
    done.store(true, Relaxed);
    samples.join().unwrap();
    let taken = taken.load(Relaxed);
    assert!(taken > 10 * size, "answers were taken");
    let highest = highest.load(Relaxed);
    println!(
        "ranges {ranges}, by hash {by_hash}: before {} MiB, highest {} MiB, the answers {} MiB; {} MiB taken in {} s",
        before / MIB,
        highest / MIB,
        highest.saturating_sub(before) / MIB,
        taken / MIB,
        TIME.as_secs(),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement; run in release, alone"]
async fn peak_of_answers_by_range() {
    peak(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement; run in release, alone"]
async fn peak_of_answers_by_hash() {
    peak(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement; run in release, alone"]
async fn peak_of_all_answers() {
    peak(true, true).await;
}

/// One answer by hash; whether it had the block. With `places`, four at a time
/// of a peer and without a turn, for comparison.
async fn by_hash(
    reader: Gov5CanonicalBlockReader,
    mut codec: Gov5BlockByHashCodec,
    whose: Option<PeerId>,
    hash: B256,
    places: Option<Arc<Semaphore>>,
) -> bool {
    let mut response = Gov5BlockByHashResponse {
        fork_digest: DIGEST,
        whose,
        ..Default::default()
    };
    let _place = if let Some(places) = places {
        let place = places.acquire_owned().await.unwrap();
        let read = tokio::task::spawn_blocking(move || reader.block_rlp_for(whose, hash));
        response.rlp = read.await.unwrap().unwrap().unwrap();
        Some(place)
    } else {
        response.fallback = Some((reader, hash));
        None
    };
    let protocol = StreamProtocol::new(GOV5_BLOCK_BY_HASH_PROTOCOL);
    let taken = Arc::new(AtomicU64::new(0));
    let mut to = Taker::new(usize::MAX, Duration::ZERO, &taken);
    let answer = codec.write_response(&protocol, &mut to, response).await;
    answer.is_ok() && taken.load(Relaxed) > 1
}

/// How long 64 blocks by hash take that a listed peer asks for at once: alone,
/// and while another listed peer and the unlisted ones each ask for large
/// blocks, four at a time: of 64 MiB, and of the 3 MB that 30M gas pay for at
/// most (10 for a zero byte of calldata). The last is what the gas limit allows.
/// Then beside ranges of such full ones, 60 MB an answer: five listed peers with
/// two each and two unlisted ones, without a pause and taken at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement; run in release, alone"]
async fn time_of_64_blocks_by_hash() {
    let largest = Chain::new(4, 1, (64 << 20) - 4096);
    let full = Chain::new(20, 24, 124_000);
    for (what, count, data) in [("small", 1, 100), ("full", 24, 124_000)] {
        let small = Chain::new(64, count, data);
        let chains = [&small, &largest, &full].map(Arc::clone);
        // By range the full ones.
        let reader = full.reader().with_hash_reader(move |hash| {
            Ok(chains.iter().find_map(|chain| chain.read_hash(hash)))
        });
        for (beside, large, ranges) in [
            ("alone", None, false),
            ("beside three of 64 MiB", Some(&largest), false),
            ("beside three full ones", Some(&full), false),
            ("beside ranges of full ones", None, true),
        ] {
            for turns in [false, true, false, true] {
                if ranges && !turns {
                    continue;
                }
                let codec = Gov5BlockByHashCodec::default();
                let places = || (!turns).then(|| Arc::new(Semaphore::new(4)));
                let mut others = tokio::task::JoinSet::new();
                for whose in [Some(PeerId::random()), None] {
                    let places = places();
                    for (_, _, hash) in large.iter().flat_map(|chain| &chain.headers[..4]) {
                        let (reader, codec) = (reader.clone(), codec.clone());
                        let (places, hash) = (places.clone(), *hash);
                        others.spawn(async move {
                            loop {
                                let (reader, codec) = (reader.clone(), codec.clone());
                                by_hash(reader, codec, whose, hash, places.clone()).await;
                                tokio::task::yield_now().await;
                            }
                        });
                    }
                }
                let listed = (0..5).map(|_| Some(PeerId::random()));
                for whose in listed.chain([None]).filter(|_| ranges) {
                    for second in [false, true] {
                        let reader = reader.clone().answering(whose);
                        others.spawn(async move {
                            let taken = Arc::new(AtomicU64::new(0));
                            loop {
                                let to = Taker::new(usize::MAX, Duration::ZERO, &taken);
                                range(reader.clone(), 20, second, to).await;
                                tokio::task::yield_now().await;
                            }
                        });
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                let (whose, places) = (Some(PeerId::random()), places());
                let start = Instant::now();
                let mut asks = tokio::task::JoinSet::new();
                for (_, _, hash) in &small.headers {
                    let (reader, codec) = (reader.clone(), codec.clone());
                    asks.spawn(by_hash(reader, codec, whose, *hash, places.clone()));
                }
                let mut served = 0;
                while let Some(had) = asks.join_next().await {
                    served += usize::from(had.unwrap());
                }
                let took = start.elapsed().as_secs_f64() * 1e3;
                others.shutdown().await;
                let how = if turns {
                    "three turns"
                } else {
                    "four at a time"
                };
                println!("{what} blocks {beside}, {how}: {served} of 64 in {took:.1} ms");
            }
        }
    }
}

/// What the answers can give a listed peer that asks for two ranges of 128
/// blocks, or of 20 full ones, at a time, 50 ms after the last answer ended, over a line that takes
/// everything at once: one peer alone, and six together.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "a measurement; run in release, alone"]
async fn rate_of_ranges_for_a_listed_peer() {
    const TIME: Duration = Duration::from_secs(20);
    for (what, blocks_each, count, data) in [
        ("4 MiB a part", 128, 1_100, 100),
        ("small blocks", 128, 1, 100),
        ("full blocks", 20, 24, 124_000),
    ] {
        let chain = Chain::new(blocks_each, count, data);
        let size = chain.read(1).unwrap().len();
        for peers in [1, 6] {
            let reader = chain.reader();
            let taken = Arc::new(AtomicU64::new(0));
            let answers = Arc::new(AtomicU64::new(0));
            let start = Instant::now();
            let mut asks = tokio::task::JoinSet::new();
            for whose in (0..peers).map(|_| Some(PeerId::random())) {
                for second in [false, true] {
                    let reader = reader.clone().answering(whose);
                    let (taken, answers) = (Arc::clone(&taken), Arc::clone(&answers));
                    asks.spawn(async move {
                        while start.elapsed() < TIME {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            let to = Taker::new(usize::MAX, Duration::ZERO, &taken);
                            range(reader.clone(), blocks_each, second, to).await;
                            answers.fetch_add(1, Relaxed);
                        }
                    });
                }
            }
            while let Some(ask) = asks.join_next().await {
                ask.unwrap();
            }
            let each = start.elapsed().as_secs_f64() * f64::from(peers);
            let blocks = (answers.load(Relaxed) * blocks_each) as f64;
            // Nothing was cut; the headers of small blocks can be compressed.
            assert!(taken.load(Relaxed) as f64 > blocks * size as f64 * 0.2);
            println!(
                "{what} ({size} bytes a block), {peers} peers: {:.0} MiB/s and {:.0} blocks/s each",
                blocks * size as f64 / MIB as f64 / each,
                blocks / each,
            );
        }
    }
}
