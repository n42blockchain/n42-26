//! AM48 step 2: 1.2 / 1.3 adoption and entry journalling (V-AM48 rows).
//!
//! The ruling is `AM48-FINAL-lock-below-view.md` (n42-52, 2026-12-09),
//! sections 1.2, 1.3, 4, 6 and 10. Rows are `(V, L.view, source, q.view
//! [, tc.view, rotate]) -> (V', L'.view, c')` with real BLS certificates
//! over four validators. Every row also checks the invariant `L.view <= V`
//! and that a moved view is backed by a durable entry record written before
//! the move (F8).
//!
//! The sign rows of the shared vote-order table are read from its file
//! ([`vote_order_vector`]): the commit rows run through the CommitVote cast
//! before leaving V on its QC, the round1 rows through a Proposal. Our own
//! rows on RoundState alone are `round::vote_watermark_table`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use alloy_primitives::{Address, B256};
use n42_chainspec::ValidatorInfo;
use n42_primitives::BlsSecretKey;
use n42_primitives::consensus::{
    ConsensusMessage, Decide, NewView, PrepareQC, Proposal, QuorumCertificate, TimeoutCertificate,
    TimeoutMessage, ViewNumber,
};
use tokio::sync::mpsc;

use super::qc_adopt::QcAdoption;
use super::quorum::{
    TimeoutCollector, VoteCollector, commit_signing_message, newview_signing_message,
    proposal_signing_message, signing_message, timeout_signing_message,
};
use super::round::RoundState;
use super::state_machine::{ConsensusEngine, ConsensusEvent, EngineOutput};
use super::view_entry::EntryCertificate;
use super::vote_order_vector;
use crate::error::ConsensusResult;
use crate::validator::ValidatorSet;
use crate::vote_log::VoteLogWriter;

/// The view every row starts in.
const V: ViewNumber = 10;

fn keys() -> Vec<BlsSecretKey> {
    (0..4u8)
        .map(|i| BlsSecretKey::key_gen(&[0x48 + i; 32]).unwrap())
        .collect()
}

fn set(sks: &[BlsSecretKey]) -> ValidatorSet {
    let infos: Vec<_> = sks
        .iter()
        .enumerate()
        .map(|(i, sk)| ValidatorInfo {
            address: Address::with_last_byte(i as u8),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&infos, 1)
}

fn hash(view: ViewNumber) -> B256 {
    B256::with_last_byte(view as u8)
}

fn prepare_qc(view: ViewNumber, sks: &[BlsSecretKey], vs: &ValidatorSet) -> QuorumCertificate {
    let mut collector = VoteCollector::new(view, hash(view), vs.len());
    for i in 0..3u32 {
        collector
            .add_vote(i, sks[i as usize].sign(&signing_message(view, &hash(view))))
            .unwrap();
    }
    collector.build_qc(vs).unwrap()
}

fn commit_qc(view: ViewNumber, sks: &[BlsSecretKey], vs: &ValidatorSet) -> QuorumCertificate {
    let message = commit_signing_message(view, &hash(view), &B256::ZERO);
    let mut collector = VoteCollector::new(view, hash(view), vs.len());
    for i in 0..3u32 {
        collector
            .add_vote(i, sks[i as usize].sign(&message))
            .unwrap();
    }
    collector.build_qc_with_message(vs, &message).unwrap()
}

/// QC of `view`; genesis for view 0.
fn pqc(view: ViewNumber, sks: &[BlsSecretKey], vs: &ValidatorSet) -> QuorumCertificate {
    if view == 0 {
        QuorumCertificate::genesis()
    } else {
        prepare_qc(view, sks, vs)
    }
}

fn timeout(
    view: ViewNumber,
    sender: u32,
    high_qc: QuorumCertificate,
    sks: &[BlsSecretKey],
) -> TimeoutMessage {
    TimeoutMessage {
        view,
        high_qc,
        sender,
        signature: sks[sender as usize].sign(&timeout_signing_message(view)),
    }
}

/// A TC for `view` whose HighQC is `high_qc` (signed by 0, 1, 2).
fn tc(
    view: ViewNumber,
    high_qc: QuorumCertificate,
    sks: &[BlsSecretKey],
    vs: &ValidatorSet,
) -> TimeoutCertificate {
    let message = timeout_signing_message(view);
    let mut collector = TimeoutCollector::new(view, vs.len());
    for i in 0..3u32 {
        collector
            .add_verified_timeout(i, sks[i as usize].sign(&message), high_qc.clone())
            .unwrap();
    }
    collector.build_tc(vs).unwrap()
}

fn decide(view: ViewNumber, sks: &[BlsSecretKey], vs: &ValidatorSet) -> ConsensusMessage {
    ConsensusMessage::Decide(Decide {
        view,
        block_hash: hash(view),
        commit_qc: commit_qc(view, sks, vs),
        validator_changes_hash: B256::ZERO,
    })
}

fn proposal(
    view: ViewNumber,
    justify_qc: QuorumCertificate,
    prepare_qc: Option<QuorumCertificate>,
    proposer: u32,
    sks: &[BlsSecretKey],
) -> Proposal {
    let block_hash = hash(view);
    Proposal {
        view,
        block_hash,
        justify_qc,
        proposer,
        signature: sks[proposer as usize].sign(&proposal_signing_message(view, &block_hash, &None)),
        prepare_qc,
        tx_root_hash: None,
        validator_changes: None,
    }
}

/// The journal calls in order; entry writes fail while `fail_entry` is set.
#[derive(Debug, Default)]
struct Journal {
    calls: Mutex<Vec<String>>,
    fail_entry: AtomicBool,
    /// AM35: blocks are reported not durable (data missing) while set.
    unavailable: AtomicBool,
}

impl Journal {
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn entries(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|c| c.starts_with("entry:"))
            .collect()
    }
}

impl VoteLogWriter for Journal {
    fn ensure_block_durable(
        &self,
        _view: u64,
        block_hash: B256,
    ) -> ConsensusResult<crate::BlockDurability> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Ok(crate::BlockDurability::Unavailable {
                missing: block_hash,
            });
        }
        Ok(crate::BlockDurability::Durable)
    }
    fn record_vote(&self, view: u64) -> ConsensusResult<()> {
        self.calls.lock().unwrap().push(format!("vote:{view}"));
        Ok(())
    }
    fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
        self.calls.lock().unwrap().push(format!("commit:{view}"));
        Ok(())
    }
    fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
        self.calls.lock().unwrap().push(format!("timeout:{view}"));
        Ok(())
    }
    fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
        self.calls.lock().unwrap().push(format!("floor:{view}"));
        Ok(())
    }
    fn record_view_entry(&self, cert: &EntryCertificate) -> ConsensusResult<()> {
        if self.fail_entry.load(Ordering::SeqCst) {
            return Err(crate::error::ConsensusError::VoteLogFsync(
                "injected entry write failure".into(),
            ));
        }
        let entry = match cert {
            EntryCertificate::Qc(qc) => format!("entry:qc:{}", qc.view),
            EntryCertificate::Tc(tc) => format!("entry:tc:{}", tc.view),
            EntryCertificate::Jc(_) => "entry:jc".to_string(),
        };
        self.calls.lock().unwrap().push(entry);
        Ok(())
    }
}

