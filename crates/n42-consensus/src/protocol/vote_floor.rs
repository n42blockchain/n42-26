//! AM43: a validator without its consensus journal takes a vote floor.
//!
//! Interim rule (until W0 comes from the nonce-signed status extension): a
//! validator whose journal is absent votes only when the operator floor
//! (`N42_CONSENSUS_VOTE_FLOOR`, rule 7) is set; the floor is then that value,
//! raised by any floor the journal already holds. Without it the node
//! abstains: it signs nothing. The floor (or the "no floor" marker) is
//! journalled before any message the node signs, and no proposal is made at or
//! below the floor.
//!
//! V14-1 (signed view report): the orchestrator collects N0, the highest
//! `enter(cert)`, from 2f+1 other members' nonce-signed reports and hands the
//! floor `VAT(N0)` (`W0 + 2` at tenure 1) to
//! [`ConsensusEngine::adopt_view_report_floor`]. The abstention ends with a
//! commit above that floor (ruling 52 (h)).

use alloy_primitives::B256;
use n42_primitives::BlsSignature;
use n42_primitives::consensus::{QuorumCertificate, TimeoutCertificate, ViewNumber};

use super::qc_adopt::QcDomain;
use super::quorum::ConsensusSigningProfile;
use crate::error::ConsensusResult;

use super::state_machine::ConsensusEngine;

/// The abstain log line, shared with n42-rs; keep the text exactly.
pub const ABSTAIN_LOG: &str = "journal missing, no floor source, abstaining";

macro_rules! floor_help {
    () => {
        "The floor: stop the old process for good; no copy of it may run. Only then read at least 2f+1 OTHER members (seven members: five). Of each take the higher one of its present view and the view that its highest certificate enters. N is the highest single value of all that were read. The floor is at or above ALL of: the view after a timeout of N; N + one leader tenure; one above every view found for this key in any record, log or message; every floor ever given to this key; the view of an entry without a certificate. Higher is always safe and costs waiting only. With fewer than 2f+1 others read there is no floor: wait."
    };
}

/// How an operator works out a floor.
pub const FLOOR_HELP: &str = floor_help!();

/// The way out for one member that cannot collect its floor (devlog-294, rule 5c).
/// A new data directory has no lock, and a floor replaces none, so the members
/// must not do it together.
pub const NEW_DIRECTORY_HELP: &str = concat!(
    "start this member in a new data directory (keep the old one aside), with the state fetched or imported again and a vote floor above every view that its key may ever have signed in, Timeouts included. ",
    floor_help!(),
    " Do this for ONE member at a time, and for the next one only when this member's lock on disk is above the highest committed view seen at its start"
);

/// What a member without a floor says, when its start may not collect one.
pub const NEEDS_GIVEN_FLOOR: &str = "this member signs nothing and needs a vote floor from the operator: this start does not collect one from view reports (--consensus.floor-from-reports allows it, for one start)";

/// The same for a member whose given floor counts no more: another one would not help.
pub const BARRED_FOR_GOOD: &str = "this member signs nothing: a message was lost beside one signed by its key, so no vote floor from the operator ends the wait in this data directory";

/// How a whole chain starts over (devlog-294, rule 5c). Members that only waited
/// signed Timeouts, and a TC made of them (it covers the identity and the view only)
/// still verifies for new data directories: with floor 0 there, a member could be
/// taken into an old view, vote, lose its log and get a floor below that view from
/// the others. Old votes and QCs still verify too, and the locks behind them are
/// gone: so a chain that has a block starts from a head above all its commits, with a
/// floor above every view.
pub const START_OVER_HELP: &str = "If the whole chain starts over, which its operations owner decides: every member takes a new data directory with ONE and the same import, whose head lies at or above every block that an old directory shows as committed, one common vote floor above every view that any key signed in or reached, Timeouts included, and --consensus.first-start-head NUMBER:HASH of the block that the CommitQC of the import names, on which each member is locked at this start: with a bundle the block AFTER that head. With a floor alone every member waits for a commit, so nobody makes one. What a key signed above that head counts no more. Some members may begin anew beside others that go on in their old directories only if every old directory of every key was read, so few get the flag that no quorum forms without EVERY member that goes on, and each of those holds the highest block that any directory shows as committed, which is the block in the command or stands on it. The flag is given once for each key, whatever directory it uses later, and to nobody from the first commit above the floor on that all running members hold: a member started after that has the floor alone, and waits. A chain without a block: floor 0, and only if no key ever signed anything on this genesis, Timeouts included; if nobody can prove that none did, only a new genesis is safe";

