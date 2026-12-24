//! v1.4 entry record (`view_entry.bin`, devlog-223 section 10) through
//! engines with file-backed journals.
//!
//! - Normal running (commits, a TC, an f+1 join) never reads as unbacked,
//!   and every vote-log watermark `w` follows a synced entry with
//!   `enter >= w` in the recorded syscall order.
//! - A crash between the entry and its watermark reads consistent; the
//!   swapped order would read unbacked.
//! - Rollback: a v1.4 datadir loads through the pin's load paths with no
//!   refusal and no truncation; a pin datadir and a pin interlude read as a
//!   first upgrade; a fresh datadir is a fresh start.

use alloy_primitives::{Address, B256};
use n42_chainspec::ValidatorInfo;
use n42_consensus::protocol::Phase;
use n42_consensus::{
    ConsensusEngine, ConsensusEvent, EngineOutput, EntryCertificate, EpochManager, ValidatorSet,
    ViewEntryStart, VoteLogWriter,
};
use n42_consensus_service::block_journal::{BLOCK_JOURNAL_FILE, BlockJournal, FnPersistedChain};
use n42_consensus_service::persistence::{
    ConsensusSnapshot, FileVoteLog, JournalState, load_consensus_state, load_durable_lock,
    save_consensus_state,
};
use n42_consensus_service::view_entry::{
    JournalFile, JournalIo, JournalOp, RecordingIo, load_view_entry, restore_view_entry,
    view_entry_path,
};
use n42_primitives::BlsSecretKey;
use n42_primitives::consensus::{ConsensusMessage, QuorumCertificate, TimeoutCertificate};
use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[allow(dead_code, unused_imports)]
#[path = "support/pin_675a9448_block_journal.rs"]
mod pin_block_journal;
#[path = "support/pin_675a9448_durable_lock.rs"]
mod pin_durable_lock;
#[path = "support/pin_675a9448_vote_log.rs"]
mod pin_vote_log;

use pin_vote_log::{classify_journal, load_vote_log};

const N: usize = 4;

fn key(i: usize) -> BlsSecretKey {
    BlsSecretKey::key_gen(&[i as u8 + 1; 32]).unwrap()
}

