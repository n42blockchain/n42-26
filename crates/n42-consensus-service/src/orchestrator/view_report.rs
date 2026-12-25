//! V14-1 signed view report, node side (`n42_network::view_report` holds
//! the wire, the checks and the round logic).
//!
//! Responder: a Profile-1 validator answers each (rate-limited) request with
//! the verified certificate it holds with the maximal `enter()`: the lock,
//! the last CommitQC, the highest TC it formed or verified, or the best entry
//! certificate (which may be the JC of an f+1 join, or the record read at
//! start); on an `enter()` tie the higher view, then QC, TC, JC. It is signed
//! over the requester's nonce with the consensus key, with
//! `v_m = min(view, enter)`. A report must cover every view the member's key
//! may have signed in (devlog-294). A node whose entry journal does not reach
//! S, the higher of its vote record and its vote floor (`view_entry.bin`,
//! E < S), does not answer until a journalled certificate with `enter >= S`
//! backs it; an abstaining node (no record, no floor) and a node that holds proof
//! of two conflicting commits do not answer at all.
//!
//! Requester: a Profile-1 validator that starts abstaining (AM43: journal
//! missing and no operator floor) asks every member in rounds. The first
//! round with 2f+1 distinct other members counted gives the floor `VAT(N0)`
//! (`W0 + 2` at tenure 1), and the rounds end. The engine signs nothing until
//! it holds a commit above that floor with its blocks (ruling 52 (h)); only then
//! it journals the floor over the "unknown floor" marker. A restart before that
//! collects again.

use super::ConsensusService;
use alloy_primitives::B256;
use n42_consensus::EntryCertificate;
use n42_network::PeerId;
use n42_network::h2_bridge::{quorum_certificate_to_h2, timeout_certificate_to_h2};
use n42_network::view_report::{
    EnterRule, RecordOutcome, ReportCandidate, ReportCertificate, ViewReportRounds,
    WireJoinCertificate, build_report, check_report, floor_log_line, fresh_nonce,
    pick_report_certificate,
};
use n42_primitives::QuorumCertificate;
use std::collections::HashSet;
use tracing::{debug, error, info, warn};

/// QC domains remembered by the responder (the lock and the CommitQC
/// change at most once a view; each is checked once).
const QC_DOMAIN_CACHE: usize = 8;

/// `(view, block, aggregate)`: identifies a held QC.
pub(super) type QcKey = (u64, B256, [u8; 96]);

/// Responder and requester state.
#[derive(Debug, Default)]
pub(super) struct ViewReportNode {
    /// Requester rounds; `Some` only while this node collects its floor.
    rounds: Option<ViewReportRounds>,
}

impl ConsensusService {
    /// V14-1 on a Profile-1 validator: serve view reports, and collect the
    /// vote floor from them when the node starts abstaining (AM43).
    pub fn with_view_report(mut self) -> Self {
        self.view_report = Some(ViewReportNode::default());
        self
    }

    /// Starts the requester when the engine abstains (called once the
    /// engine's start-up floor is set). A node that votes never asks, nor does
    /// one that has its floor collected.
    pub(super) fn init_view_report_requester(&mut self) {
        let rule = self.view_report_enter_rule();
        let Some(node) = self.view_report.as_mut() else {
            return;
        };
        if self.h2_v4_identity.is_none()
            || !self.engine.is_abstaining()
            || self.engine.collected_floor().is_some()
            // The operator's floor stands, or this start may not collect one.
            || self.engine.given_floor().is_some()
            || !self.engine.may_collect_floor()
        {
            return;
        }
        let set = self.engine.epoch_manager().current_validator_set();
        let rounds = ViewReportRounds::new(
            self.engine.my_index(),
            set.len(),
            set.fault_tolerance(),
            rule,
        );
        info!(
            target: "n42::cl::rejoin",
            needed = rounds.needed(),
            validators = set.len(),
            "V14-1: no vote floor, collecting it from signed view reports"
        );
        node.rounds = Some(rounds);
    }

    /// Collects a new floor in place of one that was given up. The first round
    /// comes after a pause.
    pub(super) fn collect_view_reports_again(&mut self) {
        self.init_view_report_requester();
        if let Some(node) = self.view_report.as_mut() {
            node.rounds = node
                .rounds
                .take()
                .map(|rounds| rounds.after_a_pause(std::time::Instant::now()));
        }
    }