/// What an operator can do about an abstention; logged after [`ABSTAIN_LOG`]. Members
/// that abstain do not answer each other, so a brand-new chain never starts by
/// itself: its members are told that it is new (devlog-294). A directory that
/// was used takes no floor.
pub fn abstain_ways_out() -> String {
    format!(
        "waiting for view reports from 2f+1 other members that hold a vote record; a member without one sends none. No floor from the operator is accepted in this data directory unless it holds one collected from reports. If the reports cannot come: (1) existing chain: {NEW_DIRECTORY_HELP}; (2) brand-new chain: {START_OVER_HELP}"
    )
}

/// What a node waits for that has its floor from the view reports.
pub fn waiting_for_a_commit() -> String {
    format!(
        "the vote floor is known; waiting for a CommitQC of a view above it, with its block and all blocks before it. The other members must make that commit: where 2f+1 of them do not vote (collecting members and absent ones together are more than f), it never comes. Then the floor must come from the operator: {NEW_DIRECTORY_HELP}"
    )
}

/// How often the abstain lines repeat after the first one.
const ABSTAIN_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// How many commits above the collected floor an abstaining node keeps. The
/// lowest stay: their blocks are here first.
const MAX_ABSTENTION_COMMITS: usize = 64;

/// What one commit did to the abstention.
enum AbstentionEnd {
    Ended,
    /// It can end the abstention.
    Due,
    /// Its block or an ancestor is not durable here.
    NoBlock,
    /// The lock or the floor was not written.
    NotWritten,
}

impl ConsensusEngine {
    /// AM43 rule 7 / restart: sets the vote floor (raised only). No Round-1
    /// vote, CommitVote or proposal at or below it. The caller has
    /// journalled it.
    pub fn set_vote_floor(&mut self, floor: ViewNumber) {
        self.round_state.raise_vote_floor(floor);
    }

    pub fn vote_floor(&self) -> ViewNumber {
        self.round_state.vote_floor()
    }

    /// §5.1(b) ruling (2026-12-14): a start whose vote log carries the
    /// journal-open marker with all records zero, beside a durable lock, may
    /// be a crash before the first vote record (legal) or a voted log
    /// replaced by a marked empty one (a rollback). Either way the node signs
    /// nothing at or below the highest view it can show it reached: the
    /// floor becomes the max of `restart_view` (which covers the snapshot
    /// view, the vote clocks, the view-entry record and a lock above the
    /// view), the lock's view and both vote clocks. It is journalled before
    /// the engine takes it. A legal crash loses at most the restart view's
    /// participation. Returns the floor set.
    ///
    /// An abstaining node writes nothing here: a floor in the vote log would
    /// replace "floor unknown", and the next start would sign without a commit
    /// above a collected floor (ruling 52 (h)).
    pub fn hold_votes_through(&mut self, restart_view: ViewNumber) -> ConsensusResult<ViewNumber> {
        if self.round_state.abstaining() {
            return Ok(self.round_state.vote_floor());
        }
        let floor = restart_view
            .max(self.round_state.locked_qc().view)
            .max(self.round_state.last_voted_view())
            .max(self.round_state.last_commit_voted_view())
            .max(self.round_state.vote_floor());
        self.vote_log.record_vote_floor(floor)?;
        self.round_state.raise_vote_floor(floor);
        Ok(floor)
    }