fn validator_set() -> ValidatorSet {
    let infos: Vec<_> = (0..N)
        .map(|i| ValidatorInfo {
            address: Address::with_last_byte(i as u8),
            bls_public_key: key(i).public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&infos, 1)
}

/// A Native-domain QC for `view` signed by members 0, 1 and 2.
fn signed_qc(view: u64) -> QuorumCertificate {
    let block_hash = B256::repeat_byte(view as u8);
    let message = n42_consensus::protocol::quorum::signing_message(view, &block_hash);
    let signatures: Vec<_> = (0..3).map(|i| key(i).sign(&message)).collect();
    let refs: Vec<_> = signatures.iter().collect();
    QuorumCertificate {
        view,
        block_hash,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(&refs).unwrap(),
        signers: (0..N).map(|i| i < 3).collect(),
    }
}

fn qc_at(view: u64) -> QuorumCertificate {
    let mut qc = QuorumCertificate::genesis();
    qc.view = view;
    qc.block_hash = B256::repeat_byte(view as u8);
    qc
}

// ── Crash-injecting I/O ─────────────────────────────────────────────────────

/// Records every journal syscall; with `crash_between = Some(k)` the node
/// crashes at the (k+1)-th vote-log write that directly follows a synced
/// entry record: the entry is durable, its watermark is not.
#[derive(Debug, Default)]
struct CrashIo {
    ops: Mutex<Vec<JournalOp>>,
    crash_between: Mutex<Option<usize>>,
    crashed: Mutex<bool>,
}

impl CrashIo {
    fn crashing_between(skip: usize) -> Self {
        Self {
            crash_between: Mutex::new(Some(skip)),
            ..Self::default()
        }
    }

    fn ops(&self) -> Vec<JournalOp> {
        self.ops.lock().unwrap().clone()
    }

    fn crashed(&self) -> bool {
        *self.crashed.lock().unwrap()
    }

    fn admit(&self, op: JournalOp) -> io::Result<()> {
        let mut crashed = self.crashed.lock().unwrap();
        if *crashed {
            return Err(io::Error::other("crashed"));
        }
        let mut ops = self.ops.lock().unwrap();
        let after_entry_sync = matches!(
            ops.last(),
            Some(JournalOp::SyncData(JournalFile::ViewEntry))
        ) || matches!(
            ops.as_slice(),
            [
                ..,
                JournalOp::SyncData(JournalFile::ViewEntry),
                JournalOp::SyncDir(JournalFile::ViewEntry)
            ]
        );
        if op.watermark().is_some() && after_entry_sync {
            let mut rule = self.crash_between.lock().unwrap();
            match rule.as_mut() {
                Some(0) => {
                    *crashed = true;
                    return Err(io::Error::other("injected crash"));
                }
                Some(skip) => *skip -= 1,
                None => {}
            }
        }
        ops.push(op);
        Ok(())
    }
}

impl JournalIo for CrashIo {
    fn write_at(
        &self,
        file: JournalFile,
        handle: &mut File,
        offset: u64,
        bytes: &[u8],
    ) -> io::Result<()> {
        self.admit(JournalOp::Write {
            file,
            offset,
            bytes: bytes.to_vec(),
        })?;
        use std::io::{Seek, SeekFrom, Write};
        handle.seek(SeekFrom::Start(offset))?;
        handle.write_all(bytes)
    }

    fn sync_data(&self, file: JournalFile, handle: &File) -> io::Result<()> {
        self.admit(JournalOp::SyncData(file))?;
        handle.sync_data()
    }

    fn sync_dir(&self, file: JournalFile, path: &Path) -> io::Result<()> {
        self.admit(JournalOp::SyncDir(file))?;
        n42_jmt::snapshot::sync_parent_directory(path)
    }
}

/// Write order: every vote-log watermark `w` (R1 vote, CommitVote,
/// Timeout) follows an entry record with `enter >= w` that was written and
/// fdatasynced before it (or was durable when the process started:
/// `initial`).
fn assert_entries_precede_watermarks(
    node: usize,
    engine: &ConsensusEngine,
    initial: u64,
    ops: &[JournalOp],
) {
    let mut written: Option<u64> = None;
    let mut durable = initial;
    let mut watermarks = 0;
    for op in ops {
        if let Some(cert) = op.entry() {
            written = Some(engine.entry_enter(&cert));
        }
        if *op == JournalOp::SyncData(JournalFile::ViewEntry) {
            durable = durable.max(written.take().expect("a synced entry was written"));
        }
        if let Some((offset, value)) = op.watermark()
            && offset < 24
            && value > 0
        {
            watermarks += 1;
            assert!(
                durable >= value,
                "node {node}: watermark {value} at offset {offset} before a durable entry with enter >= {value} (durable enter {durable})"
            );
        }
    }
    assert!(watermarks > 0, "node {node} signed something");
}

// ── A four-validator cluster ────────────────────────────────────────────────

struct Node {
    engine: ConsensusEngine,
    rx: mpsc::Receiver<EngineOutput>,
    io: Arc<CrashIo>,
    vote_log: PathBuf,
    down: bool,
    kinds: BTreeSet<u8>,
    /// `enter()` of the entry record durable when this process started.
    initial_entry: u64,
}

struct Cluster {
    _dir: tempfile::TempDir,
    nodes: Vec<Node>,
    queue: VecDeque<(usize, usize, ConsensusMessage)>,
    isolated: Option<usize>,
    silent_views: HashSet<u64>,
    proposed: HashSet<(usize, u64)>,
    max_view: u64,
}

fn engine_at(i: usize, log: Arc<FileVoteLog>) -> (ConsensusEngine, mpsc::Receiver<EngineOutput>) {
    let (tx, rx) = mpsc::channel(4096);
    let engine = ConsensusEngine::with_epoch_manager_and_vote_log(
        i as u32,
        key(i),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        tx,
        log,
    );
    (engine, rx)
}

impl Cluster {
    fn new(crash: Option<(usize, usize)>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let nodes = (0..N)
            .map(|i| {
                let vote_log = dir.path().join(format!("node{i}")).join("vote_log.bin");
                let io = Arc::new(match crash {
                    Some((node, skip)) if node == i => CrashIo::crashing_between(skip),
                    _ => CrashIo::default(),
                });
                let log = FileVoteLog::open_with_io(vote_log.clone(), io.clone()).unwrap();
                let (engine, rx) = engine_at(i, Arc::new(log));
                Node {
                    engine,
                    rx,
                    io,
                    vote_log,
                    down: false,
                    kinds: BTreeSet::new(),
                    initial_entry: 0,
                }
            })
            .collect();
        Self {
            _dir: dir,
            nodes,
            queue: VecDeque::new(),
            isolated: None,
            silent_views: HashSet::new(),
            proposed: HashSet::new(),
            max_view: 0,
        }
    }

    fn reachable(&self, i: usize) -> bool {
        !self.nodes[i].down && self.isolated != Some(i)
    }

    fn view(&self, i: usize) -> u64 {
        self.nodes[i].engine.current_view()
    }

    /// Delivers messages, block imports and leader proposals until nothing
    /// moves. Leaders propose up to `max_view`, except in `silent_views`.
    fn pump(&mut self) {
        loop {
            let mut moved = false;
            for i in 0..N {
                if !self.reachable(i) {
                    continue;
                }
                let view = self.view(i);
                let engine = &mut self.nodes[i].engine;
                if view <= self.max_view
                    && !self.silent_views.contains(&view)
                    && engine.is_current_leader()
                    && engine.current_phase() == Phase::WaitingForProposal
                    && self.proposed.insert((i, view))
                {
                    let _ = engine.process_event(ConsensusEvent::BlockReady(
                        B256::from(alloy_primitives::U256::from(view)),
                        None,
                    ));
                    moved = true;
                }
            }
            for i in 0..N {
                while let Ok(output) = self.nodes[i].rx.try_recv() {
                    moved = true;
                    match output {
                        EngineOutput::BroadcastMessage(msg) => {
                            for j in (0..N).filter(|j| *j != i) {
                                self.queue.push_back((i, j, msg.clone()));
                            }
                        }
                        EngineOutput::SendToValidator(to, msg) if to as usize != i => {
                            self.queue.push_back((i, to as usize, msg));
                        }
                        _ => {}
                    }
                }
            }
            if let Some((from, to, msg)) = self.queue.pop_front() {
                moved = true;
                if self.reachable(from) && self.reachable(to) {
                    let imported = match &msg {
                        ConsensusMessage::Proposal(p) => Some(p.block_hash),
                        _ => None,
                    };
                    let engine = &mut self.nodes[to].engine;
                    let _ = engine.process_event(ConsensusEvent::Message(msg));
                    if let Some(hash) = imported {
                        let _ = engine.process_event(ConsensusEvent::BlockImported(hash));
                    }
                    self.check(to);
                }
            }
            for i in 0..N {
                if !self.nodes[i].down && self.nodes[i].io.crashed() {
                    self.nodes[i].down = true;
                }
            }
            if !moved {
                break;
            }
        }
    }

    /// Normal running never reads as unbacked: from the files alone, the
    /// entry record enters at or above every view the vote log signed in,
    /// and the engine serves view reports.
    fn check(&mut self, i: usize) {
        let node = &mut self.nodes[i];
        if node.down {
            return;
        }
        let record = load_vote_log(&node.vote_log).unwrap();
        let signed = record
            .last_voted_view
            .max(record.last_commit_voted_view)
            .max(record.last_timeout_view);
        let entry = load_view_entry(&node.vote_log).certificate();
        if let Some(cert) = &entry {
            node.kinds.insert(cert.kind());
        }
        let enter = entry.map_or(0, |cert| node.engine.entry_enter(&cert));
        assert!(
            enter >= signed,
            "node {i}: view_entry.bin enters {enter}, the vote log signed {signed}"
        );
        assert!(node.engine.view_reports_backed(), "node {i} backed");
    }

    /// Runs until every reachable node is past `view`; a view whose leader
    /// is unreachable is left by timeout.
    fn run_to(&mut self, view: u64) {
        self.max_view = view;
        for _ in 0..64 {
            self.pump();
            let live = self.live();
            if live.iter().all(|i| self.view(*i) > view) {
                return;
            }
            self.time_out(&live);
        }
        panic!("the cluster did not reach view {view}");
    }

    /// Every reachable node times out (its leader stays silent).
    fn time_out(&mut self, nodes: &[usize]) {
        for &i in nodes {
            if self.reachable(i) {
                self.silent_views.insert(self.view(i));
                let _ = self.nodes[i].engine.on_timeout();
                self.check(i);
            }
        }
        self.pump();
    }

    fn live(&self) -> Vec<usize> {
        (0..N).filter(|i| self.reachable(*i)).collect()
    }
}

/// Offset of `cert_kind` in a view_entry.bin slot: magic (4), version (1),
/// seq (8), len (4).
const ENTRY_KIND_OFFSET: usize = 17;

#[test]
fn normal_running_never_reads_as_unbacked() {
    let mut cluster = Cluster::new(None);
    cluster.run_to(6);
    assert!(cluster.live().iter().all(|i| cluster.view(*i) == 7));

    // A silent leader: every node times out, a TC enters the next view.
    let live = cluster.live();
    cluster.time_out(&live);
    let after_tc = cluster.view(0);
    assert!(after_tc > 7);
    cluster.run_to(after_tc + 2);

    // Node 3 is cut off while the others time out of two views (their
    // locks do not move). It comes back while they time out a third time:
    // f+1 of their Timeouts make it join that view by a JC, with no QC
    // ahead of its own to jump on.
    cluster.isolated = Some(3);
    let lagging = cluster.view(3);
    cluster.time_out(&[0, 1, 2]);
    cluster.time_out(&[0, 1, 2]);
    let join_view = cluster.view(0);
    assert!(join_view >= lagging + 2);
    cluster.isolated = None;
    cluster.time_out(&[0, 1, 2]);
    // The JC is journalled when node 3 joins; the same delivery may then
    // complete the TC that the buffered Timeouts form, whose entry is
    // journalled at once (AM48 F8), so the JC is checked among the writes,
    // not only in the record left between deliveries.
    let written: Vec<u8> = cluster.nodes[3]
        .io
        .ops()
        .iter()
        .filter_map(|op| match op {
            JournalOp::Write {
                file: JournalFile::ViewEntry,
                bytes,
                ..
            } if bytes.len() > ENTRY_KIND_OFFSET => Some(bytes[ENTRY_KIND_OFFSET]),
            _ => None,
        })
        .collect();
    assert!(
        written.contains(&4),
        "node 3 entered {join_view} by a JC: {written:?}"
    );
    assert!(cluster.view(3) > join_view);
    let target = cluster.view(0) + 3;
    cluster.run_to(target);

    for (i, node) in cluster.nodes.iter().enumerate() {
        assert!(node.kinds.contains(&1), "node {i}: QC entries");
        assert!(node.kinds.contains(&3), "node {i}: TC entries");
        assert_entries_precede_watermarks(i, &node.engine, node.initial_entry, &node.io.ops());
    }
}

/// Restarts node `i` from its files the way `bin/n42-node` does: lock from
/// the durable lock, watermarks and the E7a floor from the vote log, then
/// the entry record.
fn restart(cluster: &mut Cluster, i: usize) -> ViewEntryStart {
    let path = cluster.nodes[i].vote_log.clone();
    let journal = classify_journal(&path).unwrap();
    let record = load_vote_log(&path).unwrap();
    let lock = load_durable_lock(&path)
        .unwrap()
        .unwrap_or_else(QuorumCertificate::genesis);
    let io = Arc::new(CrashIo::default());
    let log = Arc::new(FileVoteLog::open_with_io(path.clone(), io.clone()).unwrap());
    let (tx, rx) = mpsc::channel(4096);
    let view = load_view_entry(&path)
        .certificate()
        .map_or(1, |cert| cluster.nodes[0].engine.entry_enter(&cert));
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        i as u32,
        key(i),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        tx,
        view.max(lock.view + 1),
        lock,
        QuorumCertificate::genesis(),
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        log,
    );
    engine.set_timeout_floor(record.last_timeout_view);
    let (start, _) = restore_view_entry(&mut engine, &path, journal);
    let node = &mut cluster.nodes[i];
    node.engine = engine;
    node.rx = rx;
    node.io = io;
    node.down = false;
    node.initial_entry = node.engine.durable_entry_enter();
    start
}