struct Node {
    engine: ConsensusEngine,
    journal: Arc<Journal>,
    rx: mpsc::Receiver<EngineOutput>,
    sks: Vec<BlsSecretKey>,
    vs: ValidatorSet,
}

impl Node {
    /// Validator `index` in view `view` with lock `lock` (0: genesis) and
    /// the timeout count `c` = 2.
    fn at(index: u32, view: ViewNumber, lock: ViewNumber) -> Self {
        let sks = keys();
        let vs = set(&sks);
        let (tx, rx) = mpsc::channel(1024);
        let mut engine = ConsensusEngine::new(
            index,
            sks[index as usize].clone(),
            vs.clone(),
            60_000,
            120_000,
            tx,
        );
        let journal = Arc::new(Journal::default());
        engine.set_vote_log(journal.clone());
        engine.advance_to_view(view).unwrap();
        if lock > 0 {
            let lock_qc = prepare_qc(lock, &sks, &vs);
            engine.round_state.update_locked_qc(&lock_qc);
        }
        engine.round_state.restore_timeout_count(view, 2);
        let mut node = Self {
            engine,
            journal,
            rx,
            sks,
            vs,
        };
        node.drain();
        node
    }

    /// A follower in V: neither V's leader nor V + 1's.
    fn follower(lock: ViewNumber) -> Self {
        let probe = Self::at(0, V, 0);
        let busy = [
            probe.engine.leader_index_of_view(V),
            probe.engine.leader_index_of_view(V + 1),
        ];
        let index = (0..4).find(|i| !busy.contains(i)).unwrap();
        Self::at(index, V, lock)
    }

    fn drain(&mut self) -> Vec<EngineOutput> {
        let mut outputs = Vec::new();
        while let Ok(output) = self.rx.try_recv() {
            outputs.push(output);
        }
        outputs
    }

    fn deliver(&mut self, msg: ConsensusMessage) -> ConsensusResult<()> {
        self.engine.process_event(ConsensusEvent::Message(msg))
    }

    fn qc(&self, view: ViewNumber) -> QuorumCertificate {
        pqc(view, &self.sks, &self.vs)
    }

    fn other(&self) -> u32 {
        (self.engine.my_index() + 1) % 4
    }

    /// `(V', L'.view, c')`, after checking the invariant and the entry
    /// journal: a node that left V holds a durable entry record for the
    /// view it reached, except after the normal Decide(V) in V (lock V,
    /// view V + 1: its entry is written before the first signature in
    /// V + 1, as before AM48).
    fn state(&self) -> (ViewNumber, ViewNumber, u32) {
        let view = self.engine.current_view();
        let lock = self.engine.locked_qc().view;
        assert!(lock <= view, "AM48 1.1: lock {lock} above view {view}");
        let normal_decide = view == V + 1 && self.engine.last_committed_qc().view == V;
        if view > V && !normal_decide {
            assert!(
                self.engine.durable_entry_enter() >= view,
                "F8: view {view} entered without a durable entry ({})",
                self.engine.durable_entry_enter()
            );
        }
        (view, lock, self.engine.consecutive_timeouts())
    }

    fn commit_votes(outputs: &[EngineOutput], view: ViewNumber) -> usize {
        outputs
            .iter()
            .filter(|o| {
                matches!(o, EngineOutput::SendToValidator(_, ConsensusMessage::CommitVote(cv)) if cv.view == view)
            })
            .count()
    }
}

/// c is 2 in every starting state: kept = 2, reset = 0.
const KEPT: u32 = 2;
const RESET: u32 = 0;

// ── 1.2: sources up to the view, in place; above the view, q + 1 ──

/// A late Timeout (carrier below V): q < V and q == V in place, q > V
/// enters q + 1 (before AM48 a QC above V was dropped).
#[test]
fn late_timeout_high_qc() {
    for (q, expected) in [(7, (V, 7, KEPT)), (V, (V, V, KEPT)), (12, (13, 12, RESET))] {
        let mut node = Node::follower(5);
        let msg = timeout(V - 1, node.other(), node.qc(q), &node.sks);
        node.deliver(ConsensusMessage::Timeout(msg)).unwrap();
        assert_eq!(node.state(), expected, "q = {q}");
    }
}

/// A current-view Timeout with a valid signature: q == V in place (1.1
/// allows L == V), q > V enters q + 1 (before AM48 the QC was dropped).
#[test]
fn current_timeout_high_qc() {
    for (q, expected) in [(V, (V, V, KEPT)), (12, (13, 12, RESET))] {
        let mut node = Node::follower(5);
        let msg = timeout(V, node.other(), node.qc(q), &node.sks);
        node.deliver(ConsensusMessage::Timeout(msg)).unwrap();
        assert_eq!(node.state(), expected, "q = {q}");
        if q > V {
            assert_eq!(node.journal.entries(), vec!["entry:qc:12".to_string()]);
        }
    }
}

/// Nothing of a forged message is used: a real QC in a Timeout whose sender
/// signature fails changes neither lock nor view, whether the Timeout is late,
/// current, inside the buffering window or beyond it. The same Timeout with
/// the right signature then counts, so the forged one used nothing up.
#[test]
fn a_forged_timeout_gives_its_real_qc_to_nobody() {
    let far = V + super::state_machine::FUTURE_VIEW_WINDOW + 10;
    for view in [V - 1, V, V + 1, far] {
        for q in [7, V, 12] {
            let mut node = Node::follower(5);
            let good = timeout(view, node.other(), node.qc(q), &node.sks);
            let mut forged = good.clone();
            forged.signature = node.sks[0].sign(b"not a timeout");
            let _ = node.deliver(ConsensusMessage::Timeout(forged));
            assert_eq!(node.state(), (V, 5, KEPT), "view {view}, q = {q}");
            node.deliver(ConsensusMessage::Timeout(good)).unwrap();
            assert_eq!(
                node.engine.locked_qc().view,
                q,
                "the real one: view {view}, q = {q}"
            );
        }
    }
}

