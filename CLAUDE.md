# CLAUDE.md

## 全仓路线入口

开发前参阅 [总体结构、三条路线与性能基线](docs/04-Product-Lines-and-Performance.md)。区分 ETH ECDSA（secp256k1）交易兼容的自定义 H2/QMDB 主线、使用 0x50 Ed25519 交易的极限 TPS 路线和 ETH EL+CL 路线；保留各自协议配置与验收口径。最高 TPS 引用须附原始报告及测量范围。

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Git 提交规则

所有 git 提交不要包含 "Claude" 或 "Co-Authored-By: Claude" 等字样。

提交使用提交人自己的 git 身份（本机 `user.name` / `user.email`），直接 `git commit`。
不要用 `--author` 或 `GIT_COMMITTER_NAME` / `GIT_COMMITTER_EMAIL` 把提交记到别人名下：
那样 GitHub 会把改动显示在别人的账号下，谁改了什么就查不清了。

## 项目上下文

- 自定义区块链：执行端基于 reth（本地 path 依赖 `../reth`），共识端采用 HotStuff-2 变体
- 分发节点（IDC）负责出块、共识投票、存储状态；手机并行验证，不在共识关键路径上
- 规模：100-500 IDC 节点，每节点约 10,000 手机；性能目标：8 秒 slot
- Rust edition 2024，最低 Rust 1.97；开发与 CI 由 `rust-toolchain.toml` 固定为 Rust 1.97.1

### Reth 稳定版基线

当前基线为官方 **v2.11.0**，上游 commit
`b9abbcc1b982755baa9021e6874e2e58936ca65f` 加二十三个 N42 补丁（按 `reth-source.lock` 顺序，
补丁集 sha256 `9cd4667e90964403056d762286c8326d73131b3c068a770372826d3dfab02b61`，即锁文件的 `patch_set_sha256`）。版本、补丁序列与直接依赖以
[`reth-source.lock`](reth-source.lock) 为准；CI 检出官方源并应用 `patches/reth-*.patch`。
原适配分支提交 `1243a618…` 只存在于 2026-12-10 清理时删除的本地 git 目录，已不存在，仅作历史编号
（见 devlog-281）；适配源以“上游 b9abbcc1 + 补丁集”按内容定义。

本机原 `../reth` 是包含未提交改动的旧 checkout，不可直接作为当前构建源或覆盖修改。
main 的已适配源位于 `.artifacts/reth-stall/reth`：git HEAD 为上游 b9abbcc1，二十三个补丁为未提交改动
（文件清单哈希 `8f280c84…6987`）。在 `.artifacts/reth-stall/` 下建 n42-26 的 git worktree，
其 `../reth` 即解析到适配源，无需改写 Cargo.toml。`.artifacts/pin-mx7702b/reth` 是二十二个补丁的源，只供 pin
675a9448 使用，保持不动；用它构建 main 会编译失败（缺 `UNKNOWN_BLOCK_HASH_IS_ERROR`）。
用 `bash scripts/check-reth-source.sh <reth-source>` 验证源码：它核对补丁集 sha256 并打印补丁数与哈希。
改补丁后须同步更新 `patch_set_sha256`。

EVM 为 evm2（reth v2.9.0 起取代 revm）：git `alloy-rs/evm2` rev
`66687c18b34d3bdbb899f5eb7605070615c03475`；evm2 本体经 `[patch]` 换成 vendored 修复
`vendor/dependency-repairs/evm2-66687c18`（同一 rev，加 `set_eip8282_builder_requests` 开关，N42 原生链关闭
EIP-8282 调用，见其 `N42-PROVENANCE.md`），evm2-macros / evm2-jit 经 `[patch]` 指向 `DaniPopes/evm2` 同一 rev，图中各只有一份；
workspace 不再依赖 revm、alloy-evm、reth-revm。reth-primitives-traits 0.8.2 等 reth-core crate 经
`[patch.crates-io]` 取自 `paradigmxyz/reth-core` rev `275ce4cf5befeb9f1e8acd935ff2882d2d25fc61`；
Alloy 2.6.1（Cargo.toml 下限 2.5.0）、alloy-primitives 1.7.3。`vendor/dependency-repairs/evm2-inspectors-0.1.0` 取代原 revm-inspectors 修复。
不要为旧源码降低这些依赖。
QMDB bin 状态读取、交易根缓存、缓存执行拒绝回退、原生导入路径、已执行块收件箱及 Engine 状态 provider
补丁均须保留；原导入批处理两个补丁（`reth-import-batch`、`reth-import-batch-tail`）在 v2.11.0 不再迁移。
迁移记录见 [Reth 2.11.0 升级（revm → evm2）](docs/devlog-186-reth-2110-evm2-upgrade-20261119.md)，
上一轮见 [Reth 2.8.1 升级](docs/devlog-178-reth-281-upgrade-20261025.md)。

