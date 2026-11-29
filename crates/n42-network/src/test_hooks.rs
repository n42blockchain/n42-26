//! Fault-injection hooks for test rounds (standard amendment AM41).
//!
//! The injections themselves are compiled only with the `test-hooks` cargo
//! feature, so a production binary contains none of them. What every build
//! keeps is the resolution of the switch: an injection variable set on a
//! binary built without the feature, or on any chain other than the shared
//! test chain, is refused with a warning and never honoured.
//!
//! [`admit`] is the one gate every injection in the workspace goes through;
//! other crates (the qualification hooks in `n42-consensus-service`, the
//! rewind refusal in `n42-node`) reuse it and [`log_refusal`].

use std::time::Duration;

/// The Profile-1 production chain id. No injection runs on it (AM41 item 2).
pub const PRODUCTION_CHAIN_ID: u64 = 1144;

/// The shared test chain id of every injection round (AM41 item 5). It is
/// the only chain on which a hook is admitted.
pub const TEST_CHAIN_ID: u64 = 4242;

/// Why an injection variable was not honoured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookRefusal {
    /// The binary was built without the `test-hooks` feature.
    NotCompiled,
    /// The chain is not the test chain [`TEST_CHAIN_ID`]; the production
    /// chain 1144 is one such chain.
    NotTestChain(u64),
    /// The value is not one the hook understands.
    Malformed(String),
}

/// The AM41 gate: admits an injection only when the binary carries it
/// (`compiled`, normally `cfg!(feature = "test-hooks")` of the caller's
/// crate) and the chain is [`TEST_CHAIN_ID`].
pub fn admit(chain_id: u64, compiled: bool) -> Result<(), HookRefusal> {
    if !compiled {
        return Err(HookRefusal::NotCompiled);
    }
    if chain_id != TEST_CHAIN_ID {
        return Err(HookRefusal::NotTestChain(chain_id));
    }
    Ok(())
}

/// Logs that the injection switch `env` was refused and is ignored
/// (AM41 item 3: never silently honoured).
pub fn log_refusal(env: &str, chain_id: u64, refusal: &HookRefusal) {
    tracing::warn!(
        target: "n42::test_hooks",
        env,
        ?refusal,
        chain_id,
        "fault-injection variable refused and ignored"
    );
}

/// Reads an injection variable. A value that is not valid unicode is kept
/// (lossily) so that it is refused rather than mistaken for unset.
pub fn read_env(env: &str) -> Option<String> {
    std::env::var_os(env).map(|value| value.to_string_lossy().into_owned())
}

/// Seconds after start at which a `test-hooks` node publishes one gossip
/// frame larger than every receiver accepts. A receiver fails to decode it
/// and half-closes its inbound stream without a reset, which reproduces the
/// stalled link of 14c and exercises the stalled-peer reset.
pub const GOSSIP_OVERSIZE_ENV: &str = "N42_TEST_GOSSIP_OVERSIZE_AT_S";

/// An armed oversized-frame injection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GossipOversize {
    /// Delay from service start to the publish.
    pub at: Duration,
}

/// Resolves the oversized-frame switch from its raw value. `compiled` says
/// whether this binary carries the injection.
pub fn resolve_gossip_oversize(
    raw: Option<&str>,
    chain_id: u64,
    compiled: bool,
) -> Result<Option<GossipOversize>, HookRefusal> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    admit(chain_id, compiled)?;
    let secs: u64 = raw
        .trim()
        .parse()
        .map_err(|_| HookRefusal::Malformed(raw.to_owned()))?;
    Ok(Some(GossipOversize {
        at: Duration::from_secs(secs),
    }))
}

/// Reads [`GOSSIP_OVERSIZE_ENV`] for a node on `chain_id`; a refused value
/// is logged and ignored.
pub fn gossip_oversize_from_env(chain_id: u64) -> Option<GossipOversize> {
    let raw = read_env(GOSSIP_OVERSIZE_ENV);
    match resolve_gossip_oversize(raw.as_deref(), chain_id, cfg!(feature = "test-hooks")) {
        // The armed branch, and its log text, exist only in a test-hooks
        // build; without the feature the resolution never arms.
        #[cfg(feature = "test-hooks")]
        Ok(Some(hook)) => {
            tracing::warn!(
                target: "n42::net::test_hooks",
                env = GOSSIP_OVERSIZE_ENV,
                at_s = hook.at.as_secs(),
                chain_id,
                "TEST HOOK ARMED: one oversized gossip frame will be published"
            );
            Some(hook)
        }
        #[cfg(not(feature = "test-hooks"))]
        Ok(Some(_)) => None,
        Ok(None) => None,
        Err(refusal) => {
            log_refusal(GOSSIP_OVERSIZE_ENV, chain_id, &refusal);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_is_off_everywhere() {
        assert_eq!(
            resolve_gossip_oversize(None, PRODUCTION_CHAIN_ID, true),
            Ok(None)
        );
        assert_eq!(resolve_gossip_oversize(None, 4242, false), Ok(None));
    }

    #[test]
    fn the_gate_admits_only_a_test_hooks_build_on_the_test_chain() {
        assert_eq!(admit(TEST_CHAIN_ID, true), Ok(()));
        assert_eq!(admit(TEST_CHAIN_ID, false), Err(HookRefusal::NotCompiled));
        for chain_id in [PRODUCTION_CHAIN_ID, 1, 1337, 4241, 4243, 0] {
            assert_eq!(
                admit(chain_id, true),
                Err(HookRefusal::NotTestChain(chain_id))
            );
        }
    }

    #[test]
    fn non_test_chains_and_malformed_values_are_refused() {
        assert_eq!(
            resolve_gossip_oversize(Some("30"), PRODUCTION_CHAIN_ID, true),
            Err(HookRefusal::NotTestChain(PRODUCTION_CHAIN_ID))
        );
        assert_eq!(
            resolve_gossip_oversize(Some("30"), 1337, true),
            Err(HookRefusal::NotTestChain(1337))
        );
        assert!(matches!(
            resolve_gossip_oversize(Some("soon"), 4242, true),
            Err(HookRefusal::Malformed(_))
        ));
        assert_eq!(
            resolve_gossip_oversize(Some("30"), 4242, true),
            Ok(Some(GossipOversize {
                at: Duration::from_secs(30)
            }))
        );
    }

    /// AM41 item 3: a default build refuses the variable, on any chain.
    #[cfg(not(feature = "test-hooks"))]
    #[test]
    fn a_default_build_refuses_the_injection_variable() {
        assert_eq!(
            resolve_gossip_oversize(Some("30"), 4242, cfg!(feature = "test-hooks")),
            Err(HookRefusal::NotCompiled)
        );
    }
}
