use crate::components::{N42ConsensusBuilder, N42ExecutorBuilder};
use crate::consensus_state::SharedConsensusState;
use crate::engine_types::N42EngineTypes;
use crate::engine_validator::N42EngineValidatorBuilder;
use crate::native_rpc::N42EthApiBuilder;
use crate::p1_network::N42NetworkBuilder;
use crate::payload::N42PayloadBuilder;
use crate::pool::N42PoolBuilder;
use crate::qmdb_state_root::{Gov5QmdbStateRootStore, N42EngineTreeValidatorBuilder};
use crate::committed_rpc::{CommittedLatestLayer, CommittedPinLayer, CommittedTip};
use crate::cp1_rpc::{Cp1SnapshotLayer, SnapshotBounds, SnapshotHashes};
use crate::rpc_batch::{ConcurrentBatchLayer, N42RpcMiddleware};
use crate::rpc_compat::Gov5RpcCompatLayer;
use n42_consensus::{N42HeaderProfile, ValidatorSetResolver};
use n42_tx_types::{N42Primitives, N42TxEnvelope};
use reth_chainspec::{ChainSpec, EthChainSpec, EthereumHardforks, Hardforks};
use reth_evm::{ConfigureEvm, NextBlockEnvAttributes};
use reth_node_api::{FullNodeComponents, NodeAddOns};
use reth_node_builder::{
    Node, NodeAdapter, PayloadBuilderConfig,
    components::{BasicPayloadServiceBuilder, ComponentsBuilder},
    node::{FullNodeTypes, NodeTypes},
    rpc::{
        BasicEngineApiBuilder, EngineApiBuilder, EngineValidatorAddOn, EngineValidatorBuilder,
        EthApiBuilder, Identity, PayloadValidatorBuilder, RethRpcAddOns, RethRpcMiddleware,
        RpcAddOns, RpcHandle, RpcHooks,
    },
};
use reth_provider::EthStorage;
use reth_rpc::TestingApi;
use reth_rpc_api::servers::TestingApiServer;
use reth_rpc_builder::RethRpcModule;
use reth_rpc_eth_api::helpers::config::{EthConfigApiServer, EthConfigHandler};
use reth_rpc_eth_types::{EthApiError, error::FromEvmError};
use std::sync::Arc;

/// N42 node type configuration.
///
/// Holds shared consensus state injected into the PayloadBuilder and available
/// to the `on_node_started` hook for the Orchestrator.
#[derive(Clone)]
pub struct N42Node {
    pub consensus_state: Arc<SharedConsensusState>,
    pub validator_set_resolver: Option<ValidatorSetResolver>,
    pub header_profile: N42HeaderProfile,
    pub qmdb_state_root_store: Option<Arc<Gov5QmdbStateRootStore>>,
    /// Accept proposers' state roots without a local QMDB forest.
    pub trusted_state_root: bool,
    /// How the calls of one JSON-RPC batch are scheduled.
    pub rpc_batches: ConcurrentBatchLayer,
    /// CP1 section 7: the JSON-RPC history bounds. The node binary always
    /// sets them ([`SnapshotBounds::genesis`] on a genesis-synced node);
    /// `None` (library tests) answers with a zero hash.
    pub cp1_snapshot: Option<SnapshotBounds>,
    /// CP1 section 7: the hashes below the first body, gated by number.
    pub cp1_hashes: SnapshotHashes,
    /// JSON-RPC `latest` = the consensus-committed head
    /// ([`crate::committed_rpc`]); detached: reth's head.
    pub committed_tip: CommittedTip,
}

impl std::fmt::Debug for N42Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("N42Node")
            .field(
                "has_validator_set_resolver",
                &self.validator_set_resolver.is_some(),
            )
            .field("header_profile", &self.header_profile)
            .field(
                "has_qmdb_state_root_store",
                &self.qmdb_state_root_store.is_some(),
            )
            .field("trusted_state_root", &self.trusted_state_root)
            .field("rpc_batches", &self.rpc_batches)
            .field("cp1_snapshot", &self.cp1_snapshot)
            .field("committed_tip", &self.committed_tip)
            .finish()
    }
}

