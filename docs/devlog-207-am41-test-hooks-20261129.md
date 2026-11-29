# devlog-207：AM41 生产 Profile-1 二进制不含故障注入代码（2026-11-29）

标准修订 AM41（n42-rs `docs/MIXED_PRODUCTION_STANDARD.md`）要求：

1. 生产 Profile-1 二进制不含任何故意偏离协议的注入路径；注入只在构建期开关后面（n42-26：cargo feature `test-hooks`）。
2. 运行期门槛不得放行 Profile-1 链 1144；注入轮次用共享测试链 4242（item 5）。
3. 没有构建期开关时，设置注入变量或参数要被拒绝并记录，绝不静默生效。
6. Profile 1 默认构建拒绝把头回退到已提交头之下的 rewind RPC（debug_setHead 之类），只在 test-hooks 下可用。

## 设计决策

- **门槛统一为"只放行 4242"**：PR #73 的 gossip 注入只拒绝 1144。AM41 item 5 规定 4242 是唯一注入链，
  所以把门槛改成白名单：`n42_network::test_hooks::admit(chain_id, compiled)` 只在
  `compiled && chain_id == TEST_CHAIN_ID(4242)` 时放行，其他一律 `HookRefusal::NotTestChain(chain_id)`
  （原 `ProductionChain` 变体改名）。白名单比黑名单安全：未来新增的生产链 id 不用再记得加进拒绝表。
- **门槛与拒绝日志放在 n42-network**：它是所有需要注入的 crate（consensus-service、n42-node、node-bin）
  共同的最低依赖，且已有 `test-hooks` feature。`log_refusal` 统一打印
  `fault-injection variable refused and ignored`（target `n42::test_hooks`），默认构建也保留，满足 item 3。
- **qualification 钩子启动时一次性武装**：`qualification_abort_at` 的 6 个调用点（共识服务 5 处 + QMDB commit 1 处）
  拿不到链 id。改为 `n42_consensus_service::test_hooks::arm_from_env(chain_id)` 在 node-bin 读到 genesis 后、
  任何持久化边界之前调用一次：解析两个变量、过门槛、记录 ARMED 或拒绝日志，把结果存进 `OnceLock`/`AtomicBool`。
  调用点只查静态量。未调用 `arm_from_env` 的进程（如 `n42-qmdb-replay`）永远不武装。
- **无 feature 时注入体不存在**：`abort_at` 是空的 `#[inline(always)]` 函数；forge 分支与
  `BlsSecretKey` 导入整体 `#[cfg(feature = "test-hooks")]`；ARMED 日志分支也加 cfg，
  所以注入专属的日志文本不进默认二进制（见下方 strings 计数）。
- **forge 从 `debug_assertions` 改为 `test-hooks`**：原来 debug 构建无条件可用、release 不可用。现在 debug 构建也需要
  feature 和 4242。之前的注释已经说明"仅凭环境变量不安全"，现在多了链门槛。
- **未知值拒绝而非休眠**：`N42_QUALIFICATION_ABORT_AT` 只接受 5 个已知边界名
  （`commit_qc_persisted`/`vote_persisted`/`block_journal_synced`/`execution_validated`/`qmdb_committed`），
  拼错就按 `Malformed` 拒绝并记录；`N42_QUALIFICATION_FORGE_CONSENSUS` 只接受 `1`。原实现拼错会静默不生效，
  测试轮会误以为注入了。
- **rewind**：n42 自定义 RPC（`n42_*`）没有任何 rewind / setHead 方法；reth v2.11 的 `debug_setHead`
  实现为空操作（`Ok(())`，见 `reth/crates/rpc/rpc/src/debug.rs` `debug_set_head`），不需门槛。
  唯一能让在线节点把规范头退回祖先的是 reth 参数 `--engine.allow-unwind-canonical-header`（Engine API
  forkchoice 指向规范祖先时回退）。Profile-1 genesis 上若该参数打开且门槛不放行，节点记录拒绝并通过
  `builder.config_mut()` 把它关掉，而不是退出（与环境变量"refused and ignored"一致）。
  非 Profile-1 链保持原语义（AM41 item 6 只约束 Profile 1；ETH EL+CL 路线不受影响）。

