//! The first block after a start from an imported snapshot (chain 1210, view
//! 192592). The parent is executed above the durable head and has no CommitQC
//! here, so the proposal's block can reach execution through the catch-up
//! importer. Its Round-1 vote must leave in the same view: from the
//! authenticated proposal and the Gov5 bodies to the published vote.

use super::profile1::{ScriptedCheck, gov5_wire_block, raw, v1};
use super::*;
use crate::deferred_check::DeferredCheck;
use n42_chainspec::profile1::Profile1Header;
use n42_network::h2_wire::H2Message;
use n42_primitives::consensus::h2_v4_commit_signing_message;

struct Member {
    orch: ConsensusService,
    network: MockConsensusNetwork,
    el: Arc<ScriptedCheck>,
    peer: PeerId,
    keys: Vec<BlsSecretKey>,
    /// Hash and Gov5 body of blocks 1 (the anchor) and 2 (the first live one).
    blocks: [(B256, Vec<u8>); 2],
}

/// Member 0 of four, started at the pivot (genesis here) from the Commit QC
/// of block 1, as a CP1 start is; it waits in view 2.
fn member(outcomes: Vec<DeferredCheck>) -> Member {
    let (f, gate) = v1();
    let identity = test_h2_identity();
    let blocks = [&f.block1, &f.block2].map(|raw| {
        let header = Profile1Header::decode(raw).unwrap();
        (
            header.hash(),
            gov5_wire_block(raw, header.header.beneficiary),
        )
    });
    let genesis = Profile1Header::decode(&f.block1)
        .unwrap()
        .header
        .parent_hash;
    // The vector's genesis set: the headers' leaders and the anchor's signers.
    let keys: Vec<_> = (0..4)
        .map(|i| {
            let key = raw(&f.vector["validators"][i]["blsSecretKey"]);
            BlsSecretKey::from_bytes(&key.try_into().unwrap()).unwrap()
        })
        .collect();
    let (output_tx, output_rx) = mpsc::channel(1024);
    let set = gate.validators().clone();
    let mut engine = ConsensusEngine::new(0, keys[0].clone(), set, 60_000, 120_000, output_tx);
    engine.set_vote_rules(n42_consensus::VoteRules::PROFILE1);
    let network = MockConsensusNetwork::default();
    let (_net_event_tx, net_event_rx) = mpsc::channel(64);
    let el = ScriptedCheck::new(outcomes);
    let mut orch =
        ConsensusService::new(engine, Arc::new(network.clone()), net_event_rx, output_rx);
    orch.el = Some(el.clone());
    let mut orch = orch
        .with_h2_v4_participant(identity)
        .with_profile1_gate(gate)
        .with_cp1_anchor_qc(anchor_qc(&keys, blocks[0].0));
    orch.engine.set_round1_check_required(true);
    orch.head_block_hash = genesis;
    orch.head_block_number = 0;
    orch.adopt_cp1_anchor_qc();
    assert_eq!(orch.engine.current_view(), 2);
    let peer = PeerId::random();
    orch.connected_peers.insert(peer);
    Member {
        orch,
        network,
        el,
        peer,
        keys,
        blocks,
    }
}

fn anchor_qc(keys: &[BlsSecretKey], block: B256) -> QuorumCertificate {
    let message = h2_v4_commit_signing_message(test_h2_identity(), 1, block, B256::ZERO);
    let signatures: Vec<_> = keys[1..]
        .iter()
        .map(|key| key.sign_h2_v4(&message))
        .collect();
    QuorumCertificate {
        view: 1,
        block_hash: block,
        aggregate_signature: n42_primitives::bls::AggregateSignature::aggregate(
            &signatures.iter().collect::<Vec<_>>(),
        )
        .unwrap(),
        signers: (0..4).map(|i| i != 0).collect(),
    }
}

impl Member {
    /// The Gov5 body of block `number` arrives by gossip.
    async fn body(&mut self, number: usize) {
        let rlp = self.blocks[number - 1].1.clone();
        self.orch
            .handle_h2_v4_gov5_block(self.peer, rlp, None)
            .await;
    }

    /// View 2's leader proposes block 2 on the anchor.
    async fn proposal(&mut self) {
        let (view, block) = (2, self.blocks[1].0);
        let proposer = self.orch.engine.leader_index_of_view(view);
        let message = self
            .orch
            .engine
            .signing_profile()
            .proposal_message(view, block, &None);
        let proposal = ConsensusMessage::Proposal(n42_primitives::consensus::Proposal {
            view,
            block_hash: block,
            justify_qc: anchor_qc(&self.keys, self.blocks[0].0),
            proposer,
            signature: self.keys[proposer as usize].sign_h2_v4(&message),
            prepare_qc: None,
            tx_root_hash: None,
            validator_changes: None,
        });
        self.orch
            .process_consensus_message(self.peer, Box::new(proposal), None)
            .await
            .expect("handled")
            .expect("accepted");
    }

