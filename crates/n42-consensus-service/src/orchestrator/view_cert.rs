//! TC gap, node side: `/rpc/view_cert/1/ssz_snappy` (cross-client rule
//! draft 3; `n42_network::view_cert` holds the wire, the server's choice,
//! the client's schedule and limiter).
//!
//! Server (R2): a member's request for view `v` is answered with the
//! highest-ranked certificate this node holds as verified (the lock, the
//! last CommitQC, the highest TC it formed or verified, the best entry
//! certificate; never a JC), ranked by `enter(cert)` with the QC winning a
//! tie, when it enters above `v`; RESOURCE_UNAVAILABLE otherwise. The body
//! is unsigned, so the E < S silence of view reports does not apply. The
//! network layer answers members only, once per member and second.
//!
//! Client (R3): (a) in the AM42 start view after the AM42 Timeout, each
//! member is asked once as soon as its connection is up; (b) after each own
//! Timeout(v) (timer, AM33(b) join, AM42), every connected member is asked
//! at 1, 3 and 7 s, then every 8 s, before the armed timeout of v. Any view
//! change cancels every pending ask. One request per member per ask, and at
//! most one per member per second whatever the trigger.
//!
//! Receipt (R4): a reply entering at or below the current view is ignored
//! without penalty, and one whose epoch's validator set is not known yet is
//! dropped without penalty (draft 4; the next ask retries). Otherwise its
//! certificate goes through the gossip path:
//! a QC as the unsigned PrepareQC (kind 1) or Decide (kind 2) gossip
//! message carrying it, through [`ConsensusService::process_consensus_message`];
//! a TC through the engine's NewView TC path
//! (`ConsensusEngine::process_view_cert_tc`). A certificate that fails to
//! decode or to verify counts as one misbehaviour of its sender.

use super::ConsensusService;
use n42_consensus::N42ConsensusError;
use n42_network::PeerId;
use n42_network::view_cert::{
    AskLimiter, ViewCert, ViewCertAsker, ViewCertResponse, answer_view_cert, decode_view_cert,
    pick_view_cert, require_v4_zero_changes_hash,
};
use n42_primitives::consensus::{ConsensusMessage, Decide, PrepareQC};
use std::time::Instant;
use tracing::{debug, info};

/// Client state: the R3 triggers and the per-member request limiter.
#[derive(Debug, Default)]
pub(super) struct ViewCertNode {
    pub(super) asker: ViewCertAsker,
    pub(super) limiter: AskLimiter,
    /// Requests sent (tests, logs).
    pub(super) requests_sent: u64,
}

/// R4: an engine refusal that proves the certificate bad (one misbehaviour
/// of the sender, as for gossip). Local conditions (a full output channel,
/// a journal write, a safety check against local state) are not.
pub(super) fn is_certificate_fault(error: &N42ConsensusError) -> bool {
    matches!(
        error,
        N42ConsensusError::InvalidQC { .. }
            | N42ConsensusError::InvalidTC { .. }
            | N42ConsensusError::InvalidSignature { .. }
            | N42ConsensusError::InsufficientVotes { .. }
            | N42ConsensusError::UnknownValidator { .. }
            | N42ConsensusError::Bls(_)
    )
}

impl ConsensusService {
    /// The TC-gap rule on a Profile-1 validator: serve view certificates and
    /// ask for them (R2, R3).
    pub fn with_view_cert(mut self) -> Self {
        self.view_cert = Some(ViewCertNode::default());
        self
    }

    fn view_cert_enabled(&self) -> bool {
        self.view_cert.is_some() && self.h2_v4_identity.is_some()
    }

    // ------------------------------------------------------------ server

    /// R2: a member asks for a certificate entering above `view`.
    pub(super) fn handle_view_cert_request(&mut self, peer: PeerId, request_id: u64, view: u64) {
        let response = self.build_view_cert_response(view);
        debug!(
            target: "n42::cl::rejoin",
            %peer,
            view,
            found = matches!(response, ViewCertResponse::Cert(_)),
            "view cert request answered"
        );
        self.network.respond_view_cert(request_id, response);
    }

    pub(super) fn build_view_cert_response(&mut self, view: u64) -> ViewCertResponse {
        if !self.view_cert_enabled() {
            return ViewCertResponse::Unavailable;
        }
        let candidates = self.held_certificate_candidates(false);
        answer_view_cert(view, pick_view_cert(candidates))
    }

    // ------------------------------------------------------------ client

    /// The peers to ask: the other known members' peers and the operator's
    /// static trusted peers (declared member addresses: right after a
    /// restart no member has authenticated yet), connected now, one per
    /// peer, never this node.
    fn view_cert_connected_members(&self) -> Vec<PeerId> {
        let mut peers: Vec<PeerId> = self
            .view_cert_target_peers()
            .into_iter()
            .filter(|peer| self.connected_peers.contains(peer))
            .collect();
        peers.sort_unstable();
        peers.dedup();
        peers
    }

