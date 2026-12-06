# N42-26 Development Log

项目路线与当前性能口径见 [总体结构、三条路线与性能基线](docs/04-Product-Lines-and-Performance.md)。

2026-10-12：新增 [两个硕士课题研究建议（HTML）](docs/research/two-master-theses-20261012.html)，聚焦故障域感知共享执行及 QMDB 跨实现持久化一致性。

> Project: HotStuff-2 Consensus + reth Execution Layer Custom Blockchain
> Repository: n42-26
> Start Date: 2026-02-15

---

## Log Index

Logs are split into separate files by phase for easy maintenance:

| File | Content | Phase |
|------|---------|-------|
| [devlog-211-journal-replay-header-gate-20261129](docs/devlog-211-journal-replay-header-gate-20261129.md) | AM35 日志重放重启 panic（`Profile 1 refused its header`，rule=parent_unknown）：QMDB 恢复把共识头回退到滞后的快照块，Profile 1 门只播种到回退头，而重放把 reth 已持久化的块当已知父块；修复为重放跳过已持久化记录时把其头放入门（`seed_persisted`），启动时门播种到 reth 持久化头；865ac27 与 main 均在 2 s slot 第 3 周期复现，修复版 10/10 通过（分支未合并） | Consensus |
| [devlog-206-profile1-am39-config-rules-20261129](docs/devlog-206-profile1-am39-config-rules-20261129.md) | Profile 1 AM39（分支未合并，矩阵后统一重生成创世）：创世 `extraData` = configDigest（keccak256("N42P1CFG" ‖ 0x01 ‖ 字段表)），`--chain` 按文本加载并先查重复键/大小写变体键/alloc 地址与 storage 槽按值重复（3a）/> 2^53-1 字面量，P4 后算 digest；与 gov5、n42-rs 的 digest 及 mxa1-am39 创世哈希一致，gov5 45209592 的 18 个拒绝向量全拒；解析接受空 extraData（V1–V11 回放），node/init/init-state 拒绝，启动时核对已存储 0 号块头 | Consensus |
| [devlog-210-identify-private-20261129](docs/devlog-210-identify-private-20261129.md) | `N42_H2_IDENTIFY_PRIVATE=1`（默认关闭，与 n42-rs 同名）：identify 不宣告监听地址、不缓存对端宣告的地址，mDNS/Kademlia 关闭，identify 不再替换重连的静态地址，静态地址经 `add_peer_address` 成为 request-response 按 peer id 拨号的唯一候选；混合轮次中的 netfault 代理不再被绕过；进程内双 swarm 测试证明只拨静态地址 | Network |
| [devlog-212-b4-live-time-bound-20261129](docs/devlog-212-b4-live-time-bound-20261129.md) | B4 澄清（2026-11-29）：gossip 校验（gov5 `block` 主题，Ignore 不扣分）、活跃区块导入与 Round-1 投票门统一 `header.time ≤ floor(now)+2`，共用 `live_time_bound`；活跃拒绝不缓存、非永久，追块/同步/AM35 重放仍无时钟；reth 的 15 s 未来检查仅在 Paris 之前，Profile 1 不触发 | Consensus |
| [devlog-205-am38-reproposal-recheck-20261129](docs/devlog-205-am38-reproposal-recheck-20261129.md) | AM38 第 6 项澄清（justify 须在构造提案时读取并复核头部 view 约束）：n42-26 无此缺口——leader 只提新块、header view = 构建 view，`handle_payload_build_ready` 发送时按当前 view 与 lock 父块复核、同步读取 lock 作 justify，且未提案时 lock.view < 当前 view；新增迟到 Timeout 重认证父块的竞态测试并做变异验证 | Consensus |
| [devlog-203-am38-hotstuff2-conformance-20261128](docs/devlog-203-am38-hotstuff2-conformance-20261128.md) | AM38 HotStuff-2 一致性修订（待 owner 裁决，分支未合并）：第 1 项当前 view Timeout、stale NewView、stale Decide 中已验证的 QC 立即采纳为 lock（中途抬锁仍经 `persist_before_commit_vote` 落盘）；第 9 项无 commit 的换 view（TC 等）立即写快照保存 view 与 c，重启后不在持久化 view 及以下提案；第 6 项 Profile 1 投票门执行 `justify.view < header.view <= proposal.view`；取回块携带 QC 的采纳未做 | Consensus |
| [devlog-202-profile1-b1-ancestry-20261128](docs/devlog-202-profile1-b1-ancestry-20261128.md) | Profile 1 B1 祖先检查只在正面矛盾时拒绝：本地历史缺口（重启后 gate 只有持久化头）返回可重试的 `AncestryUnknown`，不再永久拒绝；启动时 gate seed 头以下 256 个规范祖先（n42-rs F8 第二部分的同形问题） | Consensus |
| [devlog-201-profile1-header-store-20261128](docs/devlog-201-profile1-header-store-20261128.md) | Profile-1 原生区块头持久化：共识数据目录 `native_headers.store` 追加帧（torn tail 截断、读时校验 keccak），reth 规范链通知写入、注册表 miss 回退到磁盘，重启后可按 range / 头 / 哈希服务旧块；按哈希取块失败后 250 ms 起倍增到 30 s 的退避与 warn 限速（原先约 1000 次/秒重试） | Consensus/Node |
| [devlog-200-b5-heap-growth-20261128](docs/devlog-200-b5-heap-growth-20261128.md) | B5 堆增长归因：用新增 opt-in `jemalloc-prof` feature（`N42_HEAP_PROFILE_SECS` 定时 `prof.dump`）做 90 分钟 jemalloc 堆剖析，devlog-194 之后剩下的稳态增长来自 reth `EthStateCache`——每个规范块都被送进去、1 小时无命中才过期，负载开始后涨一小时再持平（1200 tx/slot 约 +0.24 GiB，8000 tx/slot 约 +1.8 GiB）；N42 默认把块/收据缓存字节预算设为 64/32 MiB；committed 环与 served 缓存的长尾按设计在 6–7 小时后平台 | Memory |
| [devlog-195-range-catchup-pipeline-20261126](docs/devlog-195-range-catchup-pipeline-20261126.md) | Range 追块提速：Stage 0 分段计时（`n42_range_catchup_stage_ms{stage}` 与 stopped 时的汇总行，墙钟可完整拆分）；Stage 1 流水线导入（解码与 payload 构建移到 worker、有序 submitter、每批一次 FCU，INVALID 中途停止不越过）；本机 1200 笔块 + 17 ms engine：20.2→18.2 ms/块，FCU 300→11；Stage 2（#55）提前恢复发送者；F2 合入 main 9b75e13 后真实节点重测（32 核，3067 块×1192 笔）：main 12.51、#53 12.00（−4%）、#53+#55 10.84 ms/块（−13%，79.9→92.3 块/s） | Interop |
| [devlog-199-deps-update-20261128](docs/devlog-199-deps-update-20261128.md) | 依赖更新：reth 上游仍是 v2.11.0 无新版；`cargo update` 184 项均为兼容升级（alloy 2.6.1 等），git rev 依赖与 reth v2.11.0 保持一致；base64 升到 0.23，rand_core / bincode / sp1 大版本暂不升并说明原因 | Build |
| [devlog-197-reth-rocksdb-memtable-20261127](docs/devlog-197-reth-rocksdb-memtable-20261127.md) | 第二十个 reth 补丁 `reth-rocksdb-memtable-history`：OptimisticTransactionDB 把每列族 2×128 MiB 已 flush 的 memtable 留作冲突检查历史（节点只写 WriteBatch，`RocksTx` 仅测试使用），改为历史上限 1 字节、`N42_ROCKSDB_MEMTABLE_MB` 预算默认 512 MiB（每列族 16 MiB，0 回到上游）；写 1 GiB 后 memtable 581→32 MiB；`N42_MEM` 加 `rocksdb_memtable_mib`；锁文件 adapted `61b79664` | Storage |
| [devlog-198-restart-reth-ahead-of-snapshot-20261127](docs/devlog-198-restart-reth-ahead-of-snapshot-20261127.md) | 重启时 reth 已持久化的头高于共识快照：启动回退到公共祖先后，把 reth 已持久化的规范块交给补块，补块对这些块只做 new_payload、不再发回退 FCU（"too deep reorg"），第一个不同的块仍 FCU；E9 第 10 次 kill 的 v3 卡住即此 | Consensus |
| [devlog-196-am35-block-journal-20261127](docs/devlog-196-am35-block-journal-20261127.md) | AM35 (option A): every R2 vote, the leader's self-vote included, waits until its block and every unpersisted ancestor (checked by hash) are fdatasynced in the consensus-dir block journal `blocks.journal`, before the lock write; restart re-imports journalled blocks above the EL head before building, voting or serving, FCU only to the committed block; Profile 1 cannot disable it; ~0.45 ms per 1200-tx block on /data NVMe | Consensus |
| [devlog-190-profile1-genesis-20261124](docs/devlog-190-profile1-genesis-20261124.md) §19 | 混合生产标准 v1.2 补齐（F1）：V7 leader 调度与 V2 收据根（含 EIP-7708 日志）已满足并补 gov5 向量测试；AM34 第 3 项 view 2^64-1 的 QC/TC 全路径拒绝（`view_after_tc` 不再回绕）；V9 GossipSub 参数（700 ms heartbeat、Anonymous、78 293 706 B 上限、64 MiB 块 gossip）与 AM34 第 4-5 项 Profile 1 只订阅/发布 G2 主题；§19.7 AM36 先校验后转发（`validate_messages` + 每条消息恰好一次上报） | Network/Consensus |
| [devlog-194-steady-load-memory-20261126](docs/devlog-194-steady-load-memory-20261126.md) | 稳态负载内存增长归因与限界（B5）：committed 同步环加 256 MiB 字节预算、Gov5 served 缓存降到 256 MiB、reth cross-block 缓存默认 1 GiB，修复 native `imported_parents` 与手机 `attestation_builders` 无界增长；N42_MEM 增加 `structures=` 各结构计数与字节（QMDB、RocksDB memtable 等）；RocksDB 选项与 QMDB 磁盘形态给出建议 | Node |
| [devlog-190-profile1-genesis-20261124](docs/devlog-190-profile1-genesis-20261124.md) §18 | AM33 连续缺席 leader 超时退避（v1.2，仅 Profile 1）：`timeout(c) = min(base_eff·2^floor(c/g), max)`，`g = min(f+1, 3)`，c 只在 commit 与 QC 跳转清零、TC（含 NewView 携带）不清零；gov5 AM33 向量 29 条 runs 在 pacemaker 与引擎上全部一致 | Consensus |
| [devlog-190-profile1-genesis-20261124](docs/devlog-190-profile1-genesis-20261124.md) §17.6 | 跨视图边界的迟到作恶证据：保留最近 3 个已关闭 view 的 equivocation tracker 与迟到消息（未验签存放、仅冲突时验签），CommitQC 之后才到的冲突 commit vote、R1 vote、proposal 均产出 AM28 证据 | Consensus |
| [devlog-193-deferred-check-speed-20261126](docs/devlog-193-deferred-check-speed-20261126.md) | Profile 1 延迟预检查提速：gossip 入口把 secp256k1 发送者写入 reth 共享缓存，预检查先读缓存、少量未命中串行恢复，不再与导入争 rayon 池；1200 笔块单机 3.9→1.7 ms，新增阶段指标与 `deferred check stages` 日志 | Consensus |
| [devlog-192-sync-v11-range-v2-commit-qc-20261126](docs/devlog-192-sync-v11-range-v2-commit-qc-20261126.md) | 同步标准 v1.1：`bodies_by_range/2` 服务端与客户端（字节预算、HEADERS_ONLY、END 原因，Identify 发现 `/2`，协商失败回退 `/1` 并记 1 小时）与 `commit_qc/1` 服务端与客户端（已提交头部嵌入 QC + 已提交 QC，哈希链与 §3.3 严格验证）；gov5 黄金向量全部用例逐字节一致 | Interop |
| [devlog-191-restart-stalled-reverse-walk-20261125](docs/devlog-191-restart-stalled-reverse-walk-20261125.md) | 验证者重启后反向补块停住不恢复：父块只以原生块数据缓存时绕过缓存重拉 Gov5 拷贝，补块进行中不再把 Gov5 拷贝当重复丢弃；本地混合链 48 轮重启 0 次卡住 | Consensus |
| [devlog-190-profile1-genesis-20261124](docs/devlog-190-profile1-genesis-20261124.md) | 混合生产标准 Profile 1 第一步：`config.n42Profile` 开关与 V8 封闭键表、Profile-1 创世头（QMDB stateRoot，哈希等于 V1 `0x188e9d93…`，AM24 requestsHash=sha256("")）、24 元素头编解码与封印、V1 头校验与 14 个 V8 拒绝用例、J4 环境变量拒绝；第二步：各导入路径与 Round-1 投票的头校验门、AM2 maxBlockBytes、AM1 Amsterdam 执行集合、V3/V4 全部相等；第三步：Profile-1 块走通 reth 执行（引擎绑定、N42Consensus 内处理 slotNumber 与等时间戳、进程内 genesis→1→2 导入测试）、leader 封印出块、C1-C4 进交易池与导入、四节点真实进程按 8 秒 slot 出块定案；延迟执行深度 1（PR 1-4：deferred_depth 移植、五字段执行结果登记表与持久日志、导入时的延迟检查与 V5、leader 封印携带父块结果）；PR 7 E14 标签、E12 停机与重启边界，PR 6 gov5 可包含性、Phase B（检查释放 Round 1）与构建器过滤，PR 8 延迟链 range 同步、观察者重启头检查与 20 块 range 测试；§12 Profile 1 跟随者（AM6 验证型非验证者，`N42_FOLLOWER_MODE`，range 强制锚定）；§13 V5 重新发布（AM25，8 块）与 EIP-8282 builder 合约向量全部等于 gov5 | Consensus |
| [devlog-189-chain94-current-gov5-header-profile-20261124](docs/devlog-189-chain94-current-gov5-header-profile-20261124.md) | 对齐当前 Gov5 的 chain-94 块头：原生 profile 按 Cancun 字段判定、注册根跟随父块、requests hash 从 Gov5 `pragueTime` 起携带 | chain-94 interop |
| [devlog-188-rotate-on-timeout-20261124](docs/devlog-188-rotate-on-timeout-20261124.md) | 同步标准 §10：leader tenure 改由创世 `config.hotstuff.leaderTenure` 决定（`N42_LEADER_TENURE` 仅作基准覆盖），rotate-on-timeout（`rotateOnTimeoutView` / `N42_HOTSTUFF_ROTATE_ON_TIMEOUT`）在所有 TC→下一 view 处使用 `view_after_tc`；§10.4 全部向量为单元测试 | Consensus |
| [devlog-187-mixed-3go-4rust-fresh-fleet-20261117](docs/devlog-187-mixed-3go-4rust-fresh-fleet-20261117.md) | 3 Gov5 + 4 n42-26 全新创世混合舰队（单机）：修复 pre-Shanghai leader 未注册原生头导致无法出块；零小费交易在未设 `unchangedAccountNoOpTime` 时两端 QMDB 根不同并新增启动告警；停启/掉节点/kill -9 演练 17 项通过 | Interop |
| [devlog-186-reth-2110-evm2-upgrade-20261119](docs/devlog-186-reth-2110-evm2-upgrade-20261119.md) | Reth v2.11.0 upgrade with revm replaced by evm2: twenty-patch series (eight ported, import-batch pair dropped, twelve new), mobile SDK on evm2, touched-but-unchanged accounts kept in the bundle, `n42-parallel-evm` / `n42-evm-bench` parked; lock, patches, scripts, CI and docs aligned | Upgrade |
| [devlog-180-native-port-phase1-20261107](docs/devlog-180-native-port-phase1-20261107.md) | Native-path port phase 1: node on N42Primitives (pool/payload/engine/RPC/QMDB/mobile), 0x50 gated by genesis `altSigTx`; 1851/0 tests; 7-node 0x50 + mixed 0x02/0x50 over RPC with matching roots; tx storage format change | Port |
| [devlog-181-native-port-phase2-20261107](docs/devlog-181-native-port-phase2-20261107.md) | Native-path port phase 2: native ingest frames (gateway attestation, batch Ed25519 fallback), native-flood, in-process pprof, asm-keccak; 7 nodes on one host commit 1.6 M attested 0x50 txs at ~59k TPS (~65-70k steady), profile attribution | Port |
| [devlog-182-native-port-phase3a-20261107](docs/devlog-182-native-port-phase3a-20261107.md) | Native-path port phase 3a: mobile packets only with phones, state-diff decode only with sidecars, compact execution output in MessagePack (2.3x decode), 0x50 in the parallel transfer prefix; node CPU -20%, cycle 1.4-1.5 s bound by parent import + MPT state roots | Port |
| [devlog-183-native-port-phase3b-qmdb-20261108](docs/devlog-183-native-port-phase3b-qmdb-20261108.md) | Native-path port phase 3b: 0x50 on the H2-v4/QMDB fleet (Gov5 codec over N42TxEnvelope), no builder MPT root in H2 mode, header-only normalization, one tx root per validation, native data before Gov5 copy, overlapped leader validation; cycle 2.9 s -> 1.94 s, 46.4k TPS wall clock | Port |
| [devlog-184-native-port-phase4-shared-exec-frame-refs-20261110](docs/devlog-184-native-port-phase4-shared-exec-frame-refs-20261110.md) | Native-path port phase 4: runs 17-23 (65.5k), cycle breakdown and redesign, shared execution for co-located validators (`N42_SHARED_EXECUTION`), frame-referenced block transport (`N42_FRAME_REF_BLOCKS`), frame-ordered build, seventh reth patch; rounds A-C, best 75,554 wall-clock TPS (run41) | Port |
| [devlog-185-native-port-phase5-plan-review-20261113](docs/devlog-185-native-port-phase5-plan-review-20261113.md) | Native-path port phase 5: plan review against n42-rs X22; run41 cycle is 88% leader path (337 ms self-import, 163 ms before the builder starts); revised order: stage A shortens the chain, stage B ports the single-execution-layer structure | Port |
| [devlog-179-native-port-phase0-20261106](docs/devlog-179-native-port-phase0-20261106.md) | Native-path port from n42-rs tag fleet7-x22-5.2M (reth 2.8.1): phase 0 difference list (reth forks, header, QMDB root, tx-types sync, Eth-typed code) | Plan |
| [devlog-178-reth-281-upgrade-20261025](docs/devlog-178-reth-281-upgrade-20261025.md) | Reth v2.8.1 six-patch port (one conflict), multiproof_v2 API change, revm-inspectors 0.44.3, dependency refresh, 1823/0/30 workspace tests; 7-node mixed 1 h soak PASS after RS body-retry fix | Upgrade |
| [devlog-177-reth-27-upgrade-20261003](docs/devlog-177-reth-27-upgrade-20261003.md) | Reth v2.7.0 six-patch port, N42 compatibility changes, immediate persistence, workspace verification and remaining fleet gates | Upgrade |
| [devlog-145-ci-reth-cache-api-20260914](docs/devlog-145-ci-reth-cache-api-20260914.md) | 修复 CI 缺少 reth 交易根缓存 API 导致的三个编译失败检查 | CI |
| [devlog-144-independent-chain94-fleet-20260904](docs/devlog-144-independent-chain94-fleet-20260904.md) | Gov5 历史快照上的纯 Rust 七节点独立舰队、原生出块、重启验收 | Deployment |
| [devlog-141-three-month-audit-20260904](docs/devlog-141-three-month-audit-20260904.md) | 三个月审计：SBMT 证明边界、Gov5 误封禁/缓存、崩溃恢复、n42-rs 对照优化 | Audit |
| [devlog-01-foundation](docs/devlog-01-foundation.md) | Phase 1-6: Execution, Consensus, Network, Mobile Verify, Integration | Foundation |
| [devlog-02-integration-test](docs/devlog-02-integration-test.md) | Phase 7-15: E2E Integration, Testing, Feature Completion | Integration |
| [devlog-03-audit-hardening](docs/devlog-03-audit-hardening.md) | Code Audit, Test Coverage, Production Hardening | Production |
| [devlog-04-research-notes](docs/devlog-04-research-notes.md) | Consensus Research: Leader Election, Attack Resistance, Recovery | Research |
| [devlog-05-network-arch-research](docs/devlog-05-network-arch-research.md) | IDC-Mobile Network Architecture: Bottleneck Analysis, Firedance | Research |
| [devlog-06-network-quick-optimize](docs/devlog-06-network-quick-optimize.md) | Phase 1: Zero-copy, Send Timeout, zstd Compression, CacheSync | Optimization |
| [devlog-07-network-arch-improvement](docs/devlog-07-network-arch-improvement.md) | Phase 2: Pre-framing, Connection Tiers, Multi-Endpoint Sharding | Architecture |
| [devlog-08-network-smart-optimize](docs/devlog-08-network-smart-optimize.md) | Phase 3: EWMA RTT, Arc Lock-free, Tiered Broadcast | Optimization |
| [devlog-09-stream-format-refactor](docs/devlog-09-stream-format-refactor.md) | Versioned Sequential Stream Format: StreamPacket, ReadLogDB | Protocol |
| [devlog-10-blob-tx-support](docs/devlog-10-blob-tx-support.md) | EIP-4844 Blob Transaction Support: EL Enable, GossipSub Sidecar | Ecosystem |
| [devlog-11-7node-testnet](docs/devlog-11-7node-testnet.md) | 7-Node HotStuff-2 Testnet: One-click Launch, Blockscout | Testnet |
| [devlog-12-code-simplification](docs/devlog-12-code-simplification.md) | Project-wide Code Simplification: -3860 lines | Quality |
| [devlog-13-mobile-verify-reward](docs/devlog-13-mobile-verify-reward.md) | Mobile Verify Simulator, EIP-4895 Reward Distribution | Feature |
| [devlog-14-code-simplification-extra](docs/devlog-14-code-simplification-extra.md) | Post-Mobile Verify Code Simplification: -254 lines | Quality |
| [devlog-15-production-readiness](docs/devlog-15-production-readiness.md) | P0/P1/P2 Production Readiness: Dynamic Validators, iOS FFI, RPC Auth | Production |
| [devlog-16-full-module-maturity-audit](docs/devlog-16-full-module-maturity-audit.md) | 8-Crate Deep Audit: 13 P0 + 25 P1 + 33 P2 Findings, 442 Tests | Audit |
| [devlog-17-unified-testnet](docs/devlog-17-unified-testnet.md) | Unified Testnet Setup | Testnet |
| [devlog-17b-mining-plugin-ui](docs/devlog-17b-mining-plugin-ui.md) | n42_mining Flutter Package: Embeddable Mining UI, FFI, Riverpod | Mobile UI |
| [devlog-18-tps-deep-optimize](docs/devlog-18-tps-deep-optimize.md) | TPS 680→1000+: Genesis GasLimit, GossipSub 8MB, v6 Stress Tool | Performance |
| [devlog-19-tps-optimize-phase1](docs/devlog-19-tps-optimize-phase1.md) | TPS Optimization Phase 1 | Performance |
| [devlog-20-tps-optimize-phase2](docs/devlog-20-tps-optimize-phase2.md) | TPS Optimization Phase 2 | Performance |
| [devlog-21-fast-block-tps-breakthrough](docs/devlog-21-fast-block-tps-breakthrough.md) | Fast Block Production & TPS Breakthrough | Performance |
| [devlog-22-consensus-exec-pipeline](docs/devlog-22-consensus-exec-pipeline.md) | Consensus-Execution Pipelining | Architecture |
| [devlog-23-parallel-evm-research](docs/devlog-23-parallel-evm-research.md) | Parallel EVM Research & Implementation | Research |
| [devlog-24-pipeline-optimize-diagnose](docs/devlog-24-pipeline-optimize-diagnose.md) | Pipeline Optimization & Diagnostics | Performance |
| [devlog-25-chain-startup-stability](docs/devlog-25-chain-startup-stability.md) | Chain Startup Stability & Stress Testing | Stability |
| [devlog-26-high-load-stall-fix-baseline](docs/devlog-26-high-load-stall-fix-baseline.md) | High-Load Chain Stall Fix & TPS Baseline | Bug Fix |
| [devlog-27-evm-skip-bench-bottleneck](docs/devlog-27-evm-skip-bench-bottleneck.md) | EVM Skip Benchmark & Bottleneck Location | Analysis |
| [devlog-28-perf-optimize-design](docs/devlog-28-perf-optimize-design.md) | Performance Optimization Design | Planning |
| [devlog-29-tx-gossip-bottleneck-fix](docs/devlog-29-tx-gossip-bottleneck-fix.md) | TX Gossip Bottleneck Diagnosis & Fix | Bug Fix |
| [devlog-29-high-load-stall-cure-direct-push](docs/devlog-29-high-load-stall-cure-direct-push.md) | High-Load Stall Root Cause & Direct Push | Bug Fix |
| [devlog-29b-tx-forward-to-leader](docs/devlog-29b-tx-forward-to-leader.md) | TX Forward to Leader Implementation | Feature |
| [devlog-30-tps-bottleneck-analysis-roadmap](docs/devlog-30-tps-bottleneck-analysis-roadmap.md) | TPS Bottleneck Deep Analysis & Optimization Roadmap | Analysis |
| [devlog-31-full-pipeline-diagnose-100k-roadmap](docs/devlog-31-full-pipeline-diagnose-100k-roadmap.md) | Full Pipeline Diagnosis & 100K TPS Roadmap | Analysis |
| [devlog-32-compact-block-delayed-sr](docs/devlog-32-compact-block-delayed-sr.md) | Compact Block & Delayed State Root Experiment | Feature |
| [devlog-33-stress-v8-gas-limit](docs/devlog-33-stress-v8-gas-limit.md) | Stress Tool v8 & Gas Limit Breakthrough | Performance |
| [devlog-34-2g-gas-limit-pool-overflow](docs/devlog-34-2g-gas-limit-pool-overflow.md) | 2G Gas Limit & Pool Overflow Fix | Bug Fix |
| [devlog-35-pipeline-profiling-bottleneck](docs/devlog-35-pipeline-profiling-bottleneck.md) | Pipeline Profiling & Bottleneck Location | Analysis |
| [devlog-36-stress-v9-block-size-mgmt](docs/devlog-36-stress-v9-block-size-mgmt.md) | Stress Tool v9 & Block Size Management | Performance |
| [devlog-37-43k-tps-plan](docs/devlog-37-43k-tps-plan.md) | 43K TPS Breakthrough Plan | Planning |
| [devlog-38-hot-state-zerocopy-timeout-fix](docs/devlog-38-hot-state-zerocopy-timeout-fix.md) | Hot State Zero-copy & Timeout Bug Fix | Bug Fix |
| [devlog-39-timeout-fix-stress-tps](docs/devlog-39-timeout-fix-stress-tps.md) | Timeout Fix Stress Verification & TPS | Performance |
| [devlog-40-pipeline-timing-analysis](docs/devlog-40-pipeline-timing-analysis.md) | Pipeline Timing Analysis & Optimization | Analysis |
| [devlog-41-fast-propose-tps](docs/devlog-41-fast-propose-tps.md) | Fast Propose & TPS Breakthrough | Performance |
| [devlog-42-gossipsub-fallback-stress](docs/devlog-42-gossipsub-fallback-stress.md) | GossipSub Fallback & Stress Breakthrough | Performance |
| [devlog-42b-regression-fix-timing-audit](docs/devlog-42b-regression-fix-timing-audit.md) | Regression Fix & Timing Audit | Bug Fix |
| [devlog-43-deep-timing-analysis-tps](docs/devlog-43-deep-timing-analysis-tps.md) | Deep Timing Analysis & TPS Optimization | Analysis |
| [devlog-43b-detailed-timing-tps-eval](docs/devlog-43b-detailed-timing-tps-eval.md) | Detailed Timing Analysis & TPS Evaluation | Analysis |
| [devlog-44-24k-block-12k-tps-verify](docs/devlog-44-24k-block-12k-tps-verify.md) | 24K Block Stable 12K TPS Verification | Performance |
| [devlog-44b-concurrent-timing-txpool-optimize](docs/devlog-44b-concurrent-timing-txpool-optimize.md) | Concurrent Timing & TX Pool Optimization | Performance |
| [devlog-45-pool-ordmap-packing](docs/devlog-45-pool-ordmap-packing.md) | Pool OrdMap & Packing Optimization | Performance |
| [devlog-46-optimistic-voting-r1](docs/devlog-46-optimistic-voting-r1.md) | Optimistic Voting: R1 vote_delay 363ms→0ms | Performance |
| [devlog-47-channel-split-runtime](docs/devlog-47-channel-split-runtime.md) | Channel Split + Independent Runtime: R2 -40% | Performance |
| [devlog-48-28k-cap-14k-tps-timing](docs/devlog-48-28k-cap-14k-tps-timing.md) | 28K Cap Full Optimization Timing Baseline: 13.4K TPS | Analysis |
| [devlog-49-lan-max-tps-cap-sweep](docs/devlog-49-lan-max-tps-cap-sweep.md) | LAN Max TPS: Cap Sweep, 48K+FP = **39K TPS** | Performance |
| [devlog-50-cachehit-fastpath-90k-tps](docs/devlog-50-cachehit-fastpath-90k-tps.md) | Cache Hit Fast Path: **90,949 TPS** | Performance |
| [devlog-51-jmt-blake3-integration](docs/devlog-51-jmt-blake3-integration.md) | JMT + Blake3: 16-shard Parallel, Prometheus, Mobile Proofs | Architecture |
| [devlog-52-jmt-full-integration](docs/devlog-52-jmt-full-integration.md) | JMT Full Integration: Orchestrator, RPC, Snapshot, Dart SDK | Architecture |
| [devlog-53-zk-sidecar-proof-system](docs/devlog-53-zk-sidecar-proof-system.md) | ZK Sidecar Proof System: SP1 zkVM Backend | Architecture |
| [devlog-54-dynamic-validator-set](docs/devlog-54-dynamic-validator-set.md) | Commit-then-Activate: Dynamic Validator Set Change Protocol | Feature |
| [devlog-55-audit-reth-upgrade-tier1](docs/devlog-55-audit-reth-upgrade-tier1.md) | Go Audit Fix + reth Upgrade + Rotor/Precompile/DA/Auth | Feature |

