# Devlog 201 — Profile-1 原生区块头持久化 + 按哈希取块退避（2026-11-28）

分支：`fix/profile1-persist-native-headers`

## 1. 问题

本地 AM35 catch-up e2e（`/data/n42-build/am35e2e-f2-n42-26/f55-cu/`，case 4 模式 W）中，
一个落后的验证者在全体 kill -9 之后再也追不上：

- 重启后的三个对等节点对它的 range 请求一律回 `refused … code=2 cannot recover persisted native header <hash>`，
  按哈希取块同样失败（服务端 `persistent Gov5 block-by-hash lookup failed`）。
- 落后节点永远卡住、不投票，网络以 3/4 运行，失去容错。
- 落后节点把同一个哈希重新请求约 347,000 次/6 分钟（约 1000 次/秒）：日志里
  `H2-authenticated gov5 block fetch failed … all fan-out peers failed` 共约 975k 行，请求方日志 114 MB，
  每个服务端 31 MB（`persistent Gov5 block-by-hash lookup failed` 325k 行）。range 路径本身只有 7 次请求，已有退避，不是问题来源。

### 根因 1：Profile-1 原生区块头只在内存里

Profile-1 的区块哈希是 24 元素原生区块头的 keccak；reth 存的 alloy 头重新编码后不等于这个哈希。
节点只在 `n42_consensus` 的进程内注册表（上限 8192）里按哈希记住原生头。重启后注册表为空，
`bin/n42-node/src/main.rs` 的三个服务读取器（range 块读取、headers-only 读取、按哈希读取）都退回
`Gov5NativeHeader::recover(&reth_header, hash)`，它只会尝试 gov5 的形状（无 / 零 registry root 的 23/24 字段 gov5 编码），
不会还原 Profile-1 头，于是重启前的所有块都无法服务。

### 根因 2：按哈希取块失败后立即重试

`ConsensusService` 处理 `NetworkEvent::Gov5BlockFetchFailed`（非 permanent）时立刻换一个 peer 再发
`request_h2_v4_gov5_block`；所有 peer 都试过之后清空本轮并立即从第一个 peer 再来。网络层本身已经对所有 peer
fan-out，失败事件几乎同步返回，于是形成无延迟的死循环。其它触发点（提案/QC 的父块、反向遍历、
执行 pull、`refetch_natively_cached_ancestry_gap`）也都经由 `request_h2_v4_gov5_block_inner`，失败后
`h2_v4_fetch_requested_at` 条目被删除，它们同样会立即重发。

## 2. 设计决策

### 2.1 原生头存储：追加文件 + 内存哈希索引

选择：在共识数据目录（`N42_DATA_DIR`）里新建 `native_headers.store`，仿照 AM35 `blocks.journal` 的帧格式：

```text
magic "N42H" | version u8 | 3 reserved | rlp len u32 LE | number u64 LE | hash 32 | blake3(number|hash|rlp)[..8] | rlp
```

- 打开时顺序扫描，遇到短帧、超长、magic/版本错误或校验失败即截断（torn tail），与区块日志一致；
  内存中重建 `B256 -> (offset, len)` 索引（约 48 B/块）和最大块号。
- 追加按批一次 `pwrite`，不 fsync：缺一个头只会让本节点无法服务该块，不影响安全；写失败时把文件截回原长度，
  避免半帧挡在后续记录前面。
- 每次读取都重新检查：帧里的哈希等于请求的哈希、校验和正确、`keccak(rlp) == hash`。损坏的记录只会成为 miss，
  永远不会返回错误的头。
- 体量：e2e 实测约 1,033 B/块（Profile-1 头 extra data 带 QC，约 970 B，加 60 B 帧头），8 s 出块约 11 MiB/天；索引内存约 48 B/块（约 0.5 MiB/天）。暂不裁剪；需要时可以按块号做离线压缩。

考虑过的替代方案：

- 小型 KV（RocksDB/MDBX 新表）：reth 的 MDBX 表结构由补丁固定，新增表要改 reth；为 ~600 B 的定长追加记录
  单独引入一个 KV 引擎不划算。
- 放进 AM35 区块日志：日志条目在 reth 持久化后即失效并被压缩回收，语义相反。
- 只用 "零 registry root" 重建：本次 e2e 中链上 registry root 都是零，确实能还原（启动时
  `profile1_import_gate` 对 head 就是这么做的），因此作为第三级兜底加入了读取器；但一旦 mobile registry 非空就失效，
  不能作为主方案。

### 2.2 写入时机：reth 规范链通知

持久化挂在 reth 的 `CanonStateSubscriptions`（独立任务 `n42-profile1-native-header-store`），而不是共识 commit 路径：