impl N42Node {
    pub fn new(consensus_state: Arc<SharedConsensusState>) -> Self {
        Self {
            consensus_state,
            validator_set_resolver: None,
            header_profile: N42HeaderProfile::Ethereum,
            qmdb_state_root_store: None,
            trusted_state_root: false,
            rpc_batches: ConcurrentBatchLayer::default(),
            cp1_snapshot: None,
            cp1_hashes: SnapshotHashes::default(),
            committed_tip: CommittedTip::default(),
        }
    }

    /// Resolve JSON-RPC `latest` to the committed head `tip` follows.
    pub fn with_committed_tip(mut self, tip: CommittedTip) -> Self {
        self.committed_tip = tip;
        self
    }

    /// Gate JSON-RPC history below a CP1 snapshot (section 7).
    pub const fn with_cp1_snapshot(mut self, bounds: SnapshotBounds) -> Self {
        self.cp1_snapshot = Some(bounds);
        self
    }

    /// Gate JSON-RPC requests naming a hash below a CP1 snapshot's first
    /// body; the node fills `hashes` from its provider before serving.
    pub fn with_cp1_hashes(mut self, hashes: SnapshotHashes) -> Self {
        self.cp1_hashes = hashes;
        self
    }

    /// Schedule a JSON-RPC batch's calls as the layer says (`N42_RPC_BATCH_CONCURRENCY`).
    pub const fn with_rpc_batches(mut self, rpc_batches: ConcurrentBatchLayer) -> Self {
        self.rpc_batches = rpc_batches;
        self
    }

    pub fn with_validator_set_resolver(
        mut self,
        validator_set_resolver: ValidatorSetResolver,
    ) -> Self {
        self.validator_set_resolver = Some(validator_set_resolver);
        self
    }

    pub const fn with_header_profile(mut self, header_profile: N42HeaderProfile) -> Self {
        self.header_profile = header_profile;
        self
    }

    /// Install an authenticated, bounded QMDB execution base. Startup wiring must keep this
    /// observer-only until continuous cross-client execution gates pass.
    pub fn with_gov5_qmdb_state_root_store(mut self, store: Arc<Gov5QmdbStateRootStore>) -> Self {
        self.qmdb_state_root_store = Some(store);
        self
    }

    /// Take proposers' state roots on trust (no local QMDB forest).
    pub fn with_gov5_trusted_state_root(mut self) -> Self {
        self.trusted_state_root = true;
        self
    }
}

impl NodeTypes for N42Node {
    type Primitives = N42Primitives;
    type ChainSpec = ChainSpec;
    type Storage = EthStorage<N42TxEnvelope>;
    type Payload = N42EngineTypes;
}

/// RPC add-ons over [`N42Primitives`].
///
/// reth's `EthereumAddOns` is bound to Ethereum's primitives. This is the same
/// wrapper around [`RpcAddOns`] for N42's, without the Ethereum-only extra
/// modules (flashbots block validation, `eth_config`, the testing builder and
/// the Engine SSZ proxy), which this node never enabled.
#[derive(Debug)]
pub struct N42AddOns<
    N: FullNodeComponents,
    EthB: EthApiBuilder<N>,
    PVB,
    EB = BasicEngineApiBuilder<PVB>,
    EVB = reth_node_builder::rpc::BasicEngineValidatorBuilder<PVB>,
    RpcMiddleware = Identity,
> {
    inner: RpcAddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>,
}

impl<N, EthB, PVB, EB, EVB, RpcMiddleware> N42AddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>
where
    N: FullNodeComponents,
    EthB: EthApiBuilder<N>,
{
    /// Creates the add-ons from the inner `RpcAddOns`.
    pub const fn new(inner: RpcAddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>) -> Self {
        Self { inner }
    }
}

