# System Architecture

产品路线与协议边界见 [总体结构、三条路线与性能基线](04-Product-Lines-and-Performance.md)；下文记录现有组件架构。

## Executive summary

N42 is a high-performance blockchain node that combines:

- HotStuff-2 style BFT consensus
- reth-backed EVM execution
- a libp2p-based validator network
- a QUIC-based mobile verifier side channel
- a default QMDB-style binary twig state-proof backend
- optional asynchronous ZK proof generation

The system is intentionally split into an on-critical-path validator plane and an off-critical-path verification plane.

## Runtime composition

```mermaid
flowchart LR
    CLI["bin/n42-node main()"]
    CLI --> BOOT["Bootstrap and config"]
    BOOT --> RETH["reth node components"]
    BOOT --> CONS["ConsensusEngine"]
    BOOT --> NET["NetworkService"]
    BOOT --> ORCH["ConsensusOrchestrator"]
    BOOT --> HUB["ShardedStarHub"]
    BOOT --> MBR["MobileVerificationBridge"]
    BOOT --> RPC["JSON-RPC server"]
    BOOT -->|"default: N42_TWIG"| TREE["QMDB-style ShardedTwig"]
    BOOT -->|"N42_ZK_PROOF=1"| ZK["ProofScheduler"]
    BOOT --> REWARD["MobileRewardManager"]
    BOOT --> STAKE["StakingManager"]
    BOOT --> ADMIN["Admin Channel (mpsc)"]

    ORCH --> CONS
    ORCH --> NET
    ORCH --> RETH
    ORCH -->|"execution-validated StateDiff"| TREE
    ORCH --> ZK
    ORCH --> MBR
    ORCH --> STAKE
    RPC --> ADMIN
    ADMIN --> ORCH
```

## Major planes

### 1. Consensus plane

Purpose:

- elect leader
- propose blocks
- collect votes and timeout certificates
- finalize commits

Primary code:

- [`crates/n42-consensus/src/`](crates/n42-consensus/src)
- [`crates/n42-node/src/orchestrator/`](crates/n42-node/src/orchestrator)

### 2. Execution plane

Purpose:

- build payloads through reth integration
- import committed blocks
- optionally generate execution witness and compact execution output
- derive state diffs for QMDB/LtHash and mobile verification

Primary code:

- [`crates/n42-execution/src/`](crates/n42-execution/src)
- [`crates/n42-node/src/payload.rs`](crates/n42-node/src/payload.rs)
- [`crates/n42-node/src/orchestrator/execution_bridge.rs`](crates/n42-node/src/orchestrator/execution_bridge.rs)

### 3. P2P validator network plane

Purpose:

- consensus message dissemination
- block announcement and direct block delivery
- transaction forwarding to leader
- state sync and peer management

Primary code:

- [`crates/n42-network/src/service.rs`](crates/n42-network/src/service.rs)
- [`crates/n42-network/src/transport.rs`](crates/n42-network/src/transport.rs)

### 4. Mobile verification plane

Purpose:

- push verification packets to phones
- collect signed receipts
- aggregate attestation state
- feed reward accounting

Primary code:

- [`crates/n42-network/src/mobile/star_hub.rs`](crates/n42-network/src/mobile/star_hub.rs)
- [`crates/n42-node/src/mobile_bridge.rs`](crates/n42-node/src/mobile_bridge.rs)
- [`crates/n42-mobile/src/`](crates/n42-mobile/src)

### 5. Proof and state proof plane

Purpose:

- maintain the QMDB-style binary twig root and proofs
- generate and store asynchronous ZK proofs
- expose proof queries via RPC

Primary code:

- [`crates/n42-twig-core/src/`](../crates/n42-twig-core/src)
- [`crates/n42-jmt/src/twig.rs`](../crates/n42-jmt/src/twig.rs)
- [`crates/n42-zkproof/src/`](../crates/n42-zkproof/src)

> **当前状态树选择**：`N42_TWIG` 未设置时默认启用 QMDB 风格的 16-shard
> binary twig；`N42_JMT=1` 是显式选择的 reserve SBMT 路径。PR #22 之后，tree
> diff 仅在 execution acceptance 后按 committed view 顺序应用。目标 follower
> commitment 规则是 QMDB root + LtHash summary；Rust 的 LtHash 与 proposal/header
> wiring 尚未完成，详见
> [`follower-validation-modes.md`](follower-validation-modes.md)，不得把该目标能力写成
> 已经上线。