/// The same for a Proposal: late, future, beyond the window, and one refused
/// because its justify is not below its view.
#[test]
fn a_forged_proposal_gives_its_real_qcs_to_nobody() {
    let far = V + super::state_machine::FUTURE_VIEW_WINDOW + 10;
    for (view, q) in [(V - 1, 7), (V + 1, 7), (V + 1, V), (far, 12), (V - 1, 12)] {
        let mut node = Node::follower(5);
        let leader = node.engine.leader_index_of_view(view);
        let good = proposal(view, node.qc(q), None, leader, &node.sks);
        let mut forged = good.clone();
        forged.signature = node.sks[(leader as usize + 1) % 4].sign(b"not a proposal");
        let _ = node.deliver(ConsensusMessage::Proposal(forged));
        assert_eq!(node.state(), (V, 5, KEPT), "view {view}, q = {q}");
        let _ = node.deliver(ConsensusMessage::Proposal(good));
        assert_eq!(
            node.engine.locked_qc().view,
            q,
            "the real one: view {view}, q = {q}"
        );
    }
    // A late one with the piggybacked PrepareQC of its own view.
    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(8);
    let good = proposal(8, node.qc(7), Some(node.qc(8)), leader, &node.sks);
    let mut forged = good.clone();
    forged.signature = node.sks[(leader as usize + 1) % 4].sign(b"not a proposal");
    let _ = node.deliver(ConsensusMessage::Proposal(forged));
    assert_eq!(node.state(), (V, 5, KEPT));
    let _ = node.deliver(ConsensusMessage::Proposal(good));
    assert_eq!(node.engine.locked_qc().view, 8);
}

/// A future Timeout (carrier above V, inside the window): q < V in place
/// (before AM48 it was dropped), q == V enters V + 1 (lower bound; B+ is a
/// later step), q > V enters q + 1.
#[test]
fn future_timeout_high_qc() {
    for (q, expected) in [
        (7, (V, 7, KEPT)),
        (V, (V + 1, V, RESET)),
        (12, (13, 12, RESET)),
    ] {
        let mut node = Node::follower(5);
        let msg = timeout(V + 1, node.other(), node.qc(q), &node.sks);
        node.deliver(ConsensusMessage::Timeout(msg)).unwrap();
        assert_eq!(node.state(), expected, "q = {q}");
    }
}

// ── n42-52's carrier rule: a real QC(V) in a carrier that is itself
// rejected does not move the node; from a Timeout or Proposal whose signature
// fails it is not used at all ──

/// (a) A future Proposal(V + 1, justify QC(V)) with a garbage proposer
/// signature: not used. The same proposal correctly signed by V + 1's
/// leader moves the node to V + 1; a garbage-signed one whose justify is
/// above V moves nothing either.
#[test]
fn carrier_rule_future_proposal() {
    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(V + 1);
    let mut p = proposal(V + 1, node.qc(V), None, leader, &node.sks);
    p.signature = node.sks[(leader as usize + 1) % 4].sign(b"not a proposal");
    let _ = node.deliver(ConsensusMessage::Proposal(p));
    assert_eq!(node.state(), (V, 5, KEPT), "garbage signature, q == V");

    let mut node = Node::follower(5);
    let p = proposal(V + 1, node.qc(V), None, leader, &node.sks);
    let _ = node.deliver(ConsensusMessage::Proposal(p));
    assert_eq!(
        node.state(),
        (V + 1, V, RESET),
        "leader's signature, q == V"
    );

    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(13);
    let mut p = proposal(13, node.qc(12), None, leader, &node.sks);
    p.signature = node.sks[(leader as usize + 1) % 4].sign(b"not a proposal");
    let _ = node.deliver(ConsensusMessage::Proposal(p));
    assert_eq!(node.state(), (V, 5, KEPT), "garbage signature, q > V");
}

/// (b) A Timeout beyond the buffering window carrying QC(V) with a bad
/// signature: not used; with a valid signature it moves to V + 1; a bad
/// signature over a QC above V moves nothing either.
#[test]
fn carrier_rule_timeout_beyond_window() {
    let far = V + super::state_machine::FUTURE_VIEW_WINDOW + 10;
    for (q, bad, expected) in [
        (V, true, (V, 5, KEPT)),
        (V, false, (V + 1, V, RESET)),
        (12, true, (V, 5, KEPT)),
        (12, false, (13, 12, RESET)),
    ] {
        let mut node = Node::follower(5);
        let mut msg = timeout(far, node.other(), node.qc(q), &node.sks);
        if bad {
            msg.signature = node.sks[0].sign(b"not a timeout");
        }
        let _ = node.deliver(ConsensusMessage::Timeout(msg));
        assert_eq!(node.state(), expected, "q = {q}, bad signature = {bad}");
    }
}

/// (c) A PrepareQC whose view is not its QC's (view V + 1, QC(V)), with
/// either block hash: in place. A mismatched one whose QC is above V still
/// enters q + 1.
#[test]
fn carrier_rule_mismatched_prepare_qc() {
    for block in [hash(V + 1), hash(V)] {
        let mut node = Node::follower(5);
        let pqc = PrepareQC {
            view: V + 1,
            block_hash: block,
            qc: node.qc(V),
        };
        let _ = node.deliver(ConsensusMessage::PrepareQC(pqc));
        assert_eq!(node.state(), (V, V, KEPT), "block {block}");
    }
    let mut node = Node::follower(5);
    let pqc = PrepareQC {
        view: 13,
        block_hash: hash(13),
        qc: node.qc(12),
    };
    let _ = node.deliver(ConsensusMessage::PrepareQC(pqc));
    assert_eq!(node.state(), (13, 12, RESET));
}