### Standalone Documents

| File | Content |
|------|---------|
| [90K-cap-timing-analysis](docs/90K-cap-timing-analysis.md) | 90K Cap Timing Analysis |
| [stress-test-58k](docs/stress-test-58k.md) | 58K Cap Stress Test Guide |
| [low-end-device-test](docs/low-end-device-test.md) | Low-End Device Testing |
| [starknet-poseidon-vs-aptos-jmt-comparison](docs/starknet-poseidon-vs-aptos-jmt-comparison.md) | Starknet Poseidon vs Aptos JMT Comparison |

---

| [devlog-56-consensus-evidence-persistence](docs/devlog-56-consensus-evidence-persistence.md) | Consensus Evidence Persistence, Validator Change Protocol, Prague Upgrade |
| [devlog-58-jmt-vs-qmdb-gap-p0](docs/devlog-58-jmt-vs-qmdb-gap-p0.md) | JMT vs QMDB/NOMT Gap Analysis + P0: In-Memory Tree + Background Snapshot, Disk 33–48× Slower | Architecture |
| [devlog-59-jmt-to-bmt-sbmt-phase1](docs/devlog-59-jmt-to-bmt-sbmt-phase1.md) | Decision JMT→Self-built SBMT, Persistent SBMT WAL/fsync, Recovery E2E, EOA code_hash alignment | Architecture |
| [devlog-60-sbmt-e2e-verification](docs/devlog-60-sbmt-e2e-verification.md) | SBMT RPC Proof + Restart Recovery E2E: Genesis Snapshot, Inclusion/Exclusion Proofs, Mobile Verify | Verification |
| [devlog-61-sbmt-proof-key-binding](docs/devlog-61-sbmt-proof-key-binding.md) | SBMT 证明 key+shard 绑定安全修复（轻客户端 soundness）+ key 派生/shard_index 单一来源去重 | Security |
| [devlog-62-sbmt-benchmark-vs-gov5](docs/devlog-62-sbmt-benchmark-vs-gov5.md) | SBMT 规模化 benchmark + in-place insert 优化（1.8×）+ 对标 gov5 BMT/QMDB；识别路径压缩机会 | Benchmark |
| [devlog-63-twig-memory-core-design](docs/devlog-63-twig-memory-core-design.md) | 决策：走 AlDBaran 全 DRAM 路线（非 QMDB SSD 路线）；内存即吞吐；Rust 自建 twig 核心 | Design |
| [devlog-64-rust-twig-engine-spec](docs/devlog-64-rust-twig-engine-spec.md) | Rust 全-DRAM twig engine 实现 spec + P1–P6 实现（对 gov5 字节验证、#11 绑定、StateDiff 桥接） | Design |
| [devlog-65-twig-real-data-profiling](docs/devlog-65-twig-real-data-profiling.md) | twig 引擎真实主网账户剖析（reth2k）+ value-arena 优化（−8% RSS，280 B/acct，root 不变） | Profiling |
| [devlog-68-twig-node-integration](docs/devlog-68-twig-node-integration.md) | Twig P6 持久化、mobile/FFI 验证、节点接线、mac 4-node E2E + WAL 恢复 | Architecture |
| [devlog-69-concurrency-audit](docs/devlog-69-concurrency-audit.md) | 跨 crate 并发/正确性审计：consensus 状态机+twig 边界+orchestrator 判定健全；修复 network set_validator_context 静默丢弃 + execution destroyed-then-recreated 账户误删（EIP-6780 DestroyedChanged） | Audit |
| [devlog-70-p6-node-e2e-closeout](docs/devlog-70-p6-node-e2e-closeout.md) | P6 节点 E2E 收尾：fresh 4-node Twig root 一致、WAL crash recovery、leader drain finalization；真实 8s slot profiling 另见 devlog-71 | Verification |
| [devlog-71-real-slot-profile](docs/devlog-71-real-slot-profile.md) | macOS 真实 4-node slot profiling pilot：transfer/contract-heavy + mobile sim + Twig，记录 critical-path 和采样限制 | Profiling |

