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
- 离线 CLI `n42-node stage unwind` 等 reth 维护子命令：见下节"离线回滚子命令"（Profile 1 上拒绝）。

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
- [x] 离线回滚子命令：Profile 1 上拒绝（见下节），日志目录与 reth datadir 不相交由测试证明
- [x] 实际节点验证（4242 临时链，见文末"运行验证"）

## 离线回滚子命令（2026-11-29 补充）

### 两条裁决

1. 标准 owner：停机节点上的离线 `stage unwind/drop` 是运维工具，不是故障注入，AM41 下保留；但在 Profile 1 上不得
   触碰 AM35 vote/lock 日志与 E7a 超时 view，回滚后节点重新取已提交块并保持 lock。
2. AM41 附注（n42-rs main e995422d9）：不能把状态承诺（QMDB）与区块库一起回滚的回滚工具，在 Profile-1 数据目录上
   必须拒绝，而不是让两者分开。

第 2 条优先：n42-26 的这些子命令不回滚 QMDB（证据见下），所以在 Profile 1 上一律拒绝；第 1 条的"日志不被触碰"
对仍允许的场景（非 Profile-1 链，以及 Profile 1 上的只读子命令）用测试证明。

### 共识日志与 QMDB 的位置

全部在 `N42_DATA_DIR`（默认 `./n42-data`，`bin/n42-node/src/main.rs` 读取），与 reth `--datadir` 是两个独立参数：

| 文件 | 内容 |
|---|---|
| `vote_log.bin` | AM35 投票日志（`persistence.rs` vote log） |
| `locked_qc.bin` | 持久化 lock（`durable_lock_path`，与 vote_log 同目录） |
| `consensus_state.json` | view 快照：`current_view`、`consecutive_timeouts`（E7a/AM38 第 9 项的超时 view）、`locked_qc`、`last_committed_qc`、`last_voted_view` 等 |
| `blocks.journal`、`native_headers.store` | AM35 区块日志、Profile-1 原生头 |
| `gov5_qmdb_branches.bin` + `.wal` + `.replay.base.qmdb` | QMDB 状态承诺（`load_profile1_execution_base`） |

reth 的 `stage`/`db`/`prune` 等子命令由 `Cli::run` 分派到 reth 自己的 `EthereumNode` 组件
（`reth/crates/ethereum/cli/src/app.rs` `run` → `run_commands_with`），不经过 N42 的启动闭包，也不读
`N42_DATA_DIR`；它们只打开 `--datadir` 下的 `db/`、`static_files/`、`rocksdb/`（`ChainPath::{db,static_files,rocksdb}`）
和 `reth.toml`。所以代码上不存在从这些子命令到共识日志或 QMDB 的路径——这也正是 QMDB 不会被一起回滚的原因。
`scripts/testnet.sh` 把两者设成同一目录，此时只靠文件名区分，测试按这一最坏布局做。

### 证据：4242 临时链上的不一致（拒绝前的二进制 e5a8f24）

临时 Profile-1 链：V1 genesis 改 chainId 4242、timestamp 取当前，4 个 validator 中跑 0–2（quorum 3），
端口 26600+（`ss -ltn` 检查空闲），CPU 100–127，数据在 `/data/n42-build/am41-unwind-scratch`（用完删除）。

1. 出到块 7 后按已验证 pid SIGINT 停三个节点。node0：MDBX `Finish=7`；`consensus/` 下全部文件记 sha256。
2. `n42-node stage unwind --datadir node0/reth --chain genesis.json num-blocks 3`：
   - 退出报错：`stage encountered an error in block #4: validation error: mismatched block state root: got 0xd381a2b0…
     expected 0x91b426ab…`（`MerkleUnwind` 用 MPT 根对比 header 里的 QMDB 根，必然失败）；
   - 失败前已经提交了部分 stage：`Finish/MerkleExecute/AccountHashing/StorageHashing/IndexAccountHistory/
     IndexStorageHistory/TransactionLookup/Prune = 4`，而 `Headers/Bodies/SenderRecovery/Execution/MerkleUnwind = 7`；
   - `consensus/` 下的 QMDB（`gov5_qmdb_branches.*`，head 仍是块 7）与日志 sha256 完全不变。
3. 用同一二进制重启 node0：reth 启动的一致性检查再次尝试 `Unwinding{stage=Finish}`，同样
   `Failed to verify block state root!` → `shutting down due to error`，节点无法启动（node1/2 照常在块 7）。

即：reth 的回滚工具在 Profile 1 上既回滚不了 QMDB，自身也无法完成，留下一个 MDBX 各 stage 不一致、
QMDB 在旧 head、且无法启动的数据目录。