- reth 让一个块变成规范块时（实时 commit、range catch-up、AM35 日志重放、leader 构建时的 FCU）都会发通知，
  一处覆盖所有导入路径；此时注册表里一定还有这个头（刚执行完）。
- 不在共识热路径上：通知在单独任务里处理，一批一次写。
- 订阅 lag 或启动时，对最近 8192 个规范块（等于注册表容量，再早的头注册表也不可能还有）按块号扫一遍补写。
- 只对 Profile-1 节点打开（其他 profile 能从 reth 头还原，不需要）。

### 2.3 读取：注册表的持久化后端

在 `n42_consensus::gov5_native_header` 加 `NativeHeaderBackend` trait 和
`install_native_header_backend`；`gov5_native_header_rlp` 在内存注册表 miss 时查后端，并再次校验 keccak。
因此所有按哈希查头的地方（三个服务读取器、`remembered_profile1_header`、FCU tags、执行桥的父块查找等）
重启后都能找到旧块。磁盘命中不回填注册表，避免服务历史区间时挤掉实时祖先链。另提供
`cached_gov5_native_header_rlp`（只查内存），持久化任务用它。

服务读取器统一为 `serving_native_header`：注册表 → 存储 → gov5 形状还原 → 零 registry root 的 Profile-1 还原，
任一来源都必须 keccak 等于规范哈希；否则报 `native header … is neither remembered, stored nor recoverable`。
`encode_profile1_payload` 另外核对交易根与奖励根，与 reth 块体不符时拒绝，所以不会把错误的头配上块体发出。

### 2.4 按哈希取块的指数退避

新模块 `n42-consensus-service/src/fetch_backoff.rs`：`FetchBackoff<K, P>` 按 key 记录连续失败次数，
延迟 `250 ms · 2^(n-1)`，上限 30 s；被持有期间的请求被“停放”（记住 peer 与 native-copy 标志，最新者为准），
到期后由取块定时器释放一次；成功（`remember_h2_v4_fetch_fulfilled`，含 permanent 退休与别处满足）清零。容量 4096，
空闲条目自动淘汰。

接入点：

- `request_h2_v4_gov5_block_inner`：哈希处于退避中则停放并返回——所有触发路径都经过这里。
- `Gov5BlockFetchFailed`：记录失败，换 peer 的重试同样被停放；告警只在第 1 次和 2 的幂次失败时打 warn
  （附 `failures`、`retry_in_ms`），其余降为 debug；新指标 `n42_h2_v4_block_fetch_backoffs_total`。
- `retry_expired_h2_v4_fetches` 先释放到期的停放请求；`h2_v4_fetch_timer` 的截止时间取请求超时与最早到期停放的较小值。
  无已连接 peer 时停放顺延一个取块超时（2 s），不会忙等。
- 服务端 `persistent Gov5 block-by-hash lookup failed` 全进程每秒最多一条 warn，附 `suppressed` 计数。

按模拟（每次立即被拒），6 分钟内请求从约 36 万次降到不超过 20 次，warn 不超过 5 条。

## 3. 实施细节

| 文件 | 改动 |
|------|------|
| `crates/n42-consensus/src/gov5_native_header.rs`、`lib.rs` | `NativeHeaderBackend`、`install_native_header_backend`、`cached_gov5_native_header_rlp`；`gov5_native_header_rlp` 回退到后端 |
| `crates/n42-consensus-service/src/native_header_store.rs` | 新：`NativeHeaderStore`（open/截断/索引、`append_batch`、`get` 校验）+ 5 个单测 |
| `crates/n42-consensus-service/src/fetch_backoff.rs` | 新：`FetchBackoff` + 4 个单测 |
| `crates/n42-consensus-service/src/orchestrator/mod.rs` | `h2_v4_fetch_backoff` 字段、请求门控、失败处理、定时器、`release_due_h2_v4_fetches`；单测 `refused_h2_block_fetch_backs_off_instead_of_looping` |
| `crates/n42-network/src/gov5_rpc.rs` | 服务端查找失败 warn 限速 |
| `bin/n42-node/src/main.rs` | `open_native_header_store`、`spawn_native_header_persister`（规范链通知 + 启动/lag 扫描）、`serving_native_header` / `ensure_serving_native_header`，三个读取器改用它们 |

## 4. 问题与解决

- orchestrator 使用 `tokio::time::Instant`，`FetchBackoff` 也改用它，以便直接参与 `sleep_until` 截止时间计算。
- 单测中 `request_h2_v4_gov5_block_inner` 取真实时钟，不能传入“未来时间”来模拟到期；释放路径的测试用一次失败
  （250 ms）后真实等待 300 ms。