/// n42-52 (P2P-OPEN): an honest Proposal(V + 1, justify QC(V)) whose view's
/// validator set is not known exactly (an unstaged epoch boundary: V is
/// the last view of epoch 0) does not move the node on QC(V); it is taken
/// in place and the proposal is buffered. Once the next set is staged the
/// same proposal moves the node to V + 1.
#[test]
fn carrier_rule_unknown_set_does_not_move() {
    let sks = keys();
    let vs = set(&sks);
    let infos: Vec<_> = sks
        .iter()
        .enumerate()
        .map(|(i, sk)| ValidatorInfo {
            address: Address::with_last_byte(i as u8),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    let (tx, rx) = mpsc::channel(1024);
    let probe = ConsensusEngine::new(0, sks[0].clone(), vs.clone(), 60_000, 120_000, tx.clone());
    let busy = [probe.leader_in_set(V, &vs), probe.leader_in_set(V + 1, &vs)];
    let index = (0..4).find(|i| !busy.contains(i)).unwrap();
    let mut engine = ConsensusEngine::with_epoch_manager(
        index,
        sks[index as usize].clone(),
        crate::validator::EpochManager::with_epoch_length(vs.clone(), V),
        60_000,
        120_000,
        tx,
    );
    let journal = Arc::new(Journal::default());
    engine.set_vote_log(journal.clone());
    engine.advance_to_view(V).unwrap();
    engine
        .round_state
        .update_locked_qc(&prepare_qc(5, &sks, &vs));
    engine.round_state.restore_timeout_count(V, 2);
    assert!(
        engine
            .epoch_manager()
            .known_validator_set_for_view(V + 1)
            .is_none()
    );
    let mut node = Node {
        engine,
        journal,
        rx,
        sks,
        vs,
    };
    node.drain();
    let leader = busy[1];
    let p = proposal(V + 1, node.qc(V), None, leader, &node.sks);

    let _ = node.deliver(ConsensusMessage::Proposal(p.clone()));
    assert_eq!(node.state(), (V, V, KEPT), "set of V + 1 unknown");

    node.engine
        .epoch_manager_mut()
        .stage_next_epoch(&infos, 1)
        .unwrap();
    let _ = node.deliver(ConsensusMessage::Proposal(p));
    assert_eq!(node.state(), (V + 1, V, RESET), "set of V + 1 staged");
}

/// P2P-OPEN row 2: a future Proposal with a wrong proposer or a bad
/// signature, whose set is known, is refused at ingress with an error and
/// is not buffered (it would otherwise be refused only on replay).
#[test]
fn future_proposal_failing_carrier_is_not_buffered() {
    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(V + 2);
    let mut bad_sig = proposal(V + 2, node.qc(9), None, leader, &node.sks);
    bad_sig.signature = node.sks[(leader as usize + 1) % 4].sign(b"not a proposal");
    let wrong = (leader + 1) % 4;
    let wrong_proposer = proposal(V + 2, node.qc(9), None, wrong, &node.sks);
    for p in [bad_sig, wrong_proposer] {
        assert!(node.deliver(ConsensusMessage::Proposal(p)).is_err());
        assert!(node.engine.future_msg_buffer.is_empty());
    }
    let honest = proposal(V + 2, node.qc(9), None, leader, &node.sks);
    node.deliver(ConsensusMessage::Proposal(honest)).unwrap();
    assert_eq!(
        node.engine.future_msg_buffer.len(),
        1,
        "honest one buffered"
    );
    assert_eq!(node.state(), (V, 9, KEPT));
}

/// A fetched answer (`commit_qc/1`, the CP1 anchor) has no signature of
/// its own: a prepare-domain QC of V is taken in place, a CommitQC(V)
/// decides V and moves the node to V + 1.
#[test]
fn carrier_rule_fetched_qc_of_view() {
    let mut node = Node::follower(5);
    let qc = node.qc(V);
    assert_eq!(
        node.engine.adopt_verified_qc(&qc).unwrap(),
        QcAdoption::NotAbove
    );
    assert_eq!(node.state(), (V, V, KEPT));

    let mut node = Node::follower(5);
    let cqc = commit_qc(V, &node.sks, &node.vs);
    assert_eq!(
        node.engine.adopt_verified_qc(&cqc).unwrap(),
        QcAdoption::Jumped
    );
    assert_eq!(node.state(), (V + 1, V, RESET));
}

/// A proposal of V whose piggybacked PrepareQC is above V: the node enters
/// q + 1 and casts no Round-1 vote for the proposal of the view it left
/// (before AM48 it locked above its view and voted).
#[test]
fn piggybacked_prepare_qc_above_view() {
    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(V);
    let p = proposal(V, node.qc(9), Some(node.qc(12)), leader, &node.sks);
    node.deliver(ConsensusMessage::Proposal(p)).unwrap();
    assert_eq!(node.state(), (13, 12, RESET));
    let outputs = node.drain();
    assert!(
        !outputs.iter().any(|o| matches!(
            o,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(_))
        )),
        "no vote for a view left: {outputs:?}"
    );
}

/// A piggybacked PrepareQC of V itself (carrier is V's proposal): in place.
#[test]
fn piggybacked_prepare_qc_of_view_in_place() {
    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(V);
    let p = proposal(V, node.qc(9), Some(node.qc(V)), leader, &node.sks);
    node.deliver(ConsensusMessage::Proposal(p)).unwrap();
    assert_eq!(node.state(), (V, V, KEPT));
}

/// Ruling A (#162): a refused proposal's verified justify: q == V in
/// place, q > V enters q + 1.
#[test]
fn refused_justify() {
    for (q, expected) in [(V, (V, V, KEPT)), (12, (13, 12, RESET))] {
        let mut node = Node::follower(5);
        let leader = node.engine.leader_index_of_view(V);
        let p = proposal(V, node.qc(q), None, leader, &node.sks);
        assert!(node.deliver(ConsensusMessage::Proposal(p)).is_err());
        assert_eq!(node.state(), expected, "q = {q}");
    }
}

/// A view report reply's QC (one member's reply; B+ will hold it, step 4):
/// q < V in place, q == V
/// enters V + 1 (before AM48 it stayed in V), q > V enters q + 1.
#[test]
fn view_report_qc() {
    for (q, expected) in [
        (7, (V, 7, KEPT)),
        (V, (V + 1, V, RESET)),
        (12, (13, 12, RESET)),
    ] {
        let mut node = Node::follower(5);
        let qc = node.qc(q);
        node.engine.adopt_view_report_qc(&qc).unwrap();
        assert_eq!(node.state(), expected, "q = {q}");
    }
}

/// A `/rpc/view_cert/1` reply's prepare-domain QC of V, after its
/// PrepareQC path: V + 1. Any other view does nothing here.
#[test]
fn view_cert_prepare_qc_of_view() {
    let mut node = Node::follower(5);
    let qc = node.qc(V);
    assert!(!node.engine.enter_on_view_cert_qc(&node.qc(9)).unwrap());
    assert!(node.engine.enter_on_view_cert_qc(&qc).unwrap());
    assert_eq!(node.state(), (V + 1, V, RESET));
}

/// A commit-QC pull (commit domain) of V: V + 1, and no CommitVote(V)
/// even when this node could cast one (objection 1).
#[test]
fn commit_qc_pull_of_view_casts_no_commit_vote() {
    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(V);
    let p = proposal(V, node.qc(9), None, leader, &node.sks);
    node.deliver(ConsensusMessage::Proposal(p)).unwrap();
    node.engine
        .process_event(ConsensusEvent::BlockImported(hash(V)))
        .unwrap();
    node.drain();
    let cqc = commit_qc(V, &node.sks, &node.vs);
    assert_eq!(
        node.engine.adopt_verified_qc(&cqc).unwrap(),
        QcAdoption::Jumped
    );
    let outputs = node.drain();
    assert_eq!(Node::commit_votes(&outputs, V), 0, "{outputs:?}");
    assert_eq!(node.state(), (V + 1, V, RESET));
}

/// A Decide above V (exempt from the future buffer, so it never reaches the
/// QC jump) enters q + 1 with its CommitQC journalled first; Decide(V) in V
/// is the normal commit path and writes no entry.
#[test]
fn decide_entry() {
    let mut node = Node::follower(5);
    let msg = decide(12, &node.sks, &node.vs);
    node.deliver(msg).unwrap();
    assert_eq!(node.state().0, 13);
    assert_eq!(node.engine.locked_qc().view, 12);
    assert_eq!(node.journal.entries(), vec!["entry:qc:12".to_string()]);

    let mut node = Node::follower(5);
    let msg = decide(V, &node.sks, &node.vs);
    node.deliver(msg).unwrap();
    assert_eq!(node.state().0, V + 1);
    assert!(
        node.journal.entries().is_empty(),
        "Decide(V): no entry write"
    );
}

// ── 1.3: TC entry T = max(VAT, hqc + 1); stale TCs ──

/// A received TC (view_cert) without rotation, VAT = tc.view + 1 = V + 1:
/// HighQC below VAT - 1 and the tie (hqc + 1 == VAT) enter VAT by the TC
/// and keep c; hqc + 1 > VAT enters hqc + 1 by the QC and resets c.
#[test]
fn received_tc_entry() {
    for (hqc, expected, entry) in [
        (8, (V + 1, 8, KEPT), "entry:tc:10"),
        (V, (V + 1, V, KEPT), "entry:tc:10"),
        (V + 2, (V + 3, V + 2, RESET), "entry:qc:12"),
    ] {
        let mut node = Node::follower(5);
        let cert = tc(V, node.qc(hqc), &node.sks, &node.vs);
        node.engine.process_view_cert_tc(cert).unwrap();
        assert_eq!(node.state(), expected, "hqc = {hqc}");
        assert_eq!(
            node.journal.entries(),
            vec![entry.to_string()],
            "hqc = {hqc}"
        );
    }
}

/// The same under A22 rotation with tenure 8: TC(10) leads to VAT = 16.
#[test]
fn received_tc_entry_under_rotation() {
    for (hqc, expected) in [
        (14, (16, 14, KEPT)),
        (15, (16, 15, KEPT)),
        (17, (18, 17, RESET)),
    ] {
        let mut node = Node::follower(5);
        node.engine
            .set_leader_schedule(crate::validator::LeaderSchedule {
                tenure: 8,
                rotate_on_timeout_from: Some(0),
            });
        assert_eq!(node.engine.view_after_tc(V), 16);
        let cert = tc(V, node.qc(hqc), &node.sks, &node.vs);
        node.engine.process_view_cert_tc(cert).unwrap();
        assert_eq!(node.state(), expected, "hqc = {hqc}");
    }
}

/// A gossiped NewView(VAT) whose TC's HighQC is above VAT: hqc + 1.
#[test]
fn new_view_entry_above_vat() {
    let mut node = Node::follower(5);
    let vat = V + 1;
    let leader = node.engine.leader_index_of_view(vat);
    let nv = NewView {
        view: vat,
        timeout_cert: tc(V, node.qc(V + 3), &node.sks, &node.vs),
        leader,
        signature: node.sks[leader as usize].sign(&newview_signing_message(vat)),
    };
    node.deliver(ConsensusMessage::NewView(nv)).unwrap();
    assert_eq!(node.state(), (V + 4, V + 3, RESET));
}

/// A TC this node forms as VAT's leader with a HighQC above VAT: it still
/// sends NewView(VAT), after the entry of T = hqc + 1 is journalled, and
/// enters T.
#[test]
fn own_tc_entry_above_vat_still_sends_new_view() {
    let probe = Node::at(0, V, 0);
    let vat = V + 1;
    let leader = probe.engine.leader_index_of_view(vat);
    drop(probe);
    let mut node = Node::at(leader, V, 5);
    let cert = tc(V, node.qc(V + 3), &node.sks, &node.vs);
    let mut collector = TimeoutCollector::new(V, node.vs.len());
    let message = timeout_signing_message(V);
    for i in 0..3u32 {
        collector
            .add_verified_timeout(i, node.sks[i as usize].sign(&message), cert.high_qc.clone())
            .unwrap();
    }
    node.engine.timeout_collector = Some(collector);
    node.engine.try_form_tc_and_advance(V, vat).unwrap();
    assert_eq!(node.state(), (V + 4, V + 3, RESET));
    assert_eq!(node.journal.entries(), vec!["entry:qc:13".to_string()]);
    let outputs = node.drain();
    assert!(
        outputs.iter().any(|o| matches!(
            o,
            EngineOutput::BroadcastMessage(ConsensusMessage::NewView(nv)) if nv.view == vat
        )),
        "NewView(VAT) is still sent: {outputs:?}"
    );
}

/// A stale TC (VAT <= V, F2): it moves no view by itself; its HighQC is a
/// 1.2 source: == V in place, > V enters hqc + 1.
#[test]
fn stale_tc_high_qc() {
    for (hqc, expected) in [(V, (V, V, KEPT)), (V + 2, (V + 3, V + 2, RESET))] {
        let mut node = Node::follower(5);
        let cert = tc(V - 2, node.qc(hqc), &node.sks, &node.vs);
        node.engine.process_view_cert_tc(cert).unwrap();
        assert_eq!(node.state(), expected, "hqc = {hqc}");
    }
}

// ── F8: a failed entry write adopts nothing, not even in memory ──

#[test]
fn failed_entry_write_adopts_nothing() {
    type Path = fn(&mut Node) -> bool;
    let paths: [(&str, Path); 8] = [
        ("future Decide, q > V", |n| {
            let msg = decide(12, &n.sks, &n.vs);
            n.deliver(msg).is_err()
        }),
        ("late Timeout, q > V", |n| {
            let msg = timeout(V - 1, n.other(), n.qc(12), &n.sks);
            n.deliver(ConsensusMessage::Timeout(msg)).is_err()
        }),
        ("current Timeout, q > V", |n| {
            let msg = timeout(V, n.other(), n.qc(12), &n.sks);
            n.deliver(ConsensusMessage::Timeout(msg)).is_err()
        }),
        ("future Timeout, q == V", |n| {
            let msg = timeout(V + 1, n.other(), n.qc(V), &n.sks);
            n.deliver(ConsensusMessage::Timeout(msg)).is_err()
        }),
        ("view report, q > V", |n| {
            let qc = n.qc(12);
            n.engine.adopt_view_report_qc(&qc).is_err()
        }),
        ("commit-QC pull, q > V", |n| {
            let qc = commit_qc(12, &n.sks, &n.vs);
            n.engine.adopt_verified_qc(&qc).is_err()
        }),
        ("received TC, hqc < VAT", |n| {
            let cert = tc(V, n.qc(8), &n.sks, &n.vs);
            n.engine.process_view_cert_tc(cert).is_err()
        }),
        ("received TC, hqc + 1 > VAT", |n| {
            let cert = tc(V, n.qc(12), &n.sks, &n.vs);
            n.engine.process_view_cert_tc(cert).is_err()
        }),
    ];
    for (name, path) in paths {
        let mut node = Node::follower(5);
        node.journal.fail_entry.store(true, Ordering::SeqCst);
        let errored = path(&mut node);
        // A QC of V itself still runs V's PrepareQC path in place before the
        // entry (the CommitVote-first SHOULD; L == V is allowed by 1.1); the
        // failed entry adopts nothing beyond it.
        let lock = if name.contains("q == V") { V } else { 5 };
        assert_eq!(
            node.state(),
            (V, lock, KEPT),
            "{name}: stays in V, L not raised by the entry"
        );
        assert_eq!(node.engine.durable_entry_enter(), 0, "{name}");
        assert!(node.journal.entries().is_empty(), "{name}");
        let outputs = node.drain();
        assert!(
            !outputs
                .iter()
                .any(|o| matches!(o, EngineOutput::ViewChanged { .. })),
            "{name}: {outputs:?}"
        );
        // The engine paths return the write error; the message paths log it
        // (adoption is liveness only) and keep processing the message.
        let _ = errored;

        // The same QC after the journal recovers enters as usual.
        node.journal.fail_entry.store(false, Ordering::SeqCst);
        path(&mut node);
        assert!(node.state().0 > V, "{name}: retried");
    }
}

// ── 1.2 SHOULD: CommitVote(V) first, when it can be released now ──

/// A follower that voted in V and lacks PrepareQC(V) receives
/// Proposal(V + 1) justified by PrepareQC(V): it casts CommitVote(V)
/// (journalled first) and only then enters V + 1.
#[test]
fn commit_vote_before_leaving_on_a_higher_proposal() {
    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(V);
    let p = proposal(V, node.qc(9), None, leader, &node.sks);
    node.deliver(ConsensusMessage::Proposal(p)).unwrap();
    // The import reports the parent (the justify block), so the native
    // Round-1 vote in V is released (#166) before the CommitVote(V).
    node.engine
        .process_event(ConsensusEvent::BlockImportedWithParent {
            block_hash: hash(V),
            parent_hash: hash(9),
        })
        .unwrap();
    let voted = node.drain();
    assert!(
        voted.iter().any(|o| matches!(
            o,
            EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v)) if v.view == V
        )),
        "the follower voted in V: {voted:?}"
    );

    let next_leader = node.engine.leader_index_of_view(V + 1);
    let next = proposal(V + 1, node.qc(V), None, next_leader, &node.sks);
    node.deliver(ConsensusMessage::Proposal(next)).unwrap();

    let outputs = node.drain();
    let commit_at = outputs
        .iter()
        .position(|o| {
            matches!(o, EngineOutput::SendToValidator(to, ConsensusMessage::CommitVote(cv))
                if *to == leader && cv.view == V && cv.block_hash == hash(V))
        })
        .unwrap_or_else(|| panic!("CommitVote(V) cast: {outputs:?}"));
    let changed_at = outputs
        .iter()
        .position(|o| matches!(o, EngineOutput::ViewChanged { new_view } if *new_view == V + 1))
        .expect("entered V + 1");
    assert!(commit_at < changed_at, "CommitVote(V) before the entry");
    assert_eq!(node.engine.last_commit_voted_view(), V);
    let calls = node.journal.calls();
    let commit = calls.iter().position(|c| c == "commit:10").unwrap();
    let entry = calls.iter().position(|c| c == "entry:qc:10").unwrap();
    assert!(commit < entry, "{calls:?}");
    assert_eq!(node.state().0, V + 1);
}

