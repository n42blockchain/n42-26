//! TC gap, node side: `/rpc/view_cert/1/ssz_snappy` (cross-client rule,
//! draft 6; `n42_network::view_cert` holds the wire, the server's choice,
//! the client's schedule and limiters).
//!
//! Server (R2): a request for view `v` from any connected peer is answered
//! with the highest-ranked certificate this node holds as verified (the
//! lock, the last CommitQC, the highest TC it formed or verified, the best
//! entry certificate; never a JC), ranked by `enter(cert)` with the QC
//! winning a tie, when it enters above `v`; RESOURCE_UNAVAILABLE otherwise.
//! The body is unsigned, so the E < S silence of view reports does not
//! apply. The network layer limits replies to one per peer and second, and
//! replies to peers not mapped to a member to `G = 2 * (n - 1) + 8` per
//! second in total (draft 6: members are never held to G); this node keeps
//! `n`, the validator count of its current view's set, up to date there.
//!
//! Client (R3): "ask" means every connected mapped member plus at most n
//! connected peers not mapped to a member yet, rotating through them across
//! steps. (a) In the start view, each such peer is asked once: those
//! connected when the start view is set (CP1 anchor, journal or genesis;
//! mxv2) or when the AM42 start entry announces its Timeout, and each other
//! one as soon as its connection is up. (b) After each own
//! Timeout(v) (timer, AM33(b) join, AM42) an ask runs at 1, 3 and 7 s, then
//! every 8 s, before the armed timeout of v. Any view change cancels every
//! pending ask. One request per peer per ask, and consecutive requests to a
//! peer at least 1.05 s apart (delayed, never skipped).
//!
//! Receipt (R4), whatever the sender: a reply entering at or below the
//! current view is ignored without penalty, and one whose epoch's validator
//! set is not known yet is dropped without penalty (the next ask retries).
//! Otherwise its certificate goes through the gossip path: a QC as the
//! unsigned PrepareQC (kind 1) or Decide (kind 2) gossip message carrying
//! it, through [`ConsensusService::process_consensus_message`]; a TC
//! through the engine's NewView TC path
//! (`ConsensusEngine::process_view_cert_tc`). A certificate that fails to
//! decode or to verify counts as one misbehaviour of the transport peer
//! that sent it.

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
    /// R3 (draft 5): where the next ask step starts in the unmapped peers.
    pub(super) unmapped_cursor: usize,
    /// R2: the committee size last given to the network's global limit.
    pub(super) committee: usize,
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
        self.view_cert_sync_view();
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
        if !self.view_cert_enabled() || self.safety_halted() {
            return ViewCertResponse::Unavailable;
        }
        let candidates = self.held_certificate_candidates(false);
        answer_view_cert(view, pick_view_cert(candidates))
    }

    // ------------------------------------------------------------ client

    /// `n`: the validator count of the set of the current view.
    fn view_cert_committee(&self) -> usize {
        self.engine
            .epoch_manager()
            .validator_set_for_view(self.engine.current_view())
            .len() as usize
    }

    /// The connected peers to ask (rule draft 5), never this node: the
    /// other members this node maps to a connected peer, and the connected
    /// peers not mapped to any member yet (right after a restart no member
    /// has sent a consensus message, so none is mapped). Both sorted.
    fn view_cert_peer_classes(&self) -> (Vec<PeerId>, Vec<PeerId>) {
        let my_index = self.engine.my_index();
        let map = self.network.all_validator_peers();
        let mapped: std::collections::HashSet<PeerId> = map.iter().map(|(_, peer)| *peer).collect();
        let mut members: Vec<PeerId> = map
            .into_iter()
            .filter(|(index, peer)| *index != my_index && self.connected_peers.contains(peer))
            .map(|(_, peer)| peer)
            .collect();
        members.sort_unstable();
        members.dedup();
        let mut unmapped: Vec<PeerId> = self
            .connected_peers
            .iter()
            .filter(|peer| !mapped.contains(*peer))
            .copied()
            .collect();
        unmapped.sort_unstable();
        unmapped.dedup();
        (members, unmapped)
    }

    /// One ask step's targets: every connected mapped member, then at most
    /// `n` unmapped connected peers, rotating through them across steps.
    fn view_cert_step_targets(&mut self) -> Vec<PeerId> {
        let n = self.view_cert_committee();
        let (mut targets, unmapped) = self.view_cert_peer_classes();
        let Some(node) = self.view_cert.as_mut() else {
            return Vec::new();
        };
        if !unmapped.is_empty() {
            let start = node.unmapped_cursor % unmapped.len();
            let take = n.min(unmapped.len());
            targets.extend(unmapped.iter().cycle().skip(start).take(take).copied());
            node.unmapped_cursor = (start + take) % unmapped.len();
        }
        targets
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
        // R2: the server's global limit follows the current view's set.
        let n = self.view_cert_committee();
        if let Some(node) = self.view_cert.as_mut()
            && node.committee != n
        {
            node.committee = n;
            self.network.set_view_cert_committee_size(n);
        }
    }

    /// R3(a): the AM42 start entry announced Timeout(`view`) and the node is
    /// still in that view: ask every member whose connection is up now, and
    /// the others as each comes up.
    pub(super) fn view_cert_on_start_timeout(&mut self, view: u64) {
        if !self.view_cert_enabled() || self.engine.current_view() != view {
            return;
        }
        self.view_cert_arm_start(view, "start");
    }

    /// R3(a) on every start path (mxv2): the start view is set, by the CP1
    /// anchor, the journal or genesis. Arms (a) in it and asks every peer
    /// connected now, then each one as its connection comes up. A cold start
    /// below its vote floor signs no Timeout, so neither the AM42 trigger
    /// above nor R3(b) would ever arm there; peers connected before the
    /// start view was set would otherwise never be asked.
    pub(super) fn view_cert_on_start_view(&mut self) {
        if !self.view_cert_enabled() {
            return;
        }
        let view = self.engine.current_view();
        self.view_cert_arm_start(view, "start view");
    }

    /// Arms R3(a) in `view` and asks the connected peers not yet asked in
    /// it: every mapped member, and unmapped peers up to n.
    fn view_cert_arm_start(&mut self, view: u64, trigger: &'static str) {
        let n = self.view_cert_committee();
        let (members, unmapped) = self.view_cert_peer_classes();
        let Some(node) = self.view_cert.as_mut() else {
            return;
        };
        node.asker.arm_start(view);
        let mut due: Vec<PeerId> = members
            .into_iter()
            .filter(|peer| node.asker.start_ask(view, *peer))
            .collect();
        due.extend(
            unmapped
                .into_iter()
                .filter(|peer| node.asker.start_ask_unmapped(view, *peer, n)),
        );
        self.send_view_cert_asks(due, trigger);
    }

    /// R3(a): a connection is up; if (a) is armed, ask that peer: a mapped
    /// member always, an unmapped peer while fewer than `n` were asked.
    pub(super) fn view_cert_on_peer_connected(&mut self, peer: PeerId) {
        if !self.view_cert_enabled() {
            return;
        }
        let view = self.engine.current_view();
        let n = self.view_cert_committee();
        let (members, unmapped) = self.view_cert_peer_classes();
        let Some(node) = self.view_cert.as_mut() else {
            return;
        };
        let ask = if members.contains(&peer) {
            node.asker.start_ask(view, peer)
        } else if unmapped.contains(&peer) {
            node.asker.start_ask_unmapped(view, peer, n)
        } else {
            // Mapped to this node's own index, or not connected.
            false
        };
        if ask {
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
            let members = self.view_cert_step_targets();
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
            Err(n42_network::view_cert::ViewCertRefusal::VoidView(view)) => {
                n42_consensus::void_views::note_refused(view, &peer);
                return;
            }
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
                // AM48 1.2: a prepare-domain QC of the current view moves
                // the node to the next view after its PrepareQC path ran.
                let entering_qc = (!commit_domain).then(|| (*qc).clone());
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
                let result = self
                    .process_consensus_message(peer, Box::new(message), None)
                    .await;
                if matches!(result, Some(Ok(())))
                    && let Some(qc) = entering_qc
                    && self.engine.current_view() == qc.view
                    && let Err(error) = self.engine.enter_on_view_cert_qc(&qc)
                {
                    debug!(target: "n42::cl::rejoin", %peer, cert_view, %error, "view cert: no entry on the current view's QC");
                }
                result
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