## 5. 完成状态

- [x] 原生头持久化存储（追加、torn tail 截断、keccak 校验、重启重建索引）
- [x] 规范链通知写入 + 启动 / lag 扫描
- [x] 三个服务读取器回退到存储，并加零 registry root 兜底；绝不服务 keccak 不符的头
- [x] 按哈希取块指数退避 + warn 限速（请求方、服务方）
- [x] 单测；`cargo check --all-targets`、`cargo clippy --all-targets -- -D warnings`、相关 crate 测试
- [x] 本地 e2e（AM37 落后成员变体）：修复版 4/4 通过，main 2/2 复现失败，见第 6 节

## 6. 本地 e2e

脚本与数据：`/data/n42-build/hdrstore-n42-26/`（`tools/am37.sh`、`tools/am37check.py`，由 AM35 catch-up 套件
`tools/catchup.sh`/`net.sh` 改出；端口 23900-23923，CPU 64-95）。4 验证者 Profile-1，1 s slot，node0/1 上 800 tx/s 重负载。

AM37 落后成员变体：node3 先 SIGKILL；`wipe` 变体同时删除其整个数据目录（密钥在环境变量里，保留）；
300 s 后在负载下对整组 SIGKILL，2 s 后四个节点一起重启，重启后的成员必须通过 range 把 node3 补上来。
判定：node3 追到其他成员的头（且网络越过 kill 前的头），没有持续的 range 拒绝，
四个节点在 0..公共高度的每个高度上块哈希（= 原生头 keccak）都相同。

| 二进制 | 变体 | 轮次 | kill 前头 | node3 重启时头 | 追平用时 | range 拒绝 | 取块失败日志 | node3 日志 | 0..公共高度哈希一致 | 结果 |
|--------|------|------|-----------|----------------|----------|-----------|--------------|------------|--------------------|------|
| 修复版 | 落后 128 块 | 1 | 188 | 60 | 4.56 s | 0 | 0 | 0.35 MB | 0..204 全等 | 通过 |
| 修复版 | 落后 128 块 | 2 | 188 | 60 | 4.56 s | 0 | 0 | 0.35 MB | 0..204 全等 | 通过 |
| 修复版 | 清空 | 1 | 188 | 0 | 5.56 s | 0 | 0 | 0.42 MB | 0..204 全等 | 通过 |
| 修复版 | 清空 | 2 | 188 | 0 | 6.06 s | 0 | 0 | 0.42 MB | 0..204 全等 | 通过 |
| main 9b75e13 | 落后 128 块 | 1 | 188 | 60 | 未追平（300 s） | 18，`Stalled` ×2 | 918,229 | 299 MB | 卡在 60 | 失败 |
| main 9b75e13 | 清空 | 1 | 188 | 0 | 未追平（300 s） | 18，`Stalled` ×2 | 967,975 | 316 MB | 卡在 0 | 失败 |

修复版中 node3 一次 range 会话（`range catch-up started head=60 target=189` → `stopped reason=CaughtUp released=127`）
即追平；重启后各成员的存储里有 1..190 全部 190 条记录（启动扫描 `missing=1` 是创世头：持久化任务启动时
header gate 尚未把创世头放入注册表，创世头可由零 registry root 还原，不影响服务）。
main 上 range 被 `cannot recover persisted native header` 拒绝，按哈希取块进入约 3000 次/秒的失败循环。

退避单独验证（`tools/am37-mixed.sh`，node0-2 跑 main、只有 node3 跑修复版，落后变体）：服务端仍拒绝，node3 预期追不上，
但 3 分钟里 node3 只有 4 条 `H2-authenticated gov5 block fetch failed` warn（`failures=1/2/4/8`，`retry_in_ms=250/500/2000/30000`），
日志 0.67 MB；服务端各只有 4 条 lookup 失败；对照同形状的纯 main 为 918k 条、299 MB。

此前也用 AM35 catch-up 套件（`catchup.sh "W W"`，laggard 补块过程中整组 kill）各跑一遍：修复版 2/2 通过
（追平 2.57 s / 1.06 s），main 第 1 轮即失败（与 `f55-cu` case 4 相同，node3 日志 186 MB）。


## 7. 后续

- 升级前已执行的历史块没有存储记录；若其 registry root 非零，仍无法服务，需要从其它节点补取或重建。
- 存储不裁剪；长期运行可按块号阈值离线压缩（保留最近 N 天或与 reth 剪枝对齐）。
- 网络层 `Gov5BlockFetchFailed` 在服务端出错时回的是“缺少状态字节”的 IO 错误，可改为状态码 1（未找到），
  让请求方区分“对方没有”与“传输错误”。