### 处理

- `bin/n42-node/src/main.rs`：`Cli::parse()` 拆成 `CommandFactory::command().get_matches()` +
  `FromArgMatches`，先取子命令路径（reth 的 `db::Command.command` 是私有字段，只能从 `ArgMatches` 读），
  命令的 chain spec 带 `config.n42Profile` 时，`stage unwind`、`stage drop`、`stage run`（先 unwind 其区间）、
  `db clear`、`db drop` 以退出码 2 拒绝，消息：
  ``error: `stage unwind` is refused on a Profile-1 chain (AM41): it rolls back the block DB but not the QMDB
  state commitment under N42_DATA_DIR, which would leave the two apart. Resync the node or restore both from one
  snapshot instead.``
  在打开任何数据库之前拒绝。所有构建都拒绝（一致性规则，不是注入门槛；test-hooks + 4242 也不放行）。
  与 AM39 分支（`feat/am39-config-rules`，未合并，整体拒绝 Profile 1 上的 `db`）相互独立。
- 仍允许与离线写入（import 等）：见下节"离线写入：完整拒绝表"。

### 测试

- `bin/n42-node/tests/am41_rollback.rs`（运行真实 `n42-node` 二进制）：
  - `profile1_refuses_rollback_subcommands_before_opening_anything`：chainId 1144 与 4242 的 Profile-1 genesis，
    6 种回滚调用都以退出码 2 和 AM41 消息拒绝，reth datadir 未被创建，`N42_DATA_DIR` 下 7 个共识/QMDB 文件字节不变；
    之后 `init` 与 `db path` 仍成功且文件不变。
  - `allowed_rollbacks_leave_the_consensus_journal_untouched`：`--chain dev`，`N42_DATA_DIR` 与 `--datadir`
    为同一目录（最坏布局），`init`、`stage drop headers`、`stage unwind to-block 0`、`db clear mdbx Headers`
    都成功，7 个文件字节不变，目录里只多出 reth 自己的条目（`db`、`static_files`、`rocksdb`、`reth.toml`…）。
    属于"结构上不相交"一类：这些子命令只拿到 reth 的 datadir、不执行任何 N42 代码，测试同时验证了同目录时的行为。
    （`stage drop execution` 在只有 genesis 的库上 reth 自身就失败，故用 `headers`。）
- `main.rs` 单测 `profile1_refuses_only_the_rollback_subcommands`：拒绝表与放行表。

### 运行验证（新二进制，同一临时链）

- 回滚拒绝：在完好的 node1 数据目录上，默认与 test-hooks 两个 release 二进制对 `stage unwind num-blocks 3`、
  `stage drop headers`、`stage run --from 1 --to 2 execution`、`db clear mdbx Headers`、`db drop --force`
  全部退出码 2、打印 AM41 消息；之后 MDBX `Finish/Execution/Headers = 7` 不变，`consensus/` 文件 sha256 不变。
- 注入拒绝：默认构建 node1 带 `N42_QUALIFICATION_ABORT_AT=vote_persisted`、`N42_QUALIFICATION_FORGE_CONSENSUS=1`、
  `N42_TEST_GOSSIP_OVERSIZE_AT_S=30` 启动，日志三行
  `fault-injection variable refused and ignored env=… refusal=NotCompiled chain_id=4242`，节点正常运行。
- 注入武装：test-hooks 构建同链带 `N42_QUALIFICATION_ABORT_AT=vote_persisted`，日志
  `TEST HOOK ARMED: the process aborts after this durable boundary … chain_id=4242`（只有两个节点在线，没有达到投票，未触发 abort）。
- 新 release strings：`is refused on a Profile-1 chain (AM41)` 默认 1 / test-hooks 1；注入文本计数与上表相同（默认 0）。
- 临时数据 5 MB，二进制与数据目录已删除。

## 离线写入：完整拒绝表（2026-11-29 第二次补充，PR #81）

### 裁决

任何让 MDBX 前进而 QMDB 不同步前进的离线写入（import、import-era、init-state 等）在 Profile-1 数据目录上
以退出码 2 拒绝、且在打开任何东西之前；唯一例外是同时写 QMDB 的正常 Profile-1 导入路径（若存在）。
随后与 n42-rs（分支 `fix/p1-offline-unwind`）对齐：`prune` 也拒绝（它离线写 MDBX 历史）。

### 路由与 QMDB

