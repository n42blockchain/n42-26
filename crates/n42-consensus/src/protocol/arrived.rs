//! What an abstaining member does with the messages that had arrived before
//! its abstention ends.
//!
//! The engine sees a message only when it is handled. Its owner tells it with
//! [`ConsensusEngine::wait_for_arrived_messages`] that others may wait outside.
//! Then the engine only shows that the end is due
//! ([`ConsensusEngine::abstention_end_due`]); the owner handles all that had
//! arrived by then and calls [`ConsensusEngine::end_abstention`].
//!
//! Two things show a view that this key may have signed in:
//! - a verified certificate, also one that a message carries: the floor covers
//!   the view it leads to;
//! - a message signed by this key itself. A Timeout or NewView raises the
//!   floor over its view. A Vote, CommitVote or Proposal may stand for a lock
//!   that is lost, so the abstention ends only with a commit above its view.
//!
//! What another member claims without a certificate shows nothing.

use n42_primitives::consensus::{
    ConsensusMessage, QuorumCertificate, TimeoutCertificate, ViewNumber,
};

use super::state_machine::ConsensusEngine;

/// When the abstention may end, and what its floor must cover besides the
/// certificates. In memory only.
#[derive(Debug, Default)]
pub(crate) struct Abstention {
    /// Messages may wait outside the engine.
    pub(super) waits: bool,
    /// The view of a commit that could end the abstention.
    pub(super) due: Option<ViewNumber>,
    /// The highest view of a Timeout or NewView of this key that came back.
    pub(super) own_timeout_view: ViewNumber,
    /// The highest view of a Vote, CommitVote or Proposal of this key that
    /// came back.
    pub(super) own_vote_view: ViewNumber,
    /// One of the two views above is not on the disk yet. Nothing ends until it is.
    pub(super) own_view_unwritten: bool,
    /// The floor that the operator gave, 0 for none.
    pub(super) given: ViewNumber,
    /// The given floor counts no more; only one collected since does.
    pub(super) barred: bool,
    /// Nobody knows whether this key signed a message that came in: the given floor does not
    /// count in this process. A restart begins the checks anew.
    pub(super) own_unknown: bool,
    /// `barred` is not on the disk yet. Nothing ends until it is.
    pub(super) bar_unwritten: bool,
    /// This start may collect a floor from view reports.
    pub(super) may_collect: bool,
}

impl Abstention {
    pub(super) fn ended(&mut self) {
        *self = Self {
            waits: self.waits,
            may_collect: self.may_collect,
            ..Self::default()
        };
    }
}

/// A certificate that a message carries.
pub(super) enum Carried {
    Qc(QuorumCertificate),
    /// The CommitQC of a Decide, with the changes hash it names.
    Commit(QuorumCertificate, alloy_primitives::B256),
    Tc(TimeoutCertificate),
}

impl ConsensusEngine {
    /// From now on messages may wait outside the engine: the abstention ends
    /// in [`Self::end_abstention`] only.
    pub fn wait_for_arrived_messages(&mut self) {
        self.abstention.waits = true;
    }

    /// Whether the abstention could end now, all messages being handled.
    pub fn abstention_end_due(&self) -> bool {
        self.floor_for_the_end()
            .zip(self.abstention.due)
            .is_some_and(|(floor, commit)| commit > floor)
    }

    /// Looks again whether the abstention could end: a block becomes durable
    /// without an event.
    pub fn recheck_abstention_end(&mut self) -> bool {
        self.try_end_abstention();
        self.abstention_end_due()
    }

    /// The operator allowed this start to collect a floor from view reports. Without it
    /// a member that waits needs a floor from the operator. Not kept anywhere.
    pub fn allow_floor_from_reports(&mut self) {
        self.abstention.may_collect = true;
    }

    pub fn may_collect_floor(&self) -> bool {
        self.abstention.may_collect
    }

    /// The floor from the operator that this wait goes on with. It lies above all that
    /// the key may have signed, so a commit above it ends the wait. Call after
    /// [`Self::abstain_without_vote_floor`]; `barred` is what the vote log says.
    pub fn wait_with_given_floor(&mut self, floor: ViewNumber, barred: bool) {
        self.abstention.given = floor;
        self.abstention.barred = barred;
        tracing::info!(target: "n42::cl::rejoin", floor, barred, "abstaining: a vote floor was given; waiting for a commit above it");
    }