impl<N, EthB, PVB, EB, EVB, RpcMiddleware> NodeAddOns<N>
    for N42AddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>
where
    N: FullNodeComponents<
            Types: NodeTypes<
                ChainSpec: EthChainSpec + Hardforks + EthereumHardforks,
                Primitives = N42Primitives,
                Payload: reth_engine_primitives::EngineTypes<
                    ExecutionData = alloy_rpc_types_engine::ExecutionData,
                >,
            >,
            Evm: ConfigureEvm<NextBlockEnvCtx = NextBlockEnvAttributes>,
        >,
    EthB: EthApiBuilder<N>,
    PVB: PayloadValidatorBuilder<N>,
    EB: EngineApiBuilder<N>,
    EVB: EngineValidatorBuilder<N>,
    EthApiError: FromEvmError<N::Evm>,
    RpcMiddleware: RethRpcMiddleware,
{
    type Handle = RpcHandle<N, EthB::EthApi>;

    async fn launch_add_ons(
        self,
        ctx: reth_node_api::AddOnsContext<'_, N>,
    ) -> eyre::Result<Self::Handle> {
        let chain = &ctx.config.chain;
        if n42_chainspec::native::is_n42_native(chain.genesis()) {
            return self.inner.launch_add_ons(ctx).await;
        }
        // An Ethereum chain also has `eth_config` and, where the operator names
        // the module, `testing_*`, as reth's Ethereum node does.
        let eth_config =
            EthConfigHandler::new(ctx.node.provider().clone(), ctx.node.evm_config().clone());
        let gas_limit = ctx.config.builder.gas_limit_for(chain.chain());
        let engine = ctx.beacon_engine_handle.clone();
        self.inner
            .launch_add_ons_with(ctx, move |container| {
                let testing = TestingApi::new(
                    container.registry.eth_api().clone(),
                    container.registry.evm_config().clone(),
                    gas_limit,
                    engine,
                );
                let modules = container.modules;
                modules.merge_if_module_configured(RethRpcModule::Eth, eth_config.into_rpc())?;
                modules.merge_if_module_configured(RethRpcModule::Testing, testing.into_rpc())?;
                Ok(())
            })
            .await
    }
}

impl<N, EthB, PVB, EB, EVB, RpcMiddleware> RethRpcAddOns<N>
    for N42AddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>
where
    N: FullNodeComponents<
            Types: NodeTypes<
                ChainSpec: EthChainSpec + Hardforks + EthereumHardforks,
                Primitives = N42Primitives,
                Payload: reth_engine_primitives::EngineTypes<
                    ExecutionData = alloy_rpc_types_engine::ExecutionData,
                >,
            >,
            Evm: ConfigureEvm<NextBlockEnvCtx = NextBlockEnvAttributes>,
        >,
    EthB: EthApiBuilder<N>,
    PVB: PayloadValidatorBuilder<N>,
    EB: EngineApiBuilder<N>,
    EVB: EngineValidatorBuilder<N>,
    EthApiError: FromEvmError<N::Evm>,
    RpcMiddleware: RethRpcMiddleware,
{
    type EthApi = EthB::EthApi;

    fn hooks_mut(&mut self) -> &mut RpcHooks<N, Self::EthApi> {
        self.inner.hooks_mut()
    }
}

impl<N, EthB, PVB, EB, EVB, RpcMiddleware> EngineValidatorAddOn<N>
    for N42AddOns<N, EthB, PVB, EB, EVB, RpcMiddleware>
where
    N: FullNodeComponents,
    EthB: EthApiBuilder<N>,
    PVB: Send,
    EB: EngineApiBuilder<N>,
    EVB: EngineValidatorBuilder<N>,
    RpcMiddleware: Send,
{
    type ValidatorBuilder = EVB;

    fn engine_validator_builder(&self) -> Self::ValidatorBuilder {
        self.inner.engine_validator_builder()
    }
}

