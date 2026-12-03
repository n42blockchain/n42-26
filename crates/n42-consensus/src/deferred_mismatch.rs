//! The cross-client divergence line for a carried-field mismatch (n42-rs
//! `docs/P1_INCLUDABILITY_DRAFT.md` section 13.2, normative for the next
//! pins).
//!
//! When header N+1 carries execution fields for its parent N that differ
//! from this node's own execution of N, every client logs one stable logfmt
//! line per differing field:
//!
//! ```text
//! N42_DEFERRED_MISMATCH number=<N+1> hash=<0x> parent_number=<N> parent_hash=<0x> field=<name> carried=<value> own=<value> coinbase=<0x> leader_index=<u16> view=<u64>
//! ```
//!
//! The marker and every key=value pair are in the message text itself (not
//! `tracing` structured fields), so `grep N42_DEFERRED_MISMATCH` and
//! `grep field=state_root` match whatever the log envelope. The key set is
//! fixed: a path that does not know the proposal's view or leader writes
//! `view=unknown leader_index=unknown`. Every refusing site builds its lines
//! with [`deferred_mismatch_lines`], so the sites are byte-identical.

use crate::ExecutedFields;
use alloy_primitives::{Address, B256, hex};
use std::collections::VecDeque;
use std::sync::Mutex;

/// The literal, stable marker that starts every line.
pub const DEFERRED_MISMATCH_TOKEN: &str = "N42_DEFERRED_MISMATCH";

/// The `tracing` target the lines are written under.
pub const DEFERRED_MISMATCH_TARGET: &str = "n42::deferred_mismatch";

/// The proposal a block arrived in: its view and the leader of that view.
/// `None` for a path that does not know it (`unknown` in the line).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProposalContext {
    /// The view of the proposal.
    pub view: Option<u64>,
    /// The validator index of the view's leader.
    pub leader_index: Option<u16>,
}

impl ProposalContext {
    /// Neither the view nor the leader is known (range sync, a block this
    /// node never saw proposed).
    pub const UNKNOWN: Self = Self {
        view: None,
        leader_index: None,
    };

    /// A proposal of `view` led by validator `leader_index`. An index that
    /// does not fit the line's u16 is written as unknown.
    pub fn new(view: u64, leader_index: u32) -> Self {
        Self {
            view: Some(view),
            leader_index: u16::try_from(leader_index).ok(),
        }
    }
}

/// The refused block N+1 the lines describe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MismatchSite {
    /// N+1.
    pub number: u64,
    /// The hash of N+1.
    pub hash: B256,
    /// The hash of N.
    pub parent_hash: B256,
    /// Header N+1's coinbase.
    pub coinbase: Address,
    /// The proposal of N+1, when this path knows it.
    pub proposal: ProposalContext,
}

impl MismatchSite {
    /// The site of `header` (N+1, whose hash is `hash`) in `proposal`.
    pub fn of_header(
        header: &alloy_consensus::Header,
        hash: B256,
        proposal: ProposalContext,
    ) -> Self {
        Self {
            number: header.number,
            hash,
            parent_hash: header.parent_hash,
            coinbase: header.beneficiary,
            proposal,
        }
    }
}

/// The fields of `carried` (what header N+1 holds) and `own` (this node's
/// execution of N) that differ, in header order, as `(field, carried, own)`
/// with the line's value formatting: hashes and roots 0x lowercase hex,
/// `gas_used` decimal, `logs_bloom` the full 256-byte hex.
pub fn differing_fields(
    carried: &ExecutedFields,
    own: &ExecutedFields,
) -> Vec<(&'static str, String, String)> {
    let mut fields = Vec::new();
    if carried.state_root != own.state_root {
        fields.push((
            "state_root",
            hex::encode_prefixed(carried.state_root),
            hex::encode_prefixed(own.state_root),
        ));
    }
    if carried.receipts_root != own.receipts_root {
        fields.push((
            "receipts_root",
            hex::encode_prefixed(carried.receipts_root),
            hex::encode_prefixed(own.receipts_root),
        ));
    }
    if carried.logs_bloom != own.logs_bloom {
        fields.push((
            "logs_bloom",
            hex::encode_prefixed(carried.logs_bloom),
            hex::encode_prefixed(own.logs_bloom),
        ));
    }
    if carried.gas_used != own.gas_used {
        fields.push((
            "gas_used",
            carried.gas_used.to_string(),
            own.gas_used.to_string(),
        ));
    }
    if carried.requests_hash != own.requests_hash {
        fields.push((
            "requests_hash",
            hex::encode_prefixed(carried.requests_hash),
            hex::encode_prefixed(own.requests_hash),
        ));
    }
    fields
}

