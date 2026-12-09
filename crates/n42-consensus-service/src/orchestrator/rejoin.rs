//! AM42 (rejoin view sync) on the orchestrator side: which state counts as
//! catch-up, the hooks at catch-up exit and at start, and the leader that is
//! behind (item 4). The rules themselves live in
//! `n42_consensus::protocol::rejoin`. The base-rate Timeout re-broadcast
//! (item 2) is deferred to v1.4; the existing timer-driven re-broadcast is
//! unchanged.

use super::ConsensusService;
use n42_consensus::RejoinEntry;
use std::time::Duration;
use tokio::time::Instant;
use tracing::{error, info};

/// A catch-up episode at least this long is a return from catch-up (AM42
/// item 1): the full entry runs, including the immediate Timeout. A shorter
/// one (one block fetched behind its child) only re-evaluates the standing
/// proposal; the node was never away from the fleet's view.
pub(super) const AM42_MIN_CATCHUP_EPISODE: Duration = Duration::from_secs(1);

/// AM42 bookkeeping of the orchestrator.
#[derive(Debug, Default)]
pub(super) struct Am42Tracker {
    /// Start of the current catch-up episode and the view it started in.
    pub(super) catchup_since: Option<(Instant, u64)>,
    /// The node started with a stored view; the item-1 entry runs once a
    /// quorum of validator peers is connected (a Timeout sent before that
    /// reaches nobody).
    pub(super) start_entry_pending: bool,
    /// The view in which the leader-behind Timeout (item 4) was sent.
    pub(super) leader_behind_view: Option<u64>,
}

impl ConsensusService {
    /// AM42 applies to Profile 1 (the mixed production standard).
    pub(super) fn am42_enabled(&self) -> bool {
        self.engine.vote_rules().profile1
    }

    /// AM42: the node is pulling the chain rather than following it live: a
    /// range catch-up round, or the reverse walk over authenticated blocks
    /// staged above a missing parent. A sync request still in flight alone
    /// does not count: it can outlive the gap it was sent for, and
    /// suspending votes on it would cost a caught-up node its votes.
    pub(super) fn in_catchup(&self) -> bool {
        self.range_catchup.is_active() || self.h2_v4_catchup_active
    }

    /// Whether this node leads its current view and will build there.
    fn leader_will_build(&self) -> bool {
        self.engine.is_current_leader() && !self.leader_disabled && self.el.is_some()
    }

    /// AM42 items 1 and 4, run on every turn of the event loop: suspends
    /// votes while in catch-up, runs the entry when it ends (or at start),
    /// and times a leader out at once when it is behind at its own view.
    pub(super) async fn track_am42(&mut self) {
        if !self.am42_enabled() {
            return;
        }
        if self.am42.start_entry_pending && self.has_quorum_peers() {
            self.am42.start_entry_pending = false;
            info!(target: "n42::cl::rejoin", view = self.engine.current_view(), consecutive_timeouts = self.engine.consecutive_timeouts(), "AM42: started with a stored view");
            self.run_am42_entry(true).await;
        }

        let catching_up = self.in_catchup();
        match (self.am42.catchup_since, catching_up) {
            (None, true) => {
                self.am42.catchup_since = Some((Instant::now(), self.engine.current_view()));
                self.engine.set_catching_up(true);
            }
            (Some((since, view)), false) => {
                self.am42.catchup_since = None;
                let returned = since.elapsed() >= AM42_MIN_CATCHUP_EPISODE
                    || self.engine.current_view() != view;
                if returned {
                    info!(target: "n42::cl::rejoin", view = self.engine.current_view(), episode_ms = since.elapsed().as_millis() as u64, "AM42: left catch-up");
                    self.run_am42_entry(false).await;
                } else {
                    // Only re-drive the standing proposal; the node did not
                    // fall behind the fleet's view.
                    self.engine.set_catching_up(false);
                    if let Err(e) = self.engine.revisit_standing_proposal() {
                        error!(target: "n42::cl::rejoin", error = %e, "AM42: standing proposal re-evaluation failed");
                    }
                }
            }
            (Some((since, _)), true) => {
                // Item 4: a leader still pulling at its own view cannot build
                // there; it times out at once rather than going silent.
                let view = self.engine.current_view();
                if since.elapsed() >= AM42_MIN_CATCHUP_EPISODE
                    && self.engine.is_current_leader()
                    && self.am42.leader_behind_view != Some(view)
                {
                    self.am42_leader_behind(view, "parent not imported (catch-up)");
                }
            }
            (None, false) => {}
        }
    }

    /// AM42 item 4: this node leads `view` but cannot build there.
    pub(super) fn am42_leader_behind(&mut self, view: u64, reason: &'static str) {
        if !self.am42_enabled() || self.am42.leader_behind_view == Some(view) {
            return;
        }
        self.am42.leader_behind_view = Some(view);
        info!(target: "n42::cl::rejoin", view, reason, "AM42: leader is behind at its own view, timing out at once");
        if let Err(e) = self.engine.announce_timeout() {
            error!(target: "n42::cl::rejoin", view, error = %e, "AM42: leader-behind Timeout failed");
        }
    }

    /// AM42 item 1 (a)-(c). A start entry (`at_start`) arms the restart
    /// timer (the base on Profile 1, timeout(c) with the restored count on
    /// the other lines); a return from catch-up arms the base timeout.
    async fn run_am42_entry(&mut self, at_start: bool) {
        let leader_builds = self.leader_will_build();
        let start_view = self.engine.current_view();
        let entry = if at_start {
            self.engine.enter_live_at_start(leader_builds)
        } else {
            self.engine.enter_live(leader_builds)
        };
        match entry {
            Ok(RejoinEntry::LeaderBuilds) => {
                if self.next_build_at.is_none()
                    && self.speculative_build_hash.is_none()
                    && self.building_on_parent.is_none()
                {
                    self.schedule_build_retry();
                }
            }
            // TC gap R3(a): the start entry announced Timeout(v), or the
            // start view is below the journalled Timeout; while still in v,
            // ask each member as its connection comes up.
            Ok(RejoinEntry::TimedOut | RejoinEntry::BelowJournalledTimeout) if at_start => {
                self.view_cert_on_start_timeout(start_view);
            }
            Ok(_) => {}
            Err(e) => {
                error!(target: "n42::cl::rejoin", error = %e, "AM42: entry failed");
            }
        }
    }
}
