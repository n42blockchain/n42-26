//! GATE BUILD ONLY (mxpin2 cell). This module exists on the branch
//! `gate/r1-abort-675a9448` and never on a pin or main branch.
//!
//! Armed only by the file `<consensus data dir>/GATE_R1_GAP` holding one view
//! number V. When armed, the node drops incoming PrepareQC(V) and Decide(V)
//! before the engine, and aborts right after the Round-1 vote for V+1 is
//! fsynced to the vote log. That leaves the crash window the gate step needs:
//! consensus snapshot at V, vote-log R1 watermark V+1, no R2 vote in V.
//! Without the file nothing changes.

use std::{path::Path, sync::OnceLock};

/// The gate file's name inside the consensus data directory.
pub const GATE_FILE: &str = "GATE_R1_GAP";

static GAP: OnceLock<Option<u64>> = OnceLock::new();

/// Parses the gate file's content: one decimal view, surrounding
/// whitespace allowed.
pub fn parse_gap(content: &str) -> Result<u64, String> {
    content
        .trim()
        .parse::<u64>()
        .map_err(|e| format!("{GATE_FILE} must hold one view number: {e}"))
}

/// Reads the gate file once at start. Returns the armed view, if any.
pub fn init(consensus_dir: &Path) -> Result<Option<u64>, String> {
    let path = consensus_dir.join(GATE_FILE);
    let gap = match std::fs::read_to_string(&path) {
        Ok(content) => Some(parse_gap(&content)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let gap = *GAP.get_or_init(|| gap);
    match gap {
        Some(view) => {
            eprintln!("GATE BUILD: R1-gap file names view {view}");
            tracing::warn!(target: "n42::gate", view, "GATE BUILD: R1-gap file names view {view}");
        }
        None => tracing::warn!(target: "n42::gate", "GATE BUILD: no R1-gap file, gate inert"),
    }
    Ok(gap)
}

/// True when an incoming PrepareQC or Decide of `view` is to be dropped.
pub fn drops(gap: Option<u64>, view: u64) -> bool {
    gap == Some(view)
}

/// True when the Round-1 vote just recorded in `view` is the gate's abort point.
pub fn aborts_after_r1(gap: Option<u64>, view: u64) -> bool {
    gap.is_some_and(|v| v.checked_add(1) == Some(view))
}

/// The armed view (None before [`init`] or without the file).
pub fn armed() -> Option<u64> {
    GAP.get().copied().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_one_view() {
        assert_eq!(parse_gap(" 42\n"), Ok(42));
        assert!(parse_gap("").is_err());
        assert!(parse_gap("4 2").is_err());
        assert!(parse_gap("-1").is_err());
    }

    #[test]
    fn drops_only_the_named_view_and_aborts_only_after_r1_in_the_next() {
        assert!(!drops(None, 7));
        assert!(drops(Some(7), 7));
        assert!(!drops(Some(7), 8));
        assert!(!drops(Some(7), 6));
        assert!(!aborts_after_r1(None, 8));
        assert!(aborts_after_r1(Some(7), 8));
        assert!(!aborts_after_r1(Some(7), 7));
        assert!(!aborts_after_r1(Some(7), 9));
        assert!(!aborts_after_r1(Some(u64::MAX), 0));
    }

    #[test]
    fn missing_file_is_inert() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(init_uncached(dir.path()), Ok(None));
        std::fs::write(dir.path().join(GATE_FILE), "12\n").expect("write");
        assert_eq!(init_uncached(dir.path()), Ok(Some(12)));
        std::fs::write(dir.path().join(GATE_FILE), "x").expect("write");
        assert!(init_uncached(dir.path()).is_err());
    }

    fn init_uncached(dir: &Path) -> Result<Option<u64>, String> {
        match std::fs::read_to_string(dir.join(GATE_FILE)) {
            Ok(content) => parse_gap(&content).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }
}
