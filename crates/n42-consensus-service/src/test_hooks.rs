//! Qualification fault-injection hooks (standard amendment AM41).
//!
//! Two hooks drive the qualification matrix: a deterministic process abort
//! right after a durable boundary (`N42_QUALIFICATION_ABORT_AT`), and
//! deliberately forged consensus signatures (`N42_QUALIFICATION_FORGE_CONSENSUS`).
//! Both deviate from the protocol on purpose, so they are compiled only with
//! the `test-hooks` cargo feature and armed only on the test chain 4242
//! (the shared gate [`n42_network::test_hooks::admit`]).
//!
//! The node arms them once at startup with [`arm_from_env`], which knows the
//! chain id. Every build keeps the resolution, so a default build that sees
//! either variable refuses it and logs that it was ignored. Without the
//! feature [`abort_at`] is an empty inline function and the forging code is
//! absent.

use n42_network::test_hooks::{HookRefusal, admit, log_refusal, read_env};

/// Names the durable boundary at which a `test-hooks` node aborts.
pub const ABORT_AT_ENV: &str = "N42_QUALIFICATION_ABORT_AT";

/// `1` makes a `test-hooks` node sign its own consensus messages with a fixed
/// foreign key so peers can be observed rejecting them.
pub const FORGE_CONSENSUS_ENV: &str = "N42_QUALIFICATION_FORGE_CONSENSUS";

/// The durable boundaries the abort hook knows. A value outside this list is
/// refused as malformed instead of never firing.
pub const ABORT_POINTS: &[&str] = &[
    "commit_qc_persisted",
    "vote_persisted",
    "block_journal_synced",
    "execution_validated",
    "qmdb_committed",
];

/// Resolves the abort switch from its raw value. `compiled` says whether this
/// binary carries the hook.
pub fn resolve_abort_at(
    raw: Option<&str>,
    chain_id: u64,
    compiled: bool,
) -> Result<Option<&'static str>, HookRefusal> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    admit(chain_id, compiled)?;
    ABORT_POINTS
        .iter()
        .copied()
        .find(|point| *point == raw.trim())
        .map(Some)
        .ok_or_else(|| HookRefusal::Malformed(raw.to_owned()))
}

/// Resolves the forge switch from its raw value; only `1` arms it.
pub fn resolve_forge_consensus(
    raw: Option<&str>,
    chain_id: u64,
    compiled: bool,
) -> Result<bool, HookRefusal> {
    let Some(raw) = raw else {
        return Ok(false);
    };
    admit(chain_id, compiled)?;
    match raw.trim() {
        "1" => Ok(true),
        _ => Err(HookRefusal::Malformed(raw.to_owned())),
    }
}

#[cfg(feature = "test-hooks")]
static ARMED_ABORT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

#[cfg(feature = "test-hooks")]
static ARMED_FORGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reads both qualification variables for a node on `chain_id`, arms what the
/// gate admits and logs every refusal. Call once at startup, before the node
/// reaches any durable boundary.
pub fn arm_from_env(chain_id: u64) {
    let compiled = cfg!(feature = "test-hooks");
    match resolve_abort_at(read_env(ABORT_AT_ENV).as_deref(), chain_id, compiled) {
        Ok(None) => {}
        Ok(Some(point)) => arm_abort(point, chain_id),
        Err(refusal) => log_refusal(ABORT_AT_ENV, chain_id, &refusal),
    }
    match resolve_forge_consensus(read_env(FORGE_CONSENSUS_ENV).as_deref(), chain_id, compiled) {
        Ok(false) => {}
        Ok(true) => arm_forge(chain_id),
        Err(refusal) => log_refusal(FORGE_CONSENSUS_ENV, chain_id, &refusal),
    }
}

#[cfg(feature = "test-hooks")]
fn arm_abort(point: &'static str, chain_id: u64) {
    tracing::warn!(
        target: "n42::test_hooks",
        env = ABORT_AT_ENV,
        point,
        chain_id,
        "TEST HOOK ARMED: the process aborts after this durable boundary"
    );
    let _ = ARMED_ABORT.set(point);
}