### 6. Staking plane

Purpose:

- track validator stake deposits and registrations
- resolve BLS pubkey → staker EVM address for reward distribution
- manage cooldown period and pending returns

Primary code:

- [`crates/n42-node/src/staking.rs`](crates/n42-node/src/staking.rs)
- Orchestrator: `scan_committed_block()` on each block commit
- Execution bridge: staked pubkey resolution for reward address mapping

## Process-level architecture

```mermaid
flowchart TD
    subgraph Node["IDC Node Process"]
        A["CLI/bootstrap"]
        B["ConsensusEngine"]
        C["ConsensusOrchestrator"]
        D["NetworkService"]
        E["StarHub shards"]
        F["MobileVerificationBridge"]
        G["RPC server"]
        H["reth engine API"]
        I["QMDB-style ShardedTwig"]
        J["ZK scheduler"]
        K["Reward manager"]
        L["StakingManager"]
        M["Admin channel"]
    end

    subgraph Phones["Mobile verifiers"]
        P1["Phone verifier runtime"]
        P2["FFI / simulator"]
    end

    A --> C
    C --> B
    C --> D
    C --> H
    C --> I
    C --> J
    C --> L
    E --> F
    F --> K
    K --> L
    G --> M --> C
    G --> F
    P1 --> E
    P2 --> E
```

## Critical-path versus non-critical-path work

### Critical path

- proposal creation
- proposal validation
- consensus vote and commit rounds
- block import/finalization

### Off critical path

- mobile packet dispatch
- mobile receipt aggregation
- mobile rewards
- QMDB binary twig background updates
- ZK proof generation
- many observability and persistence tasks

This split matters operationally: a failure in mobile verification should not prevent consensus progress unless the implementation incorrectly couples the two.

## Production wiring audit (2026-07-12)

Each module's end-to-end integration status: constructed in `main.rs` → events connected → RPC exposed.

| Module | Status | Activation | Key callsite |
|--------|--------|-----------|-------------|
| ConsensusEngine | ✅ Wired | always | `main.rs:948` → orchestrator select! |
| N42Consensus (reth adapter) | ✅ Wired | always | `components.rs:92` → reth node builder |
| NetworkService (GossipSub) | ✅ Wired | always | `main.rs:770` |
| StarHub + MobileBridge | ✅ Wired | always | `main.rs:815,891` → critical tasks |
| MobileRewardManager | ✅ Wired | always | `main.rs:863` → `execution_bridge:232` → EIP-4895 withdrawals |
| StakingManager | ✅ Wired | always | `main.rs:528` → block scan + reward address resolve |
| Crash Recovery | ✅ Wired | always | `main.rs:440` → `ConsensusEngine::with_recovered_state` |
| ZK ProofScheduler | ✅ Wired | `N42_ZK_PROOF=1` | `main.rs:535` → `consensus_loop:413` → `on_block_committed` |
| Validator Reconfig RPC | ✅ Wired | always | `main.rs:515` → admin channel → orchestrator select! |
| QMDB binary twig (`ShardedTwig`) | ✅ Wired | default (`N42_TWIG` unset/on) | `main.rs` → `with_twig()` → execution-validated, ordered `apply_diff` worker |
| Reserve SBMT | ⚙️ Opt-in | `N42_JMT=1` | `main.rs` → `with_jmt()`; disabled when twig is selected |
| Parallel EVM | ❌ Parked | — | `n42-parallel-evm` is REVM-only; the `N42_PARALLEL_EVM` switch was removed at the evm2 migration (devlog-186) |

### Open issues