`n42-node` 的 CLI 是未扩展的 `reth_ethereum_cli::Cli<N42ChainSpecParser>`（`bin/n42-node/src/main.rs:2005`，
无 `Ext` 子命令）。除 `node` 外的所有子命令都由 `Cli::run` → `run_commands_with` 分派到 reth 自己的
`EthereumNode` 组件（`reth/crates/ethereum/cli/src/app.rs:68-86`、`:198-213`），不经过 N42 启动闭包。
QMDB 只在 `node` 的启动闭包里由 `load_profile1_execution_base` 打开和写入（`main.rs:2343`，路径
`N42_DATA_DIR/gov5_qmdb_branches.bin`）。因此 **reth CLI 中不存在同时写 QMDB 的 Profile-1 导入路径**；
Profile-1 节点只通过运行中的节点（区块导入/range catch-up 每块提交 QMDB）获取区块。
`n42-init-snapshot` 是单独的二进制（gov5 状态快照初始化），不是 `n42-node` 子命令，不在本表内。

`init` 保持允许：`InitCommand::execute`（`reth/crates/cli/commands/src/init_cmd.rs:21-35`）只经
`EnvironmentArgs::init(RW)` 写 genesis 块；节点启动时 `load_profile1_execution_base` 由同一 genesis 构建
QMDB 的 genesis base，两者一致（临时 4242 链即从空目录由节点自身 init 并正常出块）。

### 表（Profile-1 genesis；非 Profile-1 链全部照旧）

| 子命令 | reth 打开方式 | 处理 | 理由 |
|---|---|---|---|
| `stage unwind` | RW | 拒绝（rollback 文案） | 回滚 MDBX，QMDB 不动；实测半途失败并使节点无法启动 |
| `stage drop` | RW | 拒绝（rollback） | 删除 stage 表/静态文件 |
| `stage run` | RW | 拒绝（rollback） | 先 unwind 区间再重跑 |
| `db clear` / `db drop` | RW | 拒绝（rollback） | 删表/删库 |
| `import` | RW（`import.rs:59`） | 拒绝（advance 文案） | RLP 区块写入 MDBX，不写 QMDB |
| `import-era` | RW（`import_era.rs:93`） | 拒绝（advance） | 同上 |
| `init-state` | RW（`init_state/mod.rs:78`） | 拒绝（advance） | 状态 dump 写入 MDBX 某高度 |
| `download` | 写 datadir | 拒绝（advance） | 用快照替换 MDBX/静态文件 |
| `db stage-checkpoints set` | RW | 拒绝（advance） | 直接改 stage checkpoint（可移动 Finish） |
| `prune` | RW（`prune.rs:38`） | 拒绝（advance 文案） | 离线写 MDBX 历史，与 n42-rs 对齐 |
| `init` | RW | 允许 | 只写 genesis，与 QMDB genesis 一致 |
| `db stats/list/get/path/checksum/version/static-file-header/stage-checkpoints get/prune-checkpoints get/settings get/account-storage/state/diff/copy` | RO / 读 | 允许 | 只读（`copy` 写到别处） |
| `db prune-checkpoints set`、`db settings set`、`db repair-trie`、`db migrate-v2` | RW | 允许（记录） | 不移动 head；n42-rs 对齐表未列，留作后续评估 |
| `stage dump` | 源库 RW（`stage/dump/mod.rs:129`，仅 reth 打开时的一致性修复）、写 `--output-datadir` | 允许 | 不改节点数据 |
| `re-execute` | RO（`re_execute.rs:91`） | 允许 | 已确认只读 |
| `export-era` | RO（`export_era.rs:97`） | 允许 | 只读 |
| `dump-genesis`、`config`、`p2p`、`snapshot-manifest` | 不开库 | 允许 | 不写节点数据 |
| `import-receipts` | — | 不存在 | 只在 op-reth CLI 中；n42-node 未暴露 |

拒绝文案均含 `refused on a Profile-1 chain (AM41)`：rollback 类为 "it rolls back the block DB but not the QMDB
state commitment …"，advance 类为 "it writes the block DB offline without the QMDB state commitment … Let the
node sync the blocks, or restore both from one snapshot instead."

### 测试

- `am41_rollback.rs::profile1_refuses_rollback_subcommands_before_opening_anything`：在 1144 与 4242 两个
  Profile-1 genesis 上新增 `import`、`import-era`、`init-state`、`download`、`db stage-checkpoints set`、`prune`
  各一例（共 12 例），与原 6 例相同断言：退出码 2、AM41 文案、未创建 datadir、共识/QMDB 7 个文件字节不变；
  之后 `init` 与 `db path` 仍成功。
- `main.rs` 单测改为 `profile1_refuses_only_the_offline_writes_that_skip_qmdb`：两类拒绝表 + 18 条放行路径。
