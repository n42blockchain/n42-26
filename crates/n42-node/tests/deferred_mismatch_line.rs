//! The cross-client divergence line (n42-rs P1 draft section 13.2) from
//! the follower's pre-vote deferred check: a proposal whose header carries
//! a state root and a gasUsed that are not this node's result for its
//! parent is refused with `deferred_fields`, and one
//! `N42_DEFERRED_MISMATCH` line per differing field is written, with the
//! proposal's view and leader the consensus side noted for the block.
//!
//! Real: `n42_node::el::DeferredChecker::check` and the header and
//! executed-fields registries it reads. Simulated: the parent (a hash whose
//! result is filed by hand; the carried check runs before any state read).

use alloy_consensus::{EMPTY_ROOT_HASH, Header};
use alloy_primitives::{Address, B256, hex};
use alloy_rpc_types_engine::ExecutionData;
use n42_chainspec::profile1::{Profile1Header, profile1_chain_spec};
use n42_consensus::{ExecutedFields, ProposalContext};
use n42_consensus_service::deferred_check::{CheckId, DeferredCheck};
use n42_node::el::DeferredChecker;
use n42_tx_types::N42TxEnvelope;
use std::{path::PathBuf, sync::Arc};

#[path = "common/mismatch_log.rs"]
mod mismatch_log;

fn genesis() -> serde_json::Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../n42-chainspec/testdata/profile1/V1/genesis_8s.json");
    serde_json::from_slice(&std::fs::read(path).expect("genesis")).expect("json")
}

/// A proposal of block `number` on `parent` carrying `carried`, its header
/// admitted as the follower's proposal path admits it.
fn proposal(
    parent: B256,
    number: u64,
    coinbase: Address,
    carried: &ExecutedFields,
) -> ExecutionData {
    let header = Profile1Header {
        header: Header {
            parent_hash: parent,
            beneficiary: coinbase,
            transactions_root: EMPTY_ROOT_HASH,
            withdrawals_root: Some(EMPTY_ROOT_HASH),
            state_root: carried.state_root,
            receipts_root: carried.receipts_root,
            logs_bloom: carried.logs_bloom,
            gas_used: carried.gas_used,
            requests_hash: Some(carried.requests_hash),
            number,
            gas_limit: 30_000_000,
            timestamp: 1_800_000_000 + number,
            base_fee_per_gas: Some(875_000_000),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: Some(number),
            ommers_hash: B256::ZERO,
            extra_data: n42_chainspec::profile1::profile1_extra(number, &[]),
            ..Default::default()
        },
        mobile_registry_root: B256::ZERO,
    };
    let hash = n42_consensus::remember_gov5_native_header(&header.encode());
    let block = alloy_consensus::Block::<N42TxEnvelope> {
        header: header.header.clone(),
        body: alloy_consensus::BlockBody {
            transactions: Vec::new(),
            ommers: Vec::new(),
            withdrawals: Some(Vec::new().into()),
        },
    };
    ExecutionData::from_block_unchecked(hash, &block)
}

#[test]
fn the_pre_vote_check_writes_one_line_per_differing_field() {
    mismatch_log::install();
    let (spec, _, genesis_header) = profile1_chain_spec(&genesis()).expect("a Profile-1 genesis");
    let checker = DeferredChecker::new(Arc::new(spec), |_| None);

    // This node's result for the parent (block 9).
    let parent = B256::repeat_byte(0x9a);
    let own = ExecutedFields {
        gas_used: 63_000,
        ..ExecutedFields::carried_by(&genesis_header.header)
    };
    n42_consensus::remember_executed_fields(parent, own).expect("filed");

    // The proposal of block 10 carries another state root and gasUsed.
    let carried = ExecutedFields {
        state_root: B256::repeat_byte(0xee),
        gas_used: 64_000,
        ..own
    };
    let coinbase = Address::repeat_byte(0xc0);
    let payload = proposal(parent, 10, coinbase, &carried);
    let hash = payload.block_hash();
    n42_consensus::note_proposal_context(hash, ProposalContext::new(11, 4));

    let verdict = checker.check(&payload);
    assert_eq!(
        verdict.check_id(),
        Some(CheckId::DeferredFields),
        "{verdict:?}"
    );
    assert!(matches!(verdict, DeferredCheck::Refused(_)));

    let head = format!(
        "N42_DEFERRED_MISMATCH number=10 hash={} parent_number=9 parent_hash=0x{}",
        hex::encode_prefixed(hash),
        "9a".repeat(32),
    );
    let tail = format!("coinbase=0x{} leader_index=4 view=11", "c0".repeat(20));
    assert_eq!(
        mismatch_log::lines_for(hash),
        [
            format!(
                "{head} field=state_root carried=0x{} own={} {tail}",
                "ee".repeat(32),
                hex::encode_prefixed(own.state_root),
            ),
            format!("{head} field=gas_used carried=64000 own=63000 {tail}"),
        ]
    );

    // A block nobody noted a proposal for (range sync): unknown, every key kept.
    let unnoted = proposal(parent, 10, Address::repeat_byte(0xc1), &carried);
    assert_eq!(
        checker.check(&unnoted).check_id(),
        Some(CheckId::DeferredFields)
    );
    let lines = mismatch_log::lines_for(unnoted.block_hash());
    assert_eq!(lines.len(), 2);
    assert!(
        lines
            .iter()
            .all(|line| line.ends_with(" leader_index=unknown view=unknown")),
        "{lines:?}"
    );
}