    /// The chain's view-entry rule: the engine's leader schedule and epoch
    /// length, so `enter()` and `VAT` are the engine's `view_after_tc`.
    pub(super) fn view_report_enter_rule(&self) -> EnterRule {
        EnterRule {
            schedule: self.engine.leader_schedule(),
            epoch_length: self.engine.epoch_manager().epoch_length(),
        }
    }

    /// When the next requester round is due, if one is.
    pub(super) fn view_report_round_deadline(&self) -> Option<tokio::time::Instant> {
        let rounds = self.view_report.as_ref()?.rounds.as_ref()?;
        rounds
            .next_round_at(std::time::Instant::now())
            .map(tokio::time::Instant::from_std)
    }

    /// Starts a round: a fresh nonce to every member this node can reach
    /// (validator bindings, and every connected peer: the signature, not the
    /// peer, says who answered). The previous round is discarded.
    pub(super) fn start_view_report_round(&mut self) {
        let Some(rounds) = self
            .view_report
            .as_mut()
            .and_then(|node| node.rounds.as_mut())
        else {
            return;
        };
        let nonce = fresh_nonce();
        let Some(members) = rounds.start_round(nonce, std::time::Instant::now()) else {
            return;
        };
        let round = rounds.rounds_started();
        let mut peers: HashSet<PeerId> = members
            .into_iter()
            .filter_map(|member| self.network.validator_peer(member))
            .collect();
        peers.extend(self.connected_peers.iter().copied());
        let mut asked = 0usize;
        for peer in peers {
            if self.network.request_view_report(peer, nonce).is_ok() {
                asked += 1;
            }
        }
        debug!(target: "n42::cl::rejoin", round, asked, "V14-1: view report round started");
    }

    /// A peer asks for this node's report over `nonce`.
    pub(super) fn handle_view_report_request(
        &mut self,
        peer: PeerId,
        request_id: u64,
        nonce: B256,
    ) {
        let body = self.build_view_report(nonce);
        if body.is_none() {
            debug!(target: "n42::cl::rejoin", %peer, "V14-1: no view report to send");
        }
        self.network.respond_view_report(request_id, body);
    }

    fn build_view_report(&mut self, nonce: B256) -> Option<Vec<u8>> {
        self.view_report.as_ref()?;
        self.h2_v4_identity?;
        // Two conflicting commits are proven: no report until an operator has
        // decided. After a halt because this node's execution refuses a
        // committed block a report would be allowed (its certificates are valid
        // and S still holds), but the halted loop answers nothing.
        if self.safety_halted() {
            debug!(target: "n42::cl::rejoin", "V14-1: view report withheld after a safety halt");
            return None;
        }
        // v1.4 entry record: an unbacked node (it signed past every durable
        // entry certificate, e.g. its first start after the upgrade) sends
        // no report until a durable entry with enter >= S backs it again.
        // The same holds for a node whose floor stands in for a lost record,
        // and for an abstaining one (devlog-294).
        if !self.engine.view_reports_backed() {
            debug!(
                target: "n42::cl::rejoin",
                entry_enter = self.engine.durable_entry_enter(),
                signed = self.engine.view_report_watermark(),
                abstaining = self.engine.is_abstaining(),
                "V14-1: view report withheld, the entry journal does not back it yet"
            );
            return None;
        }
        let candidates = self.held_certificate_candidates(true);
        let certificate = pick_report_certificate(candidates)?;
        // The report must back every view this key may have signed in: when the
        // certificate that backs it cannot be sent (e.g. its JC has no wire
        // form), the best remaining one may enter below S. Stay silent then
        // rather than report a lower view.
        let signed = self.engine.view_report_watermark();
        if certificate.enter < signed {
            debug!(
                target: "n42::cl::rejoin",
                enter = certificate.enter,
                signed,
                "V14-1: view report withheld, no sendable certificate enters at or above S"
            );
            return None;
        }
        let engine = &self.engine;
        build_report(
            engine.my_index(),
            engine.current_view(),
            certificate,
            nonce,
            |v_m, nonce, digest| engine.sign_view_report(v_m, nonce, digest),
        )
    }

