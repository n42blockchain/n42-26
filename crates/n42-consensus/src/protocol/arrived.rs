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
//! - a message signed by this key itself, of any kind: the abstention ends only with a
//!   commit above its view.
//!
//! What another member claims without a certificate shows nothing.
//!
//! A member that signs looks for its own key as well. A message above everything that it
//! can have signed itself shows that the key signs elsewhere: the member goes back to
//! waiting, for a commit above that message. How often that was so is on the disk.

use alloy_primitives::B256;
use n42_primitives::consensus::{
    ConsensusMessage, QuorumCertificate, TimeoutCertificate, ViewNumber,
};

use super::own_blocks::{OwnBlocks, OwnKeyHalt, OwnKind, OwnSigned};
use super::state_machine::ConsensusEngine;

/// The line of a member that signs and hears its own key above all that it signed.
pub const SIGNED_ELSEWHERE: &str =
    "this key has signed elsewhere; look for a second process or a copied directory";

/// When the abstention may end, and what its floor must cover besides the
/// certificates. In memory only.
#[derive(Debug, Default)]
pub(crate) struct Abstention {
    /// Messages may wait outside the engine.
    pub(super) waits: bool,
    /// The view of a commit that could end the abstention.
    pub(super) due: Option<ViewNumber>,
    /// The highest view of a message of this key that came back.
    pub(super) own_view: ViewNumber,
    /// It is not on the disk yet. Nothing ends until it is.
    pub(super) own_view_unwritten: bool,
    /// This wait began with such a message at a member that signed. Its view is the floor.
    pub(super) signed_elsewhere: bool,
    /// The floor that the operator gave, 0 for none.
    pub(super) given: ViewNumber,
    /// The given floor counts no more; only one collected since does.
    pub(super) barred: bool,
    /// The lock came with the record of this key: its block ends the wait too. The highest
    /// view that this record knows as signed; a higher given floor does not raise it.
    pub(super) handed: Option<ViewNumber>,
    /// A message was lost before it was checked: the handed lock doesn't end the wait this
    /// time, a commit above the floor may.
    pub(super) handed_lock_held: bool,
    /// Nobody knows whether this key signed a message that came in: the given floor does not
    /// count in this process. A restart begins the checks anew.
    pub(super) own_unknown: bool,
    /// `barred` is not on the disk yet. Nothing ends until it is.
    pub(super) bar_unwritten: bool,
    /// This start may collect a floor from view reports.
    pub(super) may_collect: bool,
    /// The member looks for its own key also while it signs.
    pub(super) watched: bool,
    /// The last wait ended with a floor from view reports.
    pub(super) collected: bool,
    /// A message of this key at or below this view is from before the last wait.
    pub(super) base: ViewNumber,
    /// How often this key was heard elsewhere.
    pub(super) count: u32,
    /// What this process signed for.
    pub(super) own_blocks: std::sync::Arc<super::own_blocks::OwnBlocks>,
    /// Nothing ends this wait but people.
    pub(super) halt: Option<OwnKeyHalt>,
}

