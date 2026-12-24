//! W2 contract workload: presigned secp256k1 ERC-20 `transfer` calls over the
//! node's plain binary ingest batch.
//!
//! The transaction set follows `/data/n42-build/perf/W2/README.md`, section
//! "Transaction rules (coordinator ruling 12-14, final)":
//!
//! - global tx index `g = sender_index * pertx + nonce`, set-wide;
//! - sender key: `seed = keccak256("n42-txflood-sender-v1" ++ be64(offset + i + 1))`,
//!   re-hashed while it is not a valid secp256k1 scalar;
//! - token: `b = splitmix64(g) % 300`; token 0 if `b < 90`, else `1 + b % 15`;
//!   token `t` lives at 18 bytes of 0x42 followed by `be16(t)`;
//! - recipient: Knuth's scatter of `g` over `--recipients` slots;
//! - EIP-1559, gas 60,000, value 0, calldata `transfer(recipient, 1)`.
//!
//! The chain id and the fee fields are this client's (the ruling leaves both
//! to each client; state them with the base fee in every result).
//!
//!   w2-flood --vector /data/n42-build/perf/W2/vectors/w2rules.json
//!   w2-flood --print-addresses --senders 18750
//!   w2-flood --ingest 127.0.0.1:19900 --chain-id 4242 --senders 18750 --nonces 400
//!
//! Every transaction is signed before the clock starts. Batch `j` of group `k`
//! carries nonce `j` of `--batch-size` consecutive senders; a group is pinned to
//! one connection and sends one batch at a time, so a sender's nonces arrive
//! in order. Wire (`crates/n42-node/src/ingest.rs`, legacy batch):
//! `[u32 n] ([u16 len] tx [20-byte sender])*n`, ack `[u32 accepted][u32 pending]`.
//! The node recovers or checks every sender under its `N42_INGEST_VERIFY` mode
//! (default `all`); the wire's sender is only a claim.
use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Address, Bytes, TxKind, U256, hex, keccak256};
use alloy_signer::SignerSync;
use alloy_signer_local::PrivateKeySigner;
use clap::Parser;
use rayon::prelude::*;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{Read, Write},
    net::TcpStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "../corpus.rs"]
mod corpus;