    /// The verified certificates this node holds, in wire form: the lock,
    /// the last CommitQC, the highest TC it formed or verified, and the best
    /// entry certificate (the record read at start counts as held; a JC
    /// only with `include_jc`). A QC that verifies in neither domain is
    /// never offered. Shared by the view-report responder and the
    /// view-cert server (TC gap, R2).
    pub(super) fn held_certificate_candidates(&mut self, include_jc: bool) -> Vec<ReportCandidate> {
        let rule = self.view_report_enter_rule();
        let mut candidates = Vec::with_capacity(4);
        let mut qcs = vec![
            self.engine.locked_qc().clone(),
            self.engine.last_committed_qc().clone(),
        ];
        let mut tcs: Vec<n42_primitives::consensus::TimeoutCertificate> = self
            .engine
            .highest_verified_tc()
            .cloned()
            .into_iter()
            .collect();
        // The best entry certificate: the record read at start counts as
        // held, and a JC of an f+1 join lives only here.
        match self.engine.best_entry_certificate() {
            Some(EntryCertificate::Qc(qc)) => qcs.push(qc.clone()),
            Some(EntryCertificate::Tc(tc)) => tcs.push((**tc).clone()),
            Some(EntryCertificate::Jc(jc)) if include_jc => {
                if let Some(wire) = WireJoinCertificate::from_engine(jc) {
                    candidates.push(ReportCandidate::jc(&wire));
                }
            }
            Some(EntryCertificate::Jc(_)) | None => {}
        }
        // AM50 items 3 and 7a: a lock or CommitQC unverified at restore is
        // not held: never offered to another node.
        qcs.retain(|qc| !self.engine.unverified_at_restore(qc));
        for qc in qcs {
            let Some(commit_domain) = self.qc_domain(&qc) else {
                continue;
            };
            // Profile 1 has no validator changes: the Commit-domain
            // changes_hash is zero.
            if let Some(candidate) = quorum_certificate_to_h2(&qc)
                .ok()
                .and_then(|wire| ReportCandidate::qc(&wire, commit_domain, B256::ZERO))
            {
                candidates.push(candidate);
            }
        }
        for tc in tcs {
            if let Some(candidate) = timeout_certificate_to_h2(&tc)
                .ok()
                .and_then(|wire| ReportCandidate::tc(&wire, B256::ZERO, rule))
            {
                candidates.push(candidate);
            }
        }
        candidates
    }

    /// The domain a held QC verifies in: `Some(false)` Vote (also the
    /// genesis QC), `Some(true)` Commit, `None` neither (never sent). The
    /// engine accepts either domain for its lock and keeps no tag, so the
    /// responder checks once per QC and remembers it.
    fn qc_domain(&mut self, qc: &QuorumCertificate) -> Option<bool> {
        use n42_consensus::protocol::quorum::{
            verify_commit_qc_with_profile, verify_qc_with_profile,
        };
        if qc.view == 0 && qc.block_hash == B256::ZERO && qc.signers.not_any() {
            return Some(false);
        }
        let key = (qc.view, qc.block_hash, qc.aggregate_signature.to_bytes());
        if let Some((_, domain)) = self.held_qc_domains.iter().find(|(held, _)| *held == key) {
            return *domain;
        }
        let set = self.engine.epoch_manager().validator_set_for_view(qc.view);
        let profile = self.engine.signing_profile();
        let domain = if verify_qc_with_profile(qc, set, profile).is_ok() {
            Some(false)
        } else if verify_commit_qc_with_profile(qc, set, &B256::ZERO, profile).is_ok() {
            Some(true)
        } else {
            None
        };
        if self.held_qc_domains.len() >= QC_DOMAIN_CACHE {
            self.held_qc_domains.remove(0);
        }
        self.held_qc_domains.push((key, domain));
        domain
    }