    /// AM43 interim: the journal is absent and no operator floor is set.
    /// The node signs nothing at all, Timeouts included (ruling 52 (h)): a
    /// Timeout stays valid for ever and could hide a lock that this key lost.
    /// The caller has journalled [`crate::VOTE_FLOOR_UNKNOWN`].
    pub fn abstain_without_vote_floor(&mut self) {
        self.round_state.set_abstaining(true);
        self.log_abstaining();
    }

    pub fn is_abstaining(&self) -> bool {
        self.round_state.abstaining()
    }

    /// V14-1: the floor `VAT(N0)` from a completed view-report round, raised by
    /// a floor already held and to the view entered or being entered. Only an
    /// abstaining engine takes it. It doesn't end the abstention by itself
    /// (ruling 52 (h)): this key may have locked on a QC that no report names.
    /// It ends with a commit above the highest floor collected
    /// ([`Self::try_end_abstention`]). What is written here is only the least value
    /// of a later floor: a restart before the end collects again. Returns the floor
    /// kept, or `None` when the engine was not abstaining.
    pub fn adopt_view_report_floor(
        &mut self,
        floor: ViewNumber,
    ) -> ConsensusResult<Option<ViewNumber>> {
        // AM50 item 3a (second review N2).
        self.with_restore_recheck(|engine| {
            if !engine.round_state.abstaining() {
                return Ok(None);
            }
            // Only in a start that allows it.
            if !engine.may_collect_floor() {
                return Err(crate::error::ConsensusError::VoteLogFsync(
                    "this start may not take a floor from view reports".to_owned(),
                ));
            }
            // Never below the view the engine is in or could enter on a
            // certificate it holds, nor below a view named on its disk (rule
            // 5e): the reports may have been answered before a certificate
            // brought it here, and what this key signed there before the loss
            // is not known.
            let floor = floor
                .max(engine.round_state.vote_floor())
                .max(engine.entered_or_known_view())
                .max(engine.collected_floor.unwrap_or(0));
            engine.vote_log.collected_floor(floor)?;
            engine.collected_floor = Some(floor);
            Ok(Some(floor))
        })
    }

    /// The view entered or being entered, or the one after the highest commit that
    /// the committed-head rule knows and the engine has not entered yet.
    fn entered_or_known_view(&self) -> ViewNumber {
        let known = self.committed_head.known_commit();
        self.entered_or_entering_view()
            .max(known.map_or(0, |qc| qc.view.saturating_add(1)))
    }

    /// The floor collected from view reports while this node still abstains.
    pub fn collected_floor(&self) -> Option<ViewNumber> {
        self.collected_floor
    }

    /// Ruling 52 (h): the abstention ends once this node holds, all durable, a
    /// CommitQC of a view above the highest floor collected and its block with
    /// every block before it. Every lock that this key may have lost lies at or
    /// below the floor, so behind that commit. The CommitQC is the durable lock
    /// before the floor is written, and the floor before anything is signed. If
    /// a write fails the node goes on abstaining and tries again with the next
    /// message, event or timer expiry.
    ///
    /// Any such commit will do, not only the last one: an import that runs
    /// behind the commits never has the newest block. It must also lie above
    /// every message of this key that came back ([`Self::note_own_signed_view`]), and
    /// have its place on the committed head's chain: the lock file may name it before.
    ///
    /// An engine that waits for the messages that have arrived
    /// ([`Self::wait_for_arrived_messages`]) only notes here that the end is
    /// due; [`Self::end_abstention`] makes it.
    pub(super) fn try_end_abstention(&mut self) {
        self.look_for_the_end(!self.abstention.waits);
    }