#[cfg(not(feature = "test-hooks"))]
fn arm_abort(_point: &'static str, _chain_id: u64) {}

#[cfg(feature = "test-hooks")]
fn arm_forge(chain_id: u64) {
    tracing::warn!(
        target: "n42::test_hooks",
        env = FORGE_CONSENSUS_ENV,
        chain_id,
        "TEST HOOK ARMED: own consensus messages go out with forged signatures"
    );
    ARMED_FORGE.store(true, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(not(feature = "test-hooks"))]
fn arm_forge(_chain_id: u64) {}

/// Deterministic process crash right after the durable boundary `point`,
/// when [`arm_from_env`] armed exactly that point.
#[cfg(feature = "test-hooks")]
pub fn abort_at(point: &str) {
    if ARMED_ABORT.get().is_some_and(|armed| *armed == point) {
        eprintln!("TEST HOOK {ABORT_AT_ENV}={point}: aborting after durable boundary");
        std::process::abort();
    }
}

/// Without `test-hooks` the abort hook does not exist.
#[cfg(not(feature = "test-hooks"))]
#[inline(always)]
pub fn abort_at(_point: &str) {}

/// Whether own consensus messages are to be signed with the forged key.
#[cfg(feature = "test-hooks")]
pub(crate) fn forge_consensus_armed() -> bool {
    ARMED_FORGE.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use n42_network::test_hooks::{PRODUCTION_CHAIN_ID, TEST_CHAIN_ID};

    #[test]
    fn unset_is_off_everywhere() {
        for compiled in [false, true] {
            assert_eq!(
                resolve_abort_at(None, PRODUCTION_CHAIN_ID, compiled),
                Ok(None)
            );
            assert_eq!(
                resolve_forge_consensus(None, TEST_CHAIN_ID, compiled),
                Ok(false)
            );
        }
    }

    #[test]
    fn only_the_test_chain_admits_the_hooks() {
        for chain_id in [PRODUCTION_CHAIN_ID, 1, 1337] {
            assert_eq!(
                resolve_abort_at(Some("vote_persisted"), chain_id, true),
                Err(HookRefusal::NotTestChain(chain_id))
            );
            assert_eq!(
                resolve_forge_consensus(Some("1"), chain_id, true),
                Err(HookRefusal::NotTestChain(chain_id))
            );
        }
        for point in ABORT_POINTS {
            assert_eq!(
                resolve_abort_at(Some(point), TEST_CHAIN_ID, true),
                Ok(Some(*point))
            );
        }
        assert_eq!(
            resolve_forge_consensus(Some("1"), TEST_CHAIN_ID, true),
            Ok(true)
        );
    }

    #[test]
    fn unknown_values_are_refused_not_dormant() {
        assert!(matches!(
            resolve_abort_at(Some("somewhere"), TEST_CHAIN_ID, true),
            Err(HookRefusal::Malformed(_))
        ));
        assert!(matches!(
            resolve_forge_consensus(Some("yes"), TEST_CHAIN_ID, true),
            Err(HookRefusal::Malformed(_))
        ));
    }

    /// AM41 item 3: a default build refuses both variables, on any chain,
    /// and never arms the hooks.
    #[cfg(not(feature = "test-hooks"))]
    #[test]
    fn a_default_build_refuses_the_injection_variables() {
        let compiled = cfg!(feature = "test-hooks");
        assert_eq!(
            resolve_abort_at(Some("vote_persisted"), TEST_CHAIN_ID, compiled),
            Err(HookRefusal::NotCompiled)
        );
        assert_eq!(
            resolve_forge_consensus(Some("1"), TEST_CHAIN_ID, compiled),
            Err(HookRefusal::NotCompiled)
        );
        // Inert: returns instead of aborting the test process.
        abort_at("vote_persisted");
    }
}