#[test]
fn a_crash_between_the_entry_and_its_watermark_reads_consistent() {
    // Node 1 crashes at its fourth watermark that follows a synced entry.
    let mut cluster = Cluster::new(Some((1, 3)));
    cluster.run_to(8);
    assert!(cluster.nodes[1].down, "node 1 crashed");
    let path = cluster.nodes[1].vote_log.clone();
    let record = load_vote_log(&path).unwrap();
    let signed = record
        .last_voted_view
        .max(record.last_commit_voted_view)
        .max(record.last_timeout_view);
    let entry = load_view_entry(&path).certificate().unwrap();
    let enter = cluster.nodes[0].engine.entry_enter(&entry);
    assert!(
        enter > signed,
        "the entry for view {enter} is durable, its watermark is not (signed {signed})"
    );
    let node = &cluster.nodes[1];
    assert_entries_precede_watermarks(1, &node.engine, node.initial_entry, &node.io.ops());

    // The restart reads consistent and the node runs on, still backed.
    let start = restart(&mut cluster, 1);
    assert_eq!(start, ViewEntryStart::Consistent { enter, signed });
    assert!(cluster.nodes[1].engine.view_reports_backed());
    let target = cluster.view(0) + 4;
    cluster.run_to(target);
    let live = cluster.live();
    cluster.time_out(&live);
    let target = cluster.view(0) + 2;
    cluster.run_to(target);
    assert!(cluster.view(1) >= target, "node 1 caught up");
    let node = &cluster.nodes[1];
    assert_entries_precede_watermarks(1, &node.engine, node.initial_entry, &node.io.ops());
}

