//! Cold start (native signing domain; the H2-v4 Commit(0) check of the
//! CP1 anchor is covered by the orchestrator tests): every member of a 4-validator set starts at view 1 with the
//! genesis lock (a fleet started from one CP1 bundle: no consensus journal,
//! no peer pre-positioned high). The chain they share has its highest QC at
//! view `V`, and every member holds the vote floor `F > V`.
//!
//! The cross-client rule "adopting a verified QC advances the view" moves
//! every member to `V + 1` (the CP1 anchor QC at start, or a `commit_qc/1`
//! answer during catch-up). From there the TCs (one tenure each) reach a
//! view above `F` and the set commits a new block there.
//!
//! Without the rule the members stay at view 1: the TCs walk up one tenure
//! at a time and a bounded run never reaches `F` (on the chain-94 cutover
//! `F` is millions of views up: a permanent stall).

use alloy_primitives::{Address, B256};
use n42_chainspec::ValidatorInfo;
use n42_consensus::protocol::VoteCollector;
use n42_consensus::protocol::quorum::commit_signing_message;
use n42_consensus::{
    ConsensusEngine, ConsensusEvent, EngineOutput, LeaderSchedule, QcAdoption, ValidatorSet,
};
use n42_primitives::BlsSecretKey;
use n42_primitives::consensus::{ConsensusMessage, QuorumCertificate};
use std::collections::HashSet;
use tokio::sync::mpsc;

const N: usize = 4;
/// The view of the highest QC on the common chain.
const V: u64 = 1_000;
/// The vote floor every member holds (AM43 / CP1: at least q + 2).
const F: u64 = 1_030;
/// Leader tenure of the chain (TC moves to the next window).
const TENURE: u64 = 8;
/// Timeout rounds a run may take.
const MAX_ROUNDS: usize = 40;

struct Fleet {
    engines: Vec<ConsensusEngine>,
    outputs: Vec<mpsc::Receiver<EngineOutput>>,
    committed: Vec<(u64, B256)>,
    proposed: HashSet<(usize, u64)>,
    /// Views of every Round-1 vote and CommitVote sent.
    votes: Vec<u64>,
}

fn keys() -> Vec<BlsSecretKey> {
    (0..N as u8)
        .map(|i| BlsSecretKey::key_gen(&[0x70 + i; 32]).unwrap())
        .collect()
}

fn validator_set(sks: &[BlsSecretKey]) -> ValidatorSet {
    let infos: Vec<_> = sks
        .iter()
        .enumerate()
        .map(|(i, sk)| ValidatorInfo {
            address: Address::with_last_byte(i as u8),
            bls_public_key: sk.public_key(),
            p2p_peer_id: None,
        })
        .collect();
    ValidatorSet::new(&infos, (N as u32 - 1) / 3)
}

/// The commit-domain QC on the common chain's block at view `V` (what the
/// CP1 bundle's `commit-qc.bin` and a `commit_qc/1` answer carry).
fn chain_commit_qc(sks: &[BlsSecretKey], vs: &ValidatorSet) -> QuorumCertificate {
    let block = B256::repeat_byte(0xC1);
    let message = commit_signing_message(V, &block, &B256::ZERO);
    let mut collector = VoteCollector::new(V, block, vs.len());
    for (i, sk) in sks.iter().enumerate().take(3) {
        collector.add_vote(i as u32, sk.sign(&message)).unwrap();
    }
    collector.build_qc_with_message(vs, &message).unwrap()
}

impl Fleet {
    fn cold_start(sks: &[BlsSecretKey], vs: &ValidatorSet) -> Self {
        let mut engines = Vec::new();
        let mut outputs = Vec::new();
        for (i, sk) in sks.iter().enumerate() {
            let (tx, rx) = mpsc::channel(4096);
            let mut engine =
                ConsensusEngine::new(i as u32, sk.clone(), vs.clone(), 60_000, 120_000, tx);
            engine.set_leader_schedule(LeaderSchedule {
                tenure: TENURE,
                rotate_on_timeout_from: Some(1),
            });
            engine.set_vote_floor(F);
            assert_eq!(engine.current_view(), 1);
            assert_eq!(engine.locked_qc().view, 0);
            engines.push(engine);
            outputs.push(rx);
        }
        Self {
            engines,
            outputs,
            committed: Vec::new(),
            proposed: HashSet::new(),
            votes: Vec::new(),
        }
    }