/// SHOULD row (native, AM35): the block of V cannot be made durable here
/// (its data is missing), so no CommitVote(V) goes out before leaving; the
/// node still enters V + 1 on the leader's Proposal(V + 1).
#[test]
fn no_commit_vote_before_leaving_when_the_block_is_not_durable() {
    let mut node = Node::follower(5);
    let leader = node.engine.leader_index_of_view(V);
    let p = proposal(V, node.qc(9), None, leader, &node.sks);
    node.deliver(ConsensusMessage::Proposal(p)).unwrap();
    node.drain();
    node.journal.unavailable.store(true, Ordering::SeqCst);
    let next_leader = node.engine.leader_index_of_view(V + 1);
    let next = proposal(V + 1, node.qc(V), None, next_leader, &node.sks);
    let _ = node.deliver(ConsensusMessage::Proposal(next));
    let outputs = node.drain();
    assert_eq!(Node::commit_votes(&outputs, V), 0, "{outputs:?}");
    assert!(!node.journal.calls().contains(&"commit:10".to_string()));
    assert_eq!(node.state().0, V + 1);
}

/// Second review M4: a forged QC above V given to the adoption rule is
/// neither adopted nor jumped to.
#[test]
fn forged_qc_above_view_is_not_adopted() {
    let mut node = Node::follower(5);
    let others: Vec<BlsSecretKey> = (0..4u8)
        .map(|i| BlsSecretKey::key_gen(&[0x90 + i; 32]).unwrap())
        .collect();
    let other_set = set(&others);
    let forged = prepare_qc(12, &others, &other_set);
    node.engine.adopt_qc_if_higher(&forged, false);
    assert_eq!(node.state(), (V, 5, KEPT));
    node.engine.adopt_qc_if_higher(&forged, true);
    assert_eq!(node.state(), (V, 5, KEPT));
}