#[derive(Parser, Debug)]
#[command(about = "W2: presigned ERC-20 transfer calls over the binary ingest")]
struct Args {
    /// Comma-separated ingest endpoints (host:port).
    #[arg(long)]
    ingest: Option<String>,
    /// This client's chain id (the rs set uses 1143; the vector check uses the file's).
    #[arg(long, default_value_t = 4242)]
    chain_id: u64,
    /// Senders in the set (sender_index 0..senders).
    #[arg(long, default_value_t = 18_750)]
    senders: usize,
    /// Key offset of sender_index 0.
    #[arg(long, default_value_t = 900_000)]
    offset: u64,
    /// The `g` stride per sender (the rule's PERTX, 32,000 whatever `--nonces` is).
    #[arg(long, default_value_t = 32_000)]
    pertx: u64,
    /// Transactions per sender sent in this run (nonces start_nonce..start_nonce+nonces).
    #[arg(long, default_value_t = 100)]
    nonces: u64,
    /// First nonce of every sender.
    #[arg(long, default_value_t = 0)]
    start_nonce: u64,
    /// Recipient slots (SPREAD).
    #[arg(long, default_value_t = 2_000_000)]
    recipients: u32,
    /// max_fee_per_gas in wei (this client's value).
    #[arg(long, default_value_t = 5_000_000_000)]
    max_fee: u128,
    /// max_priority_fee_per_gas in wei (this client's value).
    #[arg(long, default_value_t = 1_000_000_000)]
    priority_fee: u128,
    /// Transactions per batch; must divide `--senders`.
    #[arg(long, default_value_t = 1250)]
    batch_size: usize,
    /// Batches in flight per connection before waiting for an ack.
    #[arg(long, default_value_t = 4)]
    window: usize,
    /// Connections per endpoint.
    #[arg(long, default_value_t = 1)]
    connections: usize,
    /// Batches of one sender group in flight at once (default 1). A group is
    /// pinned to one connection, so its batches travel there in nonce order
    /// and the node admits them in arrival order; with depth > 1 a refused
    /// batch could let a later one of the same group in past the gap, so the
    /// first refusal stops that group (reported, never retried) and every
    /// later batch of it already in flight is counted if accepted.
    #[arg(long, default_value_t = 1)]
    group_depth: usize,
    /// Sends of one refused batch before it is given up on (20 ms apart); 0 = never.
    #[arg(long, default_value_t = 500)]
    max_attempts: u32,
    /// Print the sender addresses (comma-separated), then exit.
    #[arg(long)]
    print_addresses: bool,
    /// Check the rule against a w2rules.json vector (sender, nonce, token, recipient,
    /// calldata, and the sender recovered from the signed transaction), then exit.
    #[arg(long)]
    vector: Option<String>,
    /// Pool-pruning probe: send `--senders` x `--nonces` plain 21,000-gas transfers
    /// (1 wei from sender i to sender i+1, an existing account) to this JSON-RPC URL
    /// with eth_sendRawTransaction, nonce round by nonce round, then exit.
    #[arg(long)]
    rpc_transfers: Option<String>,
    /// Comparable secp256k1 leg (coordinator 12-15): plain 21,000-gas transfers of
    /// 1 wei to the rule's recipient instead of ERC-20 calls (same senders, nonces,
    /// fees and recipients), over the same batch wire. The node recovers every
    /// sender at ingest under N42_INGEST_VERIFY=all.
    #[arg(long)]
    plain_transfers: bool,
    /// Recovery-rate probe (plan X1/P1.3): presign `--senders` x `--nonces` txs, then
    /// decode each as the node's N42TxEnvelope and recover its sender (the node's
    /// N42_INGEST_BATCH_VERIFY path) on rayon pools of these sizes, comma-separated;
    /// print txs/s and µs per tx per thread for each, then exit.
    #[arg(long)]
    recover_bench: Option<String>,
    /// Track B data ahead, form (b) (coordinator 12-16): comma-separated ingest
    /// endpoints that receive every batch once more, marked as a hold batch
    /// (header bit 0x2000_0000), as it is first sent to `--ingest`. The node
    /// (N42_TB_BATCH_AHEAD=1) recovers every sender itself and keeps the batch
    /// for blocks that refer to it, without pooling it.
    #[arg(long)]
    hold_ingest: Option<String>,
    /// Common line "G": send the signed corpus files of this directory
    /// (`corpus-0.bin` ..) instead of signing. Each file is one group: its
    /// transactions go in the file's order, one batch at a time (or
    /// `--group-depth`), on one connection. `--chain-id` must be the corpus's.
    #[arg(long, requires = "corpus_txs_per_file")]
    corpus: Option<std::path::PathBuf>,
    /// Files of the corpus to send from (all of them, for a comparable leg).
    #[arg(long, default_value_t = 48)]
    corpus_files: usize,
    /// Senders in each file, sending in turn.
    #[arg(long, default_value_t = 166)]
    corpus_senders: usize,
    /// Transactions taken from the start of each file; whole batches.
    #[arg(long)]
    corpus_txs_per_file: Option<usize>,
    /// Reads the corpus while it is sent and keeps at most this many
    /// transactions of each file in memory (whole batches). Unset: all of them.
    #[arg(long, requires = "corpus")]
    corpus_ahead: Option<usize>,
}

/// The batches of a run, by their number `round * groups + group`.
#[derive(Clone)]
enum Batches {
    Held(Arc<Vec<Vec<u8>>>),
    Streamed(Arc<corpus::CorpusStream>),
}

/// One batch, for as long as it is written.
enum Batch<'a> {
    Held(&'a [u8]),
    Streamed(Arc<Vec<u8>>),
}

impl std::ops::Deref for Batch<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Held(bytes) => bytes,
            Self::Streamed(bytes) => bytes,
        }
    }
}

impl Batches {
    fn get(&self, index: usize) -> Batch<'_> {
        match self {
            Self::Held(all) => Batch::Held(&all[index]),
            Self::Streamed(stream) => Batch::Streamed(stream.get(index)),
        }
    }

    /// The node has taken batch `index`; it is not sent again.
    fn taken(&self, index: usize) {
        if let Self::Streamed(stream) = self {
            stream.taken(index);
        }
    }
}

/// Header bit of a hold batch (see `--hold-ingest`).
const HOLD_BATCH: u32 = 0x2000_0000;

/// Sends each batch index it receives to `endpoint` as a hold batch, `window`
/// in flight, reading the acks; ends when the channel closes.
fn hold_sender(
    endpoint: String,
    batches: Batches,
    receiver: std::sync::mpsc::Receiver<usize>,
    window: usize,
    held: Arc<AtomicU64>,
) -> std::thread::JoinHandle<std::io::Result<()>> {
    std::thread::spawn(move || {
        let mut stream = TcpStream::connect(&endpoint)?;
        stream.set_nodelay(true)?;
        let mut in_flight = 0usize;
        let read_ack = |stream: &mut TcpStream| -> std::io::Result<()> {
            let mut ack = [0u8; 8];
            stream.read_exact(&mut ack)?;
            held.fetch_add(
                u32::from_le_bytes(ack[..4].try_into().unwrap()) as u64,
                Ordering::Relaxed,
            );
            Ok(())
        };
        for index in receiver {
            let batch = batches.get(index);
            let header = u32::from_le_bytes(batch[..4].try_into().unwrap()) | HOLD_BATCH;
            stream.write_all(&header.to_le_bytes())?;
            stream.write_all(&batch[4..])?;
            in_flight += 1;
            while in_flight >= window {
                read_ack(&mut stream)?;
                in_flight -= 1;
            }
        }
        while in_flight > 0 {
            read_ack(&mut stream)?;
            in_flight -= 1;
        }
        stream.write_all(&0u32.to_le_bytes())?;
        Ok(())
    })
}

