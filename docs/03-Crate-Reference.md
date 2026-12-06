# Crate Reference

组件对应的产品路线见 [总体结构、三条路线与性能基线](04-Product-Lines-and-Performance.md)。

## Crate matrix

| Crate | Role | Key exports / entrypoints | Depends on | Production status |
|---|---|---|---|---|
| `n42-primitives` | shared domain types | BLS keys, signatures, consensus messages | foundational | ✅ Active |
| `n42-chainspec` | configuration and genesis | `ConsensusConfig`, dev/test specs | primitives | ✅ Active |
| `n42-consensus` | deterministic consensus engine | `ConsensusEngine`, `EpochManager`, `ValidatorSet` | primitives, chainspec | ✅ Active |
| `n42-execution` | execution helper layer | `execute_block_full`, witness/state diff | reth stack | ✅ Active |
| `n42-network` | validator and mobile network plumbing | `NetworkService`, `StarHub`, `ShardedStarHub` | primitives, libp2p, quinn | ✅ Active |
| `n42-mobile` | phone-side protocol and verification | packets, receipts, attestation builder | primitives | ✅ Active |
| `n42-mobile-ffi` | mobile SDK bindings | C/JNI exported functions | mobile, chainspec | ✅ Active |
| `n42-node` | orchestration and product assembly | `ConsensusOrchestrator`, RPC, persistence | consensus, network, mobile, JMT, ZK | ✅ Active |
| `n42-parallel-evm` | parallel execution engine | `parallel_execute` | revm | **❌ Parked** (REVM-only, excluded from the workspace since the evm2 migration) |
| `n42-jmt` | merkle tree and proof serving | `ShardedJmt`, proofs, snapshots | jmt, blake3 | **❌ Not wired** |
| `n42-zkproof` | proof scheduling and storage | `ProofScheduler`, `ProofStore` | SP1/mock backend | ✅ Active (conditional) |

## Module hotspots by crate

### `n42-node`

- orchestration: `orchestrator/*`
- mobile path: `mobile_bridge.rs`, `mobile_reward.rs`, `mobile_packet.rs`
- control plane: `rpc.rs`, `consensus_state.rs`, `persistence.rs`
- assembly: `node.rs`, `components.rs`, `payload.rs`, `pool.rs`

### `n42-network`

- P2P runtime: `service.rs`, `transport.rs`
- direct paths: `consensus_direct.rs`, `block_direct.rs`, `tx_forward.rs`
- mobile ingress: `mobile/star_hub.rs`, `mobile/sharded_hub.rs`

### `n42-consensus`

- protocol stages: `protocol/*`
- validator lifecycle: `validator/*`
- reth bridge: `adapter.rs`

### `n42-mobile`

- packets and wire format: `packet.rs`, `wire.rs`
- receipts: `receipt.rs`
- verifier runtime: `verifier.rs`, `verification.rs`
- aggregate signatures: `attestation.rs`
- cache sync: `code_cache.rs`

### `n42-jmt`

- tree core: `tree.rs`, `store.rs`
- key derivation: `keys.rs`
- proof creation: `proof.rs`
- horizontal scaling: `sharded.rs`
- persistence: `snapshot.rs`

### `n42-zkproof`

- scheduler: `scheduler.rs`
- proving backend: `prover.rs`, `sp1_prover.rs`
- persistence: `store.rs`
- error boundary: `error.rs`

## Entry binaries

| Binary | Operational role |
|---|---|
| `n42-node` | primary node bootstrap and runtime host |
| `n42-mobile-sim` | simulated phone swarm for mobile verification load |
| `n42-stress` | transaction injection and stress benchmarking |
| `n42-evm-bench` | execution benchmarking / profiling (REVM-only; parked, excluded from the workspace) |

## Cross-cutting state surfaces

| State surface | Producers | Consumers |
|---|---|---|
| `SharedConsensusState` | orchestrator, mobile bridge, JMT, ZK | RPC, bridge, startup/recovery |
| `ConsensusSnapshot` | orchestrator persistence | startup bootstrap |
| `AttestationStore` | mobile bridge | reward manager, later queries |
| `VerificationTask` | committed-block notifier | RPC subscription, mobile bridge |

## JSON-RPC block tags (Profile 1)

- `latest` is the committed head N (`crates/n42-node/src/committed_rpc.rs`); before the startup decision, latest-class requests return -32002 (retryable).
- `safe` and `finalized` are answered at most N−1, except at genesis and at a CP1 pivot P while N = P, where all three tags are P.
- After a CP1 (bundle) start, blocks, receipts and logs at or below P return -32010 (`n42_lowestAvailableBlock`); headers and state at P are served.
- Known limit: while N = P, `eth_feeHistory` and the gas price oracle read P's placeholder body (no transactions), so reward percentiles at P are zero.

See [devlog-246](devlog-246-rpc-tags-cold-start-20261205.md) and [devlog-247](devlog-247-rpc-latest-committed-20261205.md).

## Recommended deep dives

- [`Docs/modules/foundations.md`](Docs/modules/foundations.md)
- [`Docs/modules/n42-node.md`](Docs/modules/n42-node.md)
- [`Docs/modules/n42-network.md`](Docs/modules/n42-network.md)
- [`Docs/modules/n42-consensus.md`](Docs/modules/n42-consensus.md)
- [`Docs/modules/n42-mobile-and-ffi.md`](Docs/modules/n42-mobile-and-ffi.md)
- [`Docs/modules/data-exec-zk.md`](Docs/modules/data-exec-zk.md)
- [`Docs/modules/binaries-and-tests.md`](Docs/modules/binaries-and-tests.md)