## 常用命令

```bash
# 检查编译（所有 target）
cargo check --all-targets

# Lint（警告即报错）
cargo clippy --all-targets -- -D warnings

# 单元测试
cargo test --workspace

# 单个 crate 测试
cargo test -p n42-consensus

# 单个测试函数
cargo test -p n42-consensus test_name

# 集成测试（n42-consensus 有 7 个模块）
cargo test -p n42-consensus --test integration_test                        # 全部
cargo test -p n42-consensus --test integration_test fault_tolerance        # 单模块
cargo test -p n42-consensus --test integration_test -- --nocapture         # 带输出

# 性能基准（标记为 #[ignore]，需显式指定）
cargo test -p n42-consensus --test performance_bench --release -- --ignored --nocapture

# Release 构建（节点 + E2E 测试工具）
cargo build --release -p n42-node-bin -p e2e-test

# 其他二进制
cargo build --release -p n42-stress       # 压力测试工具（TCP 注入，122K tx/s）
cargo build --release -p n42-mobile-sim   # 手机模拟器

# 本地测试网（推荐，7 节点默认）
./scripts/testnet.sh
./scripts/testnet.sh --nodes 3 --debug        # 3 节点 debug 构建
./scripts/testnet.sh --nodes 21 --clean       # 21 节点，清除旧数据
./scripts/testnet.sh --nodes 1 --no-explorer  # 单节点，无 Blockscout

# E2E 测试（需先 release 构建）
E2E_SCENARIO_FILTER=1,3,4 target/release/e2e-test --binary target/release/n42-node
E2E_SCENARIO_FILTER=5,8,12 target/release/e2e-test --binary target/release/n42-node

# 手机模拟器
./scripts/mobile-sim.sh

# 压力测试
./scripts/step_stress.sh
```

## 代码架构

### Crate 职责

| Crate | 职责 |
|-------|------|
| `n42-primitives` | BLS 密钥、共识消息、共享类型 |
| `n42-chainspec` | 链配置、ValidatorInfo、ConsensusConfig（含 deterministic_key_bytes） |
| `n42-consensus` | HotStuff-2 状态机、验证者生命周期、reth 适配器 |
| `n42-execution` | EVM 执行辅助、witness 生成、state diff |
| `n42-mobile` | 手机协议、数据包、收据、本地验证（用 reth-evm + evm2 重执行，签名走 n42-primitives 的 BLS） |
| `n42-mobile-ffi` | Android/iOS C/JNI 绑定（staticlib + cdylib） |
| `n42-network` | libp2p 服务、QUIC StarHub、共识/区块直连通道 |
| `n42-node` | 编排器（ConsensusOrchestrator 3-way select! loop）、RPC、持久化、手机桥接、奖励分发 |
| `n42-parallel-evm` | 乐观并行 EVM 执行（仅支持 revm；evm2 迁移时搁置，已从 workspace 排除，`bin/n42-evm-bench` 同） |
| `n42-jmt` | Blake3 Jellyfish Merkle Tree，16 分片并行，快照 |
| `n42-zkproof` | ZK sidecar 证明系统（SP1 zkVM 后端，trait ZkProver + MockProver） |

