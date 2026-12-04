//! reth's devp2p network on a Profile-1 chain: started, but never connected.
//!
//! A Profile-1 header is 24 RLP elements and its block hash is the keccak of
//! that encoding; the eth wire carries reth's header, which lacks
//! `mobileRegistryRoot`, and reth seals a downloaded header under its own
//! (Ethereum) hash. A block that reaches reth over devp2p (the engine's
//! download after a `forkchoiceUpdated` to an unknown head, pipeline /
//! backfill sync) therefore never binds to a Profile-1 hash, and the header
//! gate refuses it as a layout error: reth caches it as invalid and
//! penalises the peer. Profile-1 blocks travel over N42's own network, so on
//! such a chain this builder starts reth's network with no discovery, no boot
//! nodes, no inbound or outbound peers and only trusted peers (of which there
//! are none) admitted, whatever the command line asks for, and with an `eth`
//! handshake that refuses every peer: a trusted peer added at runtime
//! (`admin_addTrustedPeer`) is dialed and admitted beyond the slot limits,
//! but no `eth` session ever starts, so no peer can serve a block. Download
//! and backfill requests then find no peer and stay pending; nothing is
//! fetched, refused or cached.
//!
//! On any other chain the network is reth's Ethereum network unchanged.

use reth_chainspec::{EthChainSpec, ForkFilter, Hardforks};
use reth_eth_wire::{
    DisconnectReason, UnifiedStatus,
    errors::{EthStreamError, P2PStreamError},
    handshake::{EthRlpxHandshake, UnauthEth},
};
use reth_network::{
    NetworkConfigBuilder, NetworkHandle, NetworkManager, NetworkPrimitives, PeersConfig,
    PeersInfo as _, primitives::BasicNetworkPrimitives,
};
use reth_network_peers::TrustedPeer;
use reth_node_api::{NodeTypes, PrimitivesTy, TxTy};
use reth_node_builder::{
    BuilderContext, components::NetworkBuilder as ComponentsNetworkBuilder, node::FullNodeTypes,
};
use reth_transaction_pool::{PoolPooledTx, PoolTransaction, TransactionPool};
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};
use tracing::{info, warn};

/// reth's Ethereum network builder, isolated on a Profile-1 chain.
#[derive(Debug, Default, Clone, Copy)]
pub struct N42NetworkBuilder;

/// The `eth` handshake of a Profile-1 node's devp2p network: every peer is
/// disconnected as useless before any `eth` message, so no session (and no
/// block or header request) ever reaches one.
#[derive(Debug, Default, Clone, Copy)]
pub struct RefuseEveryPeer;

impl EthRlpxHandshake for RefuseEveryPeer {
    fn handshake<'a>(
        &'a self,
        unauth: &'a mut dyn UnauthEth,
        _status: UnifiedStatus,
        _fork_filter: ForkFilter,
        _timeout_limit: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<UnifiedStatus, EthStreamError>> + 'a + Send>> {
        Box::pin(async move {
            let _ = unauth.disconnect(DisconnectReason::UselessPeer).await;
            Err(P2PStreamError::Disconnected(DisconnectReason::UselessPeer).into())
        })
    }
}

/// `builder` with every way to a devp2p peer closed: discovery (discv4,
/// discv5, DNS) and NAT off, no boot nodes, zero inbound and outbound slots,
/// trusted peers only with an empty trusted set, and the [`RefuseEveryPeer`]
/// handshake. reth admits a trusted peer beyond the slot limits, and the
/// admin API can add one at runtime, so the handshake is what guarantees
/// that no session starts.
pub fn isolate_profile1_network<N: NetworkPrimitives>(
    builder: NetworkConfigBuilder<N>,
) -> NetworkConfigBuilder<N> {
    builder
        .disable_discovery()
        .disable_nat()
        .boot_nodes(std::iter::empty::<TrustedPeer>())
        .peer_config(
            PeersConfig::default()
                .with_max_inbound(0)
                .with_max_outbound(0)
                .with_trusted_nodes(Vec::new())
                .with_trusted_nodes_only(true),
        )
        .eth_rlpx_handshake(Arc::new(RefuseEveryPeer))
}

impl<Node, Pool> ComponentsNetworkBuilder<Node, Pool> for N42NetworkBuilder
where
    Node: FullNodeTypes<Types: NodeTypes<ChainSpec: Hardforks + EthChainSpec>>,
    Pool: TransactionPool<Transaction: PoolTransaction<Consensus = TxTy<Node::Types>>>
        + Unpin
        + 'static,
{
    type Network =
        NetworkHandle<BasicNetworkPrimitives<PrimitivesTy<Node::Types>, PoolPooledTx<Pool>>>;

    async fn build_network(
        self,
        ctx: &BuilderContext<Node>,
        pool: Pool,
    ) -> eyre::Result<Self::Network> {
        let mut builder = ctx.network_config_builder()?;
        if n42_chainspec::profile1::genesis_declares_profile(ctx.chain_spec().genesis()) {
            let network = &ctx.config().network;
            if !network.discovery.disable_discovery
                || !network.trusted_peers.is_empty()
                || network
                    .bootnodes
                    .as_ref()
                    .is_some_and(|nodes| !nodes.is_empty())
                || network.max_inbound_peers != Some(0)
                || network.max_outbound_peers != Some(0)
            {
                warn!(
                    target: "n42::profile1",
                    "Profile 1: reth's devp2p network carries no Profile-1 block; discovery, boot nodes and every peer are turned off whatever the command line asks for"
                );
            }
            builder = isolate_profile1_network(builder);
        }
        let network = NetworkManager::builder(ctx.build_network_config(builder)).await?;
        let handle = ctx.start_network(network, pool);
        info!(target: "reth::cli", enode = %handle.local_node_record(), "P2P networking initialized");
        Ok(handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_network::EthNetworkPrimitives;

    /// Every way to a peer is closed, from a builder with reth's defaults
    /// (discv4 and DNS discovery on, boot nodes, peer slots).
    #[test]
    fn a_profile1_network_has_no_discovery_and_no_peers() {
        let spec = reth_chainspec::MAINNET.clone();
        let builder = || {
            NetworkConfigBuilder::<EthNetworkPrimitives>::with_rng_secret_key(
                reth_tasks::Runtime::test(),
            )
            .boot_nodes(reth_network_peers::mainnet_nodes())
            .peer_config(
                PeersConfig::default()
                    .with_trusted_nodes(vec![reth_network_peers::mainnet_nodes()[0].into()]),
            )
        };
        let open = builder().build(reth_storage_api::noop::NoopProvider::eth(spec.clone()));
        assert!(open.discovery_v4_config.is_some() && open.dns_discovery_config.is_some());
        assert!(!open.boot_nodes.is_empty());
        assert!(!open.peers_config.trusted_nodes.is_empty());

        let config = isolate_profile1_network(builder())
            .build(reth_storage_api::noop::NoopProvider::eth(spec));
        assert!(config.discovery_v4_config.is_none());
        assert!(config.discovery_v5_config.is_none());
        assert!(config.dns_discovery_config.is_none());
        assert!(config.nat.is_none());
        assert!(config.boot_nodes.is_empty());
        let peers = &config.peers_config;
        assert_eq!(peers.connection_info.max_inbound, 0);
        assert_eq!(peers.connection_info.max_outbound, 0);
        assert!(peers.trusted_nodes.is_empty());
        assert!(peers.trusted_nodes_only);
        assert!(peers.basic_nodes.is_empty());
        assert_eq!(format!("{:?}", config.handshake), "RefuseEveryPeer");
    }
}