const SENDER_DOMAIN: &[u8] = b"n42-txflood-sender-v1";
const RECIPIENT_SPREAD: u32 = 2_654_435_761;
const GAS_LIMIT: u64 = 60_000;
const TRANSFER_SELECTOR: [u8; 4] = [0xa9, 0x05, 0x9c, 0xbb];

fn splitmix64(g: u64) -> u64 {
    let mut z = g.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn token_index(g: u64) -> u16 {
    let bucket = splitmix64(g) % 300;
    if bucket < 90 {
        0
    } else {
        1 + (bucket % 15) as u16
    }
}

fn token_address(token: u16) -> Address {
    let mut bytes = [0x42u8; 20];
    bytes[18..].copy_from_slice(&token.to_be_bytes());
    Address::new(bytes)
}

fn recipient(spread: u32, g: u64) -> Address {
    if spread <= 1 {
        return Address::repeat_byte(0x42);
    }
    let slot = (g as u32).wrapping_mul(RECIPIENT_SPREAD) % spread;
    let mut bytes = [0u8; 20];
    bytes[..4].copy_from_slice(&slot.to_be_bytes());
    bytes[4] = 0x42;
    Address::new(bytes)
}

fn calldata(recipient: Address) -> Bytes {
    let mut data = Vec::with_capacity(68);
    data.extend_from_slice(&TRANSFER_SELECTOR);
    data.extend_from_slice(&[0u8; 12]);
    data.extend_from_slice(recipient.as_slice());
    data.extend_from_slice(&U256::from(1).to_be_bytes::<32>());
    data.into()
}

fn sender_key(offset: u64, index: u64) -> PrivateKeySigner {
    let mut preimage = SENDER_DOMAIN.to_vec();
    preimage.extend_from_slice(&(offset + index + 1).to_be_bytes());
    let mut seed = keccak256(&preimage);
    loop {
        if let Ok(signer) = PrivateKeySigner::from_bytes(&seed) {
            return signer;
        }
        seed = keccak256(seed);
    }
}

struct Set {
    plain_transfers: bool,
    chain_id: u64,
    pertx: u64,
    recipients: u32,
    max_fee: u128,
    priority_fee: u128,
}

impl Set {
    /// The unsigned transaction of `g`.
    fn transaction(&self, g: u64) -> TxEip1559 {
        if self.plain_transfers {
            return TxEip1559 {
                chain_id: self.chain_id,
                nonce: g % self.pertx,
                gas_limit: 21_000,
                max_fee_per_gas: self.max_fee,
                max_priority_fee_per_gas: self.priority_fee,
                to: TxKind::Call(recipient(self.recipients, g)),
                value: U256::from(1),
                input: Bytes::new(),
                access_list: Default::default(),
            };
        }
        TxEip1559 {
            chain_id: self.chain_id,
            nonce: g % self.pertx,
            gas_limit: GAS_LIMIT,
            max_fee_per_gas: self.max_fee,
            max_priority_fee_per_gas: self.priority_fee,
            to: TxKind::Call(token_address(token_index(g))),
            value: U256::ZERO,
            input: calldata(recipient(self.recipients, g)),
            access_list: Default::default(),
        }
    }

    fn signed(&self, key: &PrivateKeySigner, g: u64) -> Vec<u8> {
        let tx = self.transaction(g);
        let signature = key.sign_hash_sync(&tx.signature_hash()).expect("sign");
        let mut out = Vec::with_capacity(200);
        tx.into_signed(signature).encode_2718(&mut out);
        out
    }
}

fn check_vector(path: &str) -> Result<(), Box<dyn std::error::Error>> {
    use alloy_consensus::{TxEnvelope, transaction::SignerRecoverable};
    use alloy_eips::eip2718::Decodable2718;
    let raw = std::fs::read(path)?;
    eprintln!("vector {path} sha256 {}", sha256_hex(&raw));
    let file: serde_json::Value = serde_json::from_slice(&raw)?;
    let set_json = &file["set"];
    let field = |key: &str| set_json[key].as_u64().ok_or(format!("set.{key}"));
    let (offset, pertx) = (field("offset")?, field("pertx")?);
    let set = Set {
        plain_transfers: false,
        chain_id: field("chain_id")?,
        pertx,
        recipients: field("recipients")? as u32,
        max_fee: 1,
        priority_fee: 1,
    };
    let mut differ = 0;
    let vectors = file["vectors"].as_array().ok_or("vectors")?;
    for v in vectors {
        let g = v["global_index"].as_u64().ok_or("global_index")?;
        let sender_index = g / pertx;
        let key = sender_key(offset, sender_index);
        let encoded = set.signed(&key, g);
        let envelope = TxEnvelope::decode_2718(&mut encoded.as_slice())?;
        let recovered = envelope.recover_signer()?;
        let TxEnvelope::Eip1559(signed) = &envelope else {
            return Err("not EIP-1559".into());
        };
        let tx = signed.tx();
        let to = tx.to.to().copied().ok_or("no to")?;
        let ours = [
            (
                "sender",
                key.address().to_string(),
                v["sender"].as_str().unwrap_or("").to_owned(),
            ),
            (
                "recovered sender",
                recovered.to_string(),
                v["sender"].as_str().unwrap_or("").to_owned(),
            ),
            (
                "sender_index",
                sender_index.to_string(),
                v["sender_index"].to_string(),
            ),
            ("nonce", tx.nonce.to_string(), v["nonce"].to_string()),
            (
                "splitmix64",
                format!("{:#018x}", splitmix64(g)),
                v["splitmix64"].as_str().unwrap_or("").to_owned(),
            ),
            (
                "bucket",
                (splitmix64(g) % 300).to_string(),
                v["bucket"].to_string(),
            ),
            ("token", token_index(g).to_string(), v["token"].to_string()),
            (
                "token_address",
                to.to_string(),
                v["token_address"].as_str().unwrap_or("").to_owned(),
            ),
            (
                "recipient",
                recipient(set.recipients, g).to_string(),
                v["recipient"].as_str().unwrap_or("").to_owned(),
            ),
            (
                "calldata",
                tx.input.to_string(),
                v["calldata"].as_str().unwrap_or("").to_owned(),
            ),
        ];
        for (name, mine, theirs) in ours {
            if !mine.eq_ignore_ascii_case(&theirs) {
                differ += 1;
                println!("DIFFER g={g} {name}: ours {mine} vector {theirs}");
            }
        }
        println!(
            "W2RULE g={g} sender_index={sender_index} sender={} nonce={} token={} recipient={}",
            key.address(),
            tx.nonce,
            token_index(g),
            recipient(set.recipients, g)
        );
    }
    println!(
        "vector: {} transactions, {differ} differing fields",
        vectors.len()
    );
    if differ == 0 {
        Ok(())
    } else {
        Err("vector differs".into())
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// One JSON-RPC POST over a fresh HTTP/1.1 connection; returns the body.
fn rpc_post(url: &str, body: &str) -> std::io::Result<String> {
    let rest = url.trim_start_matches("http://");
    let (host, path) = rest
        .split_once('/')
        .map_or((rest, "/".to_owned()), |(h, p)| (h, format!("/{p}")));
    let mut stream = TcpStream::connect(host)?;
    write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response
        .split_once("\r\n\r\n")
        .map_or(String::new(), |(_, b)| b.to_owned()))
}

fn rpc_transfers(args: &Args, url: &str) -> Result<(), Box<dyn std::error::Error>> {
    let keys: Vec<PrivateKeySigner> = (0..args.senders as u64)
        .into_par_iter()
        .map(|i| sender_key(args.offset, i))
        .collect();
    let started = Instant::now();
    let (mut sent, mut errors) = (0u64, 0u64);
    let mut first_error = None;
    for nonce in args.start_nonce..args.start_nonce + args.nonces {
        let raws: Vec<String> = (0..args.senders)
            .into_par_iter()
            .map(|i| {
                let tx = TxEip1559 {
                    chain_id: args.chain_id,
                    nonce,
                    gas_limit: 21_000,
                    max_fee_per_gas: args.max_fee,
                    max_priority_fee_per_gas: args.priority_fee,
                    to: TxKind::Call(keys[(i + 1) % args.senders].address()),
                    value: U256::from(1),
                    input: Bytes::new(),
                    access_list: Default::default(),
                };
                let signature = keys[i].sign_hash_sync(&tx.signature_hash()).expect("sign");
                let mut out = Vec::with_capacity(120);
                tx.into_signed(signature).encode_2718(&mut out);
                hex::encode_prefixed(out)
            })
            .collect();
        for chunk in raws.chunks(args.batch_size.max(1)) {
            let body = serde_json::to_string(
                &chunk
                    .iter()
                    .enumerate()
                    .map(|(id, raw)| serde_json::json!({"jsonrpc":"2.0","id":id,"method":"eth_sendRawTransaction","params":[raw]}))
                    .collect::<Vec<_>>(),
            )?;
            let reply: serde_json::Value = serde_json::from_str(&rpc_post(url, &body)?)?;
            for item in reply.as_array().ok_or("batch reply")? {
                sent += 1;
                if let Some(error) = item.get("error") {
                    errors += 1;
                    first_error.get_or_insert_with(|| error.to_string());
                }
            }
        }
    }
    println!(
        "rpc transfers: sent {sent} errors {errors} in {:.1}s (chain {} max_fee {} priority {}){}",
        started.elapsed().as_secs_f64(),
        args.chain_id,
        args.max_fee,
        args.priority_fee,
        first_error
            .map(|e| format!("; first error {e}"))
            .unwrap_or_default()
    );
    Ok(())
}

fn encode_batch(transactions: &[(Vec<u8>, Address)]) -> Vec<u8> {
    let body: usize = transactions.iter().map(|(tx, _)| 2 + tx.len() + 20).sum();
    let mut out = Vec::with_capacity(4 + body);
    out.extend_from_slice(&(transactions.len() as u32).to_le_bytes());
    for (tx, sender) in transactions {
        out.extend_from_slice(&u16::try_from(tx.len()).expect("tx fits u16").to_le_bytes());
        out.extend_from_slice(tx);
        out.extend_from_slice(sender.as_slice());
    }
    out
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    if let Some(url) = &args.rpc_transfers {
        return rpc_transfers(&args, url);
    }
    if let Some(path) = &args.vector {
        return check_vector(path);
    }
    if args.corpus.is_none()
        && (args.batch_size == 0 || !args.senders.is_multiple_of(args.batch_size))
    {
        return Err("--batch-size must be nonzero and divide --senders".into());
    }
    if args.start_nonce + args.nonces > args.pertx {
        return Err("nonces past --pertx would reuse g".into());
    }
    let started = Instant::now();
    let signing = if args.corpus.is_some() {
        0
    } else {
        args.senders as u64
    };
    let keys: Vec<PrivateKeySigner> = (0..signing)
        .into_par_iter()
        .map(|i| sender_key(args.offset, i))
        .collect();
    if args.print_addresses {
        let addresses: Vec<String> = keys.iter().map(|k| k.address().to_string()).collect();
        println!("{}", addresses.join(","));
        return Ok(());
    }
    let endpoints: Vec<String> = args
        .ingest
        .as_deref()
        .or(args.recover_bench.as_ref().map(|_| "unused"))
        .ok_or("--ingest is required")?
        .split(',')
        .map(str::to_string)
        .collect();
    let set = Set {
        plain_transfers: args.plain_transfers,
        chain_id: args.chain_id,
        pertx: args.pertx,
        recipients: args.recipients,
        max_fee: args.max_fee,
        priority_fee: args.priority_fee,
    };
    if args.corpus_ahead.is_some()
        && (args.recover_bench.is_some()
            || args.hold_ingest.is_some()
            || args.group_depth > 1
            || args.max_attempts > 0)
    {
        return Err("--corpus-ahead gives a batch's memory back once the node has taken it: not with --recover-bench, --hold-ingest, --group-depth over 1 or --max-attempts".into());
    }
    // Batch `round * groups + group` is the `round`-th of its group.
    let (batches, groups, rounds) = match (&args.corpus, args.corpus_ahead) {
        (Some(dir), Some(ahead)) => {
            if args.batch_size == 0 || ahead == 0 || !ahead.is_multiple_of(args.batch_size) {
                return Err("--corpus-ahead must be whole batches".into());
            }
            let stream = corpus::CorpusStream::open(
                dir,
                args.corpus_files,
                args.corpus_senders,
                args.corpus_txs_per_file.unwrap_or_default(),
                args.batch_size,
                args.chain_id,
                ahead / args.batch_size,
            )?;
            let rounds = stream.rounds;
            (Batches::Streamed(stream), args.corpus_files, rounds)
        }
        (Some(dir), None) => {
            let corpus = corpus::load(
                dir,
                args.corpus_files,
                args.corpus_senders,
                args.corpus_txs_per_file.unwrap_or_default(),
                args.batch_size,
                args.chain_id,
            )?;
            (
                Batches::Held(Arc::new(corpus.batches)),
                corpus.files,
                corpus.rounds,
            )
        }
        (None, _) => {
            let groups = args.senders / args.batch_size;
            let batches: Vec<Vec<u8>> = (args.start_nonce..args.start_nonce + args.nonces)
                .flat_map(|nonce| (0..groups).map(move |group| (nonce, group)))
                .collect::<Vec<_>>()
                .into_par_iter()
                .map(|(nonce, group)| {
                    let signed: Vec<(Vec<u8>, Address)> = (group * args.batch_size
                        ..(group + 1) * args.batch_size)
                        .map(|sender| {
                            let g = sender as u64 * args.pertx + nonce;
                            (set.signed(&keys[sender], g), keys[sender].address())
                        })
                        .collect();
                    encode_batch(&signed)
                })
                .collect();
            (
                Batches::Held(Arc::new(batches)),
                groups,
                args.nonces as usize,
            )
        }
    };
    let total_batches = groups * rounds;
    let total_txs = total_batches as u64 * args.batch_size as u64;
    if let (Some(sizes), Batches::Held(all)) = (&args.recover_bench, &batches) {
        return recover_bench(all, total_txs, sizes);
    }
    if let Some(dir) = &args.corpus {
        eprintln!(
            "corpus {}: the first {} transactions of each of {groups} files, {total_txs} in all, {} in {:.1}s; \
             chain {}, senders claimed from each file's first round",
            dir.display(),
            rounds * args.batch_size,
            match args.corpus_ahead {
                Some(ahead) => format!("the first {ahead} of each read"),
                None => "read".into(),
            },
            started.elapsed().as_secs_f64(),
            args.chain_id,
        );
    } else {
        let mut tokens = [0u64; 16];
        for sender in 0..args.senders as u64 {
            for nonce in args.start_nonce..args.start_nonce + args.nonces {
                tokens[token_index(sender * args.pertx + nonce) as usize] += 1;
            }
        }
        eprintln!(
            "presigned {} batches ({total_txs} txs) in {:.1}s; chain {} max_fee {} priority {} gas {}; \
             token 0 share {:.2}%",
            total_batches,
            started.elapsed().as_secs_f64(),
            args.chain_id,
            args.max_fee,
            args.priority_fee,
            if args.plain_transfers {
                21_000
            } else {
                GAS_LIMIT
            },
            if args.plain_transfers {
                0.0
            } else {
                100.0 * tokens[0] as f64 / total_txs as f64
            }
        );
    }

    // `--hold-ingest`: one sender per endpoint; each batch goes to every one of
    // them once, when it is first sent to `--ingest`.
    let held = Arc::new(AtomicU64::new(0));
    let mut hold_threads = Vec::new();
    let mut hold_channels = Vec::new();
    // `host:first-last` names a port range (the leg runner splits its own
    // lists on commas).
    let hold_endpoints: Vec<String> = args
        .hold_ingest
        .as_deref()
        .unwrap_or("")
        .split(',')
        .filter(|e| !e.is_empty())
        .flat_map(|endpoint| {
            let range = endpoint.rsplit_once(':').and_then(|(host, ports)| {
                let (first, last) = ports.split_once('-')?;
                Some((
                    host.to_string(),
                    first.parse::<u16>().ok()?,
                    last.parse::<u16>().ok()?,
                ))
            });
            match range {
                Some((host, first, last)) => (first..=last)
                    .map(|port| format!("{host}:{port}"))
                    .collect(),
                None => vec![endpoint.to_string()],
            }
        })
        .collect();
    for endpoint in hold_endpoints {
        let (sender, receiver) = std::sync::mpsc::channel();
        hold_channels.push(sender);
        hold_threads.push(hold_sender(
            endpoint,
            batches.clone(),
            receiver,
            args.window.max(1) * 4,
            held.clone(),
        ));
    }
    let hold_channels = Arc::new(std::sync::Mutex::new(hold_channels));
    let forwarded: Arc<Vec<AtomicBool>> =
        Arc::new((0..total_batches).map(|_| AtomicBool::new(false)).collect());
    let connections: Vec<String> = endpoints
        .iter()
        .flat_map(|endpoint| std::iter::repeat_n(endpoint.clone(), args.connections))
        .collect();
    let count = connections.len();
    let accepted = Arc::new(AtomicU64::new(0));
    let deferred = Arc::new(AtomicU64::new(0));
    let stopped_groups = Arc::new(AtomicU64::new(0));
    let past_refusal = Arc::new(AtomicU64::new(0));
    // Batches the node took only a part of: their senders have a gap.
    let short = Arc::new(AtomicU64::new(0));
    let depth = args.group_depth.max(1);
    let send_started = Instant::now();
    let workers: Vec<_> = connections
        .into_iter()
        .enumerate()
        .map(|(connection, endpoint)| {
            let (batches, accepted, deferred) =
                (batches.clone(), accepted.clone(), deferred.clone());
            let (stopped_groups, past_refusal) = (stopped_groups.clone(), past_refusal.clone());
            let short = short.clone();
            let (hold_channels, forwarded) = (hold_channels.clone(), forwarded.clone());
            let mut queue: VecDeque<usize> = (0..rounds)
                .flat_map(|nonce| {
                    (connection % count..groups)
                        .step_by(count)
                        .map(move |group| nonce * groups + group)
                })
                .collect();
            let window = args.window.max(1);
            let max_attempts = args.max_attempts;
            std::thread::spawn(move || -> std::io::Result<()> {
                let mut stream = TcpStream::connect(&endpoint)?;
                stream.set_nodelay(true)?;
                let mut in_flight = VecDeque::new();
                let mut retry = VecDeque::new();
                let mut attempts = HashMap::<usize, u32>::new();
                // One batch per group in flight, none past a refused one: a later nonce
                // accepted first would leave a gap the pool cannot build from.
                let mut blocked = HashSet::<usize>::new();
                let mut held = VecDeque::<usize>::new();
                // depth > 1: groups stopped at their first refusal.
                let mut stopped = HashSet::<usize>::new();
                loop {
                    while in_flight.len() < window {
                        let next = if let Some(index) = retry.pop_front() {
                            Some(index)
                        } else {
                            let mut picked = None;
                            while let Some(index) = queue.pop_front() {
                                let group = index % groups;
                                if stopped.contains(&group) {
                                    continue;
                                }
                                if blocked.contains(&group)
                                    || in_flight.iter().filter(|i: &&usize| *i % groups == group).count()
                                        >= depth
                                {
                                    held.push_back(index);
                                } else {
                                    picked = Some(index);
                                    break;
                                }
                            }
                            picked
                        };
                        let Some(index) = next else { break };
                        if !forwarded[index].swap(true, Ordering::Relaxed) {
                            for channel in hold_channels.lock().unwrap().iter() {
                                let _ = channel.send(index);
                            }
                        }
                        stream.write_all(&batches.get(index))?;
                        in_flight.push_back(index);
                    }
                    let Some(index) = in_flight.pop_front() else {
                        if held.is_empty() {
                            break;
                        }
                        blocked.clear();
                        queue.extend(held.drain(..));
                        continue;
                    };
                    let mut ack = [0u8; 8];
                    stream.read_exact(&mut ack)?;
                    let count = u32::from_le_bytes(ack[..4].try_into().unwrap()) as u64;
                    let group = index % groups;
                    if stopped.contains(&group) {
                        // In flight behind a refused batch of its group.
                        if count > 0 {
                            past_refusal.fetch_add(1, Ordering::Relaxed);
                            eprintln!("GROUP-DEPTH: batch {index} of stopped group {group} accepted past a refused batch");
                            accepted.fetch_add(count, Ordering::Relaxed);
                        }
                        continue;
                    }
                    if count == 0 && depth > 1 {
                        deferred.fetch_add(1, Ordering::Relaxed);
                        stopped.insert(group);
                        stopped_groups.fetch_add(1, Ordering::Relaxed);
                        eprintln!("GROUP-DEPTH: batch {index} refused; group {group} stopped (depth {depth})");
                        held.retain(|i| i % groups != group);
                        continue;
                    }
                    if count == 0 {
                        deferred.fetch_add(1, Ordering::Relaxed);
                        let tries = attempts.entry(index).or_default();
                        *tries += 1;
                        if max_attempts == 0 || *tries < max_attempts {
                            blocked.insert(group);
                            retry.push_back(index);
                        } else {
                            eprintln!("batch {index} refused {tries} times; dropped");
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    } else {
                        let sent =
                            u32::from_le_bytes(batches.get(index)[..4].try_into().unwrap());
                        batches.taken(index);
                        if count != u64::from(sent) {
                            short.fetch_add(1, Ordering::Relaxed);
                            eprintln!("batch {index} of group {group}: {count} of {sent} accepted");
                        }
                        accepted.fetch_add(count, Ordering::Relaxed);
                        blocked.remove(&group);
                        if held.iter().any(|i| i % groups == group) {
                            let (mine, others): (VecDeque<usize>, VecDeque<usize>) =
                                held.drain(..).partition(|i| i % groups == group);
                            held = others;
                            for index in mine.into_iter().rev() {
                                queue.push_front(index);
                            }
                        }
                    }
                }
                stream.write_all(&0u32.to_le_bytes())?;
                Ok(())
            })
        })
        .collect();

    let reporter_accepted = accepted.clone();
    // On every progress line, so a killed client still leaves its counts.
    let (reporter_deferred, reporter_stopped, reporter_past) = (
        deferred.clone(),
        stopped_groups.clone(),
        past_refusal.clone(),
    );
    let done = Arc::new(AtomicBool::new(false));
    let reporter_done = done.clone();
    let reporter = std::thread::spawn(move || {
        let mut last = 0;
        while !reporter_done.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(1));
            let now = reporter_accepted.load(Ordering::Relaxed);
            eprintln!(
                "accepted {now} (+{}/s) deferred batches {}, stopped groups {}, accepted past a refusal {}",
                now - last,
                reporter_deferred.load(Ordering::Relaxed),
                reporter_stopped.load(Ordering::Relaxed),
                reporter_past.load(Ordering::Relaxed)
            );
            last = now;
        }
    });
    for worker in workers {
        if let Err(error) = worker.join().expect("worker thread panicked") {
            eprintln!("connection error: {error}");
        }
    }
    hold_channels.lock().unwrap().clear();
    for thread in hold_threads {
        if let Err(error) = thread.join().expect("hold thread panicked") {
            eprintln!("hold connection error: {error}");
        }
    }
    done.store(true, Ordering::Relaxed);
    let _ = reporter.join();
    let elapsed = send_started.elapsed().as_secs_f64();
    let accepted = accepted.load(Ordering::Relaxed);
    println!(
        "accepted {accepted}/{total_txs} txs in {elapsed:.2}s ({:.0} tx/s ingest), deferred batches {}, group depth {depth}, stopped groups {}, accepted past a refusal {}, batches accepted in part {}",
        accepted as f64 / elapsed,
        deferred.load(Ordering::Relaxed),
        stopped_groups.load(Ordering::Relaxed),
        past_refusal.load(Ordering::Relaxed),
        short.load(Ordering::Relaxed)
    );
    if args.hold_ingest.is_some() {
        println!(
            "hold: {} txs acked as held across the hold endpoints",
            held.load(Ordering::Relaxed)
        );
    }
    Ok(())
}

/// See `--recover-bench`. Each batch is `[u32 n] ([u16 len] tx [20-byte sender])*n`.
fn recover_bench(
    batches: &[Vec<u8>],
    total_txs: u64,
    sizes: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use alloy_consensus::transaction::SignerRecoverable;
    let mut items: Vec<(&[u8], Address)> = Vec::with_capacity(total_txs as usize);
    for batch in batches {
        let n = u32::from_le_bytes(batch[..4].try_into()?) as usize;
        let mut at = 4;
        for _ in 0..n {
            let len = u16::from_le_bytes(batch[at..at + 2].try_into()?) as usize;
            at += 2;
            let tx = &batch[at..at + len];
            at += len;
            let sender = Address::from_slice(&batch[at..at + 20]);
            at += 20;
            items.push((tx, sender));
        }
    }
    for size in sizes.split(',') {
        let threads: usize = size.trim().parse()?;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()?;
        // X1: rs's x8 batch kernel on the same items, in 64-lane chunks.
        let started = Instant::now();
        let wrong_x8: usize = pool.install(|| {
            items
                .par_chunks(n42_secp256k1_x8::KERNEL_BATCH)
                .map(|chunk| {
                    let txs: Vec<Option<n42_tx_types::N42TxEnvelope>> = chunk
                        .iter()
                        .map(|(tx, _)| {
                            alloy_eips::eip2718::Decodable2718::decode_2718(&mut &tx[..]).ok()
                        })
                        .collect();
                    let mut inputs = Vec::with_capacity(chunk.len());
                    let mut senders = Vec::with_capacity(chunk.len());
                    let mut wrong = 0;
                    for (tx, (_, sender)) in txs.iter().zip(chunk) {
                        match tx {
                            Some(n42_tx_types::N42TxEnvelope::Eth(eth)) => {
                                let sig = eth.signature();
                                inputs.push(n42_secp256k1_x8::RecoverInput::new(
                                    eth.signature_hash().0,
                                    sig.r().to_be_bytes::<32>(),
                                    sig.s().to_be_bytes::<32>(),
                                    u8::from(sig.v()),
                                ));
                                senders.push(*sender);
                            }
                            Some(other) => {
                                wrong += usize::from(other.recover_signer().ok() != Some(*sender))
                            }
                            None => wrong += 1,
                        }
                    }
                    wrong
                        + n42_secp256k1_x8::recover_addresses_eip2(&inputs)
                            .into_iter()
                            .zip(senders)
                            .filter(|(got, sender)| got.as_ref().ok() != Some(sender))
                            .count()
                })
                .sum()
        });
        let secs = started.elapsed().as_secs_f64();
        println!(
            "recover_bench x8=on threads={threads} txs={} seconds={secs:.3} rate={:.0} tx/s \
             per_thread_us={:.2} wrong={wrong_x8} kernel={}",
            items.len(),
            items.len() as f64 / secs,
            secs * 1e6 * threads as f64 / items.len() as f64,
            n42_secp256k1_x8::x8_supported()
        );
        let started = Instant::now();
        let wrong: usize = pool.install(|| {
            items
                .par_iter()
                .filter(|(tx, sender)| {
                    let tx: n42_tx_types::N42TxEnvelope =
                        match alloy_eips::eip2718::Decodable2718::decode_2718(&mut &tx[..]) {
                            Ok(tx) => tx,
                            Err(_) => return true,
                        };
                    tx.recover_signer().ok() != Some(*sender)
                })
                .count()
        });
        let secs = started.elapsed().as_secs_f64();
        println!(
            "recover_bench x8=off threads={threads} txs={} seconds={secs:.3} rate={:.0} tx/s \
             per_thread_us={:.2} wrong={wrong}",
            items.len(),
            items.len() as f64 / secs,
            secs * 1e6 * threads as f64 / items.len() as f64
        );
    }
    Ok(())
}