/// Second review F1 (D2-1): a future Proposal of the next epoch is not
/// refused at ingress against the next set staged now: a later Decide in
/// the current epoch may re-stage it. On a non-fixed chain the honest
/// leader's Proposal(V + 1) of epoch 1 (V is the last view of epoch 0) is
/// buffered while this node holds another staged set, and accepted on
/// replay once the set it was signed under is staged.
#[test]
fn next_epoch_proposal_is_buffered_not_refused_at_ingress() {
    let sks = keys();
    let vs = set(&sks);
    let infos = |keys: &[BlsSecretKey]| -> Vec<ValidatorInfo> {
        keys.iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect()
    };
    let stale: Vec<BlsSecretKey> = (0..4u8)
        .map(|i| BlsSecretKey::key_gen(&[0x90 + i; 32]).unwrap())
        .collect();
    let (tx, rx) = mpsc::channel(1024);
    let mut epochs = crate::validator::EpochManager::with_epoch_length(vs.clone(), V);
    epochs.stage_next_epoch(&infos(&stale), 1).unwrap();
    let probe = ConsensusEngine::new(0, sks[0].clone(), vs.clone(), 60_000, 120_000, tx.clone());
    let busy = [probe.leader_in_set(V, &vs), probe.leader_in_set(V + 1, &vs)];
    let index = (0..4).find(|i| !busy.contains(i)).unwrap();
    let mut engine = ConsensusEngine::with_epoch_manager(
        index,
        sks[index as usize].clone(),
        epochs,
        60_000,
        120_000,
        tx,
    );
    let journal = Arc::new(Journal::default());
    engine.set_vote_log(journal.clone());
    engine.advance_to_view(V).unwrap();
    let mut node = Node {
        engine,
        journal,
        rx,
        sks,
        vs,
    };
    node.drain();
    let p = proposal(V + 1, node.qc(V), None, busy[1], &node.sks);

    node.deliver(ConsensusMessage::Proposal(p))
        .expect("a next-epoch proposal is buffered, not refused");
    assert_eq!(
        node.engine.current_view(),
        V,
        "the stale set does not hold it"
    );
    assert_eq!(node.engine.future_msg_buffer.len(), 1, "buffered");

    // A later Decide in epoch 0 re-stages the next set: here, the set the
    // leader signed under. The CommitQC(V) then moves the node into V + 1,
    // and the replay accepts the buffered proposal.
    node.engine
        .epoch_manager_mut()
        .stage_next_epoch(&infos(&node.sks), 1)
        .unwrap();
    let cqc = commit_qc(V, &node.sks, &node.vs);
    assert_eq!(
        node.engine.adopt_verified_qc(&cqc).unwrap(),
        QcAdoption::Jumped
    );
    assert_eq!(node.engine.current_view(), V + 1);
    assert!(node.engine.future_msg_buffer.is_empty(), "replayed");
    assert_eq!(
        node.engine.pending_proposal.as_ref().map(|p| p.view),
        Some(V + 1),
        "the replayed proposal was accepted"
    );
}