    /// Ends the abstention with the lowest commit that can (`end`), or notes
    /// that one could.
    pub(super) fn look_for_the_end(&mut self, end: bool) {
        let Some(collected) = self.floor_for_the_end() else {
            return;
        };
        if !end && self.abstention.due.is_some_and(|view| view > collected) {
            return;
        }
        if !self.write_own_views() {
            return;
        }
        self.abstention.due = None;
        let held = end && std::mem::take(&mut self.abstention.handed_lock_held);
        if held && self.handed_lock_counts() {
            // Asked for again with the next messages.
            self.abstention.due = Some(collected.saturating_add(1));
        } else if self.handed_lock_counts() {
            let lock = self.durable_locked_qc.clone();
            if self.imported_blocks.contains(&lock.block_hash)
                || self.vote_log.block_is_persisted(lock.block_hash)
            {
                match self.end_abstention_with(collected, &lock, end) {
                    AbstentionEnd::Ended => return,
                    AbstentionEnd::Due => {
                        self.abstention.due = Some(collected.saturating_add(1));
                        return;
                    }
                    AbstentionEnd::NoBlock => {}
                    AbstentionEnd::NotWritten => return,
                }
            }
        }
        self.abstention_commits.retain(|view, _| *view > collected);
        // The lowest first: its block is the most likely to be durable, and it is
        // the nearest to the committed head it is decided against.
        let mut commits: Vec<QuorumCertificate> = self
            .abstention_commits
            .values()
            .chain(std::iter::once(self.round_state.last_committed_qc()))
            .filter(|commit| {
                commit.view > collected
                    && !self.unverified_at_restore(commit)
                    && self.imported_blocks.contains(&commit.block_hash)
            })
            .cloned()
            .collect();
        commits.dedup();
        for commit in &commits {
            match self.end_abstention_with(collected, commit, end) {
                AbstentionEnd::Ended => return,
                AbstentionEnd::Due => {
                    self.abstention.due = Some(commit.view);
                    return;
                }
                AbstentionEnd::NoBlock => {}
                // The next one would fail the same way.
                AbstentionEnd::NotWritten => break,
            }
        }
        // Room for the next commit: `imported_blocks` forgets old blocks, so a
        // full set of commits tried in vain would never end the abstention.
        if self.abstention_commits.len() >= MAX_ABSTENTION_COMMITS
            && let Some(tried) = commits.first()
        {
            self.abstention_commits.remove(&tried.view);
        }
    }

    /// Tries to end the abstention with `commit`, a verified CommitQC of a view
    /// above the `collected` floor whose block is imported. Without `end` it
    /// only sees whether the blocks are durable.
    fn end_abstention_with(
        &mut self,
        collected: ViewNumber,
        commit: &QuorumCertificate,
        end: bool,
    ) -> AbstentionEnd {
        match self
            .vote_log
            .ensure_block_durable(commit.view, commit.block_hash)
        {
            Ok(crate::BlockDurability::Durable) => {}
            // The execution layer has persisted the block since an earlier try, so
            // the journal has dropped it.
            Ok(crate::BlockDurability::Unavailable { missing })
                if missing == commit.block_hash
                    && self.vote_log.block_is_durable(commit.block_hash) => {}
            Ok(crate::BlockDurability::Unavailable { missing }) => {
                tracing::debug!(target: "n42::cl::rejoin", view = commit.view, %missing, "abstaining: a block of the commit above the floor is not here yet");
                return AbstentionEnd::NoBlock;
            }
            Err(error) => {
                tracing::warn!(target: "n42::cl::rejoin", view = commit.view, %error, "abstaining: the block of the commit above the floor was not written");
                return AbstentionEnd::NotWritten;
            }
        }
        if self.committed_head.enforced()
            && (!self.block_on_committed_chain(commit.block_hash)
                || self.committed_head.committed_view().is_none())
        {
            tracing::debug!(target: "n42::cl::rejoin", view = commit.view, "abstaining: the commit above the floor has no place yet");
            return AbstentionEnd::NoBlock;
        }
        if !end {
            return AbstentionEnd::Due;
        }
        // A handed lock is the durable one already, and may be no commit.
        if *commit != self.durable_locked_qc {
            self.advance_durable_lock_on_commit(commit);
        }
        if self.durable_locked_qc.view < commit.view {
            return AbstentionEnd::NotWritten;
        }
        // No vote in a view that this node was in before it could sign, nor in
        // one that this key is seen to have signed in (`collected` covers it).
        let floor = collected.max(self.entered_or_known_view());
        if let Err(error) = self.vote_log.end_wait(floor, commit) {
            tracing::error!(target: "n42::cl::rejoin", floor, %error, "V14-1: failed to journal the vote floor; still abstaining");
            return AbstentionEnd::NotWritten;
        }
        self.round_state.update_locked_qc(commit);
        self.round_state.raise_vote_floor(floor);
        self.round_state.set_abstaining(false);
        self.collected_floor = None;
        self.abstention.base = self.abstention.base.max(floor).max(commit.view);
        self.abstention.collected = self.abstention.given == 0;
        self.abstention.ended();
        self.abstention_commits.clear();
        tracing::info!(target: "n42::cl::rejoin", collected, lock_view = commit.view, vote_floor = floor, "V14-1: the abstention ends; the lock and the floor are written");
        AbstentionEnd::Ended
    }