### 高 TPS 调查（devlog-80→87，已收尾）

合成压力工况（7 节点、2s 出块、90k tx/块、skip-verify、deferred state-root）下定位高 TPS 墙钟尾的真因。**结论**：墙钟尾不是 EVM、不是卡死的 `building_on_parent` guard，而是 90k 压力下 reth(EL) 落后共识 **2-6 块**（head_lag p50=4/p95=6），leader 在 EL 还没追上的 head 上构建 → FCU 返回 `Syncing/no-payload` → 不广播 → 10s 超时级联。**leader 单边 backpressure 已被 A/B 数据否决**（验证者独立超时，治标更差）；真正的修复需网络可见的 view-extension 或抬高 EL 吞吐天花板。合成数 64-90k 块 TPS / 9k 持续已远超 8s-slot 生产目标，调查归档收手。

| 文件 | 内容 | 类型 |
|------|------|------|
| [devlog-80-interblock-cadence](docs/devlog-80-interblock-cadence.md) | inter-block cadence 探针：30s 尾是 harness pool-drain 假象，leader build 1.9-2.6s | Profiling |
| [devlog-81-batch-transfer-fastlane-bench](docs/devlog-81-batch-transfer-fastlane-bench.md) | pool-depth 诊断 + batch-transfer 快车道（CPU-only：批量 ecrecover 1e4-5e4× 降，48-64M transfers/s，带宽受限）| Benchmark |
| [devlog-82-continuous-cadence](docs/devlog-82-continuous-cadence.md) | per-node-continuous 重测：30s 假象消失（inter-block p95 31.7s→12.4s），暴露满池超时 | Profiling |
| [devlog-83-timeout-view](docs/devlog-83-timeout-view.md) | 满池超时=leader 侧不广播视图（81.8%）；smoking gun：reth worker 线程 tracing span panic | Diagnosis |
| [devlog-84-fix-payload-span-panic](docs/devlog-84-fix-payload-span-panic.md) | span panic 修复（n42 `Span::none()` + reth `parent: &parent_span`，0 panic）；但非 TPS 收益 | Bug Fix |
| [devlog-85-fcu-nopayload-noleaderbuild](docs/devlog-85-fcu-nopayload-noleaderbuild.md) | 真因二分：A=FCU 返回 Syncing/no-payload；B=leader 在 bg import 在途换届被迫 defer；均=EL/import 跟不上节奏 | Diagnosis |
| [devlog-86-el-headlag](docs/devlog-86-el-headlag.md) | EL head-lag 钩子量化：Syncing/no-payload 时 head_lag 稳定 2-6 块（真·多块滞后，非 1 块竞态）| Diagnosis |
| [devlog-87-el-backpressure-scheduler](docs/devlog-87-el-backpressure-scheduler.md) | EL-backpressure 调度器（flag 门控）A/B：no-gain，leader 单边延迟治标更差，默认 OFF，不并入 | Benchmark |