/// A recovered engine as `bin/n42-node` builds it, with `signed` as its R1
/// vote watermark and `timeout` as its E7a floor.
fn recovered_engine(lock: QuorumCertificate, signed: u64, timeout: u64) -> ConsensusEngine {
    let (tx, _rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state(
        0,
        key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        tx,
        signed.max(timeout).max(lock.view + 1),
        lock,
        QuorumCertificate::genesis(),
        0,
        signed,
    );
    engine.set_timeout_floor(timeout);
    engine
}

fn start_from_disk(dir: &Path, lock: QuorumCertificate) -> ViewEntryStart {
    let path = dir.join("vote_log.bin");
    let journal = classify_journal(&path).unwrap();
    let record = load_vote_log(&path).unwrap();
    let mut engine = recovered_engine(lock, record.last_voted_view, record.last_timeout_view);
    restore_view_entry(&mut engine, &path, journal).0
}

/// The crash between the two writes in each order, through the
/// syscall-recording writer: the code's order (entry, then watermark)
/// reads consistent; the swapped order (watermark, then entry) reads
/// unbacked. The engine's order is pinned by
/// `normal_running_never_reads_as_unbacked`.
#[test]
fn a_crash_between_the_two_writes_in_each_order() {
    for entry_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        // Before: entry QC(3) (enters 4), vote 4. Then view 5: two writes,
        // and the crash after the first (entry: write + sync; vote: write +
        // sync; the first entry write also syncs the directory).
        let io = Arc::new(RecordingIo::crashing_after(3 + 2 + 2, false));
        let log = FileVoteLog::open_with_io(path.clone(), io.clone()).unwrap();
        log.record_view_entry(&EntryCertificate::Qc(qc_at(3)))
            .unwrap();
        log.record_vote(4).unwrap();
        let entry = EntryCertificate::Qc(qc_at(4));
        if entry_first {
            log.record_view_entry(&entry).unwrap();
            assert!(log.record_vote(5).is_err(), "crash");
        } else {
            log.record_vote(5).unwrap();
            assert!(log.record_view_entry(&entry).is_err(), "crash");
        }
        assert!(io.crashed());
        drop(log);
        let start = start_from_disk(dir.path(), QuorumCertificate::genesis());
        if entry_first {
            assert_eq!(
                start,
                ViewEntryStart::Consistent {
                    enter: 5,
                    signed: 4
                }
            );
        } else {
            assert_eq!(
                start,
                ViewEntryStart::Unbacked {
                    enter: 4,
                    signed: 5
                }
            );
        }
    }
}