考虑过的替代：
- 每个调用点自己读环境变量再查链 id——调用点拿不到链 id，且重复 6 份。
- 在 n42-node crate 也加 `test-hooks` feature——不需要，它只调用 consensus-service 的 `abort_at`，
  行为随 consensus-service 的 feature 统一。
- rewind 参数遇到拒绝直接退出——会让一个误留在 unit 文件里的参数阻止 validator 启动；关掉并告警更符合 item 3。

## 实施细节

| 文件 | 变化 |
|---|---|
| `crates/n42-network/src/test_hooks.rs` | 新增 `TEST_CHAIN_ID`、`admit`、`log_refusal`、`read_env`；`HookRefusal::ProductionChain` → `NotTestChain`；gossip ARMED 分支 cfg 化；新测试覆盖 1144/1/1337/4241/4243/0 都被拒 |
| `crates/n42-consensus-service/src/test_hooks.rs`（新） | `ABORT_AT_ENV`、`FORGE_CONSENSUS_ENV`、`ABORT_POINTS`、`resolve_abort_at`、`resolve_forge_consensus`、`arm_from_env`、`abort_at`、`forge_consensus_armed`；4 个单测（含 `#[cfg(not(feature))]` 的默认构建拒绝测试） |
| `crates/n42-consensus-service/src/lib.rs` | 删除 `qualification_abort_at`，导出 `test_hooks` |
| consensus-service 5 个调用点、`crates/n42-node/src/qmdb_state_root.rs` | 改调 `test_hooks::abort_at`；删除 n42-node 里的重复实现 |
| `crates/n42-consensus-service/src/orchestrator/mod.rs` | forge 分支 `debug_assertions` → `feature = "test-hooks"` + `forge_consensus_armed()` |
| `bin/n42-node/src/main.rs` | genesis 安装后 `arm_from_env(chain_id)`；Profile 1 上 `--engine.allow-unwind-canonical-header` 过门槛 |
| `crates/n42-consensus-service/Cargo.toml` | `test-hooks = ["n42-network/test-hooks"]` |
| `bin/n42-node/Cargo.toml` | `test-hooks = ["n42-network/test-hooks", "n42-consensus-service/test-hooks"]` |

构建测试二进制：`cargo build --release -p n42-node-bin --features test-hooks`，并用 chainId 4242 的 genesis。

## 注入/降级/配置分类表

扫描范围：workspace 内 `crates/`、`bin/` 的全部 `env::var*("N42_…")`（约 250 个变量）、clap 参数、`n42_*` RPC 方法，
以及 reth 暴露的 debug/engine 能力。`bin/n42-stress`、`n42-mobile-sim`、bench/fixture 工具不是 Profile-1 节点二进制，
只列出与节点相关的项。行号为本分支提交时。

### 注入钩子（已门控：test-hooks + 4242）

| 开关 | 位置 | 行为 | 处理 |
|---|---|---|---|
| `N42_TEST_GOSSIP_OVERSIZE_AT_S` | `crates/n42-network/src/test_hooks.rs`（解析）；`bin/n42-node/src/main.rs:3674` | 发送一帧超大 gossip，制造半关闭链路 | PR #73 已在 feature 后；门槛由"拒 1144"改为"只放行 4242" |
| `N42_QUALIFICATION_ABORT_AT` | `crates/n42-consensus-service/src/test_hooks.rs`；调用点 `persistence.rs:598,630`、`orchestrator/consensus_loop.rs:873`、`orchestrator/execution_bridge.rs:1670`、`orchestrator/mod.rs:2435`、`orchestrator/range_import.rs:834`、`crates/n42-node/src/qmdb_state_root.rs:1555` | 在持久化边界后 `abort()` | **原先编进 release**；现 feature + 4242，默认构建记录拒绝 |
| `N42_QUALIFICATION_FORGE_CONSENSUS` | `crates/n42-consensus-service/src/orchestrator/mod.rs:2577` | 用固定外来密钥签自己的共识消息 | 原 `debug_assertions`；现 feature + 4242 |
| `--engine.allow-unwind-canonical-header`（reth CLI） | `bin/n42-node/src/main.rs:1959` | Engine API FCU 指向规范祖先时回退规范头 | Profile 1 上门控：不放行则拒绝、告警并强制关闭 |

### 允许的运行降级（保留，记录）