### 依赖关系要点

- `n42-primitives` 是最底层 crate，被几乎所有 crate 依赖
- `n42-mobile` **依赖 reth 与 evm2**（手机端与节点用同一执行引擎重执行）：`reth-evm`、
  `reth-primitives-traits`、`reth-ethereum-primitives`、`reth-chainspec`、`evm2`，以及
  `n42-execution`、`n42-chainspec`、`n42-tx-types`、`n42-primitives`(BLS)、`n42-bmt-core`、
  `n42-twig-core`、`alloy-primitives`/`alloy-consensus`/`alloy-eips`/`alloy-rlp`、`quinn`、`rustls`、
  `tokio`、`zstd`、`lru`、`serde`、`bincode`、`thiserror`。它自身不直接依赖 ed25519-dalek；
  `n42-tx-types`、`n42-node`、`n42-network`、`n42-stress` 直接依赖 ed25519-dalek 3.0（0x50 交易与认证帧）。
- `n42-parallel-evm`、`bin/n42-evm-bench` 仅支持 revm，已从 workspace 排除（搁置）
- `n42-zkproof-guest` 用 SP1 RISC-V 工具链构建，已从 workspace 排除
- 所有 reth 依赖通过 `../reth` 本地 path 引入

### 关键设计

- **共识**：HotStuff-2，import 门控投票（follower 在 import 报告区块父块且父块为 justify 区块后才投 R1，所有 profile；见 devlog-276），2 轮提交，3 轮超时恢复
- **共识引擎**：事件驱动状态机（`ConsensusEngine::process_event`），无内部事件循环，完全确定性
- **签名**：BLS12-381 聚合签名，紧凑 QC
- **网络**：libp2p GossipSub + QUIC；StarHub 管理手机 QUIC 连接；TX 转发给 leader（O(n) 而非 O(n²) gossip）
- **区块传播**：compact block + 执行输出缓存（缓存命中约 3ms）
- **状态树**：JMT + Blake3，16 分片并行更新，支持手机 Merkle proof
- **手机奖励**：EIP-4895 withdrawals 机制，按 epoch 分发（默认 21,600 块）
- **ZK**：`n42-zkproof-guest` 用 SP1 RISC-V 工具链构建，已从 workspace 排除

### E2E 场景编号

| 编号 | 场景 | CI |
|------|------|----|
| 1 | 单节点启动 | smoke-consensus |
| 3 | ERC-20 合约 | smoke-consensus |
| 4 | 多节点共识（correctness profile） | smoke-consensus |
| 5 | 手机验证 | mobile-rpc |
| 8 | 手机 EVM | mobile-rpc |
| 12 | Blockscout RPC | mobile-rpc |

手动 E2E 场景（不在 CI）：2（RPC load）、6（stress）、7（21×21）、9（recovery）、10（chaos）、13（reward）。详见 `tests/e2e/README.md`。

### CI 管道

| Workflow | 触发 | 内容 |
|----------|------|------|
| `e2e.yml` | push main/develop, PR to main | clippy + unit tests + E2E 1,3,4 + 5,8,12 |
| `nightly.yml` | 每日 02:00 UTC / 手动 | E2E 5,8,12 + cargo-audit |
| `execution-spec-shards.yml` | 手动 dispatch | Docker n42-node 镜像 + Hive 集成测试 |

## Code Quality

生成代码后立即运行 `cargo check` / `cargo clippy`，不等用户询问。

## 开发日志

每次完成阶段性工作后，增量追加到 `docs/` 对应文件（索引见 `DEVLOG.md`）：
1. 设计决策（选择方案的原因，考虑过的替代方案）
2. 实施细节（关键代码结构、API、模块依赖）
3. 遇到的问题及解决方案
4. 阶段完成状态
5. 后续计划

架构文档在 `docs/00-Workspace-Map.md`、`01-System-Architecture.md`、`02-Core-Flows.md`、`03-Crate-Reference.md`。

## Communication

用户使用中文（普通话）交流，始终用中文回复，除非用户切换到英文。