/// A torn or bad-checksum record at start reads as absent: the first-upgrade
/// state, never a refusal.
#[test]
fn a_damaged_record_at_start_is_a_first_upgrade() {
    for damage in ["torn", "checksum"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.record_view_entry(&EntryCertificate::Qc(qc_at(8)))
            .unwrap();
        log.record_vote(9).unwrap();
        drop(log);
        let entry = view_entry_path(&path);
        let mut bytes = std::fs::read(&entry).unwrap();
        match damage {
            "torn" => bytes.truncate(bytes.len() - 5),
            _ => bytes[20] ^= 1,
        }
        std::fs::write(&entry, &bytes).unwrap();
        assert!(load_view_entry(&path).best.is_none());
        assert_eq!(
            start_from_disk(dir.path(), QuorumCertificate::genesis()),
            ViewEntryStart::Unbacked {
                enter: 1,
                signed: 9
            },
            "{damage}"
        );
    }
}

// ── Rollback ────────────────────────────────────────────────────────────────

fn snapshot(current_view: u64, locked_qc: QuorumCertificate) -> ConsensusSnapshot {
    ConsensusSnapshot {
        version: 5,
        current_view,
        locked_qc,
        last_committed_qc: QuorumCertificate::genesis(),
        consecutive_timeouts: 0,
        timeout_count_view: 0,
        scheduled_epoch_transition: None,
        authorized_verifiers: Vec::new(),
        committed_block_count: 0,
        last_voted_view: 0,
        last_commit_voted_view: 0,
        current_epoch_validators: None,
        execution_validated_head_view: 0,
        execution_validated_head_hash: B256::ZERO,
    }
}

