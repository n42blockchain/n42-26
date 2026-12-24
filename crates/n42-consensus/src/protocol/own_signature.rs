//! One line in the log for every signature of this validator's key.

use alloy_primitives::B256;
use n42_primitives::consensus::ViewNumber;
use std::collections::VecDeque;

/// Signed messages remembered, so that signing one again gives no new line.
const REMEMBERED: usize = 64;

/// What a consensus signature is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Signs {
    Proposal(ViewNumber, B256),
    Vote(ViewNumber, B256),
    CommitVote(ViewNumber, B256),
    Timeout(ViewNumber),
    NewView(ViewNumber),
}

/// The messages signed last.
#[derive(Default)]
pub(super) struct SignedMessages(VecDeque<(Signs, Vec<u8>)>);

impl SignedMessages {
    /// Logs the signature just made over `message`, unless the same was made before.
    pub(super) fn log(&mut self, signs: Signs, message: &[u8]) {
        if self
            .0
            .iter()
            .any(|(of, signed)| *of == signs && signed == message)
        {
            return;
        }
        if self.0.len() >= REMEMBERED {
            self.0.pop_front();
        }
        self.0.push_back((signs, message.to_vec()));
        let (kind, view, block) = match signs {
            Signs::Proposal(view, block) => ("proposal", view, Some(block)),
            Signs::Vote(view, block) => ("vote", view, Some(block)),
            Signs::CommitVote(view, block) => ("commit_vote", view, Some(block)),
            Signs::Timeout(view) => ("timeout", view, None),
            Signs::NewView(view) => ("new_view", view, None),
        };
        log_own_signature(kind, view, block);
    }
}

