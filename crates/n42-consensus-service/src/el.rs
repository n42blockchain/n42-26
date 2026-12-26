//! Execution-layer port — a trait boundary over the reth Engine API that the
//! consensus service drives, decoupling consensus from the concrete reth handles
//! (a Caplin-style `ExecutionEngine` seam). The one in-process adapter
//! (`RethExecutionLayer`) lives node-side in `n42-node`; this crate holds only
//! the trait + node-neutral types. Design: `docs/task-caplin-cl-module.md`.

use alloy_primitives::B256;
use alloy_rpc_types_engine::{
    ExecutionData, ForkchoiceState, ForkchoiceUpdated, PayloadAttributes, PayloadId, PayloadStatus,
};
pub use n42_execution::ExecutionPath;

/// Error at the EL boundary. Erases reth's concrete engine error enums
/// (`BeaconOnNewPayloadError` / `BeaconForkChoiceUpdateError` / `PayloadBuilderError`)
/// — every current call site only logs the message and branches on `Ok`/`Err`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ElError(pub String);

/// Node-neutral result of a completed payload build. Carries only alloy/std
/// types so the [`ExecutionLayer`] trait stays free of reth concretes (the
/// in-process adapter converts `N42BuiltPayload` into this). The
/// orchestrator broadcasts + eager-imports from these fields.
#[derive(Debug, Clone)]
pub struct BuiltBlock {
    /// Block hash of the built block.
    pub hash: B256,
    /// Block number.
    pub number: u64,
    /// Block timestamp (seconds).
    pub timestamp: u64,
    /// Number of transactions in the block.
    pub tx_count: usize,
    /// Engine-API execution payload (alloy wire type) for re-import via
    /// `new_payload` and serialization to followers.
    pub execution_data: ExecutionData,
    /// Transaction hashes of the EIP-4844 (blob) transactions in this block,
    /// used to gather + broadcast their sidecars.
    pub blob_tx_hashes: Vec<B256>,
}

/// How to resolve a started build — node-neutral replacement for reth's
/// `PayloadKind` (the adapter maps it). Only the wait-for-pending mode is used
/// today (block until the builder finishes packing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveKind {
    /// Wait for the pending build to finish before resolving.
    WaitForPending,
}

/// The execution-layer seam the consensus orchestrator calls instead of holding
/// reth's `ConsensusEngineHandle` / `PayloadBuilderHandle` directly.
///
/// Methods mirror the exact reth calls made today (file:line in `RethExecutionLayer`),
/// returning the alloy *wire* types (`ForkchoiceUpdated` / `PayloadStatus`) so call
/// sites keep reading `.payload_status.status` / `.status` unchanged.
/// Puts a transaction list together, off the consensus loop. `None` when the
/// list cannot be: nothing is then prepared.
pub type TransactionsAhead = Box<dyn FnOnce() -> Option<Vec<alloy_primitives::Bytes>> + Send>;

/// `N42_BODY_AHEAD=1` (perf, default off): a leader names a built block's
/// transactions to the followers while the block waits for its proposal, and
/// they prepare them. Only with frame-reference blocks, one block ahead.
pub fn body_ahead_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("N42_BODY_AHEAD").is_ok_and(|v| v == "1")
            && n42_tx_types::frame_ref_blocks_enabled()
            && crate::orchestrator::build_ahead_depth() == 1
    })
}