| 开关 | 位置 | 说明 |
|---|---|---|
| `N42_DISABLE_TX_FORWARD` | `crates/n42-consensus-service/src/orchestrator/mod.rs:5192` | 交易只进本地池不转发 leader；不影响共识正确性 |
| `N42_DISABLE_MOBILE_PACKETS` | `crates/n42-consensus-service/src/orchestrator/mod.rs:2678` | 不生成手机验证包；手机不在共识关键路径 |
| `N42_BLOCK_DIRECT_ONLY` | `crates/n42-consensus-service/src/orchestrator/execution_bridge.rs:2972` | 区块只走直连通道不走 gossip 回退；传输选择 |
| `N42_ENABLE_TX_GOSSIP`（不设即关） | `crates/n42-network/src/service.rs:1696` | 交易 gossip 开关 |
| `N42_NO_AUTO_CONNECT` | `bin/n42-node/src/main.rs:3806` | 不主动拨号 validator 对端（运维拓扑） |
| `N42_OPEN_VERIFICATION` | `crates/n42-node/src/mobile_bridge.rs:254` | 接受未注册手机验证者；手机路径，不进共识 |
| `N42_MIN_ATTESTATION_THRESHOLD` | `crates/n42-consensus-service/src/consensus_state.rs:217` | 手机证明聚合阈值；不进共识 |
| `N42_BLOCK_GOSSIP_FALLBACK_DELAY_MS` | `.../execution_bridge.rs:2949` | gossip 回退发布延迟，上限 2 s；性能调参 |
| `N42_STARTUP_DELAY_MS`、`N42_MIN_PROPOSE_DELAY_MS` | `orchestrator/mod.rs:3000`、`orchestrator/consensus_loop.rs:86` | leader 预热 / 最小提案延迟；本节点自身节奏，Profile-1 节奏参数（`N42_BLOCK_INTERVAL_MS` 等）已由 AM10 禁止 |
| `N42_NETWORK_SEND_TIMEOUT_MS` | `crates/n42-network/src/service.rs:524` | 发送超时调参 |
| `N42_GRAFT_NO_CACHE`、`N42_INGEST_CREDIT_PROBE` | `crates/n42-node/src/parallel_payload.rs:415`、`crates/n42-node/src/ingest.rs:571` | 关缓存 / 入口限流探针；性能测量 |

### 已由其他机制拒绝（不属注入，未改）

| 开关 | 位置 | 现有拒绝 |
|---|---|---|
| `N42_SKIP_STATE_ROOT`、`N42_DEFER_STATE_ROOT`、`N42_SKIP_TX_VERIFY` | `bin/n42-node/src/main.rs:1977-2005`；`crates/n42-chainspec/src/profile1/mod.rs:170-172` | AM10 `PROFILE1_FORBIDDEN_ENV`：Profile-1 genesis 拒绝启动；其他链还需 `N42_ALLOW_BENCH_MODE` 与 bench 链 id |
| `N42_COLOCATED_VOTE`、`N42_QMDB_ADOPT_BUILT`、`N42_LEADER_INSERT_EXECUTED`、`N42_SYNC_ANCHOR`、`N42_MAX_EMPTY_SKIPS` 等 | `crates/n42-chainspec/src/profile1/mod.rs:151-189` | 同上（AM10/AM19 禁止表） |
| `N42_GOV5_*`（含 `N42_GOV5_STATE_ROOT_TRUST`） | `bin/n42-node/src/main.rs:2417` 等 | 前缀禁止 |
| `N42_BENCH_UNSAFE`、`N42_INGEST_VERIFY`、`N42_FRAME_GATEWAYS` | `bin/n42-node/src/main.rs:1857`；`crates/n42-tx-types/src/sender_cache.rs:111` | 信任型入口需显式确认，否则退出 |
| `N42_ALLOW_DETERMINISTIC_P2P` | `bin/n42-node/src/main.rs:2496` | 确定性 P2P 身份；Profile 1 由对端绑定约束 |

### 良性配置 / 诊断

其余变量（端口、路径、密钥文件、线程数、缓存大小、QUIC/gossip mesh 参数、ZK、twig/JMT、pprof/heap profile、
`N42_QMDB_DEBUG_ROOT`（`crates/n42-node/src/qmdb_state_root.rs:2725`，只打印 QMDB 操作）、`N42_FINALIZE_ON_TIP_CHAIN`
等实现路径选择）不改变协议行为，归为配置。

### RPC