    /// The given floor, while it counts.
    pub fn given_floor(&self) -> Option<ViewNumber> {
        let counts =
            self.abstention.given > 0 && !self.abstention.barred && !self.abstention.own_unknown;
        (self.round_state.abstaining() && counts).then_some(self.abstention.given)
    }

    /// The signature of a message that names this key could not be checked: no proof that
    /// it is false. Neither the given floor nor a collected one ends the wait in this
    /// process; one collected after this does.
    pub fn distrust_given_floor(&mut self) {
        self.give_up_collected_floor();
        self.abstention.own_unknown = true;
    }

    /// A message was lost before it was checked. A given floor that no own message lies
    /// above does not need it. Otherwise the floor in hand counts no more. Returns
    /// whether that is so.
    pub fn lose_unchecked_message(&mut self) -> bool {
        let own = self
            .abstention
            .own_vote_view
            .max(self.abstention.own_timeout_view);
        if self.given_floor().is_some_and(|floor| own <= floor) {
            return false;
        }
        self.give_up_collected_floor();
        if own > 0 && !self.abstention.barred {
            self.abstention.barred = true;
            self.abstention.bar_unwritten = true;
            self.write_own_views();
        }
        true
    }

    /// A message that had arrived was lost before it was checked, so nobody knows
    /// which view it showed: the collected floor is given up, as a restart would
    /// do. The node goes on abstaining until a new floor is collected and a
    /// commit lies above that one. Every view shown so far stays covered, and the
    /// new floor is not below the one given up.
    pub fn give_up_collected_floor(&mut self) {
        if let Some(floor) = self.collected_floor.take() {
            self.note_stored_view(floor);
        }
        self.abstention.due = None;
    }

    /// Ends the abstention if a commit still can. The caller has handled every
    /// message that had arrived when the end was due. Returns whether this node
    /// may sign now.
    pub fn end_abstention(&mut self) -> bool {
        if self.restore_corruption().is_none() {
            self.look_for_the_end(true);
        }
        !self.round_state.abstaining()
    }

    /// A message with a valid signature of this node's own key shows `view`,
    /// by a `vote` (Vote, CommitVote or Proposal) or by a Timeout or NewView.
    /// The one place where such a view is noted.
    pub fn note_own_signed_view(&mut self, view: ViewNumber, vote: bool) {
        if !self.round_state.abstaining() {
            return;
        }
        let known = match vote {
            true => &mut self.abstention.own_vote_view,
            false => &mut self.abstention.own_timeout_view,
        };
        if view > *known {
            *known = view;
            self.abstention.own_view_unwritten = true;
            self.write_own_views();
            tracing::info!(target: "n42::cl::rejoin", view, vote, "abstaining: a message signed by this key came back");
        }
    }

    /// Writes the views of [`Self::note_own_signed_view`] if they are not on the disk.
    /// Returns whether they are, and the bar of the given floor too.
    pub(super) fn write_own_views(&mut self) -> bool {
        if self.abstention.bar_unwritten {
            let written = self.vote_log.bar_given_floor();
            if let Err(error) = &written {
                tracing::error!(target: "n42::cl::rejoin", %error, "abstaining: that the given floor counts no more was not written; the wait does not end before it is");
            }
            self.abstention.bar_unwritten = written.is_err();
        }
        if self.abstention.own_view_unwritten {
            // Above a given floor any message of this key asks for a commit above it.
            let view = match self.abstention.given {
                0 => self.abstention.own_vote_view,
                _ => self.own_view_for_the_end(),
            };
            let written = self.vote_log.raise_own_view(view).and_then(|()| {
                self.vote_log
                    .raise_least_floor(self.abstention.own_timeout_view)
            });
            if let Err(error) = &written {
                tracing::error!(target: "n42::cl::rejoin", %error, "abstaining: the view of a message signed by this key was not written; the wait does not end before it is");
            }
            self.abstention.own_view_unwritten = written.is_err();
        }
        !self.abstention.own_view_unwritten && !self.abstention.bar_unwritten
    }

    /// The view of an own message that a commit must lie above. Beside a collected floor
    /// a Timeout or NewView only raises the floor of the end; one above a given floor
    /// shows that the floor was too low.
    fn own_view_for_the_end(&self) -> ViewNumber {
        let Abstention {
            given,
            own_vote_view,
            own_timeout_view,
            ..
        } = self.abstention;
        match given > 0 && own_timeout_view > given {
            true => own_vote_view.max(own_timeout_view),
            false => own_vote_view,
        }
    }