    /// Ruling 52 (h): while abstaining, keeps a certificate that is a valid
    /// CommitQC of a view above the collected floor, whatever carried it. The
    /// Decide of a view that this node left by another message changes neither
    /// the last CommitQC nor always the lock, and after it no further commit
    /// comes when the others need this node's vote.
    pub(super) fn keep_commit_while_abstaining(&mut self, qc: &QuorumCertificate) {
        let above = self
            .floor_for_the_end()
            .is_some_and(|floor| qc.view > floor);
        if !above
            || self.abstention_commits.contains_key(&qc.view)
            || (self.abstention_commits.len() >= MAX_ABSTENTION_COMMITS
                && self
                    .abstention_commits
                    .last_key_value()
                    .is_none_or(|(highest, _)| qc.view > *highest))
        {
            return;
        }
        let changes_hash = self.cached_changes_hash(&qc.block_hash);
        let valid = self.resolve_qc_validator_set(qc).and_then(|set| {
            super::quorum::verify_commit_qc_with_profile(
                qc,
                set,
                &changes_hash,
                self.signing_profile,
            )
        });
        if valid.is_ok() {
            self.abstention_commits.insert(qc.view, qc.clone());
            if self.abstention_commits.len() > MAX_ABSTENTION_COMMITS {
                self.abstention_commits.pop_last();
            }
        }
    }

    /// V14-1: a QC from a counted view report (verified by the requester
    /// against this set) is adopted on every path AM38 item 1 requires:
    /// verified again, then
    /// - at or above the current view: the QC jump (lock on it, move to
    ///   `qc.view + 1`, ask for sync), exactly as a far-future message's QC
    ///   (AM48 1.2 lists the view report reply among the sources whose QC
    ///   of the current view enters the next one; one reply is one member's
    ///   message, a single-sender carrier that B+ (step 4) will hold, unlike
    ///   a report result at the V14-1 acceptance threshold);
    /// - above the lock and below the view: taken as the lock.
    pub fn adopt_view_report_qc(&mut self, qc: &QuorumCertificate) -> ConsensusResult<()> {
        // AM50 item 3a (second review N2).
        self.with_restore_recheck(|engine| engine.adopt_view_report_qc_unguarded(qc))
    }

    fn adopt_view_report_qc_unguarded(&mut self, qc: &QuorumCertificate) -> ConsensusResult<()> {
        // AM48 1.2: a QC of the current view from a view report reply enters
        // the next one as well (CommitVote first, when it can be released
        // now). A single reply is a single-sender carrier (ruling 2): B+
        // (step 4) holds it while a CommitVote(V) or a commit collector is
        // open; a reported TC's own entry rule is V14-1 step N.
        if qc.view > 0 && qc.view >= self.round_state.current_view() {
            match self.verify_qc_any_domain_or_known(qc) {
                Ok(()) => {
                    self.note_verified_qc(qc);
                    self.jump_to_verified_qc(qc, qc.view, QcDomain::Unknown)?;
                }
                Err(error) => {
                    tracing::debug!(target: "n42::cl::engine", qc_view = qc.view, %error, "V14-1: report QC above the view does not verify");
                }
            }
            return Ok(());
        }
        self.adopt_qc_if_higher(qc, false);
        Ok(())
    }