    /// Turns of the event loop until nothing arrives for half a second.
    async fn settle(&mut self) {
        let mut quiet = 0;
        loop {
            self.orch.drain_run_ends();
            self.orch.release_waiting_bodies().await;
            while let Ok(output) = self.orch.output_rx.try_recv() {
                self.orch.handle_engine_output(output).await;
            }
            self.orch.release_ready_h2_v4_catchup_blocks().await;
            self.orch.track_am42().await;
            tokio::select! {
                biased;
                Some((hash, timestamp, parent, number, staking, diff)) =
                    self.orch.eager_import_done_rx.recv() =>
                {
                    quiet = 0;
                    self.orch
                        .handle_eager_import_done(hash, timestamp, parent, number, staking, diff)
                        .await;
                }
                Some(done) = self.orch.deferred_check_rx.recv() => {
                    quiet = 0;
                    self.orch.handle_deferred_check_report(done);
                }
                _ = tokio::time::sleep(Duration::from_millis(50)) => {
                    quiet += 1;
                    if quiet >= 10 && self.orch.output_rx.is_empty() {
                        return;
                    }
                }
            }
        }
    }

    /// The blocks this member published a Round-1 vote for, with the view.
    fn votes(&self) -> Vec<(u64, B256)> {
        self.network
            .h2_v4_broadcasts()
            .into_iter()
            .filter_map(|envelope| match envelope.message {
                H2Message::Vote(vote) => Some((vote.view, vote.block_hash)),
                _ => None,
            })
            .collect()
    }
}

/// Chain 1210: both blocks leave the reverse-ancestry buffer together when
/// the proposal arrives. The parent is below the current view and gets no
/// check; the proposed block is checked beside its import, and voted for.
#[tokio::test]
async fn a_first_block_released_as_ancestry_is_voted_for_in_its_view() {
    let mut m = member(vec![DeferredCheck::Checked]);
    let [anchor, first] = [m.blocks[0].0, m.blocks[1].0];
    // The anchor's body is staged and a walk is active; nothing executed it.
    m.orch.remember_h2_v4_block_view(anchor, 1);
    let rlp = m.blocks[0].1.clone();
    assert!(m.orch.stage_h2_v4_catchup_block(m.peer, rlp, 1, 1, true));
    m.body(2).await;
    m.proposal().await;
    m.settle().await;
    assert!(!m.orch.h2_v4_catchup_active, "the segment was released");
    for block in [anchor, first] {
        let side = &m.orch.replayed_side_blocks;
        assert!(side.contains_key(&block), "through the catch-up importer");
    }
    assert_eq!(m.el.checked(), vec![first]);
    assert_eq!(m.votes(), vec![(2, first)]);
}

/// The same start as the live fleet had it: the anchor's body was executed
/// by the follower import, then the first block arrived before its proposal.
#[tokio::test]
async fn a_first_block_on_the_executed_anchor_is_voted_for_in_its_view() {
    let mut m = member(vec![DeferredCheck::Checked, DeferredCheck::Checked]);
    let [anchor, first] = [m.blocks[0].0, m.blocks[1].0];
    m.orch.remember_h2_v4_block_view(anchor, 1);
    m.body(1).await;
    m.settle().await;
    assert_eq!(m.el.checked(), vec![anchor], "executed and checked");
    assert_eq!(m.orch.head_block_number, 0, "no CommitQC: the head stays");
    m.body(2).await;
    m.proposal().await;
    m.settle().await;
    assert_eq!(m.el.checked(), vec![anchor, first]);
    assert_eq!(m.votes(), vec![(2, first)]);
}

/// No vote without the check's pass, on this path as on any other.
#[tokio::test]
async fn a_first_block_the_check_does_not_pass_gets_no_vote() {
    for outcome in [
        DeferredCheck::Refused("scripted".into()),
        DeferredCheck::Retry("scripted".into()),
    ] {
        let mut m = member(vec![outcome]);
        let anchor = m.blocks[0].0;
        m.orch.remember_h2_v4_block_view(anchor, 1);
        let rlp = m.blocks[0].1.clone();
        assert!(m.orch.stage_h2_v4_catchup_block(m.peer, rlp, 1, 1, true));
        m.body(2).await;
        m.proposal().await;
        m.settle().await;
        assert!(!m.el.checked().is_empty(), "the check ran");
        assert!(m.votes().is_empty());
    }
}