impl<N> Node<N> for N42Node
where
    N: FullNodeTypes<Types = Self>,
{
    type ComponentsBuilder = ComponentsBuilder<
        N,
        N42PoolBuilder,
        BasicPayloadServiceBuilder<N42PayloadBuilder>,
        N42NetworkBuilder,
        N42ExecutorBuilder,
        N42ConsensusBuilder,
    >;

    type AddOns = N42AddOns<
        NodeAdapter<N>,
        N42EthApiBuilder,
        N42EngineValidatorBuilder,
        BasicEngineApiBuilder<N42EngineValidatorBuilder>,
        N42EngineTreeValidatorBuilder,
        N42RpcMiddleware,
    >;

    fn components_builder(&self) -> Self::ComponentsBuilder {
        ComponentsBuilder::default()
            .node_types::<N>()
            .pool(N42PoolBuilder::default())
            .executor(N42ExecutorBuilder::default())
            .payload(
                BasicPayloadServiceBuilder::new(
                    N42PayloadBuilder::new(self.consensus_state.clone())
                        .with_eof_guard(self.header_profile == N42HeaderProfile::Gov5H2),
                )
                // reth copies every account the parent block changed into a
                // read cache for the next build, on the payload service's
                // own task and again per job. On a full block of transfers
                // that delays the job by tens of milliseconds and the next
                // block touches other accounts. `N42_PAYLOAD_PRECACHE=0`
                // turns it off.
                .with_pre_cache_state(
                    !std::env::var("N42_PAYLOAD_PRECACHE").is_ok_and(|v| v == "0"),
                ),
            )
            // reth's Ethereum network; isolated on a Profile-1 chain.
            .network(N42NetworkBuilder)
            .consensus({
                let mut builder =
                    N42ConsensusBuilder::new(Some(self.consensus_state.validator_set.clone()));
                if let Some(resolver) = self.validator_set_resolver.clone() {
                    builder = builder.with_validator_set_resolver(resolver);
                }
                builder.with_header_profile(self.header_profile)
            })
    }

    fn add_ons(&self) -> Self::AddOns {
        let validator = N42EngineValidatorBuilder::new(self.header_profile);
        let rpc_middleware = N42RpcMiddleware {
            compat: Gov5RpcCompatLayer::new(self.header_profile == N42HeaderProfile::Gov5H2),
            batches: self.rpc_batches,
            committed_pin: CommittedPinLayer::new(self.committed_tip.clone()),
            committed: CommittedLatestLayer::new(self.committed_tip.clone()),
            cp1: Cp1SnapshotLayer::new(
                self.cp1_snapshot
                    .unwrap_or(SnapshotBounds::genesis(alloy_primitives::B256::ZERO)),
            )
            .with_hashes(self.cp1_hashes.clone()),
        };
        N42AddOns::new(RpcAddOns::new(
            N42EthApiBuilder,
            validator,
            BasicEngineApiBuilder::default(),
            N42EngineTreeValidatorBuilder::new(validator, self.qmdb_state_root_store.clone())
                .with_trusted_state_root(self.trusted_state_root)
                .with_eof_guard(self.header_profile == N42HeaderProfile::Gov5H2),
            rpc_middleware,
            Identity::new(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use n42_consensus::ValidatorSet;

    fn make_node() -> N42Node {
        let state = Arc::new(SharedConsensusState::new(ValidatorSet::new(&[], 0)));
        N42Node::new(state)
    }

    #[test]
    fn test_n42_node_with_state() {
        let _ = make_node();
    }

    #[test]
    fn test_n42_node_clone() {
        let _ = make_node().clone();
    }

    #[test]
    fn test_n42_node_debug() {
        assert!(format!("{:?}", make_node()).contains("N42Node"));
    }
}