#[async_trait::async_trait]
pub trait ExecutionLayer: Send + Sync + 'static {
    /// Engine-API `newPayload` — insert/validate a block in the EL.
    async fn new_payload(&self, payload: ExecutionData) -> Result<PayloadStatus, ElError>;

    /// Makes a block this node built, about to be proposed, available to its
    /// child's build before the block's validation runs. Nothing by default;
    /// `payload` is left as it was.
    fn publish_own_block(&self, _payload: &mut ExecutionData) {}

    /// The proposal of the own block `hash` was granted: this layer may start
    /// committing the state it already derived for the block, ahead of the
    /// block's insert. A hint that returns at once; the insert that follows
    /// answers as without it. Nothing by default.
    fn commit_own_block(&self, _hash: alloy_primitives::B256) {}

    /// The proposal of the own block `hash` was refused: what this layer made
    /// ahead for its commit can go. Nothing by default.
    fn own_block_not_proposed(&self, _hash: alloy_primitives::B256) {}

    /// Prepares the transactions the coming block is said to hold, in place
    /// of any list held before. A hint: it changes no answer of this layer.
    /// Nothing by default.
    fn prepare_transactions_ahead(&self, _list: TransactionsAhead) {}

    /// Drops the list held by [`Self::prepare_transactions_ahead`].
    fn drop_transactions_ahead(&self) {}

    /// Classified Engine-API `newPayload` call.
    ///
    /// The raw method remains the implementation seam for adapters and test
    /// doubles. Production callers should use this method so historical
    /// sequential replay is never aggregated with live EVM latency. PEVM
    /// historical replay is intentionally rejected: it is an independent,
    /// read-only replay workload and must not mutate the canonical engine tree.
    async fn new_payload_for(
        &self,
        path: ExecutionPath,
        payload: ExecutionData,
    ) -> Result<PayloadStatus, ElError> {
        if !path.uses_current_engine_api() {
            return Err(ElError(format!(
                "execution path {} is not implemented by the canonical Engine API adapter",
                path.label()
            )));
        }

        let started = std::time::Instant::now();
        let result = self.new_payload(payload).await;
        let outcome = if result.is_ok() { "ok" } else { "error" };
        metrics::histogram!(
            "n42_evm_path_duration_ms",
            "path" => path.label(),
            "phase" => "new_payload",
        )
        .record(started.elapsed().as_secs_f64() * 1_000.0);
        metrics::counter!(
            "n42_evm_path_calls_total",
            "path" => path.label(),
            "phase" => "new_payload",
            "outcome" => outcome,
        )
        .increment(1);
        result
    }

    /// Engine-API `forkchoiceUpdated` WITHOUT attributes (finalize / import path).
    async fn fork_choice_updated(
        &self,
        state: ForkchoiceState,
    ) -> Result<ForkchoiceUpdated, ElError>;

    /// Classified canonical-head update paired with [`Self::new_payload_for`].
    async fn fork_choice_updated_for(
        &self,
        path: ExecutionPath,
        state: ForkchoiceState,
    ) -> Result<ForkchoiceUpdated, ElError> {
        if !path.uses_current_engine_api() || !path.may_write_canonical_state() {
            return Err(ElError(format!(
                "execution path {} may not update canonical fork choice",
                path.label()
            )));
        }

        let started = std::time::Instant::now();
        let result = self.fork_choice_updated(state).await;
        let outcome = if result.is_ok() { "ok" } else { "error" };
        metrics::histogram!(
            "n42_evm_path_duration_ms",
            "path" => path.label(),
            "phase" => "forkchoice_updated",
        )
        .record(started.elapsed().as_secs_f64() * 1_000.0);
        metrics::counter!(
            "n42_evm_path_calls_total",
            "path" => path.label(),
            "phase" => "forkchoice_updated",
            "outcome" => outcome,
        )
        .increment(1);
        result
    }

    /// `forkchoiceUpdated` WITH attributes — starts a payload build; the caller
    /// reads `.payload_id`. Kept separate from the attribute-less FCU so the
    /// finalize path can later move off the consensus hot path.
    async fn fork_choice_updated_with_attrs(
        &self,
        state: ForkchoiceState,
        attrs: PayloadAttributes,
    ) -> Result<ForkchoiceUpdated, ElError>;

    /// Classified FCU with payload attributes, used to start a live payload build.
    async fn fork_choice_updated_with_attrs_for(
        &self,
        path: ExecutionPath,
        state: ForkchoiceState,
        attrs: PayloadAttributes,
    ) -> Result<ForkchoiceUpdated, ElError> {
        if !path.may_start_payload_build() {
            return Err(ElError(format!(
                "execution path {} may not start a canonical payload build",
                path.label()
            )));
        }

        let started = std::time::Instant::now();
        let result = self.fork_choice_updated_with_attrs(state, attrs).await;
        let outcome = if result.is_ok() { "ok" } else { "error" };
        metrics::histogram!(
            "n42_evm_path_duration_ms",
            "path" => path.label(),
            "phase" => "forkchoice_updated_with_attrs",
        )
        .record(started.elapsed().as_secs_f64() * 1_000.0);
        metrics::counter!(
            "n42_evm_path_calls_total",
            "path" => path.label(),
            "phase" => "forkchoice_updated_with_attrs",
            "outcome" => outcome,
        )
        .increment(1);
        result
    }

    /// Resolve a started build to its payload (blocks until the pending build
    /// completes). `None` ⇒ no such job. Returns a node-neutral [`BuiltBlock`]
    /// so this trait carries no reth types — the in-process adapter converts
    /// `N42BuiltPayload`.
    async fn resolve_payload(
        &self,
        id: PayloadId,
        kind: ResolveKind,
    ) -> Option<Result<BuiltBlock, ElError>>;

    /// Build a child of `parent`, an own block this node has sealed but the
    /// engine may not have yet, from the block's execution output
    /// (`N42_BUILD_ON_OUTPUT=1`). `None` ⇒ this layer cannot; the child is
    /// then built through a forkchoice update once the engine has the block.
    async fn build_on_sealed(
        &self,
        _parent: B256,
        _attributes: PayloadAttributes,
    ) -> Option<Result<BuiltBlock, ElError>> {
        None
    }

    /// Profile 1 (design 3.4): the deferred proposal check of `payload`
    /// against its parent's post-state, without executing it: the header's
    /// carried fields are this node's result for the parent, and every
    /// transaction is includable ([`crate::deferred_check`]).
    /// [`DeferredCheck::Unsupported`](crate::deferred_check::DeferredCheck)
    /// by default: the vote then waits for the import.
    async fn deferred_check(
        &self,
        _payload: &ExecutionData,
    ) -> crate::deferred_check::DeferredCheck {
        crate::deferred_check::DeferredCheck::Unsupported
    }

    /// Whether [`Self::deferred_check`] runs the check (never answers
    /// `Unsupported`). On Profile 1 the Round-1 vote then waits for the
    /// check's verdict instead of being released by the import.
    fn runs_deferred_check(&self) -> bool {
        false
    }

    /// Range catch-up (Stage 2 of `docs/devlog-195`): verifies transaction
    /// senders into the caches this layer's payload conversion reads, ahead
    /// of the blocks' `new_payload`. `None` by default: the engine then
    /// recovers every sender itself.
    fn sender_warmup(&self) -> Option<std::sync::Arc<n42_execution::SenderWarmup>> {
        None
    }

    /// RB-1 (perf/n42-26-e1, bench only): the header of `hash` as the E=1
    /// owner holds it, once it does, with the hash recomputed from the header
    /// here (never taken from the answer). `Ok(None)` when the owner does not
    /// hold it within the layer's wait. Only a delegated layer answers.
    async fn owner_header(&self, _hash: B256) -> Result<Option<OwnerHeader>, ElError> {
        Err(ElError("this execution layer has no owner to ask".into()))
    }
}

/// What a delegated key learns about a block from the E=1 owner's header
/// ([`ExecutionLayer::owner_header`]): the header hashed to the asked hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnerHeader {
    /// The header's parent hash.
    pub parent_hash: B256,
    /// The header's block number.
    pub number: u64,
    /// The header's timestamp (seconds).
    pub timestamp: u64,
}
