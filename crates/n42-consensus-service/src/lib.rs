//! n42 consensus service — the Caplin-style "decoupled but in-process" consensus
//! driver. Holds the `ConsensusService` orchestrator (HotStuff-2 ↔ EL/network
//! bridge) plus the port traits it depends on (`ExecutionLayer`,
//! `ConsensusNetwork`, `BlobStorePort`, `ExecutionOutputCache`, the sink ports).
//! The concrete adapters over reth handles / libp2p / state trees live in
//! `n42-node`. This crate carries NO hard reth dependency (no reth-node-builder /
//! reth-evm / reth-payload-* / reth-transaction-pool / reth-execution-types); it
//! uses `evm2` / `reth-ethereum-primitives::Receipt` / `n42-execution` only as
//! execution-domain type deps. See `docs/task-caplin-stage6-clean-extraction.md`.

pub mod blob_port;
pub mod committed_head;
pub mod committed_head_resolver;
pub mod waiting_commits;
pub mod block_journal;
pub mod bootstrap;
pub mod consensus_state;
pub mod deferred_check;
pub mod dir_lock;
pub mod disk_guard;
pub mod el;
pub mod epoch_schedule;
pub mod exec_cache;
pub mod fcu_tags;
pub mod halt;
pub mod handover;
pub mod fetch_backoff;
pub mod first_start;
pub mod journal_bodies;
pub mod mem_stats;
pub mod message_verifier;
pub mod native_header_store;
pub mod given_floor;
pub mod h2_finality;
pub mod ingest;
pub mod net_port;
pub mod observer;
pub mod orchestrator;
pub mod persistence;
pub mod profile1_header;
pub mod profile1_reth_gate;
pub mod range_catchup;
pub mod replay_import;
pub mod sinks;
pub mod stop_lines;
pub mod validator_peers;
pub mod wait_record;
pub mod view_entry;
pub mod void_views;

/// The noted heads are one list of 128 for the process: held by the tests that
/// look at it and by the one that notes more than it keeps.
#[cfg(test)]
static NOTED_HEADS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub use observer::ObserverOrchestrator;
pub use orchestrator::ConsensusService;
pub use replay_import::{
    ReplayExecutionPlan, ReplayImportPlanError, build_replay_execution_plan,
    build_replay_execution_plan_with_profile,
};
pub use validator_peers::expected_validator_peer_ids_with_policy;

/// Deterministic process-crash hook used only by the disposable production
/// qualification matrix. It is inert unless an operator explicitly sets the
/// exact point in `N42_QUALIFICATION_ABORT_AT`.
pub(crate) fn qualification_abort_at(point: &str) {
    if std::env::var("N42_QUALIFICATION_ABORT_AT").ok().as_deref() == Some(point) {
        eprintln!("N42_QUALIFICATION_ABORT_AT={point}: aborting after durable boundary");
        std::process::abort();
    }
}

/// Returns the current wall-clock time in milliseconds since the Unix epoch.
/// Shared utility used by the orchestrator.
pub(crate) fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