fn file_states(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| {
            (
                path.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read(&path).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

/// `sha256` of a function's text, from its signature line to the closing
/// brace at the same indentation.
fn function_hash(source: &str, signature: &str) -> String {
    use sha2::Digest;
    let lines: Vec<&str> = source.split('\n').collect();
    let start = lines
        .iter()
        .position(|line| line.trim_start().starts_with(signature))
        .unwrap_or_else(|| panic!("{signature} not found"));
    let indent = &lines[start][..lines[start].len() - lines[start].trim_start().len()];
    let close = format!("{indent}}}");
    let end = (start + 1..lines.len())
        .find(|i| lines[*i] == close)
        .unwrap();
    hex::encode(sha2::Sha256::digest(
        lines[start..=end].join("\n").as_bytes(),
    ))
}

/// The load paths this test runs are the pin's own code: each function
/// hashes to its text at 1e35881 and 2d323a1 (identical at both pins). If
/// one changes, this rollback test must run a frozen copy of the pin's
/// version instead.
#[test]
fn the_load_paths_under_test_are_the_pins_code() {
    let persistence = include_str!("../src/persistence.rs");
    // AM50 1b: the tree's `load_durable_lock` reads the lock extension; the
    // rollback test runs the frozen pin copy, whose text must stay the pin's.
    let pin_durable_lock = include_str!("support/pin_675a9448_durable_lock.rs");
    // Durability audit F8: the tree's `BlockJournal::open` always syncs the
    // directory; the rollback tests run the frozen pin copy.
    let pin_block_journal = include_str!("support/pin_675a9448_block_journal.rs");
    // §5.1(b): the tree's vote-log readers take the 40-byte marker; the
    // rollback test runs the frozen pin copies.
    let pin_vote_log = include_str!("support/pin_675a9448_vote_log.rs");
    for (source, signature, pin) in [
        (
            pin_vote_log,
            "pub fn load_vote_log(",
            "1aab70985b381eae5e4fc27deccdfde7b4e52a50758c16e760c36232369faa54",
        ),
        (
            persistence,
            "pub fn load_consensus_state(",
            "6195a0a483ba25259ae4526f879f5bdefa5a863c95e666fa1524997fced39e32",
        ),
        (
            persistence,
            "pub fn validate(",
            "c8dcac36aeb271650caaa6f23e7ec75f1bee76f162659bcc0233d3b797713e4d",
        ),
        (
            pin_vote_log,
            "pub fn classify_journal(",
            "1d0c89c2cc6556e2dd8ba267157d035967fd2a37c763be0cecdbe51cfa1c27b3",
        ),
        (
            pin_durable_lock,
            "pub fn durable_lock_path(",
            "2460ac74c8413b043c783f02982a92800fb72c4431b27dad3281706e5dd94c75",
        ),
        (
            pin_durable_lock,
            "pub fn load_durable_lock(",
            "1ad45dc11be38b17f0ccd47acd65024e6b701343d6eef23630ae29d93471254f",
        ),
        (
            pin_block_journal,
            "pub struct JournalRecord",
            "9c927097f8b6bc5dbd0e31e776f3c93d14c1d5fb6139e05c424f5f723c6acffa",
        ),
        (
            pin_block_journal,
            "fn read_frame(",
            "9e503cdc3ef3313763f06ec0f5635a031d4737a3b1b3629631b9ac9e620d16f9",
        ),
        (
            pin_block_journal,
            "pub fn open(",
            "c6f5ffa5d0821ca53e9370536f29bbe7bdd9f275cee06df7e92df28dd27402be",
        ),
        (
            pin_block_journal,
            "fn read_at(",
            "50ea3116a08fb4f8835d3930af07a50d54c16c34f4e8a14d9ad851b8634692a4",
        ),
        (
            pin_block_journal,
            "pub fn records(",
            "180f5cf25d2fb648783cf50d19858cbfb1bf9becd874277bc39c7aba24bbf902",
        ),
    ] {
        assert_eq!(
            function_hash(source, signature),
            pin,
            "{signature} differs from the pin"
        );
    }
    // The frozen decoder's constant is the pin's line, verbatim.
    assert_eq!(
        pin_durable_lock
            .lines()
            .filter(|line| line.contains("DURABLE_LOCK_MAGIC:"))
            .collect::<Vec<_>>(),
        ["const DURABLE_LOCK_MAGIC: &[u8; 4] = b\"N42L\";"]
    );
    let constants: Vec<_> = pin_block_journal
        .lines()
        .filter(|line| line.starts_with("const FRAME_") || line.starts_with("const MAX_RECORD"))
        .collect();
    assert_eq!(
        constants,
        [
            "const FRAME_MAGIC: [u8; 4] = *b\"N42J\";",
            "const FRAME_VERSION: u8 = 1;",
            "const FRAME_HEADER_BYTES: usize = 4 + 1 + 3 + 4 + 32;",
            "const MAX_RECORD_BYTES: u32 = 1 << 30;",
        ]
    );
}

/// A datadir a v1.4 node wrote (votes, a timeout, a floor, the durable
/// lock, a journalled block and several entry records) loads through the
/// pin's load paths with no refusal and no truncation, and none of them
/// touches `view_entry.bin`.
#[test]
fn a_v14_datadir_loads_through_the_pin_load_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let head = B256::repeat_byte(0x10);
    let block = B256::repeat_byte(0xB1);
    {
        let (journal, _) = BlockJournal::open(dir.path().join(BLOCK_JOURNAL_FILE)).unwrap();
        journal.set_persisted_chain(Arc::new(FnPersistedChain::new(
            || Some(0),
            move |number| (number == 0).then_some(head),
        )));
        journal.note_lineage(block, head, 1);
        journal.stage_data(block, 6, Arc::new(vec![7u8; 300]));
        let journal = Arc::new(journal);
        let log = FileVoteLog::open(path.clone())
            .unwrap()
            .with_block_journal(journal.clone());
        log.record_vote_floor(2).unwrap();
        for view in 1..=6u64 {
            log.record_view_entry(&EntryCertificate::Qc(qc_at(view - 1)))
                .unwrap();
            log.record_vote(view).unwrap();
        }
        log.record_view_entry(&EntryCertificate::Tc(Box::new(TimeoutCertificate {
            view: 6,
            aggregate_signature: key(0).sign(b"t"),
            signers: QuorumCertificate::genesis().signers,
            high_qc: qc_at(5),
        })))
        .unwrap();
        log.record_timeout(7).unwrap();
        assert_eq!(
            log.ensure_block_durable(6, block).unwrap(),
            n42_consensus::BlockDurability::Durable
        );
        log.record_lock(&qc_at(6)).unwrap();
        log.record_commit_vote(6).unwrap();
        save_consensus_state(
            &dir.path().join("consensus_state.json"),
            &snapshot(8, qc_at(6)),
        )
        .unwrap();
    }
    let before = file_states(dir.path());
    let names: Vec<_> = before.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        [
            BLOCK_JOURNAL_FILE,
            "consensus_state.json",
            "locked_qc.bin",
            "view_entry.bin",
            "vote_log.bin"
        ]
    );

    // The pin's start sequence (bin/n42-node at 1e35881 / 2d323a1).
    let loaded = load_consensus_state(&dir.path().join("consensus_state.json"))
        .unwrap()
        .unwrap();
    assert_eq!(loaded.current_view, 8);
    assert!(matches!(
        classify_journal(&path).unwrap(),
        JournalState::Present(_)
    ));
    let record = load_vote_log(&path).unwrap();
    assert_eq!(
        (
            record.last_voted_view,
            record.last_commit_voted_view,
            record.last_timeout_view,
            record.vote_floor
        ),
        (6, 6, 7, 2)
    );
    assert_eq!(
        pin_durable_lock::load_durable_lock(&path)
            .unwrap()
            .unwrap()
            .view,
        6
    );
    let (journal, report) =
        pin_block_journal::BlockJournal::open(dir.path().join(BLOCK_JOURNAL_FILE)).unwrap();
    assert_eq!(report.records, 1);
    assert_eq!(report.truncated_bytes, 0, "{:?}", report.truncation_reason);
    assert!(journal.is_durable(&block));
    drop(journal);
    // The pin's FileVoteLog::open leaves a 32-byte vote log as it is.
    drop(FileVoteLog::open(path.clone()).unwrap());

    assert_eq!(
        file_states(dir.path()),
        before,
        "no file changed or truncated"
    );
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 32);
}