/// PR #169 review L3: a next-epoch proposal this node cannot check yet (its
/// set is not the one staged now) is buffered unchecked. A copy with a bad
/// signature and the genuine justify sent first must not make the genuine
/// copy a "duplicate": unchecked copies are neither deduplicated nor
/// ranked, so both are buffered and the replay accepts the genuine one.
#[test]
fn unchecked_bad_signature_copy_first_does_not_shadow_the_genuine_one() {
    let sks = keys();
    let vs = set(&sks);
    let infos = |keys: &[BlsSecretKey]| -> Vec<ValidatorInfo> {
        keys.iter()
            .enumerate()
            .map(|(i, sk)| ValidatorInfo {
                address: Address::with_last_byte(i as u8),
                bls_public_key: sk.public_key(),
                p2p_peer_id: None,
            })
            .collect()
    };
    let stale: Vec<BlsSecretKey> = (0..4u8)
        .map(|i| BlsSecretKey::key_gen(&[0x90 + i; 32]).unwrap())
        .collect();
    let (tx, rx) = mpsc::channel(1024);
    let mut epochs = crate::validator::EpochManager::with_epoch_length(vs.clone(), V);
    epochs.stage_next_epoch(&infos(&stale), 1).unwrap();
    let probe = ConsensusEngine::new(0, sks[0].clone(), vs.clone(), 60_000, 120_000, tx.clone());
    let busy = [probe.leader_in_set(V, &vs), probe.leader_in_set(V + 1, &vs)];
    let index = (0..4).find(|i| !busy.contains(i)).unwrap();
    let mut engine = ConsensusEngine::with_epoch_manager(
        index,
        sks[index as usize].clone(),
        epochs,
        60_000,
        120_000,
        tx,
    );
    let journal = Arc::new(Journal::default());
    engine.set_vote_log(journal.clone());
    engine.advance_to_view(V).unwrap();
    let mut node = Node {
        engine,
        journal,
        rx,
        sks,
        vs,
    };
    node.drain();
    let genuine = proposal(V + 1, node.qc(V), None, busy[1], &node.sks);
    let mut forged = genuine.clone();
    forged.signature = node.sks[(busy[1] as usize + 1) % 4].sign(&proposal_signing_message(
        V + 1,
        &genuine.block_hash,
        &None,
    ));
    node.deliver(ConsensusMessage::Proposal(forged))
        .expect("unchecked: buffered");
    node.deliver(ConsensusMessage::Proposal(genuine))
        .expect("unchecked: buffered");
    assert_eq!(
        node.engine.future_msg_buffer.len(),
        2,
        "the genuine copy is not a duplicate of the unchecked one"
    );
    node.engine
        .epoch_manager_mut()
        .stage_next_epoch(&infos(&node.sks), 1)
        .unwrap();
    let cqc = commit_qc(V, &node.sks, &node.vs);
    assert_eq!(
        node.engine.adopt_verified_qc(&cqc).unwrap(),
        QcAdoption::Jumped
    );
    assert_eq!(node.engine.current_view(), V + 1);
    assert_eq!(
        node.engine.pending_proposal.as_ref().map(|p| p.view),
        Some(V + 1),
        "the genuine copy was replayed and accepted"
    );
}

/// The sign rows of the shared vote-order table, at the engine: a node in
/// view `node_view` with the row's watermarks.
///
/// A `commit` row receives Timeout(16) carrying PrepareQC(15) (property-2
/// row: the node is already in 16 and the QC is below its view); `signs` is
/// whether CommitVote(15) goes out. A `round1` row receives the leader's
/// Proposal(15) on QC(14) for an executed block; `signs` is whether
/// Vote(15) goes out.
#[test]
fn vote_order_table_sign_rows() {
    let mut rows: Vec<_> = vote_order_vector::section("sign_rows", 16)
        .iter()
        .map(|row| {
            assert_eq!(vote_order_vector::view(&row["incoming"], "view"), 15);
            let commit = match row["incoming"]["kind"].as_str() {
                Some("commit") => true,
                Some("round1") => false,
                other => panic!("kind {other:?}"),
            };
            (
                vote_order_vector::name(row),
                commit,
                vote_order_vector::watermarks(row),
                vote_order_vector::view(row, "node_view"),
                row["signs"].as_bool().expect("signs"),
            )
        })
        .collect();
    assert_eq!(rows.iter().filter(|row| row.1).count(), 8, "commit rows");
    // Not table rows: the same messages with nothing in the way, as the
    // controls for the property-2 rows.
    for commit in [false, true] {
        rows.push(("control_fresh_15".into(), commit, (0, 0, 0), 15, true));
    }
    for (name, commit, (lvv, lcvv, tv), node_view, signs) in rows {
        let probe = Node::at(0, node_view, 0);
        let busy = [
            probe.engine.leader_index_of_view(15),
            probe.engine.leader_index_of_view(16),
        ];
        drop(probe);
        let index = (0..4).find(|i| !busy.contains(i)).unwrap();
        let mut node = Node::at(index, node_view, 14);
        node.engine.round_state = RoundState::from_snapshot(
            node_view,
            node.qc(14),
            QuorumCertificate::genesis(),
            0,
            lvv,
            lcvv,
        );
        node.engine.round_state.record_timeout(tv);
        node.engine
            .process_event(ConsensusEvent::BlockImportedWithParent {
                block_hash: hash(15),
                parent_hash: hash(14),
            })
            .unwrap();
        node.drain();
        if !commit {
            let p = proposal(15, node.qc(14), None, busy[0], &node.sks);
            let _ = node.deliver(ConsensusMessage::Proposal(p));
            let outputs = node.drain();
            let votes = outputs
                .iter()
                .filter(|o| {
                    matches!(o, EngineOutput::SendToValidator(_, ConsensusMessage::Vote(v)) if v.view == 15)
                })
                .count();
            assert_eq!(votes, usize::from(signs), "{name}: {outputs:?}");
            assert_eq!(node.engine.current_view(), node_view, "{name}");
            continue;
        }
        let msg = timeout(16, (index + 1) % 4, node.qc(15), &node.sks);
        let _ = node.deliver(ConsensusMessage::Timeout(msg));
        let outputs = node.drain();
        assert_eq!(
            Node::commit_votes(&outputs, 15),
            usize::from(signs),
            "{name}: {outputs:?}"
        );
        assert!(node.engine.current_view() >= 16, "{name}");
        assert!(
            node.engine.locked_qc().view <= node.engine.current_view(),
            "{name}"
        );
    }
}