/// One line per field in which `carried` and `own` differ; empty when they
/// agree. The single formatter every refusing site uses.
pub fn deferred_mismatch_lines(
    site: &MismatchSite,
    carried: &ExecutedFields,
    own: &ExecutedFields,
) -> Vec<String> {
    let unknown = |value: Option<String>| value.unwrap_or_else(|| "unknown".to_owned());
    let leader_index = unknown(site.proposal.leader_index.map(|index| index.to_string()));
    let view = unknown(site.proposal.view.map(|view| view.to_string()));
    differing_fields(carried, own)
        .into_iter()
        .map(|(field, carried, own)| {
            format!(
                "{DEFERRED_MISMATCH_TOKEN} number={} hash={} parent_number={} parent_hash={} \
                 field={field} carried={carried} own={own} coinbase={} leader_index={leader_index} \
                 view={view}",
                site.number,
                hex::encode_prefixed(site.hash),
                site.number.saturating_sub(1),
                hex::encode_prefixed(site.parent_hash),
                hex::encode_prefixed(site.coinbase),
            )
        })
        .collect()
}

/// Writes the lines of [`deferred_mismatch_lines`] at ERROR under
/// [`DEFERRED_MISMATCH_TARGET`], the line as the whole message. Returns how
/// many were written. Call it where the block is refused, beside (never
/// instead of) the site's own message.
pub fn log_deferred_mismatch(
    site: &MismatchSite,
    carried: &ExecutedFields,
    own: &ExecutedFields,
) -> usize {
    let lines = deferred_mismatch_lines(site, carried, own);
    for line in &lines {
        tracing::error!(target: DEFERRED_MISMATCH_TARGET, "{line}");
    }
    lines.len()
}

/// Proposals remembered for the refusing sites that cannot see one (the
/// engine's import job runs inside reth).
const PROPOSALS_KEPT: usize = 256;

static PROPOSALS: Mutex<VecDeque<(B256, ProposalContext)>> = Mutex::new(VecDeque::new());

/// Remembers that block `hash` arrived in `proposal`, for the deferred check
/// and the import of that block ([`proposal_context`]). The latest note of a
/// hash wins; the oldest of [`PROPOSALS_KEPT`] is forgotten first.
pub fn note_proposal_context(hash: B256, proposal: ProposalContext) {
    let mut kept = PROPOSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    kept.retain(|(known, _)| *known != hash);
    if kept.len() >= PROPOSALS_KEPT {
        kept.pop_front();
    }
    kept.push_back((hash, proposal));
}

