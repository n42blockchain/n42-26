//! AM43: a validator without its consensus journal takes a vote floor.
//!
//! Interim rule (until W0 comes from the nonce-signed status extension): a
//! validator whose journal is absent votes only when the operator floor
//! (`N42_CONSENSUS_VOTE_FLOOR`, rule 7) is set; the floor is then that value,
//! raised by any floor the journal already holds. Without it the node
//! abstains: it sends Timeouts but never votes or proposes. The floor (or
//! the "no floor" marker) is journalled before any message the node signs,
//! and no proposal is made at or below the floor.
//!
//! TODO(AM43 W0): collect W0 through the nonce-signed status extension of
//! the standard (n42-rs `docs/MIXED_PRODUCTION_STANDARD.md`, AM43 rule 1,
//! vector V14) and set the floor to W0 + 2 instead of abstaining.

use n42_primitives::consensus::ViewNumber;

use super::state_machine::ConsensusEngine;

/// The abstain log line, shared with n42-rs; keep the text exactly.
pub const ABSTAIN_LOG: &str = "journal missing, no floor source, abstaining";

/// How often the abstain line repeats after the first one.
const ABSTAIN_LOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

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

    /// AM43 interim: the journal is absent and no operator floor is set.
    /// The node casts no vote and proposes nothing; Timeouts still go out.
    /// The caller has journalled [`crate::VOTE_FLOOR_UNKNOWN`].
    pub fn abstain_without_vote_floor(&mut self) {
        self.round_state.set_abstaining(true);
        self.log_abstaining();
    }

    pub fn is_abstaining(&self) -> bool {
        self.round_state.abstaining()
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
    }
}