### Caplin EL-seam 重构（stage 3-6）

| 文件 | 内容 | 类型 |
|------|------|------|
| [devlog-88-caplin-cl-seam-stage3-6](docs/devlog-88-caplin-cl-seam-stage3-6.md) | 把共识层重构成 Caplin 式 ports-and-adapters：sink/network/EL/blob/exec-cache 全走 port trait，抽出 `n42-consensus-service` crate（硬-reth-free，允许 revm/Receipt）；行为字节级等同，212 单测+6 集成绿；E2E 待 datc 让机 | Architecture |
| [devlog-89-caplin-cl-seam-stage7-9](docs/devlog-89-caplin-cl-seam-stage7-9.md) | stage 7 observer 折叠到 ports 并入 crate；stage 8 async finalize-FCU 本已实现（flag-gated），A/B 留真机；stage 9 `EngineApiRpcExecutionLayer`（Engine-API JSON-RPC 客户端实现 ExecutionLayer）+ standalone 共识二进制（双模），含 JWT provider-feature 统一冲突的 hmac 修复 | Architecture |

### Consensus hardening

| File | Content | Type |
|------|---------|------|
| [devlog-95-quorum-n-minus-f](docs/devlog-95-quorum-n-minus-f.md) | gov5 2026H1 S1：QC/CommitQC/TC、启动门槛与动态集合重叠统一为活跃验证者集 `n-f`；协议版本 v4 | Security |
| [devlog-96-view-proof-gates](docs/devlog-96-view-proof-gates.md) | Gov5 S2: QC successor-only jumps, quorum-only timeout progression, stale-timer guard, restart CommitQC catch-up | Security |
| [devlog-97-locked-qc-build-parent](docs/devlog-97-locked-qc-build-parent.md) | gov5 S3 audit: LockedQC-authoritative leader builds, async view/parent binding, fail-closed reth defer | Security |
| [devlog-98-equivocation-crash-guards](docs/devlog-98-equivocation-crash-guards.md) | gov5 2026H1 S4：验签后且与到达顺序无关的 Proposal/R1/R2 equivocation 检测；R1/R2 双投票崩溃持久化与 fail-closed 恢复 | Security |
| [devlog-99-bad-block-cache](docs/devlog-99-bad-block-cache.md) | gov5 2026H1 S5：512-entry LRU 确定性坏块缓存，覆盖 direct/gossip/sync/catch-up/observer；暂态失败不投毒；补 envelope/payload hash 绑定 | Liveness |
| [devlog-100-gov5-sync-p0-validation](docs/devlog-100-gov5-sync-p0-validation.md) | gov5 2026H1 P0 顺序聚合验收：S1-S5 全量测试与 6 场景 E2E；修复三节点重连后 TC 缺票死锁及 Scenario 9 假绿 | Verification |
| [devlog-101-consensus-bls-batch](docs/devlog-101-consensus-bls-batch.md) | gov5 2026H1 P1-1：R1/R2 已排队票随机系数批量验签，坏签名精确回退；500 节点 QC 351.0ms→137.3ms（2.56x） | Performance |
| [devlog-102-twig-staged-flush-audit](docs/devlog-102-twig-staged-flush-audit.md) | gov5 2026H1 P1-2：审计 QMDB bin tree/Twig staged diff、WAL fsync、内存 adopt 与快照顺序；增加 WAL 写失败后 root/version 不前进且重启回到最后 durable 状态的故障注入验收 | Reliability |
| [devlog-103-state-root-hard-floor](docs/devlog-103-state-root-hard-floor.md) | gov5 2026H1 P1-3：生产链 state-root bypass 启动硬门；按确定性低频采样比对同一块的 reth PlainState 与 QMDB bin tree/Twig 叶值，发散后锁存 unhealthy/rebuild-required 并停发手机包 | Safety |
| [devlog-104-network-liveness](docs/devlog-104-network-liveness.md) | gov5 2026H1 P1-4：验证者身份绑定与指数重连、当前 view 投票幂等重发、future-timeout quorum TC 恢复及 catch-up 入站节流；Scenario 9/10 实弹 | Liveness |
| [mobileverify-gov5-comparison](docs/mobileverify-gov5-comparison.md) | gov5 mobileverify 对照：dense/delta 位图、跨 IDC 聚合、注册表承诺与 QMDB/Twig 复用边界 | Architecture |
| [devlog-105-parallel-evm-validation-order](docs/devlog-105-parallel-evm-validation-order.md) | workspace 门禁复现并修复 Block-STM validation 领取顺序早于完成顺序的竞态；强制低位前缀完成后才验证高位交易 | Safety |
| [devlog-106-mobile-evidence-bitfield-v2](docs/devlog-106-mobile-evidence-bitfield-v2.md) | P1-5 对照审计附带修复：MDBX evidence v2 显式保存稀疏手机参与位图长度，兼容读取 v1，并拒绝非规范/越界数据 | Bug Fix |
| [devlog-107-selfdestruct-mobile-replay](docs/devlog-107-selfdestruct-mobile-replay.md) | gov5 2026H1 P1-6：真实 EVM 覆盖 create/destroy/recreate、未读 slot 与 Cancun EIP-6780 分叉语义，IDC/read-log/手机重放 receipts root 一致 | Verification |
| [devlog-108-parallel-selfdestruct-shadow](docs/devlog-108-parallel-selfdestruct-shadow.md) | P1-6/跨客户端审计附带修复：Block-STM 显式传播 Destroyed/Recreated 整地址 storage wipe，修复 MVCC、输出合并与 deferred coinbase 回退 | Safety |
| [devlog-109-gov5-p1-rework-closeout](docs/devlog-109-gov5-p1-rework-closeout.md) | gov5 2026H1 P1-1～P1-6 返工收尾：批量 BLS、Twig WAL/state floor、网络恢复、mobile/SELFDESTRUCT；补 CommitQC 预提交执行谱系 sync/2，Scenario 9/10 实弹全绿 | Verification |
| [devlog-110-s5-cache-poison-hardening](docs/devlog-110-s5-cache-poison-hardening.md) | S5 CRITICAL 返工：拒绝 sender-declared hash mismatch 投毒坏块缓存，非 Valid 回收 compact output，并绑定 sidecar canonical hash 与 sync/2 帧预算 | Security |
| [devlog-111-compact-output-cache-poison](docs/devlog-111-compact-output-cache-poison.md) | v0.5.1：peer compact execution-output 不能把诚实 hash 写入 S5 坏块缓存；sidecar early-return 清理一致性 | Security |
| [devlog-112-qmdb-cross-client-bootstrap](docs/devlog-112-qmdb-cross-client-bootstrap.md) | gov5 replay-v2 QMDB portable bootstrap：跨语言 vectors、流式全历史导出/验证、87.8M slots full replay root 对拍 | Interop |
| [devlog-113-gov5-h2-observer](docs/devlog-113-gov5-h2-observer.md) | gov5 H2 七类 wire/signing/Snappy vectors 与 Rust genesis-fork observer 订阅；签名域统一前保持只读 | Interop |
| [devlog-114-h2-v4-signing-domains](docs/devlog-114-h2-v4-signing-domains.md) | H2-v4 跨语言签名域：绑定版本、阶段、chain id、genesis、view、block 与 validator changes，消除 46/78B 分歧和跨链重放 | Interop |
| [devlog-115-h2-v4-envelope-observer](docs/devlog-115-h2-v4-envelope-observer.md) | H2-v4 chain-bound envelope、Go Snappy vector 与 Rust `/n42/h2/4/ssz_snappy` 只读 observer | Interop |
| [devlog-116-h2-v4-finality-verifier](docs/devlog-116-h2-v4-finality-verifier.md) | gov5→Rust 固定 BLS CommitQC 对拍、POP/NUL ciphersuite 隔离、只读 observer finality 证明门禁 | Interop |
| [devlog-117-h2-v4-production-profile](docs/devlog-117-h2-v4-production-profile.md) | gov5 H2-v4 静态验证者生产 profile、全路径签名域、Decide 双发与 Rust 只读最终性同步目标；默认关闭并保护旧 7 节点/QMDB/archive+ 数据 | Interop |
| [devlog-118-gov5-live-interop-observer](docs/devlog-118-gov5-live-interop-observer.md) | gov5 7 节点与 Rust observer 真机 TCP/Noise/Yamux 握手、H2-v4 Decide 接收及 BLS CommitQC 验证 | Interop |
| [devlog-119-custom-qmdb-observer-bootstrap](docs/devlog-119-custom-qmdb-observer-bootstrap.md) | gov5 自定义链 replay-v2 block 49 QMDB checkpoint 接入 Rust observer 启动门禁，437 slots/34 live 同 root | Interop |
| [devlog-120-finalized-range-qmdb-anchor](docs/devlog-120-finalized-range-qmdb-anchor.md) | gov5 canonical finalized range 与 QMDB checkpoint 同链锚定；现有七节点 block 771-898 真机只读 observer 启动验收，并修复 replay-v2 block 1 零父哈希 | Interop |
| [devlog-121-gov5-compact-receipt-verification](docs/devlog-121-gov5-compact-receipt-verification.md) | Rust 解码 gov5 compact receipts、绑定 block 交易数并逐块重算 native receipt root；runtime-02 的 49 块/247 tx 跨语言通过 | Interop |
| [devlog-122-authenticated-finalized-range-materialization](docs/devlog-122-authenticated-finalized-range-materialization.md) | finalized-range 整帧认证后才物化 header/transactions/receipts，增加 256 MiB 总上限并逐块重算 Ethereum tx trie root | Interop |
| [devlog-123-replay-engine-plan-preflight](docs/devlog-123-replay-engine-plan-preflight.md) | 已认证 entries 到 Engine payload 的无副作用预检；真实 gov5 header 的零 ommers hash 与标准 Reth 不兼容时 fail closed | Interop |
| [devlog-124-gov5-h2-engine-header-profile](docs/devlog-124-gov5-h2-engine-header-profile.md) | observer-only Gov5 H2 Engine header profile：无损重建 zero-ommers、difficulty=1、bounded N42H extra；两份真实 range 共 177 块/247 tx 计划通过 | Interop |
| [devlog-125-gov5-native-execution-commitments](docs/devlog-125-gov5-native-execution-commitments.md) | Gov5 原生 receipt commitment 的执行后硬校验，以及 reth BundleState 到 replay-v2 QMDB 排序 mutation 的逐字节转换边界 | Interop |
| [devlog-126-branch-safe-qmdb-state-root](docs/devlog-126-branch-safe-qmdb-state-root.md) | Reth 2.4.1 官方 StateRootStrategy 接入 branch-safe QMDB candidate store；认证 base、精确父分支重放和 observer-only 启动门禁 | Interop |
| [devlog-127-gov5-replay-v2-execution-import](docs/devlog-127-gov5-replay-v2-execution-import.md) | Gov5 block 0 执行基线、Paris/TTD=0、归一化父链与 dirty/no-op QMDB 语义对齐；Rust 真执行 replay-v2 block 1–49/247 tx，head hash/root 完全一致 | Interop |
| [devlog-128-gov5-finalized-live-following](docs/devlog-128-gov5-finalized-live-following.md) | Rust observer 从 replay-v2 block 49 接续 Gov5 七节点：原生 block push/hash fetch、严格 RLP/commitment 校验、H2-v4 Decide 门控，真机追至 block 60/view 13 | Interop |
| [devlog-129-h2-v4-full-shadow-verification](docs/devlog-129-h2-v4-full-shadow-verification.md) | Rust observer 对 H2-v4 七类消息做 leader/member/bitmap/quorum/QC/TC/BLS 全量只读验签；临时七节点正常流量与真实 Timeout 通过，并定位远距离加入的 status-session catch-up 门槛 | Interop |
| [devlog-130-gov5-status-session](docs/devlog-130-gov5-status-session.md) | Rust observer 实现 Gov5 Status SSZ+Snappy framed 双向握手，跨语言夹具与真机会话越过 10 秒断连门限；隔离出 >512 块远距 checkpoint/range 接续门槛 | Interop |
| [devlog-131-gov5-finalized-far-catchup](docs/devlog-131-gov5-finalized-far-catchup.md) | Rust observer 从 replay-v2 block 49 完成 2,883 块单次认证追赶并与七节点在 block 3,194/hash/state root 一致；512 body 硬上限下支持远距谱系发现、正序执行与稳态跟随 | Interop |
| [devlog-132-view-bound-validator-authority](docs/devlog-132-view-bound-validator-authority.md) | QC/CommitQC 与 sync 按 certificate view 精确绑定授权验证者集；移除 bitmap 长度猜集合，旧委员会签未来 view 在共识与同步路径均 fail closed | Security |
| [devlog-133-h2-v4-mixed-participant](docs/devlog-133-h2-v4-mixed-participant.md) | H2-v4 双向混合客户端参与者：gov5 入站订阅、Rust POP 共识/QC/TC、认证后区块执行及 gov5 leader header/RLP 生产；默认关闭并隔离现有七节点 | Interop |
| [devlog-134-gov5-live-voter-and-catchup-watermark](docs/devlog-134-gov5-live-voter-and-catchup-watermark.md) | Rust 参与者在 Gov5 真机委员会完成执行门控投票；修复乱序 catch-up 子块用 Syncing 结果提前毒化 eager-import 水位 | Interop |
| [devlog-135-interop-branch-deep-audit](docs/devlog-135-interop-branch-deep-audit.md) | 合入 main 前的互操作分支深度审计：gov5 block 响应 Snappy 解压未受声明长度约束（HIGH-1）、H2 执行门控投票的 import 证据被挤出致该 view 永久不投票（HIGH-2），均已修 | Security |
| [devlog-136-h2-v4-batch-verification](docs/devlog-136-h2-v4-batch-verification.md) | H2-v4 补齐随机系数批量验签：域与单验函数绑成 Ciphersuite 值避免 fallback 用错域，实测纯验签 7 节点 4.84x／500 节点 23.18x | Performance |
| [devlog-137-branch-convergence-audit-20260807](docs/devlog-137-branch-convergence-audit-20260807.md) | 两条长期分支（gov5-live 238 提交 + security-refresh 12 提交）收敛合并到 20260804 依赖基线 + 深度审计：未认证 gossip 撤销 Gov5 fetch（高）、伪造签名钩子进生产二进制（高）、匿名 gossip 信封作用域过宽、缓存随机驱逐、清理过期 RUSTSEC ignore | Security |
| [devlog-138-gov5-h2v4-brief-followup](docs/devlog-138-gov5-h2v4-brief-followup.md) | 按 gov5 H2-v4 hand-off brief 收口：fixture CRLF 隐患 + 原始字节 SHA 门禁、补 canonical payload 检查与五条拒绝路径、v4 签名硬编码零 changes_hash（原为日志声称但代码未做，committee 变更时会与 gov5 互拒） | Interop |
| [devlog-140-erigon-borrow-20260828](docs/devlog-140-erigon-borrow-20260828.md) | 借鉴 Erigon 三月变更六项落地：QMDB WAL fsync 移出 state 锁（提交锁持有 1.49→0.42 ms）+ 持久 WAL 句柄/fsync 与 tip-cache 指标、Block-STM 执行/abort/回退计数（强制冲突每 tx 执行 12.6 次）、zstd/Snappy 上下文复用（小帧 −43%~−65%，大负载噪声内）、gov5 range 响应 256 MiB 总预算 + 全保护 live cache 不再驱逐 index 0、range 服务端每批一个 ConsistentProvider + spawn_blocking 预取、手机 witness 父块为 head 时用 tip 状态 | Performance |
| [devlog-112-dependency-refresh-reth-2.4.1](docs/devlog-112-dependency-refresh-reth-2.4.1.md) | 2026-07-21 稳定依赖刷新：固定 N42 Reth 2.4.1 配对提交，升级可独立迁移的 Cargo 依赖，并保留 replay/共识/SP1 格式钉住项 | Maintenance |
| [devlog-118-audit-and-deps-20260804](docs/devlog-118-audit-and-deps-20260804.md) | v0.5.x 收尾 4 提交增量审计（1 minor 修复：越界测试绑常量）+ reth fork 合并上游 75 提交（20260804）+ 全依赖升级（revm 42/alloy 2.3/alloy-evm 0.38/rpt 0.6/rand 0.10/lru 0.18/toml 1.1），仅 2 处 API 适配 | Audit |
| [devlog-119-post-merge-audit-20260806](docs/devlog-119-post-merge-audit-20260806.md) | 合并后审计：HIGH-1 守卫补 observer 第 5 消费点、blob 广播发送/接收尺寸漂移修复（共享常量 + 分帧）、ingest 批字节上限；compact 缓存生命周期与 twig 缓冲复用核查为清 | Audit |