/// The proposal block `hash` arrived in, [`ProposalContext::UNKNOWN`] when
/// none was noted (range sync, an evicted entry).
pub fn proposal_context(hash: &B256) -> ProposalContext {
    PROPOSALS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .rev()
        .find(|(known, _)| known == hash)
        .map_or(ProposalContext::UNKNOWN, |(_, proposal)| *proposal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::Bloom;

    fn own() -> ExecutedFields {
        ExecutedFields {
            state_root: B256::repeat_byte(0x11),
            receipts_root: B256::repeat_byte(0x22),
            logs_bloom: Bloom::ZERO,
            gas_used: 21_000,
            requests_hash: B256::repeat_byte(0x33),
        }
    }

    fn site(proposal: ProposalContext) -> MismatchSite {
        MismatchSite {
            number: 8,
            hash: B256::repeat_byte(0xab),
            parent_hash: B256::repeat_byte(0xcd),
            // Mixed-case hex digits under EIP-55: the line is lowercase.
            coinbase: Address::repeat_byte(0xfe),
            proposal,
        }
    }

    const PREFIX: &str = "N42_DEFERRED_MISMATCH number=8 \
        hash=0xabababababababababababababababababababababababababababababababab \
        parent_number=7 \
        parent_hash=0xcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
    const SUFFIX: &str = "coinbase=0xfefefefefefefefefefefefefefefefefefefefe";

    fn expect(field: &str, carried: &str, own: &str, tail: &str) -> String {
        format!("{PREFIX} field={field} carried={carried} own={own} {SUFFIX} {tail}")
    }

    #[test]
    fn each_field_kind_has_its_exact_line() {
        let known = site(ProposalContext::new(42, 3));
        let tail = "leader_index=3 view=42";
        let hex32 = |byte: &str| format!("0x{}", byte.repeat(32));

        let mut carried = own();
        carried.state_root = B256::repeat_byte(0xa1);
        assert_eq!(
            deferred_mismatch_lines(&known, &carried, &own()),
            [expect("state_root", &hex32("a1"), &hex32("11"), tail)]
        );

        let mut carried = own();
        carried.receipts_root = B256::repeat_byte(0xb2);
        assert_eq!(
            deferred_mismatch_lines(&known, &carried, &own()),
            [expect("receipts_root", &hex32("b2"), &hex32("22"), tail)]
        );

        let mut carried = own();
        carried.logs_bloom = Bloom::repeat_byte(0x01);
        assert_eq!(
            deferred_mismatch_lines(&known, &carried, &own()),
            [expect(
                "logs_bloom",
                &format!("0x{}", "01".repeat(256)),
                &format!("0x{}", "00".repeat(256)),
                tail
            )]
        );

        let mut carried = own();
        carried.gas_used = 42_000;
        assert_eq!(
            deferred_mismatch_lines(&known, &carried, &own()),
            [expect("gas_used", "42000", "21000", tail)]
        );

        let mut carried = own();
        carried.requests_hash = B256::repeat_byte(0xc3);
        assert_eq!(
            deferred_mismatch_lines(&known, &carried, &own()),
            [expect("requests_hash", &hex32("c3"), &hex32("33"), tail)]
        );
    }

    #[test]
    fn one_line_per_field_and_the_unknown_form() {
        let mut carried = own();
        carried.state_root = B256::repeat_byte(0xa1);
        carried.gas_used = 1;
        let tail = "leader_index=unknown view=unknown";
        assert_eq!(
            deferred_mismatch_lines(&site(ProposalContext::UNKNOWN), &carried, &own()),
            [
                expect(
                    "state_root",
                    &format!("0x{}", "a1".repeat(32)),
                    &format!("0x{}", "11".repeat(32)),
                    tail
                ),
                expect("gas_used", "1", "21000", tail),
            ]
        );
        assert!(
            deferred_mismatch_lines(&site(ProposalContext::UNKNOWN), &own(), &own()).is_empty()
        );
        // A leader index beyond u16 is unknown; the view stays.
        assert_eq!(
            ProposalContext::new(9, 70_000),
            ProposalContext {
                view: Some(9),
                leader_index: None
            }
        );
    }

    #[test]
    fn a_noted_proposal_is_found_by_hash() {
        let hash = B256::repeat_byte(0x5e);
        assert_eq!(proposal_context(&hash), ProposalContext::UNKNOWN);
        note_proposal_context(hash, ProposalContext::new(5, 1));
        note_proposal_context(hash, ProposalContext::new(6, 2));
        assert_eq!(proposal_context(&hash), ProposalContext::new(6, 2));
    }
}
