//! The log lines of a node that has stopped signing for good, or that must not be
//! restarted. People and their alarms look for these texts, so each stands here once and
//! is printed from here; the runbook lists them all.

pub use n42_consensus::void_views::WRONG_START_HEAD;
pub use n42_consensus::{RESTORE_MARKER_UNWRITTEN, RESTORED_QC_FAILED};

/// A Profile-1 node has halted, and says so again each minute.
pub const HALTED: &str = "HALTED (E12): ";
/// A Profile-1 node finds the evidence of a halt at its start.
pub const STARTING_HALTED: &str = "starting HALTED (E12): ";
/// The halt is in memory only.
pub const HALT_UNWRITTEN: &str = "could not write the halt evidence; halting anyway";
/// The halt is in memory only, a minute later.
pub const HALT_STILL_UNWRITTEN: &str = "the halt evidence is still not written";
/// Verified certificates are on two chains.
pub const FOUND_FORK: &str = "HALTED BY A FOUND FORK";
/// A found fork is in memory only, or in one of its two files.
pub const FORK_UNWRITTEN: &str = "could not write the divergence flag or its evidence file";
/// A start found the flag of a fork and could not write the evidence file beside it.
pub const FORK_EVIDENCE_UNWRITTEN: &str = "could not write the evidence file";

/// Every line above.
pub const STOP_LINES: [&str; 10] = [
    HALTED,
    STARTING_HALTED,
    HALT_UNWRITTEN,
    HALT_STILL_UNWRITTEN,
    FOUND_FORK,
    FORK_UNWRITTEN,
    FORK_EVIDENCE_UNWRITTEN,
    RESTORED_QC_FAILED,
    RESTORE_MARKER_UNWRITTEN,
    WRONG_START_HEAD,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runbook_lists_every_stop_line() {
        let runbook = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/runbook-draft-p1-next-version.md"
        );
        let runbook = std::fs::read_to_string(runbook).unwrap();
        for line in STOP_LINES {
            let row = format!("| `{}` |", line.trim_end());
            assert!(runbook.contains(&row), "{row}");
        }
    }
}