/// The block journal this tree writes opens with the pin's code: after
/// appends, after a compaction (65 MiB of dead frames rewritten away), after
/// an append to the compacted file, after an emptying and after an append to
/// the emptied file. No refusal, no truncation, the same records, and the
/// pin's open changes no byte.
#[test]
fn a_block_journal_of_this_tree_opens_with_the_pins_code() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(BLOCK_JOURNAL_FILE);
    let hash = |n: u8| B256::repeat_byte(n + 1);
    let persisted = Arc::new(Mutex::new(vec![hash(0)]));
    let (journal, _) = BlockJournal::open(path.clone()).unwrap();
    let (tip, at) = (persisted.clone(), persisted.clone());
    journal.set_persisted_chain(Arc::new(FnPersistedChain::new(
        move || Some(tip.lock().unwrap().len() as u64 - 1),
        move |number| at.lock().unwrap().get(number as usize).copied(),
    )));
    let append = |n: u8, bytes: usize| {
        journal.note_lineage(hash(n), hash(n - 1), u64::from(n));
        journal.stage_data(hash(n), u64::from(n) + 5, Arc::new(vec![n; bytes]));
        journal.ensure_durable(hash(n)).unwrap();
    };
    let check = |step: &str, live: &[u8]| {
        let before = std::fs::read(&path).unwrap();
        let (pin, report) = pin_block_journal::BlockJournal::open(path.clone()).unwrap();
        assert_eq!(report.truncated_bytes, 0, "{step}: {report:?}");
        assert_eq!(report.records, live.len(), "{step}");
        assert!(live.iter().all(|n| pin.is_durable(&hash(*n))), "{step}");
        let read = pin.records().unwrap();
        let blocks: Vec<_> = read.iter().map(|record| record.block_hash).collect();
        assert_eq!(blocks, live.iter().map(|n| hash(*n)).collect::<Vec<_>>());
        assert_eq!(
            bincode::serialize(&read).unwrap(),
            bincode::serialize(&journal.records().unwrap()).unwrap(),
            "{step}: the same records"
        );
        assert!(std::fs::read(&path).unwrap() == before, "{step}: unchanged");
        before.len()
    };
    append(1, 65 << 20);
    append(2, 300);
    let full = check("appended", &[1, 2]);

    persisted.lock().unwrap().push(hash(1));
    journal.maybe_compact().unwrap();
    assert!(check("compacted", &[2]) < full / 1000);
    append(3, 400);
    check("appended after the compaction", &[2, 3]);

    persisted.lock().unwrap().extend([hash(2), hash(3)]);
    journal.maybe_compact().unwrap();
    assert_eq!(check("emptied", &[]), 0);
    append(4, 500);
    check("appended after the emptying", &[4]);
}

/// Upgrade from a pin datadir: no `view_entry.bin`, and the pin last
/// entered its view by a TC (in no snapshot field) and timed out there.
/// The snapshot's QC enters below the vote log: a first upgrade. Where the
/// snapshot's QC does enter at or above S, that QC backs the report and
/// the start is consistent (the max-enter rule over held certificates).
#[test]
fn upgrade_from_a_pin_datadir_is_a_first_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    // The pin: vote 11, TC(11) into 12, Timeout(12). Snapshot lock QC(10).
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.record_vote(11).unwrap();
    log.record_timeout(11).unwrap();
    log.record_timeout(12).unwrap();
    drop(log);
    assert!(!view_entry_path(&path).exists());
    assert_eq!(
        start_from_disk(dir.path(), qc_at(10)),
        ViewEntryStart::Unbacked {
            enter: 11,
            signed: 12
        }
    );
    // Same files, a snapshot lock that enters 12: consistent.
    assert_eq!(
        start_from_disk(dir.path(), qc_at(11)),
        ViewEntryStart::Consistent {
            enter: 12,
            signed: 12
        }
    );
}

/// v1.4, then the pin (it signs by its vote log and never writes the
/// entry), then v1.4 again: a first upgrade. The unbacked node keeps
/// signing, withholds reports, and is backed again after its next durable
/// entry with enter >= S.
#[test]
fn a_pin_interlude_makes_the_next_start_a_first_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let log = FileVoteLog::open(path.clone()).unwrap();
    log.record_view_entry(&EntryCertificate::Qc(qc_at(9)))
        .unwrap();
    log.record_vote(10).unwrap();
    drop(log);
    assert_eq!(
        start_from_disk(dir.path(), qc_at(9)),
        ViewEntryStart::Consistent {
            enter: 10,
            signed: 10
        }
    );

    // The pin interlude: Timeouts in 10 and, after a TC, in 11 and 12.
    let pin = FileVoteLog::open(path.clone()).unwrap();
    for view in [10, 11, 12] {
        pin.record_timeout(view).unwrap();
    }
    drop(pin);

    let journal = classify_journal(&path).unwrap();
    let record = load_vote_log(&path).unwrap();
    let log = Arc::new(FileVoteLog::open(path.clone()).unwrap());
    let (tx, _rx) = mpsc::channel(64);
    let mut engine = ConsensusEngine::with_recovered_state_and_vote_log(
        0,
        key(0),
        EpochManager::new(validator_set()),
        60_000,
        120_000,
        tx,
        12,
        signed_qc(9),
        QuorumCertificate::genesis(),
        0,
        record.last_voted_view,
        record.last_commit_voted_view,
        log,
    );
    engine.set_timeout_floor(record.last_timeout_view);
    let (start, _) = restore_view_entry(&mut engine, &path, journal);
    assert_eq!(
        start,
        ViewEntryStart::Unbacked {
            enter: 10,
            signed: 12
        }
    );
    assert!(!engine.view_reports_backed());

    // It still signs by its vote log: a Timeout in 12 (no certificate
    // enters 12, so the record cannot back it yet).
    engine.on_timeout().unwrap();
    assert!(!engine.view_reports_backed());
    assert_eq!(load_vote_log(&path).unwrap().last_timeout_view, 12);

    // Timeouts of members 1 and 2 complete a TC for 12 with its own: the
    // TC enters 13, and the Timeout in 13 writes that entry first.
    let message = engine.signing_profile().timeout_message(12);
    for sender in [1u32, 2] {
        engine
            .process_event(ConsensusEvent::Message(ConsensusMessage::Timeout(
                n42_primitives::consensus::TimeoutMessage {
                    view: 12,
                    high_qc: signed_qc(9),
                    sender,
                    signature: engine
                        .signing_profile()
                        .sign(&key(sender as usize), &message),
                },
            )))
            .unwrap();
    }
    assert_eq!(engine.current_view(), 13);
    engine.on_timeout().unwrap();
    assert!(engine.view_reports_backed());
    assert_eq!(engine.durable_entry_enter(), 13);
    let entry = load_view_entry(&path).certificate().unwrap();
    assert!(matches!(entry, EntryCertificate::Tc(ref tc) if tc.view == 12));
}