    /// The view that a commit must lie above to end the abstention: the
    /// collected floor, a given one or a higher vote of this key. `None` when there is
    /// no floor or the node does not abstain: without a floor nothing ends it, for
    /// this key may have signed above every message of its own that came back.
    pub(super) fn floor_for_the_end(&self) -> Option<ViewNumber> {
        self.collected_floor
            .max(self.given_floor())
            .filter(|_| self.round_state.abstaining())
            .map(|floor| floor.max(self.own_view_for_the_end()))
    }

    /// Notes `msg` if this node's own key signed it.
    pub(super) fn note_own_message(&mut self, msg: &ConsensusMessage) {
        let (view, signer, vote) = match msg {
            ConsensusMessage::Proposal(p) => (p.view, p.proposer, true),
            ConsensusMessage::Vote(v) => (v.view, v.voter, true),
            ConsensusMessage::CommitVote(v) => (v.view, v.voter, true),
            ConsensusMessage::Timeout(t) => (t.view, t.sender, false),
            ConsensusMessage::NewView(n) => (n.view, n.leader, false),
            ConsensusMessage::PrepareQC(_) | ConsensusMessage::Decide(_) => return,
        };
        let known = match vote {
            true => self.abstention.own_vote_view,
            false => self.abstention.own_timeout_view,
        };
        let own = self
            .validator_set_for_view(view)
            .get_public_key(signer)
            .is_ok_and(|key| *key == self.local_public_key);
        if own && view > known && self.authenticated_signer(msg) == Some(signer) {
            self.note_own_signed_view(view, vote);
        }
    }

    /// The certificates of `msg` that would lead above every view known here.
    pub(super) fn certificates_ahead(&self, msg: &ConsensusMessage) -> Vec<Carried> {
        let qc = |qc: &QuorumCertificate| Carried::Qc(qc.clone());
        let carried = match msg {
            ConsensusMessage::Proposal(p) => std::iter::once(&p.justify_qc)
                .chain(&p.prepare_qc)
                .map(qc)
                .collect(),
            ConsensusMessage::Timeout(t) => vec![qc(&t.high_qc)],
            ConsensusMessage::PrepareQC(p) => vec![qc(&p.qc)],
            ConsensusMessage::Decide(d) => vec![Carried::Commit(
                d.commit_qc.clone(),
                d.validator_changes_hash,
            )],
            ConsensusMessage::NewView(n) => vec![
                qc(&n.timeout_cert.high_qc),
                Carried::Tc(n.timeout_cert.clone()),
            ],
            ConsensusMessage::Vote(_) | ConsensusMessage::CommitVote(_) => Vec::new(),
        };
        carried
            .into_iter()
            .filter(|cert| self.leads_ahead(cert))
            .collect()
    }

    fn leads_ahead(&self, cert: &Carried) -> bool {
        let enters = match cert {
            Carried::Qc(qc) | Carried::Commit(qc, _) => qc.view.saturating_add(1),
            Carried::Tc(tc) => self.view_after_tc(tc.view),
        };
        enters > self.entered_or_entering_view()
    }

    /// Notes those of `certs` that still lead ahead and verify. The others
    /// were used by the message's own path, or show nothing.
    pub(super) fn note_certificates(&mut self, certs: &[Carried]) {
        for cert in certs {
            if !self.leads_ahead(cert) {
                continue;
            }
            match cert {
                Carried::Qc(qc) => {
                    if self.verify_qc_any_domain_or_known(qc).is_ok() {
                        self.note_verified_qc(qc);
                    }
                }
                Carried::Commit(qc, changes_hash) => {
                    let valid = self.resolve_qc_validator_set(qc).and_then(|set| {
                        super::quorum::verify_commit_qc_with_profile(
                            qc,
                            set,
                            changes_hash,
                            self.signing_profile,
                        )
                    });
                    if valid.is_ok() {
                        self.note_verified_qc(qc);
                    }
                }
                Carried::Tc(tc) => {
                    let set = self.validator_set_for_view(tc.view);
                    let valid =
                        super::quorum::verify_tc_with_profile(tc, set, self.signing_profile);
                    if valid.is_ok() {
                        self.note_entering(self.view_after_tc(tc.view));
                    }
                }
            }
        }
    }
}