- `n42_*` 命名空间（`crates/n42-node/src/rpc.rs`）：health/status/proof/zk 查询、`submitAttestation`、
  `proposeAddValidator`/`proposeRemoveValidator`（admin token）。没有 rewind、setHead 或注入方法。
- reth `debug_setHead`：v2.11 为空操作。`debug` 命名空间本身默认不开（HTTP RPC 默认关）。
- 离线 CLI `n42-node stage unwind` 等 reth 维护子命令：要求节点停机、直接改数据库，不是在线 RPC；本次未门控，
  见后续计划。

## 验证

- strings 计数（release，`n42-node`，`grep -c` 每条注入专属文本 / 拒绝文本）：见下节"阶段完成状态"。
- `cargo clippy -p n42-network -p n42-consensus-service -p n42-node -p n42-node-bin --all-targets -- -D warnings`，
  有无 `--features test-hooks` 均通过（只有 ../reth 的 warning）。
- `cargo test --lib`：n42-network、n42-consensus-service、n42-node，有无 feature 各一轮。

## 遇到的问题

- 默认构建 n42-node 的两个 QMDB 测试（`persistent_recovery_replays_large_history_without_full_undo_stack`、
  `default_cancun_qmdb_fast_and_parallel_match_interpreter_and_restart`）在本机失败，原因是
  `Disk quota exceeded (os error 122)`（tmp 配额，与本改动无关）；单独重跑第一个通过，test-hooks 一轮两者都通过。
- 同一 `CARGO_TARGET_DIR` 由多个 worktree 共享，release 构建前 touch 全部源文件，避免旧 rlib。

## 阶段完成状态

见本文件末尾"结果"一节。

## 后续计划

- 测试轮 genesis 统一用 chainId 4242；AM37 mislabel/equivocation 腿和矩阵 C 组记录写明所用 test-hooks 二进制（item 4）。
- 评估是否让 reth 离线子命令（`stage unwind`、`stage drop`）在 Profile-1 数据目录上要求 test-hooks 或显式确认。
- CI 加一步：默认 release 构建后 `strings | grep` 注入文本，计数非零即失败。

## 结果（2026-11-29）

release `n42-node`（`cargo build --release -p n42-node-bin --bin n42-node`，构建前 touch 全部源文件），
`strings | grep -c`：

| 文本 | 默认 | `--features test-hooks` |
|---|---|---|
| `TEST HOOK ARMED`（4 处 ARMED 日志，strings 合并为 3 行） | 0 | 3 |
| `aborting after durable boundary` | 0 | 1 |
| `n42-qualification-forged-consensus`（forge 签名消息） | 0 | 1 |
| `TEST HOOK: published an oversized gossip frame` | 0 | 1 |
| `oversized frame: no gov5 block topic` | 0 | 1 |
| `fault-injection variable refused and ignored`（拒绝日志，两者都应有） | 1 | 1 |
| `N42_QUALIFICATION_ABORT_AT` / `N42_QUALIFICATION_FORGE_CONSENSUS` / `N42_TEST_GOSSIP_OVERSIZE_AT_S`（变量名，用于拒绝） | 1/1/1 | 1/1/1 |

测试与 lint：

- `cargo test --lib -p n42-network -p n42-consensus-service -p n42-node`：默认 410 / 280 / 314+2 失败（tmp 磁盘配额，见上），
  `--features test-hooks` 409 / 279 / 316 全通过；`cargo test -p n42-node-bin --bins` 全通过。
- clippy `--all-targets -D warnings`（同上四个包），有无 feature 均通过。

计划项：

- [x] 门槛泛化为只放行 4242，gossip 钩子与测试随之更新
- [x] `N42_QUALIFICATION_ABORT_AT` 移入 test-hooks + 4242，默认构建记录拒绝
- [x] `N42_QUALIFICATION_FORGE_CONSENSUS` 从 debug-only 移入 test-hooks + 4242
- [x] 全仓 env/CLI/RPC 扫描与分类表
- [x] rewind：`n42_*` 无此方法，`debug_setHead` 空操作；`--engine.allow-unwind-canonical-header` 在 Profile 1 上门控
- [x] feature 透传（n42-consensus-service、n42-node-bin），strings 验证
- [ ] 未在实际节点上跑一次"默认构建 + 注入变量"的启动日志验证（由单测覆盖解析与拒绝）