impl Abstention {
    pub(super) fn ended(&mut self) {
        *self = Self {
            waits: self.waits,
            may_collect: self.may_collect,
            watched: self.watched,
            collected: self.collected,
            base: self.base,
            count: self.count,
            own_blocks: std::mem::take(&mut self.own_blocks),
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

/// Every certificate of `msg`.
fn carried(msg: &ConsensusMessage) -> Vec<Carried> {
    let qc = |qc: &QuorumCertificate| Carried::Qc(qc.clone());
    match msg {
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
    }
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
        if self.round_state.abstaining() {
            self.write_own_views();
        }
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
    /// [`Self::abstain_without_vote_floor`]; `barred` and `signed_elsewhere` are what the
    /// vote log says. With the second the floor is the view of a message of this key.
    pub fn wait_with_given_floor(
        &mut self,
        floor: ViewNumber,
        barred: bool,
        signed_elsewhere: bool,
    ) {
        self.abstention.given = floor;
        self.abstention.signed_elsewhere = signed_elsewhere;
        self.abstention.barred = barred;
        tracing::info!(target: "n42::cl::rejoin", floor, barred, "abstaining: a vote floor was given; waiting for a commit above it");
    }

    /// The durable lock was handed on together with the given floor: the wait ends when
    /// the lock's block was imported here. The lock is the highest one of this key only as
    /// far as its record goes: no message of the key may lie above `signed_up_to`, whatever
    /// the floor is. Call after [`Self::wait_with_given_floor`].
    pub fn wait_for_handed_lock(&mut self, signed_up_to: ViewNumber) {
        self.abstention.handed = Some(signed_up_to);
        let lock = &self.durable_locked_qc;
        tracing::info!(target: "n42::cl::rejoin", floor = self.abstention.given, signed_up_to, lock_view = lock.view, lock_block = %lock.block_hash, "abstaining: waiting for the block of the handed lock, or for a commit above the floor");
    }

    /// Whether the handed lock can end the wait.
    pub(super) fn handed_lock_counts(&self) -> bool {
        let own = self.abstention.own_view;
        (self.abstention.handed).is_some_and(|signed_up_to| own <= signed_up_to)
            && self.given_floor().is_some()
            && self.durable_locked_qc.view > 0
            && !self.unverified_at_restore(&self.durable_locked_qc)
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
        // A handed lock is not the highest one of this key for sure any more. That is on the
        // disk before anything ends: after a restart only a commit ends the wait.
        if let Some(signed_up_to) = self.abstention.handed {
            self.note_own_signed_view(signed_up_to.saturating_add(1));
        }
    }

    /// A message was lost before it was checked; `names_own` when it may be one of this
    /// key. A floor that the operator gave does not need one of anybody else, and none at
    /// all while no own message lies above it. Otherwise the floor in hand counts no more.
    /// Returns whether that is so.
    pub fn lose_unchecked_message(&mut self, names_own: bool) -> bool {
        let (own, given) = (self.abstention.own_view, self.abstention.given);
        let from_operator = given > 0 && !self.abstention.signed_elsewhere;
        let needless = from_operator && (own <= given || !names_own);
        if needless && self.given_floor().is_some() {
            self.abstention.handed_lock_held = self.abstention.handed.is_some();
            return false;
        }
        self.give_up_collected_floor();
        if own > 0 && !needless && !self.abstention.barred {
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

    /// From now on this member looks for its own key while it signs, too. `base` and `count`
    /// are what the disk says of earlier waits.
    /// `collected`: the last wait ended with a floor from view reports.
    pub fn watch_own_key(&mut self, base: ViewNumber, count: u32, collected: bool) {
        self.abstention.collected = collected;
        self.abstention.watched = true;
        self.abstention.base = self.abstention.base.max(base);
        self.abstention.count = self.abstention.count.max(count);
    }

    pub fn watches_own_key(&self) -> bool {
        self.abstention.watched
    }

    /// How often this key was heard elsewhere.
    pub fn own_key_count(&self) -> u32 {
        self.abstention.count
    }

    /// Only a message of this key above this view was not signed here: the highest of the
    /// views signed in, that of an own proposal in work, the vote floor, and where the last
    /// wait ended. A view that was only entered shows no signature, so it does not count;
    /// after a floor from view reports, which may lie below an old signature, it does.
    pub fn own_key_base(&self) -> ViewNumber {
        let known = self.view_report_watermark().max(self.abstention.base);
        match self.abstention.collected {
            true => known.max(self.entered_or_entering_view()),
            false => known,
        }
    }

    /// The same for a NewView, which leaves no record but the entry into its view.
    pub fn own_new_view_base(&self) -> ViewNumber {
        self.own_key_base().max(self.entered_or_entering_view())
    }

    /// [`Self::note_own_signed_view`] for a NewView.
    pub fn note_own_new_view(&mut self, view: ViewNumber) {
        if self.round_state.abstaining() || view > self.own_new_view_base() {
            self.note_own_signed_view(view);
        }
    }

    /// A message with a valid signature of this node's own key shows `view`, whatever its
    /// kind. The one place where such a view is noted.
    pub fn note_own_signed_view(&mut self, view: ViewNumber) {
        if self.abstention.halt.is_some() {
            return;
        }
        if !self.round_state.abstaining() {
            if self.abstention.watched && view > self.own_key_base() {
                self.wait_for_own_message(view);
            }
            return;
        }
        if view > self.abstention.own_view {
            self.abstention.own_view = view;
            if self.abstention.given > 0 && view > self.abstention.given {
                self.abstention.count = self.abstention.count.max(1);
            }
            self.abstention.own_view_unwritten = true;
            self.write_own_views();
            tracing::info!(target: "n42::cl::rejoin", view, "abstaining: a message signed by this key came back");
        }
    }

    /// This member signs, and a message of its key came that it did not sign: from now on
    /// it signs nothing until a commit above `view` and above all that is known here. In this process also when that cannot
    /// be written; the write is tried again.
    fn wait_for_own_message(&mut self, view: ViewNumber) {
        let base = self.own_key_base();
        // The message may lie below what this member entered and committed since: no commit
        // that is here already ends the wait.
        let above = [self.last_committed_qc().view, self.locked_qc().view]
            .into_iter()
            .chain(self.committed_head.known_commit().map(|qc| qc.view))
            .chain(self.committed_head.committed_view())
            .chain([base, self.entered_or_entering_view()])
            .fold(view, ViewNumber::max);
        let heard_before = self.abstention.count > 0;
        self.round_state.set_abstaining(true);
        self.collected_floor = None;
        self.abstention_commits.clear();
        self.abstention.count = self.abstention.count.saturating_add(1);
        self.abstention.given = above;
        self.abstention.own_view = above;
        self.abstention.signed_elsewhere = true;
        self.abstention.collected = false;
        self.abstention.own_view_unwritten = true;
        let written = self.write_own_views();
        tracing::error!(target: "n42::cl::rejoin", view, base, above, count = self.abstention.count, written, "{SIGNED_ELSEWHERE}. This member signs nothing until a commit above view {above}. That does not show that the other process has ended: one key, one running process");
        if heard_before {
            // The view is in the vote log first: when people have ended the halt, the
            // member waits for a commit above it.
            self.abstention.halt = Some(OwnKeyHalt::SecondSigner {
                view,
                count: self.abstention.count,
                written,
            });
        }
        self.log_abstaining();
    }

    /// Another block than the one that this process signed for in that view, by a valid
    /// signature of this key: at any time, also in a wait, this member signs no more.
    pub fn note_own_other_block(&mut self, heard: OwnSigned) {
        let own = self
            .abstention
            .own_blocks
            .other_than(heard.view, heard.kind, heard.block);
        let Some(own) = own else {
            return;
        };
        if matches!(
            self.abstention.halt,
            Some(OwnKeyHalt::DoubleSignature { .. })
        ) {
            return;
        }
        // The vote log has the wait before the evidence of the halt is written: a stop in
        // between, or a failed write of that file, leaves a member that waits.
        if !self.round_state.abstaining() && self.abstention.watched {
            self.wait_for_own_message(heard.view);
        }
        self.round_state.set_abstaining(true);
        tracing::error!(target: "n42::cl::rejoin", view = heard.view, kind = ?heard.kind, %own, heard = %heard.block, "{SIGNED_ELSEWHERE}: it signed two blocks in one view");
        self.abstention.halt = Some(OwnKeyHalt::DoubleSignature {
            own,
            heard: Box::new(heard),
        });
    }

    /// This member signs for `block`, before the signature leaves.
    pub(super) fn note_signed_for(&self, view: ViewNumber, kind: OwnKind, block: B256) {
        self.abstention.own_blocks.note(view, kind, block);
    }

    /// Why this member signs nothing any more until people have looked.
    pub fn own_key_halt(&self) -> Option<&OwnKeyHalt> {
        self.abstention.halt.as_ref()
    }

    /// The blocks that this process signed for, for whoever reads messages first.
    pub fn own_blocks(&self) -> std::sync::Arc<OwnBlocks> {
        self.abstention.own_blocks.clone()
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
            let own = crate::OwnViewRecord {
                view: self.abstention.own_view,
                count: self.abstention.count,
                signed_elsewhere: self.abstention.signed_elsewhere,
            };
            let written = self.vote_log.raise_own_view(&own);
            if let Err(error) = &written {
                tracing::error!(target: "n42::cl::rejoin", %error, "abstaining: the view of a message signed by this key was not written; the wait does not end before it is");
            }
            self.abstention.own_view_unwritten = written.is_err();
        }
        !self.abstention.own_view_unwritten && !self.abstention.bar_unwritten
    }

    /// The view that a commit must lie above to end the abstention: the
    /// collected floor, a given one or a higher message of this key. `None` when there is
    /// no floor or the node does not abstain: without a floor nothing ends it, for
    /// this key may have signed above every message of its own that came back.
    pub(super) fn floor_for_the_end(&self) -> Option<ViewNumber> {
        self.collected_floor
            .max(self.given_floor())
            .filter(|_| self.round_state.abstaining() && self.abstention.halt.is_none())
            .map(|floor| floor.max(self.abstention.own_view))
    }

    /// Notes `msg` if this node's own key signed it, while it waits or looks for its key.
    pub(super) fn note_own_message(&mut self, msg: &ConsensusMessage) {
        let (view, signer) = match msg {
            ConsensusMessage::Proposal(p) => (p.view, p.proposer),
            ConsensusMessage::Vote(v) => (v.view, v.voter),
            ConsensusMessage::CommitVote(v) => (v.view, v.voter),
            ConsensusMessage::Timeout(t) => (t.view, t.sender),
            ConsensusMessage::NewView(n) => (n.view, n.leader),
            ConsensusMessage::PrepareQC(_) | ConsensusMessage::Decide(_) => return,
        };
        let other = OwnSigned::of(msg).filter(|(_, signed)| {
            self.abstention
                .own_blocks
                .other_than(signed.view, signed.kind, signed.block)
                .is_some()
        });
        let known = match self.round_state.abstaining() {
            true => self.abstention.own_view,
            false if matches!(msg, ConsensusMessage::NewView(_)) => self.own_new_view_base(),
            false => self.own_key_base(),
        };
        if view <= known && other.is_none() {
            return;
        }
        let own = self
            .validator_set_for_view(view)
            .get_public_key(signer)
            .is_ok_and(|key| *key == self.local_public_key);
        if own && self.authenticated_signer(msg) == Some(signer) {
            if let Some((_, signed)) = other {
                self.note_own_other_block(signed);
            }
            self.note_own_signed_view(view);
        }
    }

    /// Whether `cert` names this node's key among its signers at a view above all that its
    /// data directory knows it signed ([`Self::own_key_base`]).
    fn names_own_key(&self, cert: &Carried) -> bool {
        let (view, signers) = match cert {
            Carried::Qc(qc) | Carried::Commit(qc, _) => (qc.view, &qc.signers),
            Carried::Tc(tc) => (tc.view, &tc.signers),
        };
        let known = match self.round_state.abstaining() {
            true => self.abstention.own_view,
            false if self.abstention.watched => self.own_key_base(),
            false => return false,
        };
        view > known
            && self
                .epoch_manager
                .known_validator_set_for_view(view)
                .and_then(|set| set.index_of_public_key(&self.local_public_key))
                .and_then(|own| signers.get(own as usize).map(|bit| *bit))
                .unwrap_or(false)
    }

    /// A certificate that names this node's key counts like an own message of its view,
    /// once it verifies. One that doesn't verify shows nothing.
    fn note_own_key_in(&mut self, cert: &Carried) {
        if !self.names_own_key(cert) || !self.verifies(cert) {
            return;
        }
        let (view, kind) = match cert {
            Carried::Qc(qc) | Carried::Commit(qc, _) => (qc.view, "block"),
            Carried::Tc(tc) => (tc.view, "timeout"),
        };
        tracing::warn!(target: "n42::cl::rejoin", view, kind, "a certificate has this member's key among its signers, above all that this directory knows it signed: the vote floor was too low, or a second process holds the key");
        self.note_own_signed_view(view);
    }

    /// [`Self::note_own_key_in`] for all certificates of `msg`, whatever becomes of it.
    pub(super) fn note_own_key_in_message(&mut self, msg: &ConsensusMessage) {
        for cert in carried(msg) {
            self.note_own_key_in(&cert);
        }
    }

    /// [`Self::note_own_key_in`] for a certificate that came outside a consensus message.
    pub fn note_own_key_in_qc(&mut self, qc: &QuorumCertificate) {
        self.note_own_key_in(&Carried::Qc(qc.clone()));
    }

    /// The same for a timeout certificate and the one inside it.
    pub fn note_own_key_in_tc(&mut self, tc: &TimeoutCertificate) {
        self.note_own_key_in(&Carried::Qc(tc.high_qc.clone()));
        self.note_own_key_in(&Carried::Tc(tc.clone()));
    }

    /// The certificates of `msg` that would lead above every view known here.
    pub(super) fn certificates_ahead(&self, msg: &ConsensusMessage) -> Vec<Carried> {
        carried(msg)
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

    /// Whether the signatures of `cert` hold.
    fn verifies(&self, cert: &Carried) -> bool {
        match cert {
            Carried::Qc(qc) => self.verify_qc_any_domain_or_known(qc).is_ok(),
            Carried::Commit(qc, changes_hash) => self
                .resolve_qc_validator_set(qc)
                .and_then(|set| {
                    super::quorum::verify_commit_qc_with_profile(
                        qc,
                        set,
                        changes_hash,
                        self.signing_profile,
                    )
                })
                .is_ok(),
            Carried::Tc(tc) => super::quorum::verify_tc_with_profile(
                tc,
                self.validator_set_for_view(tc.view),
                self.signing_profile,
            )
            .is_ok(),
        }
    }

    /// Notes those of `certs` that still lead ahead and verify. The others
    /// were used by the message's own path, or show nothing.
    pub(super) fn note_certificates(&mut self, certs: &[Carried]) {
        for cert in certs {
            if !self.leads_ahead(cert) || !self.verifies(cert) {
                continue;
            }
            match cert {
                Carried::Qc(qc) | Carried::Commit(qc, _) => self.note_verified_qc(qc),
                Carried::Tc(tc) => self.note_entering(self.view_after_tc(tc.view)),
            }
        }
    }
}