/// `own signature kind=<kind> view=<n> block=<0x..|none>`. The form is read by
/// tools: it is part of the message, so every log format writes it alike.
pub fn log_own_signature(kind: &'static str, view: ViewNumber, block: Option<B256>) {
    let block = block.map_or_else(|| "none".to_owned(), |block| format!("{block:#x}"));
    tracing::info!(target: "n42::cl::signature", "own signature kind={kind} view={view} block={block}");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{ConsensusError, ConsensusResult};
    use crate::protocol::quorum::{
        VoteCollector, commit_signing_message, proposal_signing_message, signing_message,
        timeout_signing_message,
    };
    use crate::{
        ConsensusEngine, ConsensusEvent, EngineOutput, EpochManager, ValidatorSet, VoteLogWriter,
    };
    use alloy_primitives::Address;
    use n42_chainspec::ValidatorInfo;
    use n42_primitives::BlsSecretKey;
    use n42_primitives::consensus::{
        CommitVote, ConsensusMessage, Decide, PrepareQC, Proposal, QuorumCertificate,
        TimeoutMessage, Vote,
    };
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    /// The lines about own signatures written on this thread.
    #[derive(Clone, Default)]
    struct Lines(Arc<Mutex<Vec<String>>>);

    impl Lines {
        fn listen() -> (Self, tracing::subscriber::DefaultGuard) {
            // With one dispatcher alive, a call site first reached on another test's
            // thread would be off for all of them.
            static ALIVE: std::sync::OnceLock<[tracing::Dispatch; 2]> = std::sync::OnceLock::new();
            ALIVE.get_or_init(|| [(); 2].map(|()| tracing::Dispatch::new(Self::default())));
            let lines = Self::default();
            let guard = tracing::subscriber::set_default(lines.clone());
            (lines, guard)
        }

        fn take(&self) -> Vec<String> {
            std::mem::take(&mut self.0.lock().unwrap())
        }
    }

    impl tracing::field::Visit for Lines {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            let line = format!("{value:?}");
            if field.name() == "message" && line.starts_with("own signature ") {
                self.0.lock().unwrap().push(line);
            }
        }
    }

    impl tracing::Subscriber for Lines {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::INFO
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            event.record(&mut self.clone());
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// A disk that is full.
    #[derive(Debug)]
    struct FullDisk;

    impl VoteLogWriter for FullDisk {
        fn record_vote(&self, _: u64) -> ConsensusResult<()> {
            Err(ConsensusError::VoteLogFsync("full".into()))
        }
        fn record_commit_vote(&self, view: u64) -> ConsensusResult<()> {
            self.record_vote(view)
        }
        fn record_timeout(&self, view: u64) -> ConsensusResult<()> {
            self.record_vote(view)
        }
        fn record_vote_floor(&self, view: u64) -> ConsensusResult<()> {
            self.record_vote(view)
        }
    }

    /// Validator 1 of four: it leads views 1 and 5.
    struct Member {
        engine: ConsensusEngine,
        keys: Vec<BlsSecretKey>,
        set: ValidatorSet,
        outputs: mpsc::Receiver<EngineOutput>,
    }

    fn member() -> Member {
        let keys: Vec<_> = (0..4u8)
            .map(|i| BlsSecretKey::key_gen(&[0x60 + i; 32]).unwrap())
            .collect();
        let infos: Vec<_> = keys
            .iter()
            .zip(0..)
            .map(|(key, i)| ValidatorInfo {
                address: Address::with_last_byte(i),
                bls_public_key: key.public_key(),
                p2p_peer_id: None,
            })
            .collect();
        let set = ValidatorSet::new(&infos, 1);
        let (output, outputs) = mpsc::channel(256);
        let epochs = EpochManager::new(set.clone());
        let key = keys[1].clone();
        let engine = ConsensusEngine::with_epoch_manager(1, key, epochs, 60_000, 120_000, output);
        Member {
            engine,
            keys,
            set,
            outputs,
        }
    }

    impl Member {
        fn event(&mut self, event: ConsensusEvent) {
            self.engine.process_event(event).unwrap();
        }

        fn message(&mut self, message: ConsensusMessage) {
            self.event(ConsensusEvent::Message(message));
        }

        fn qc(&self, view: u64, block: B256, message: &[u8]) -> QuorumCertificate {
            let mut votes = VoteCollector::new(view, block, 4);
            for i in [0, 2, 3] {
                let signature = self.keys[i as usize].sign(message);
                votes.add_vote(i, signature).unwrap();
            }
            votes.build_qc_with_message(&self.set, message).unwrap()
        }

        fn prepare_qc(&self, view: u64, block: B256) -> QuorumCertificate {
            self.qc(view, block, &signing_message(view, &block))
        }

        fn decide(&mut self, view: u64, block: B256) {
            let signed = commit_signing_message(view, &block, &B256::ZERO);
            let commit_qc = self.qc(view, block, &signed);
            self.message(ConsensusMessage::Decide(Decide {
                view,
                block_hash: block,
                commit_qc,
                validator_changes_hash: B256::ZERO,
            }));
        }

        fn propose(&mut self, view: u64, block: B256, justify_qc: QuorumCertificate) {
            let proposer = (view % 4) as u32;
            let signed = proposal_signing_message(view, &block, &None);
            self.message(ConsensusMessage::Proposal(Proposal {
                view,
                block_hash: block,
                justify_qc,
                proposer,
                signature: self.keys[proposer as usize].sign(&signed),
                prepare_qc: None,
                tx_root_hash: None,
                validator_changes: None,
            }));
        }
    }

    /// A leader's view, a follower's view, a timeout sent twice, a vote refused after
    /// it, and the NewView: one line for each signature, in order.
    #[test]
    fn every_own_signature_gives_one_line() {
        let (lines, _guard) = Lines::listen();
        let mut m = member();
        let [a, b, c, d] = [0xA1, 0xB2, 0xC3, 0xD4].map(B256::repeat_byte);

        m.event(ConsensusEvent::BlockReady(a, None));
        m.event(ConsensusEvent::BlockReady(b, None));
        for voter in [2, 3] {
            let signature = m.keys[voter as usize].sign(&signing_message(1, &a));
            m.message(ConsensusMessage::Vote(Vote {
                view: 1,
                block_hash: a,
                voter,
                signature,
            }));
        }
        for voter in [2, 3] {
            let signed = commit_signing_message(1, &a, &B256::ZERO);
            let signature = m.keys[voter as usize].sign(&signed);
            m.message(ConsensusMessage::CommitVote(CommitVote {
                view: 1,
                block_hash: a,
                voter,
                signature,
            }));
        }
        assert_eq!(m.engine.current_view(), 2);

        let justify = m.prepare_qc(1, a);
        m.propose(2, b, justify);
        m.event(ConsensusEvent::BlockImportedWithParent {
            block_hash: b,
            parent_hash: a,
        });
        let qc = m.prepare_qc(2, b);
        m.message(ConsensusMessage::PrepareQC(PrepareQC {
            view: 2,
            block_hash: b,
            qc: qc.clone(),
        }));
        m.decide(2, b);
        m.decide(3, c);
        assert_eq!(m.engine.current_view(), 4);

        m.engine.on_timeout().unwrap();
        m.engine.on_timeout().unwrap();
        // Refused: this member has left the view.
        let justify = m.prepare_qc(3, c);
        m.propose(4, d, justify);
        m.event(ConsensusEvent::BlockImportedWithParent {
            block_hash: d,
            parent_hash: c,
        });
        for sender in [2, 3] {
            let signature = m.keys[sender as usize].sign(&timeout_signing_message(4));
            m.message(ConsensusMessage::Timeout(TimeoutMessage {
                view: 4,
                high_qc: qc.clone(),
                sender,
                signature,
            }));
        }
        assert_eq!(m.engine.current_view(), 5);

        let line = |kind: &str, view: u64, block: Option<B256>| {
            let block = block.map_or("none".to_owned(), |block| block.to_string());
            format!("own signature kind={kind} view={view} block={block}")
        };
        assert_eq!(
            lines.take(),
            [
                line("proposal", 1, Some(a)),
                line("vote", 1, Some(a)),
                line("commit_vote", 1, Some(a)),
                line("vote", 2, Some(b)),
                line("commit_vote", 2, Some(b)),
                line("timeout", 4, None),
                line("new_view", 5, None),
            ]
        );
        // What left the engine is what the lines name; the leader's own two votes stay in it.
        let sent = std::iter::from_fn(|| m.outputs.try_recv().ok())
            .filter_map(|output| match output {
                EngineOutput::BroadcastMessage(message)
                | EngineOutput::SendToValidator(_, message) => Some(message),
                _ => None,
            })
            .filter_map(|message| match message {
                ConsensusMessage::Proposal(_) => Some("proposal"),
                ConsensusMessage::Vote(_) => Some("vote"),
                ConsensusMessage::CommitVote(_) => Some("commit_vote"),
                ConsensusMessage::Timeout(_) => Some("timeout"),
                ConsensusMessage::NewView(_) => Some("new_view"),
                _ => None,
            });
        assert_eq!(
            sent.collect::<Vec<_>>(),
            [
                "proposal",
                "vote",
                "commit_vote",
                "timeout",
                "timeout",
                "new_view"
            ]
        );
    }

    /// The vote log can't be written: nothing is signed and nothing is logged.
    #[test]
    fn a_signature_that_is_not_journalled_gives_no_line() {
        let (lines, _guard) = Lines::listen();
        let mut m = member();
        m.engine.set_vote_log(Arc::new(FullDisk));
        let ready = ConsensusEvent::BlockReady(B256::repeat_byte(0xA1), None);
        assert!(m.engine.process_event(ready).is_err());
        assert!(m.engine.on_timeout().is_err());
        assert!(lines.take().is_empty());
        assert!(m.outputs.try_recv().is_err());
    }

    /// The source without its `#[cfg(test)]` items.
    fn without_tests(source: &str) -> String {
        let mut kept = String::new();
        let mut lines = source.lines();
        while let Some(line) = lines.next() {
            if line.trim() != "#[cfg(test)]" {
                kept += line;
                kept.push('\n');
                continue;
            }
            let indent = &line[..line.len() - line.trim_start().len()];
            let end = format!("{indent}}}");
            for skipped in lines.by_ref() {
                let own = skipped.len() - skipped.trim_start().len() == indent.len();
                if skipped == end || own && (skipped.ends_with(';') || skipped.ends_with(',')) {
                    break;
                }
            }
        }
        kept
    }

    /// Every place outside tests that signs. A new one belongs here once it logs its
    /// signature, or is none of the validator's.
    #[test]
    fn every_place_that_signs_is_known() {
        const CALLS: [&str; 6] = [
            ".sign(",
            ".sign_h2_v4(",
            ".sign_consensus_message(",
            ".seal(",
            "seal_built_payload_for_profile1(",
            "seal_built_payload_for_profile1_signed(",
        ];
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut dirs: Vec<_> = [
            "n42-chainspec/src",
            "n42-consensus/src",
            "n42-consensus-service/src",
            "n42-network/src",
            "n42-node/src",
            "../bin/n42-node/src",
        ]
        .map(|dir| crates.join(dir))
        .into();
        let mut places = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_str().unwrap().to_owned();
                if path.is_dir() {
                    if name != "tests" {
                        dirs.push(path);
                    }
                    continue;
                }
                if !name.ends_with(".rs") || name.ends_with("tests.rs") || name == "fixture.rs" {
                    continue;
                }
                let source = without_tests(&std::fs::read_to_string(&path).unwrap());
                let signs = source
                    .lines()
                    .filter(|line| !line.trim_start().starts_with("//"))
                    .map(|line| {
                        CALLS
                            .map(|call| line.matches(call).count())
                            .iter()
                            .sum::<usize>()
                    })
                    .sum::<usize>();
                if signs > 0 {
                    let place = path.strip_prefix(&crates).unwrap();
                    places.push(format!("{} {signs}", place.display()));
                }
            }
        }
        places.sort();
        let known = [
            // The seal itself.
            "n42-chainspec/src/profile1/header.rs 1",
            // Writes the seal's line.
            "n42-consensus-service/src/orchestrator/execution_bridge.rs 1",
            // Spoils a signature in a debug build when told to.
            "n42-consensus-service/src/orchestrator/mod.rs 1",
            // Simulated members.
            "n42-consensus/src/committee_pool.rs 1",
            "n42-consensus/src/protocol/proposal.rs 4",
            "n42-consensus/src/protocol/quorum.rs 2",
            // Writes the line of every consensus signature.
            "n42-consensus/src/protocol/restart_view.rs 1",
            "n42-consensus/src/protocol/timeout.rs 2",
            // The answer to a view report: no line.
            "n42-consensus/src/protocol/vote_floor.rs 1",
            "n42-consensus/src/protocol/voting.rs 1",
            "n42-consensus/src/protocol/withheld.rs 1",
            // The road to the seal, and its short form.
            "n42-network/src/gov5_block.rs 4",
            // Checks a seal, makes none.
            "n42-network/src/service/block_topic.rs 1",
        ];
        assert_eq!(places, known);
    }
}