    fn view_cert_target_peers(&self) -> Vec<PeerId> {
        let my_index = self.engine.my_index();
        let mut peers: Vec<PeerId> = self
            .network
            .all_validator_peers()
            .into_iter()
            .filter(|(index, _)| *index != my_index)
            .map(|(_, peer)| peer)
            .collect();
        // The handle never lists this node itself as trusted.
        peers.extend(self.network.static_trusted_peers());
        peers
    }

    fn is_other_member_peer(&self, peer: &PeerId) -> bool {
        self.view_cert_target_peers().contains(peer)
    }

    /// One request for the current view to each of `peers`, through the
    /// client limiter (R3 limits): a member asked less than 1.05 s ago is
    /// deferred to the earliest allowed instant ([`Self::fire_view_cert_ask`]
    /// sends it), never skipped.
    fn send_view_cert_asks(&mut self, peers: Vec<PeerId>, trigger: &'static str) {
        let now = Instant::now();
        let Some(node) = self.view_cert.as_mut() else {
            return;
        };
        let (due, deferred): (Vec<PeerId>, Vec<PeerId>) = peers
            .into_iter()
            .partition(|peer| node.limiter.request(*peer, now));
        self.send_view_cert_requests(due, deferred.len(), trigger);
    }

    /// Sends one request for the current view to each of `peers` (already
    /// through the limiter).
    fn send_view_cert_requests(
        &mut self,
        peers: Vec<PeerId>,
        deferred: usize,
        trigger: &'static str,
    ) {
        let view = self.engine.current_view();
        let mut asked = 0usize;
        for peer in peers {
            if self.network.request_view_cert(peer, view).is_ok() {
                asked += 1;
            }
        }
        if let Some(node) = self.view_cert.as_mut() {
            node.requests_sent += asked as u64;
        }
        debug!(target: "n42::cl::rejoin", view, trigger, asked, deferred, "view cert asks sent");
    }

    /// Any view change cancels every pending ask (R3).
    pub(super) fn view_cert_sync_view(&mut self) {
        let view = self.engine.current_view();
        if let Some(node) = self.view_cert.as_mut() {
            let changed = node.asker.view() != Some(view);
            let armed = node.asker.sync_view(view);
            // Deferred requests are pending asks too.
            let deferred = if changed {
                node.limiter.cancel_deferred()
            } else {
                0
            };
            if armed || deferred > 0 {
                debug!(target: "n42::cl::rejoin", view, deferred, "view cert asks cancelled by a view change");
            }
        }
    }

    /// R3(a): the AM42 start entry announced Timeout(`view`) and the node is
    /// still in that view: ask every member whose connection is up now, and
    /// the others as each comes up.
    pub(super) fn view_cert_on_start_timeout(&mut self, view: u64) {
        if !self.view_cert_enabled() || self.engine.current_view() != view {
            return;
        }
        let members = self.view_cert_connected_members();
        let Some(node) = self.view_cert.as_mut() else {
            return;
        };
        node.asker.arm_start(view);
        let due: Vec<PeerId> = members
            .into_iter()
            .filter(|peer| node.asker.start_ask(view, *peer))
            .collect();
        self.send_view_cert_asks(due, "start");
    }

    /// R3(a): a connection is up; ask that member if (a) is armed.
    pub(super) fn view_cert_on_peer_connected(&mut self, peer: PeerId) {
        if !self.view_cert_enabled() || !self.is_other_member_peer(&peer) {
            return;
        }
        let view = self.engine.current_view();
        let Some(node) = self.view_cert.as_mut() else {
            return;
        };
        if node.asker.start_ask(view, peer) {
            self.send_view_cert_asks(vec![peer], "connection up");
        }
    }

    /// R3(b): this node sent its own Timeout(`view`) (timer, AM33(b) join or
    /// AM42); schedule the asks up to the armed timeout of the view.
    pub(super) fn view_cert_on_own_timeout(&mut self, view: u64) {
        if !self.view_cert_enabled() || self.engine.current_view() != view {
            return;
        }
        let now = Instant::now();
        let bound = now + self.engine.pacemaker().remaining();
        if let Some(node) = self.view_cert.as_mut() {
            node.asker.on_own_timeout(view, now, bound);
        }
    }

    /// When the next scheduled ask (b) or deferred request is due.
    pub(super) fn view_cert_deadline(&self) -> Option<tokio::time::Instant> {
        let node = self.view_cert.as_ref()?;
        [node.asker.next_due(), node.limiter.next_deferred()]
            .into_iter()
            .flatten()
            .min()
            .map(tokio::time::Instant::from_std)
    }

    /// The view-cert timer: the deferred requests now allowed, then R3(b)'s
    /// scheduled ask if due (every connected member, once).
    pub(super) fn fire_view_cert_ask(&mut self) {
        self.view_cert_sync_view();
        let view = self.engine.current_view();
        let now = Instant::now();
        let Some(node) = self.view_cert.as_mut() else {
            return;
        };
        let ready = node.limiter.take_deferred(now);
        let scheduled = node.asker.take_due(view, now);
        if !ready.is_empty() {
            self.send_view_cert_requests(ready, 0, "deferred");
        }
        if scheduled {
            let members = self.view_cert_connected_members();
            self.send_view_cert_asks(members, "after own timeout");
        }
    }