    /// V14-1: the highest-view TC this engine formed or verified.
    pub fn highest_verified_tc(&self) -> Option<&TimeoutCertificate> {
        self.highest_verified_tc.as_ref()
    }

    /// Records `tc` (formed here or verified) when its view is the highest.
    pub(super) fn note_verified_tc(&mut self, tc: &TimeoutCertificate) {
        if self
            .highest_verified_tc
            .as_ref()
            .is_none_or(|held| tc.view > held.view)
        {
            self.highest_verified_tc = Some(tc.clone());
        }
    }

    /// V14-1: signs a view report with this member's consensus key over
    /// `base(7, v_m) || "N42VIEWRPT" || nonce || cert_digest`. Phase 7 is
    /// no vote, commit, timeout or proposal domain, so the signature has
    /// no safety meaning here. H2-v4 signing only; `None` otherwise.
    pub fn sign_view_report(
        &self,
        v_m: ViewNumber,
        nonce: B256,
        cert_digest: B256,
    ) -> Option<BlsSignature> {
        let ConsensusSigningProfile::H2V4(identity) = self.signing_profile else {
            return None;
        };
        // AM50 (second review N2): nothing is signed after a failed re-check,
        // nor while abstaining (ruling 52 (h)) or after a found fork.
        if self.restore_corruption().is_some() || self.signs_nothing() {
            return None;
        }
        let message = n42_primitives::consensus::h2_v4_view_report_signing_message(
            identity,
            v_m,
            nonce,
            cert_digest,
        );
        Some(self.secret_key.sign_h2_v4(&message))
    }

    /// Only a new data directory helps: no floor of the operator counts here any more, and
    /// this start collects none.
    pub fn barred_for_good(&self) -> bool {
        self.round_state.abstaining() && self.abstention.barred && !self.may_collect_floor()
    }

    /// Logs [`ABSTAIN_LOG`] at start and then at most once per minute.
    pub(super) fn log_abstaining(&mut self) {
        if !self.round_state.abstaining() {
            return;
        }
        let now = std::time::Instant::now();
        if self
            .last_abstain_log
            .is_some_and(|last| now.duration_since(last) < ABSTAIN_LOG_INTERVAL)
        {
            return;
        }
        self.last_abstain_log = Some(now);
        tracing::warn!(target: "n42::cl::rejoin", view = self.round_state.current_view(), "{ABSTAIN_LOG}");
        match self.floor_for_the_end() {
            Some(floor) => {
                tracing::warn!(target: "n42::cl::rejoin", floor, "{}", waiting_for_a_commit())
            }
            None if self.abstention.own_unknown => {
                tracing::warn!(target: "n42::cl::rejoin", "abstaining: the signature of a message that names this node's own key could not be checked; a restart checks anew")
            }
            None if self.barred_for_good() => {
                tracing::warn!(target: "n42::cl::rejoin", "{BARRED_FOR_GOOD}. {NEW_DIRECTORY_HELP}")
            }
            None if !self.may_collect_floor() => {
                tracing::warn!(target: "n42::cl::rejoin", "{NEEDS_GIVEN_FLOOR}. {NEW_DIRECTORY_HELP}. {START_OVER_HELP}")
            }
            None => tracing::warn!(target: "n42::cl::rejoin", "{}", abstain_ways_out()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::abstain_ways_out;

    /// Rule 5c: no way out may lose a lock or allow a second vote.
    #[test]
    fn the_abstain_line_names_safe_ways_out() {
        let line = abstain_ways_out();
        for text in [
            "No floor from the operator is accepted in this data directory unless it holds one collected",
            "(1) existing chain: start this member in a new data directory",
            "ONE member at a time",
            "(2) brand-new chain:",
            "only if no key ever signed anything on this genesis",
            "nobody can prove that none did, only a new genesis is safe",
        ] {
            assert!(line.contains(text), "{text}: {line}");
        }
    }
}