    /// The reply to one of this node's requests, for the round of `nonce`.
    pub(super) fn handle_view_report_response(
        &mut self,
        peer: PeerId,
        nonce: B256,
        outcome: Result<Vec<u8>, String>,
    ) {
        let Some(identity) = self.h2_v4_identity else {
            return;
        };
        let of_the_round = self
            .view_report
            .as_ref()
            .and_then(|node| node.rounds.as_ref())
            .is_some_and(|rounds| {
                rounds.outcome().is_none() && rounds.current_nonce() == Some(nonce)
            });
        if !of_the_round && !self.engine.is_abstaining() {
            // An older round's reply: never counted, never verified.
            return;
        }
        let body = match outcome {
            Ok(body) => body,
            Err(error) => {
                debug!(target: "n42::cl::rejoin", %peer, %error, "V14-1: no reply");
                return;
            }
        };
        let my_index = self.engine.my_index();
        let rule = self.view_report_enter_rule();
        let set = self.engine.epoch_manager().current_validator_set();
        let counted = match check_report(identity, set, Some(my_index), nonce, &body, rule) {
            Ok(counted) => counted,
            Err(refusal) => {
                if let n42_network::view_report::ReportRefusal::VoidView(view) = refusal {
                    n42_consensus::void_views::note_refused(view, &peer);
                }
                if of_the_round && refusal.penalized() {
                    self.network
                        .penalize_view_report_peer(peer, refusal.as_str());
                }
                debug!(target: "n42::cl::rejoin", %peer, %refusal, "V14-1: view report refused");
                return;
            }
        };
        // Its certificate shows a view, whether the report is counted or not and
        // whether its round completes or not. A JC too: its f+1 signatures were
        // verified, and it leads to the lowest view among them.
        self.note_shown_view(counted.enter);
        match &counted.certificate {
            ReportCertificate::Qc { qc, .. } => self.engine.note_own_key_in_qc(qc),
            ReportCertificate::Tc(tc) => self.engine.note_own_key_in_tc(tc),
            // Its signers are in groups, one for each view.
            ReportCertificate::Jc(jc) => jc
                .groups
                .iter()
                .filter(|(_, signers)| signers.iter().any(|s| u32::from(*s) == my_index))
                .for_each(|(view, _)| self.engine.note_own_signed_view(*view)),
        }
        if !of_the_round {
            // Not counted, but a CommitQC in it is a commit all the same.
            match &counted.certificate {
                ReportCertificate::Qc { qc, .. } => self.engine.offer_commit(qc),
                ReportCertificate::Tc(tc) => self.engine.offer_commit(&tc.high_qc),
                ReportCertificate::Jc(_) => {}
            }
            return;
        }
        // AM44 item 2: certificates of a counted report are verified; one
        // above the lock is adopted like an AM38 item-1 high QC.
        let adopted = match &counted.certificate {
            ReportCertificate::Qc { qc, .. } => self.engine.adopt_view_report_qc(qc),
            ReportCertificate::Tc(tc) => self.engine.adopt_view_report_qc(&tc.high_qc),
            // A JC counts for W0 and N0 only: v1.4 enters no view on it.
            ReportCertificate::Jc(_) => Ok(()),
        };
        if let Err(error) = adopted {
            warn!(target: "n42::cl::rejoin", %peer, %error, "V14-1: adopting the report's QC failed; the report is not counted, still abstaining");
            // No floor is collected with the lock of a counted report left out;
            // the next round asks again.
            return;
        }
        let Some(rounds) = self
            .view_report
            .as_mut()
            .and_then(|node| node.rounds.as_mut())
        else {
            return;
        };
        match rounds.record(nonce, counted.member, counted.cert_view, counted.enter) {
            RecordOutcome::Completed(floor) => {
                let taken = self
                    .snapshot_before_vote_floor()
                    .map_err(|e| e.to_string())
                    .and_then(|()| {
                        self.engine
                            .adopt_view_report_floor(floor.floor)
                            .map_err(|e| e.to_string())
                    });
                match taken {
                    Ok(Some(effective)) => {
                        info!(
                            target: "n42::cl::rejoin",
                            w0 = floor.w0,
                            n0 = floor.n0,
                            members = floor.members,
                            vote_floor = effective,
                            "{}",
                            floor_log_line(&floor)
                        );
                        if self.engine.is_abstaining() {
                            info!(target: "n42::cl::rejoin", vote_floor = effective, "V14-1: {}", n42_consensus::waiting_for_a_commit());
                        }
                        if let Some(node) = self.view_report.as_mut() {
                            node.rounds = None;
                        }
                    }
                    Ok(None) => {
                        // The engine no longer abstains: nothing to set.
                        if let Some(node) = self.view_report.as_mut() {
                            node.rounds = None;
                        }
                    }
                    Err(e) => {
                        // Not taken: keep abstaining and collect again.
                        error!(target: "n42::cl::rejoin", floor = floor.floor, error = %e, "V14-1: the collected floor was not taken; still abstaining");
                        if let Some(rounds) = self
                            .view_report
                            .as_mut()
                            .and_then(|node| node.rounds.as_mut())
                        {
                            rounds.reset();
                        }
                    }
                }
            }
            RecordOutcome::Counted { count } => {
                debug!(target: "n42::cl::rejoin", %peer, member = counted.member, cert_view = counted.cert_view, enter = counted.enter, count, "V14-1: view report counted");
            }
            RecordOutcome::NotCounted => {
                warn!(target: "n42::cl::rejoin", %peer, member = counted.member, "V14-1: report not countable");
            }
            RecordOutcome::Stale | RecordOutcome::AlreadyComplete => {}
        }
    }

    /// Whether the requester is collecting (tests).
    #[cfg(test)]
    pub(super) fn view_report_collecting(&self) -> bool {
        self.view_report
            .as_ref()
            .is_some_and(|node| node.rounds.is_some())
    }
}