    /// Delivers every output until the fleet is quiet. A proposal's block
    /// is imported by each receiver right after the proposal.
    fn pump(&mut self) {
        for _ in 0..10_000 {
            let mut queue = Vec::new();
            for from in 0..N {
                while let Ok(output) = self.outputs[from].try_recv() {
                    match output {
                        EngineOutput::BroadcastMessage(message) => {
                            for to in (0..N).filter(|to| *to != from) {
                                queue.push((to, message.clone()));
                            }
                        }
                        EngineOutput::SendToValidator(to, message) => {
                            match &message {
                                ConsensusMessage::Vote(vote) => self.votes.push(vote.view),
                                ConsensusMessage::CommitVote(vote) => self.votes.push(vote.view),
                                _ => {}
                            }
                            queue.push((to as usize, message));
                        }
                        EngineOutput::BlockCommitted {
                            view, block_hash, ..
                        } => self.committed.push((view, block_hash)),
                        _ => {}
                    }
                }
            }
            if queue.is_empty() {
                return;
            }
            for (to, message) in queue {
                // The import reports the block with its parent, the justify
                // block: the extends rule needs it before any Round-1 vote.
                let imported = match &message {
                    ConsensusMessage::Proposal(proposal) => {
                        Some((proposal.block_hash, proposal.justify_qc.block_hash))
                    }
                    _ => None,
                };
                let _ = self.engines[to].process_event(ConsensusEvent::Message(message));
                if let Some((block_hash, parent_hash)) = imported {
                    let _ =
                        self.engines[to].process_event(ConsensusEvent::BlockImportedWithParent {
                            block_hash,
                            parent_hash,
                        });
                }
            }
        }
        panic!("the fleet never went quiet");
    }

    /// The leader of its current view proposes a block there (once).
    fn propose(&mut self) {
        for i in 0..N {
            let view = self.engines[i].current_view();
            if self.engines[i].is_current_leader() && self.proposed.insert((i, view)) {
                let block = B256::from(alloy_primitives::U256::from(view));
                let _ = self.engines[i].process_event(ConsensusEvent::BlockReady(block, None));
            }
        }
        self.pump();
    }

    /// Every member's pacemaker fires.
    fn time_out(&mut self) {
        for engine in &mut self.engines {
            let _ = engine.on_timeout();
        }
        self.pump();
    }

    fn committed_above_floor(&self) -> Option<(u64, B256)> {
        self.committed.iter().copied().find(|(view, _)| *view > F)
    }

    /// Runs at most [`MAX_ROUNDS`] timeout rounds; returns the round in
    /// which a block above the floor committed.
    fn run(&mut self) -> Option<usize> {
        for round in 0..MAX_ROUNDS {
            self.propose();
            if self.committed_above_floor().is_some() {
                return Some(round);
            }
            self.time_out();
        }
        None
    }

    fn views(&self) -> Vec<u64> {
        self.engines
            .iter()
            .map(ConsensusEngine::current_view)
            .collect()
    }
}

/// With the rule: each member adopts the chain's verified QC (no message
/// from any peer is needed), all reach a common view `V + 1`, then above
/// `F`, and commit a new block there. Nobody voted at or below the floor.
#[test]
fn cold_start_fleet_adopts_the_chain_qc_and_commits_above_the_floor() {
    let sks = keys();
    let vs = validator_set(&sks);
    let qc = chain_commit_qc(&sks, &vs);
    let mut fleet = Fleet::cold_start(&sks, &vs);

    for engine in &mut fleet.engines {
        assert_eq!(engine.adopt_verified_qc(&qc).unwrap(), QcAdoption::Jumped);
        assert_eq!(engine.locked_qc().view, V);
        assert_eq!(engine.vote_floor(), F, "the floor stays");
    }
    fleet.pump();
    assert_eq!(fleet.views(), vec![V + 1; N], "a common view: V + 1");

    let round = fleet.run().unwrap_or_else(|| {
        panic!(
            "no commit above the floor; views {:?}, commits {:?}",
            fleet.views(),
            fleet.committed
        )
    });
    let (view, _) = fleet.committed_above_floor().unwrap();
    assert!(view > F, "committed view {view} is above the floor {F}");
    assert!(
        round < 10,
        "reached the floor within {round} timeout rounds"
    );
    assert!(!fleet.votes.is_empty(), "the commit was voted for");
    assert!(
        fleet.votes.iter().all(|view| *view > F),
        "no vote at or below the floor: {:?}",
        fleet.votes
    );
    assert!(
        fleet.committed.iter().all(|(view, _)| *view > F),
        "nothing committed at or below the floor: {:?}",
        fleet.committed
    );
    for engine in &fleet.engines {
        assert!(engine.current_view() > F);
        assert!(engine.locked_qc().view > F);
    }
}

/// Without the rule (no member adopts the QC, nobody is pre-positioned
/// high): the same bounded run makes no progress toward the floor. Every
/// member is still far below it and nothing commits.
#[test]
fn cold_start_fleet_without_adoption_stalls_below_the_floor() {
    let sks = keys();
    let vs = validator_set(&sks);
    let mut fleet = Fleet::cold_start(&sks, &vs);

    assert_eq!(fleet.run(), None, "no commit without the rule");
    assert!(fleet.committed.is_empty(), "{:?}", fleet.committed);
    let views = fleet.views();
    assert!(
        views
            .iter()
            .all(|view| *view <= MAX_ROUNDS as u64 * TENURE + 1),
        "TCs move one tenure per round: {views:?}"
    );
    assert!(views.iter().all(|view| *view < V), "{views:?}");
    for engine in &fleet.engines {
        assert_eq!(engine.locked_qc().view, 0, "the lock never moved");
    }
}