/// devlog-308: the log of every start keeps its marker, also after its first record,
/// whichever that is. A loader without the marker refuses it and changes nothing.
#[test]
fn a_started_log_keeps_its_marker_whatever_is_recorded() {
    type Record = fn(&FileVoteLog) -> n42_consensus::error::ConsensusResult<()>;
    let records: [Record; 4] = [
        |log| log.record_vote(5),
        |log| log.record_commit_vote(5),
        |log| log.record_timeout(5),
        |log| log.record_vote_floor(5),
    ];
    for record in records {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let refused = || {
            let before = std::fs::read(&path).unwrap();
            for _ in 0..3 {
                let error = load_vote_log(&path).unwrap_err().to_string();
                assert!(error.contains("invalid vote log length 40"), "{error}");
                assert!(classify_journal(&path).is_err());
            }
            assert_eq!(std::fs::read(&path).unwrap(), before);
        };
        n42_consensus_service::persistence::record_started(&path).unwrap();
        refused();
        let log = FileVoteLog::open(path.clone()).unwrap();
        log.mark_new_key().unwrap();
        refused();
        record(&log).unwrap();
        refused();
        let ours = n42_consensus_service::persistence::load_vote_log(&path).unwrap();
        assert!(!ours.is_empty());
    }
}

/// A fresh datadir is a fresh start.
#[test]
fn a_fresh_datadir_is_a_fresh_start() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vote_log.bin");
    let journal = classify_journal(&path).unwrap();
    assert_eq!(journal, JournalState::Missing);
    let log = Arc::new(FileVoteLog::open(path.clone()).unwrap());
    let (mut engine, _rx) = engine_at(0, log);
    let (start, load) = restore_view_entry(&mut engine, &path, journal);
    assert_eq!(start, ViewEntryStart::Fresh);
    assert!(!load.present);
    assert!(engine.view_reports_backed());
}

/// What a start makes of the vote log: `refused`, `lost` (no record: it
/// abstains, or a floor is checked), or the four fields that it goes on with.
fn read_as(state: io::Result<JournalState>) -> String {
    match state {
        Err(_) => "refused".into(),
        Ok(JournalState::Missing) => "lost".into(),
        Ok(JournalState::Present(r)) => format!(
            "{} {} {} {}",
            r.last_voted_view, r.last_commit_voted_view, r.last_timeout_view, r.vote_floor
        ),
    }
}

/// A vote log that is missing, emptied or cut off, in a directory where the key
/// voted up to 18, gave up view 20 and has the floor 24. The pin takes a cut at a
/// field for an older format and forgets what came after it; the tree refuses.
#[test]
fn a_vote_log_that_was_cut_off_is_refused_on_profile1() {
    use n42_consensus_service::persistence::{classify_journal as tree, refuse_cut_vote_log};
    for (len, with_lock, pin, now) in [
        (None, true, "refused", "refused"),
        (None, false, "lost", "lost"),
        (Some(0), true, "refused", "refused"),
        (Some(0), false, "lost", "lost"),
        (Some(5), true, "refused", "refused"),
        (Some(8), true, "18 18 0 0", "refused"),
        (Some(16), true, "18 17 0 0", "refused"),
        (Some(16), false, "18 17 0 0", "refused"),
        (Some(20), true, "refused", "refused"),
        (Some(24), true, "18 17 20 0", "refused"),
        (Some(24), false, "18 17 20 0", "refused"),
        (Some(31), true, "refused", "refused"),
        (Some(32), true, "18 17 20 24", "18 17 20 24"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vote_log.bin");
        let log = FileVoteLog::open(path.clone()).unwrap();
        if with_lock {
            log.record_lock(&signed_qc(17)).unwrap();
        }
        log.record_vote(18).unwrap();
        log.record_commit_vote(17).unwrap();
        log.record_timeout(20).unwrap();
        log.record_vote_floor(24).unwrap();
        drop(log);
        match len {
            None => std::fs::remove_file(&path).unwrap(),
            Some(len) => std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(len)
                .unwrap(),
        }
        let at = format!("{len:?} bytes, lock: {with_lock}");
        assert_eq!(read_as(classify_journal(&path)), pin, "pin, {at}");
        let start = refuse_cut_vote_log(&path).and_then(|()| tree(&path));
        assert_eq!(read_as(start), now, "tree, {at}");
        let left = std::fs::metadata(&path).ok().map(|meta| meta.len());
        assert_eq!(left, len, "a refused start changes nothing, {at}");
    }
}