1. **Parallel EVM 已搁置**：`n42-parallel-evm` 仅支持 revm，evm2 迁移（devlog-186）时移出 workspace，`N42_PARALLEL_EVM` 开关随之删除，执行走 reth 标准串行路径。以下为搁置前的评估：Block-STM 在小块（< `N42_PARALLEL_THRESHOLD`，默认 8 tx）时回退顺序执行；devlog-28 评估 EVM 仅占 8s slot 约 5%，启用收益有限，仍是 opt-in。
2. **Admin RPC 无鉴权**：`proposeAddValidator`/`proposeRemoveValidator` 端点无权限控制，任何 RPC 客户端可调用（除非启用 `N42_ADMIN_TOKEN`）。
3. **Native follower R1 after a Syncing eager import: no R1 in that view (liveness); deferred by n42-52 2026-12-09.** The Round-1 vote waits for the eager import to report the block's parent (devlog-276). A follower eager import that returns Syncing/Accepted or an EL error is not resubmitted, so that node casts no R1 in the view; its R2 is still signed (an unknown parent is not judged). Safe; more than f such followers at once cost the view.
4. **Native: R2 without the block when the block journal is off (`N42_BLOCK_JOURNAL=0`): availability; decide whether a validator may run with the journal off (n42-52 inclined: config rule, not consensus code).** With the journal off a native validator signs Round 2 for a block it has not received (the normal R2 path; AM48's CommitVote-before-leaving path applies the same release condition by rule). Profile 1 refuses to start with the journal off. Recorded 2026-12-09 from the #167 review (N3).
5. **AM48 step 3 / AM50 case 2: required follow-up (AM50 1b) before this code may run on any native network: a case-2-marked node rejects every carrier of L; with more than f marked nodes a native chain halts.** A native lock that is a commit QC over validator changes cannot be checked at restore (its changes hash is not restored), so it stays marked; the node then treats every proposal, Timeout and TC that carries L as unverified. Fix ruled in `AM50-1b-FINAL-case2-checkable.md` (sha256 c905a263…625f): fill the changes hash from a local durable record at restore. Recorded 2026-12-09 from the #170 second review (LOW-B, N1).
   - *Proposed residual after the AM50 1b PR (#172), pending n42-52's decision after its review; until then the sentence above stands:* **AM50 case 2 on native: resolved by AM50 1b (devlog-280) for locks written by this tree; residual 1b-ii for pre-upgrade locks.** A native lock that is a commit QC over validator changes is now written with its changes hash in the same record (`locked_qc.bin` extension, native only; AM50 1b FINAL sha256 c905a263…625f, source (b)), so the restart checks it (1c FINAL sha256 d97cc5d8…e309 (ii)). Source (a), the block journal, is not available on n42-26: the native validator changes are committed to by neither the payload nor the block hash. **Residual 1b-ii:** three kinds of lock stay uncheckable and marked: a case-2 lock written before the upgrade (no hash); a lock still marked under d29f7f70 (that mark is lost at the upgrade, D2 is not retroactive); and a lock restored from an unreadable extension, e.g. after a rollback to an older reader and back, which keeps the never-FAIL flag. A marked node rejects every carrier of L, so **do not restart more than f such validators before the restarted ones hold a lock above L**. Was: "required follow-up before this code may run on any native network" (#170 second review LOW-B, N1).
6. **Next native wire version (protocol changes, not made in place):** the proposer signature over the whole proposal; **the block hash should commit to the validator changes** (today only `Proposal.validator_changes` and `Decide.validator_changes_hash` carry them, so no block-derived record can authenticate a commit QC's changes hash; AM50 1b source (a) would then work). Recorded 2026-12-09 (n42-52, AM50 1b).

## Shared state objects

### `SharedConsensusState`

Acts as the main cross-subsystem read/write bridge:

- latest committed QC
- attestation state
- authorized mobile verifiers
- equivocation log
- QMDB twig root/version metadata
- reserve SBMT root/version metadata when selected
- ZK latest-proof metadata
- committed-block broadcast channel
- admin command channel (validator reconfig)

### `AttestationStore`

Durable storage for:

- aggregated mobile attestations
- verifier registry bitfield mapping
- reward tracking continuity

### `ConsensusSnapshot`

Persistent recovery payload for:

- current view
- locked QC
- last committed QC
- consecutive timeout count
- staged epoch transition
- committed block count

## Architectural strengths

- clear separation between consensus engine and runtime orchestration
- strong modularization between validator network and mobile network
- room for scaling through background tasks, channel splits, and direct paths
- test harnesses exist at both crate and end-to-end levels

## Architectural friction points

- multiple optional subsystems are wired through one bootstrap path, making startup dense
- some state is shared by side effects across async tasks, which increases coupling risk
- security-sensitive mobile authorization spans `star_hub`, `mobile_bridge`, `consensus_state`, and `rpc`
- release readiness depends heavily on cross-module invariants rather than a single enforcement layer
- QMDB/LtHash proposal commitments and the explicit full-replay mode are not yet wired; see `follower-validation-modes.md`
- `n42-parallel-evm` is parked (REVM-only, excluded from the workspace since the evm2 migration)
- admin RPC endpoints (`proposeAddValidator`/`proposeRemoveValidator`) lack authentication
