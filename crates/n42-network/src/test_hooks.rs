//! Fault-injection hooks for test rounds (standard amendment AM41).
//!
//! The injections themselves are compiled only with the `test-hooks` cargo
//! feature, so a production binary contains none of them. What every build
//! keeps is the resolution of the switch: an injection variable set on a
//! binary built without the feature, or on the production chain, is refused
//! with a warning and never honoured.

use std::time::Duration;

/// The Profile-1 production chain id. No injection runs on it (AM41 item 2);
/// injection rounds use the shared test chain id 4242.
pub const PRODUCTION_CHAIN_ID: u64 = 1144;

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

/// Why an injection variable was not honoured.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookRefusal {
    /// The binary was built without the `test-hooks` feature.
    NotCompiled,
    /// The chain is the production chain.
    ProductionChain(u64),
    /// The value is not a whole number of seconds.
    Malformed(String),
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
    if !compiled {
        return Err(HookRefusal::NotCompiled);
    }
    if chain_id == PRODUCTION_CHAIN_ID {
        return Err(HookRefusal::ProductionChain(chain_id));
    }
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
    let raw = std::env::var(GOSSIP_OVERSIZE_ENV).ok();
    match resolve_gossip_oversize(raw.as_deref(), chain_id, cfg!(feature = "test-hooks")) {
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
        Ok(None) => None,
        Err(refusal) => {
            tracing::warn!(
                target: "n42::net::test_hooks",
                env = GOSSIP_OVERSIZE_ENV,
                ?refusal,
                chain_id,
                "fault-injection variable refused and ignored"
            );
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
    fn production_chain_and_malformed_values_are_refused() {
        assert_eq!(
            resolve_gossip_oversize(Some("30"), PRODUCTION_CHAIN_ID, true),
            Err(HookRefusal::ProductionChain(PRODUCTION_CHAIN_ID))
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