### 上游借鉴与跟踪

| 文件 | 内容 | 类型 |
|------|------|------|
| [devlog-93-eth-client-survey-stage1](docs/devlog-93-eth-client-survey-stage1.md) | 调研 reth/erigon/geth 近三月更新（reth 2.0→2.3 已随 fork 获得、EIP-7928 BAL、Storage V2、Ress 无状态）；借鉴清单+效果/工作量评估；阶段一执行：geth 3 CVE + OP witness 不兼容均不适用、witness 对抗回归测试 3 个（截断/插入/code_hash 篡改，9 测试全绿）、Storage V2 经 reth CLI 透传新节点已默认 | Survey |

---

Latest testing update: [devlog-176-workspace-coverage-20260923](docs/devlog-176-workspace-coverage-20260923.md) — Rust workspace source-line coverage 73.0631%, 13 new behavior tests, reproducible 70% gate; seven socket-permission failures remain in the sandbox.

- [devlog-204-rpc-gzip-request-bodies-20261129](docs/devlog-204-rpc-gzip-request-bodies-20261129.md) — RPC accepts gzip/deflate request bodies by default (Blockscout v12); verify script gains a gzip case.
- [devlog-209-no-vote-after-timeout-20261129](docs/devlog-209-no-vote-after-timeout-20261129.md) — E7a: no Round-1 vote or CommitVote in a view after this node's Timeout; timeout view journalled in the vote log before broadcast and restored on restart. Part 2: AM42 rejoin entry (catch-up suspends votes; base timer, standing-proposal vote, Timeout only without a vote; behind leader times out at once) and the AM43 interim floor (operator floor or abstain; 32-byte vote log).
- [devlog-208-explorer-rpc-perf-20261129](docs/devlog-208-explorer-rpc-perf-20261129.md) — Blockscout indexing: per-block trace cache for debug_trace* (trace-tx 30x, byte-bounded by N42_TRACE_BLOCK_CACHE_MB, default 512) and concurrent JSON-RPC batches (default 16); byte-identical answers.
- [devlog-213-am38-leader-match-20261129](docs/devlog-213-am38-leader-match-20261129.md) — AM38 item 6 leader match: Round-1 vote refused unless leader(header.view) == leader(proposal.view) (rule label `AM38-leader`); a leader's re-proposal within its tenure stays votable.
- [devlog-214-am33b-timeout-join-20261129](docs/devlog-214-am33b-timeout-join-20261129.md) — AM33(b): f+1 verified Timeouts for the current view make a member that has not timed it out do so at once (`c += 1`, E7a journal, broadcast), on every entry path; buffered Timeouts count on entry.
- [devlog-215-am38-unpersisted-view-production-20261129](docs/devlog-215-am38-unpersisted-view-production-20261129.md) — AM38 item 9 / E15: after a failed view-change persist for view v, no build, seal or proposal in v (persist retried first; cleared once a snapshot covering v succeeds); voting unaffected.
- [devlog-216-blockscout-e2e-20261130](docs/devlog-216-blockscout-e2e-20261130.md) — Blockscout 9.0.2 end to end before/after #79: catch-up 205-215 s -> 145-150 s per-tx tracing, equal by block; head lag 0 at 30 tx/s; blockscout.env uses call_tracer and indexes internal txs.
- [devlog-217-eager-import-fork-sibling-20261130](docs/devlog-217-eager-import-fork-sibling-20261130.md) — eager import keyed by block hash: a validated late block no longer hides the re-proposal at its height (mxc3 J-n26 views 92-94 stall); build parent re-imported when the build FCU gets no payload id. mxc4b J-n26 PASS.
- [devlog-218-secret-file-permissions-20261130](docs/devlog-218-secret-file-permissions-20261130.md) — secret files (validator key, P2P key, keystore, keystore password via @file) refused unless a regular file with no group/other access, owned by the node uid; inline env secrets log a WARN. Testnet cutover security check.
- [devlog-219-v131-consensus-audit-20261130](docs/devlog-219-v131-consensus-audit-20261130.md) — v1.3.1 re-audit: N1 binds only engine-verified blocks and catch-up moves head/safe/floor only under a CommitQC; N2 forbids N42_SHARED_EXECUTION on P1; N3/N7 late/mis-signed QC adoption; N4 deferred vote re-checks the lock; N5 NewView after persist; N6 first justify kept; AM33 TimedOut kept.
- [devlog-220-n42-keygen-20261130](docs/devlog-220-n42-keygen-20261130.md) — `n42-keygen`: writes a BLS key (rejection-sampled below the group order) or a libp2p node key as a new 0600 file and prints the public value for the runbook's phase K4. Separate binary; node unchanged.
- [devlog-221-v14-draft-vectors-20261130](docs/devlog-221-v14-draft-vectors-20261130.md) — rs's v1.4 draft vectors (view report, ProposalV2, failed-aggregate cache keys) decoded with n42-26's codec, no mismatch; a Profile-2 genesis is refused (n42Profile 2 or a version-2 configDigest).
- [devlog-222-cp1-fmt03-reader-20261130](docs/devlog-222-cp1-fmt03-reader-20261130.md) — CP1: streaming FMT_03_TOMBSTONE (`N42QMDB\x03`) reader into the split QMDB tree (four n42-rs vectors match; 140M synthetic slots in 42 s, +1.3 GiB); `n42-init-snapshot --bundle` verifies an `n42-cp1-bundle/1` (genesis-set Commit QC on P+1.., header chain, FMT_03 root = header(P+1).stateRoot, dump row by row, AM10) and writes a P1 datadir at P plus QMDB base, executed fields, native headers and `cp1-anchor.json` (q); P1 node starts its QMDB base from it.