    // ------------------------------------------------------------ receipt

    /// R4: a reply to this node's request for `asked`.
    pub(super) async fn handle_view_cert_response(
        &mut self,
        peer: PeerId,
        asked: u64,
        outcome: Result<ViewCertResponse, String>,
    ) {
        if !self.view_cert_enabled() {
            return;
        }
        let body = match outcome {
            Ok(ViewCertResponse::Cert(body)) => body,
            Ok(ViewCertResponse::Unavailable) => {
                debug!(target: "n42::cl::rejoin", %peer, asked, "view cert: unavailable");
                return;
            }
            Err(error) => {
                debug!(target: "n42::cl::rejoin", %peer, asked, %error, "view cert: no reply");
                return;
            }
        };
        let cert = match decode_view_cert(&body) {
            Ok(cert) => cert,
            Err(refusal) => {
                self.network.penalize_view_cert_peer(peer, refusal.as_str());
                debug!(target: "n42::cl::rejoin", %peer, %refusal, "view cert refused");
                return;
            }
        };
        let current = self.engine.current_view();
        let enter = cert.enter(self.view_report_enter_rule());
        if enter <= current {
            // The server may have moved on only to this view, or the reply
            // is late: no penalty, nothing verified.
            debug!(target: "n42::cl::rejoin", %peer, enter, current, "view cert ignored: it enters at or below the view");
            return;
        }
        let kind = cert.kind();
        let cert_view = cert.view();
        // R4 on H2-v4 (ruling A): a kind 2 or 3 carried with a non-zero
        // changes_hash is refused before any pairing, by the rule every
        // Commit-domain path applies. A TC's hash never reaches the engine,
        // so it is checked here.
        let Some(identity) = self.h2_v4_identity else {
            return;
        };
        if let Err(refusal) = require_v4_zero_changes_hash(identity, &cert) {
            self.network.penalize_view_cert_peer(peer, refusal.as_str());
            debug!(target: "n42::cl::rejoin", %peer, ?kind, cert_view, %refusal, "view cert refused: non-zero changes_hash on H2-v4");
            return;
        }
        // R4 (draft 4): a certificate this node cannot verify yet (the set
        // of its own epoch, or of its HighQC's, is unknown) is dropped, not
        // buffered, and never a penalty; the next ask retries.
        let views = match &cert {
            ViewCert::Qc { qc, .. } => [qc.view, 0],
            ViewCert::Tc { tc, .. } => [tc.view, tc.high_qc.view],
        };
        let epochs = self.engine.epoch_manager();
        if let Some(unknown) = views
            .into_iter()
            .find(|view| *view > 0 && epochs.known_validator_set_for_view(*view).is_none())
        {
            debug!(target: "n42::cl::rejoin", %peer, ?kind, cert_view, unknown, "view cert dropped: validator set not known yet");
            return;
        }
        let result = match cert {
            ViewCert::Qc {
                qc,
                commit_domain,
                changes_hash,
            } => {
                // The gossip message that carries exactly this QC and no
                // signature of its own.
                let message = if commit_domain {
                    ConsensusMessage::Decide(Decide {
                        view: qc.view,
                        block_hash: qc.block_hash,
                        commit_qc: *qc,
                        validator_changes_hash: changes_hash,
                    })
                } else {
                    ConsensusMessage::PrepareQC(PrepareQC {
                        view: qc.view,
                        block_hash: qc.block_hash,
                        qc: *qc,
                    })
                };
                self.process_consensus_message(peer, Box::new(message), None)
                    .await
            }
            ViewCert::Tc { tc, .. } => {
                let result = self.engine.process_view_cert_tc(*tc);
                self.finish_consensus_input(peer, enter, &result).await;
                Some(result)
            }
        };
        match result {
            Some(Err(error)) if is_certificate_fault(&error) => {
                self.network.penalize_view_cert_peer(peer, "cert signature");
                debug!(target: "n42::cl::rejoin", %peer, ?kind, cert_view, %error, "view cert failed verification");
            }
            Some(Err(error)) => {
                debug!(target: "n42::cl::rejoin", %peer, ?kind, cert_view, %error, "view cert not applied");
            }
            Some(Ok(())) | None => {}
        }
        let reached = self.engine.current_view();
        if reached > current {
            info!(target: "n42::cl::rejoin", %peer, ?kind, cert_view, from = current, to = reached, "view cert: left the view");
        }
        self.view_cert_sync_view();
    }

    /// Requests sent so far (tests).
    #[cfg(test)]
    pub(super) fn view_cert_requests_sent(&self) -> u64 {
        self.view_cert.as_ref().map_or(0, |node| node.requests_sent)
    }
}