// ── The invariant across every adoption path ──

/// Every adoption path (Decide included), for q below, at and above V (and TCs whose HighQC
/// is below, at and above VAT), keeps `L.view <= V'` and backs every move
/// with a durable entry (checked in `Node::state`).
#[test]
fn lock_never_above_view_on_any_adoption_path() {
    type Path = fn(&mut Node, ViewNumber);
    let paths: [(&str, Path); 14] = [
        ("Decide", |n, q| {
            let msg = decide(q, &n.sks, &n.vs);
            let _ = n.deliver(msg);
        }),
        ("late Timeout", |n, q| {
            let m = timeout(V - 1, n.other(), n.qc(q), &n.sks);
            let _ = n.deliver(ConsensusMessage::Timeout(m));
        }),
        ("current Timeout", |n, q| {
            let m = timeout(V, n.other(), n.qc(q), &n.sks);
            let _ = n.deliver(ConsensusMessage::Timeout(m));
        }),
        ("current Timeout, bad signature", |n, q| {
            let mut m = timeout(V, n.other(), n.qc(q), &n.sks);
            m.signature = n.sks[0].sign(b"x");
            let _ = n.deliver(ConsensusMessage::Timeout(m));
        }),
        ("future Timeout", |n, q| {
            let m = timeout(V + 1, n.other(), n.qc(q), &n.sks);
            let _ = n.deliver(ConsensusMessage::Timeout(m));
        }),
        ("future Timeout, bad signature", |n, q| {
            let mut m = timeout(V + 1, n.other(), n.qc(q), &n.sks);
            m.signature = n.sks[0].sign(b"x");
            let _ = n.deliver(ConsensusMessage::Timeout(m));
        }),
        ("proposal justify (refused at q >= V)", |n, q| {
            let leader = n.engine.leader_index_of_view(V);
            let p = proposal(V, n.qc(q), None, leader, &n.sks);
            let _ = n.deliver(ConsensusMessage::Proposal(p));
        }),
        ("piggybacked PrepareQC", |n, q| {
            let leader = n.engine.leader_index_of_view(V);
            let p = proposal(V, n.qc(9), Some(n.qc(q)), leader, &n.sks);
            let _ = n.deliver(ConsensusMessage::Proposal(p));
        }),
        ("late proposal", |n, q| {
            let leader = n.engine.leader_index_of_view(V - 1);
            let p = proposal(V - 1, n.qc(6), Some(n.qc(q)), leader, &n.sks);
            let _ = n.deliver(ConsensusMessage::Proposal(p));
        }),
        ("future proposal justify", |n, q| {
            let leader = n.engine.leader_index_of_view(V + 1);
            let p = proposal(V + 1, n.qc(q.min(V)), None, leader, &n.sks);
            let _ = n.deliver(ConsensusMessage::Proposal(p));
        }),
        ("view report", |n, q| {
            let qc = n.qc(q);
            let _ = n.engine.adopt_view_report_qc(&qc);
        }),
        ("commit-QC pull", |n, q| {
            let qc = commit_qc(q, &n.sks, &n.vs);
            let _ = n.engine.adopt_verified_qc(&qc);
        }),
        ("received TC", |n, q| {
            let cert = tc(V, n.qc(q), &n.sks, &n.vs);
            let _ = n.engine.process_view_cert_tc(cert);
        }),
        ("stale TC", |n, q| {
            let cert = tc(V - 2, n.qc(q), &n.sks, &n.vs);
            let _ = n.engine.process_view_cert_tc(cert);
        }),
    ];
    for (name, path) in paths {
        for q in [7, V - 1, V, V + 1, V + 3] {
            let mut node = Node::follower(5);
            path(&mut node, q);
            let (view, lock, _) = node.state();
            assert!(view >= V, "{name}, q = {q}: the view never moves back");
            assert!(lock >= 5, "{name}, q = {q}: the lock never moves back");
        }
    }
}

/// n42-52 second review of #169: fixed membership, epoch boundary at V
/// (epoch_length = V): forged copies of Proposal(V + 1) are checked and
/// refused at ingress, never buffered unchecked; the genuine one is kept.
#[test]
fn fixed_membership_boundary_copies_are_checked_before_buffering() {
    let sks = keys();
    let vs = set(&sks);
    let (tx, rx) = mpsc::channel(1024);
    let mut epochs = crate::validator::EpochManager::with_epoch_length(vs.clone(), V);
    epochs.set_fixed_membership(true);
    let probe = ConsensusEngine::new(0, sks[0].clone(), vs.clone(), 60_000, 120_000, tx.clone());
    let busy = [probe.leader_in_set(V, &vs), probe.leader_in_set(V + 1, &vs)];
    let index = (0..4).find(|i| !busy.contains(i)).unwrap();
    let mut engine = ConsensusEngine::with_epoch_manager(
        index,
        sks[index as usize].clone(),
        epochs,
        60_000,
        120_000,
        tx,
    );
    let journal = Arc::new(Journal::default());
    engine.set_vote_log(journal.clone());
    engine.advance_to_view(V).unwrap();
    let mut node = Node {
        engine,
        journal,
        rx,
        sks,
        vs,
    };
    node.drain();
    assert_ne!(
        node.engine.epoch_manager().epoch_for_view(V + 1),
        node.engine.epoch_manager().current_epoch(),
        "V + 1 is in the next epoch"
    );
    let genuine = proposal(V + 1, node.qc(V - 1), None, busy[1], &node.sks);
    for k in 0..4usize {
        let mut forged = genuine.clone();
        forged.signature = node.sks[(busy[1] as usize + 1 + k % 3) % 4]
            .sign(&proposal_signing_message(V + 1, &genuine.block_hash, &None));
        assert!(
            node.deliver(ConsensusMessage::Proposal(forged)).is_err(),
            "bad signature refused"
        );
        let mut forged_justify = genuine.clone();
        forged_justify.justify_qc.block_hash = B256::repeat_byte(0xF0 + k as u8);
        assert!(
            node.deliver(ConsensusMessage::Proposal(forged_justify))
                .is_err(),
            "forged justify refused"
        );
    }
    assert_eq!(
        node.engine.future_msg_buffer.len(),
        0,
        "nothing buffered unchecked"
    );
    node.deliver(ConsensusMessage::Proposal(genuine)).unwrap();
    assert_eq!(node.engine.future_msg_buffer.len(), 1);
    // Into V + 1 without raising the lock above the proposal's justify
    // (a CommitQC(V) would, and the replay would then refuse it by rank).
    node.engine.advance_to_view(V + 1).unwrap();
    assert_eq!(node.engine.current_view(), V + 1);
    assert_eq!(
        node.engine.pending_proposal.as_ref().map(|p| p.view),
        Some(V + 1)
    );
}