- [devlog-223-v14-items-20261130](docs/devlog-223-v14-items-20261130.md) — v1.4 on n42-26: `--consensus.vote-floor` alias, strict QC/TC decode tests, journal replay skips off-chain records, V14-3 failed-aggregate cache in the engine's QC/TC checks, V14-1 signed view report (Profile-1 floor W0+2 from 2f+1 nonce-signed reports); `view_entry.bin` entry record (written before the first signature of a view; E < S start withholds view reports; pin rollback untouched).
- [devlog-224-p1-env-allowlist-20261201](docs/devlog-224-p1-env-allowlist-20261201.md) — V14-4: a Profile-1 process accepts only allowlisted `N42_*`/`TWIG_*` names, in every `node` mode, every datadir command and `n42-init-snapshot`.
- [devlog-225-parallel-import-state-gas-20261201](docs/devlog-225-parallel-import-state-gas-20261201.md) — parallel import inclusion check follows the stock executor on EIP-8037 chains (regular and state counters).
- [devlog-226-p1-eip8037-boundary-20261201](docs/devlog-226-p1-eip8037-boundary-20261201.md) — EIP-8037 deploy-size table equals gov5 to the gas; the P1 builder packs four of five 64 KiB creates and the block imports.
- [devlog-227-deferred-check-retry-20261201](docs/devlog-227-deferred-check-retry-20261201.md) — Gap 1: on Profile 1 with the deferred check, the Round-1 vote needs the "Checked" verdict AND this node's Valid import (coordinator ruling; Phase-B vote on the check alone dropped); a Retry'd check runs again when its parent's import completes; the five unsound includability shapes get no vote.
- [devlog-228-p1-includability-final-20261201](docs/devlog-228-p1-includability-final-20261201.md) — final Profile-1 includability rule: draft check ids in the pre-vote check and the builder, binding stage (`tx_root`, `rewards_root`, `block_size`), shortcut removed, n42-rs vectors 74/74.
- [devlog-229-p1-import-rewards-20261201](docs/devlog-229-p1-import-rewards-20261201.md) — P1 import refuses a block whose withdrawals are not exactly this node's rewards (B6); pin 1e35881 checked only body-vs-header; gov5 reward vectors (16) match. Section 8: P1 rules keyed on the chain, a header without slotNumber is refused on every reth import path (B10).
- [devlog-230-upfront-cost-overflow-20261201](docs/devlog-230-upfront-cost-overflow-20261201.md) — An up-front cost (gas * fee cap + value + blob cost) over 2^256 - 1 makes the transaction invalid on every chain (coordinator ruling; vendored evm2 saturates): a guard over every handler of `N42EvmFactory`'s registry, plus pool admission; n42-rs vector `refuse_balance_value_overflow`.
- [devlog-231-evm2-vendor-upfront-overflow-20261201](docs/devlog-231-evm2-vendor-upfront-overflow-20261201.md) — Owner-approved exception to the no-vendor-edit rule (2026-12-01): n42-rs 645b174a4's evm2 repair (checked up-front cost, OverflowPaymentInTransaction) with ce2e348e2's neutral provenance; vendor tree 8a89b9c5 identical to rs; #102's guard stays as defence in depth.
- [devlog-232-p1-intake-header-gate-20261203](docs/devlog-232-p1-intake-header-gate-20261203.md) — Profile 1: the header gate (`validate_profile1_header`) on every reth intake path through one `N42Consensus::validate_header_against_parent` hook (newPayload, engine downloads after forkchoiceUpdated, devp2p sync; fail-closed without a gate), and the ungated CLI intake commands (`import`, `import-era`, `stage run/dump`, `init-state`, `download`) refused on a Profile-1 chain.
- [devlog-234-deferred-mismatch-log-20261203](docs/devlog-234-deferred-mismatch-log-20261203.md) — the cross-client `N42_DEFERRED_MISMATCH` logfmt line (n42-rs P1 draft 13.2), one per differing carried field, from one formatter at the pre-vote deferred check and the QMDB import job (range catch-up included); view and leader from the proposal path, `unknown` otherwise.
- [devlog-235-p1-vectors-r4-20261203](docs/devlog-235-p1-vectors-r4-20261203.md) — n42-rs Profile-1 vectors r4 and r5 (171). r5: vote 171/171 (node vote path 168 + 3 ruled `rewards_body`), import 171/171; both balance-saturation vectors import with the credit at 2^256 - 1 and their `expectedPostStateRoot` reproduced.
- [devlog-236-p1-check-order-rerun-race-20261203](docs/devlog-236-p1-check-order-rerun-race-20261203.md) — P1 deferred check recovers EIP-7702 authorities only in stage 3 (lazy `Authorities`), so a block refused by a cheap stateless stage costs no authority ecrecover (ids unchanged, r5 171/171); the deferred re-run cap is per block (ledger: count, one re-run in flight, stale Retry after a verdict dropped), fixing concurrent re-runs that reached 6.
- [devlog-237-qc-adopt-advances-view-20261204](docs/devlog-237-qc-adopt-advances-view-20261204.md) — Cross-client rule: adopting a verified QC (a `commit_qc/1` answer, the CP1 anchor Commit QC at a journal-less start, stored by the init) moves the view to qc.view+1 through the journalled QC jump, floors kept; a peer's Status head above the head starts range catch-up (enforce only, hint-only height, bounded attempts per peer), fixing the CP1 cold-start stall.
- [devlog-238-qc-jump-epoch-flood-20261204](docs/devlog-238-qc-jump-epoch-flood-20261204.md) — A QC jump from view 8 to 14,701,377 (epochLength 200) crossed 73,506 epoch boundaries one by one, emitting an EpochTransition each into the bounded output channel; the channel filled and the jump failed half-applied (lock raised, epoch partly advanced, view 8) for over two minutes. The epoch manager now advances to the target epoch in one bounded step, an EpochTransition is emitted only on a membership change, the jump and every view advance reserve their outputs before changing state, and catch-up epoch advances are O(1).
- [devlog-239-cp1-pivot-fields-restart-20261204](docs/devlog-239-cp1-pivot-fields-restart-20261204.md) — A CP1-started node refused to restart 283 blocks after its pivot: opening executed_fields.log keeps only the newest 256 blocks in memory, so the pivot (record 0) was evicted, and compaction (4096 to 1024 records) would drop it from disk too. The registry now pins genesis and the CP1 pivot (never evicted, rewritten first by compaction); a log that already lost the pivot is repaired from header P+1 in the native header store, else the start is refused.
- [devlog-240-p1-no-seal-before-propose-20261204](docs/devlog-240-p1-no-seal-before-propose-20261204.md) — Key 3 sealed and published two different Profile-1 blocks for view 14,702,201 (0x8d5d1afa… after its own Timeout, 0x9b2d5d65… after a restart at or below its floors) because the orchestrator built, sealed and broadcast before the engine refused BlockReady. The leader now asks a pure `may_propose` (the exact BlockReady rules) before building, reserves the view durably (vote-log watermark, fsync) before the build, asks a seal permit before sealing, and publishes body, sidecars and Gov5 copy only after the engine signed the Proposal; a restart never re-seals a reserved view.
- [devlog-241-low-severity-followups-20261204](docs/devlog-241-low-severity-followups-20261204.md) — Follow-ups: a seal retry with a different header QC is refused once the view's seal is confirmed (test only); the TC path makes the leader's entry record durable before the lock moves; the leader's Decide is sent with backpressure instead of dropped on a full priority channel; executed-fields directory fsync errors propagate, a start-up scan log line, the epoch-staging warn is once per epoch, and `n42_epoch_transitions_total` is renamed `n42_epoch_membership_changes_total`.
- [devlog-242-consensus-backlog-20261205](docs/devlog-242-consensus-backlog-20261205.md) — Review backlog: the engine records its Proposal only after the emit (a lost Proposal's block is never published); a seal grant reaching a cancelled build task is released (`PendingSealPermit`); view-report events wait in the bounded data backlog instead of being dropped; validator-change staging runs before the commit and durable lock (a refused transition commits nothing); a refused CP1 anchor adoption is retried (bounded); the f+1 weak-sync join's journal-before-broadcast order is pinned; a lost view after a signed seal is documented as by design.
- [devlog-243-persist-consecutive-timeouts-20261205](docs/devlog-243-persist-consecutive-timeouts-20261205.md) — The pacemaker back-off count `c`, already persisted with the entered view in `consensus_state.json` (AM38 item 9), now arms the first timer after a restart: the recovered engine arms `timeout(c)` (capped at 128) and the AM42 start entry keeps it instead of re-arming the base timeout; a catch-up return still arms the base. A snapshot without the field reads `c = 0`. Liveness only.
- [devlog-244-timeout-count-durable-20261205](docs/devlog-244-timeout-count-durable-20261205.md) — The back-off count `c` a timer expiry raised is fdatasynced to `timeout_count.bin` before that view's Timeout watermark (so before the Timeout is signed); the snapshot records the counted view its `c` reflects, and a restart takes the journal's `c` only when it is newer. A crash after Timeout(v) and before a TC no longer restarts one lower; repeats and the AM42 announce (which does not count) write nothing. `vote_log.bin` formats unchanged. Liveness only.
- [devlog-245-view-cert-tc-gap-20261205](docs/devlog-245-view-cert-tc-gap-20261205.md) — TC gap (cross-client rule draft 3): `/rpc/view_cert/1/ssz_snappy` (8-byte view request; `0x00 ‖ kind ‖ changes_hash ‖ len ‖ cert`, cap 1329, or `0x03 0x00`). The server answers members only, once per member and second, with its highest-`enter()` verified certificate (QC on a tie), even under E < S. The client asks (a) each member once in the AM42 start view after the AM42 Timeout and (b) at 1/3/7 s then every 8 s after each own Timeout, with any view change cancelling. Replies go through the gossip path (PrepareQC/Decide; the NewView TC path shared via `enter_view_by_received_tc`). Ruling A: one rule refuses a non-zero H2-v4 changes_hash on every Commit-domain path before pairing (`verify_h2_v4_commit_qc_with_changes` deleted; gov5 finality fixture now refused); schema-1 V14 fixture retired.
- [devlog-246-rpc-tags-cold-start-20261205](docs/devlog-246-rpc-tags-cold-start-20261205.md) — eth RPC `safe`/`finalized` after a cold start (PR-A): CP1 init stores reth's safe = finalized = P; the E14 persisted source falls back to reth's database tip while the persisted marker is empty; one startup forkchoice update names the restored committed head (never a new canonical block); per-tag high-water marks seeded from reth's stored tags keep both tags from moving back (P after a bundle start). Numbered 246 to leave 245 to the parallel PR-B.
- [devlog-247-rpc-latest-committed-20261205](docs/devlog-247-rpc-latest-committed-20261205.md) — JSON-RPC `latest` is the consensus-committed head (PR-B, option 2): the orchestrator publishes the head whose commit was finalized (`committed_head`), and one resolver feeds a middleware that rewrites `latest`/omitted blocks to it. Numbers above it answer as missing blocks, log ranges are clamped, log/block filters poll up to it, and `newHeads`/`logs` subscriptions emit each committed block once, in order. `pending`/`safe`/`finalized` and by-hash requests are unchanged; no EL build or import change.

New entries: append to the corresponding category file, or create a new numbered file (e.g., `devlog-57-xxx.md`) in `docs/`.
