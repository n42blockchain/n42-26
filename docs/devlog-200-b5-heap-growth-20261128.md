# devlog-200：B5 堆增长归因——reth RPC 状态缓存与 jemalloc 堆剖析

日期：2026-11-28　分支：`perf/b5-heap-growth`（基于 origin/main 9b75e13）

## 1. 背景与问题

B5 前一轮（[devlog-194](devlog-194-steady-load-memory-20261126.md)）给 committed 环、served 缓存、
cross-block 缓存加了上限，但之后两次运行 RSS 仍持续上涨：

- **mem7 混合轮**（11-27 22:00 → 11-28 05:00，v3 = main 4e1a07d）：RSS 1,299 → 2,792 MiB，每小时增量从 579 MiB
  降到 60 MiB，但没有完全变平。
- **reth 补丁 20 A/B**（4+4 节点，8000 tx/slot，98 min）：RSS 两组都涨约 1.6 GiB，与 RocksDB memtable 上限无关。

## 2. 先用现有 N42_MEM 行分层

把每条 `N42_MEM` 行的 jemalloc `allocated` 减去 `structures=` 中已知有上限结构的字节
（`committed_block_mib + served_block_mib + qmdb_ops_mib + qmdb_undo_mib + qmdb_read_view_mib`），得到"未归因堆"：

**mem7（v3，验证者 3）**

| 时间 (Z) | rss | allocated | 已知结构 | 未归因堆 | committed_blocks |
|---|---|---|---|---|---|
| 03:01 | 343 | 726 | 0 | 726 | 1 |
| 04:01 | 1397 | 1311 | 166 | 1135 | 451 |
| 05:01 | 1941 | 1522 | 336 | 1165 | 902 |
| 07:01 | 2418 | 1792 | 574 | 1176 | 1802 |
| 09:01 | 2730 | 2008 | 772 | 1173 | 2702 |
| 09:47 | 2782 | 2011 | 774 | 1166 | 2724 |

（单位 MiB。QMDB 活叶树约 200 B/条目，到结束约 72 MiB，已从未归因堆中扣除。）

**A/B（node2，8000 tx/slot）**

| 时间 (Z) | rss | allocated | 已知结构 | 未归因堆 | committed_blocks |
|---|---|---|---|---|---|
| 02:44 | 337 | 177 | 0 | 177 | 0 |
| 03:14 | 1693 | 1655 | 263 | 1392 | 225 |
| 03:44 | 2548 | 2463 | 463 | 2000 | 450 |
| 04:04 | 2735 | 2515 | 510 | 2005 | 548 |
| 04:23 | 2742 | 2504 | 510 | 1994 | 552 |

结论：

1. 增长是 **jemalloc 堆**（allocated），不是分配器滞留（resident − allocated 稳定在约 0.3–0.5 GiB），也不是
   文件映射（本轮 RssFile 全程约 71 MiB 不变）。
2. 堆增长分两部分：
   - 已知有上限的结构逐渐填满（committed 环 256 MiB、served 缓存 1024 块/256 MiB、QMDB ops 128 MiB、undo 256 MiB）。
     mem7 中这部分到约 2700 块（约 6 小时）才填满，此后 allocated 完全持平（09:01 → 09:57 都是 2011 MiB）。
   - 一个**未被 N42_MEM 统计**的结构：在负载开始后**正好一小时**内线性增长，然后持平。
     mem7 增加约 440 MiB（1200 tx/slot 混合），A/B 增加约 1.8 GiB（8000 tx/slot）。大小与块大小成正比，与状态规模无关
     （A/B 只有 2213 个活键）。
3. mem7 后期每小时约 60 MiB 的 RSS 增量来自 RocksDB memtable 波动（420–570 MiB）和页面驻留，堆本身已平。

"一小时后持平、幅度与块大小成正比"指向一个按时间过期的缓存。

## 3. jemalloc 堆剖析

### 3.1 工具

- `bin/n42-node` 新增 opt-in feature `jemalloc-prof`（= `jemalloc` + `tikv-jemallocator/profiling` +
  `tikv-jemalloc-sys/profiling`），默认构建不变。
- 新模块 `bin/n42-node/src/heap_profile.rs`：设置 `N42_HEAP_PROFILE_SECS=<n>` 时起一个线程，每 n 秒调用
  `mallctl("prof.dump")`，写 `heap-<seq>-<unix>.prof` 到 `N42_HEAP_PROFILE_DIR`（默认 `<N42_DATA_DIR>/heap-profiles`）。
  第 0 个在启动时写，作基线。
- 运行：`_RJEM_MALLOC_CONF=prof:true,prof_active:true,lg_prof_sample:19`（tikv-jemalloc-sys 在 Linux 上带
  `_rjem_` 前缀，所以环境变量是 `_RJEM_MALLOC_CONF`），平均每 512 KiB 采样一次。
- 构建：`CARGO_PROFILE_PROFILING_DEBUG=line-tables-only cargo build --profile profiling -p n42-node-bin --features jemalloc-prof`。
- 分析：`jeprof --text --cum --base=<前一个> <binary> <后一个>`。

### 3.2 运行

- 4 验证者本地网（Profile-1 创世 m3d，端口 23700–23728，`taskset -c 64-95`），单 faucet 每 8 s 1200 笔转账
  （约 150 tx/s，2000 个收款地址），90 分钟，每 15 分钟一次 dump。
- 工作目录 `/data/n42-build/b5-n42-26/`（`tools/` 为脚本，`P/` 为基线，`F/` 为修复组；`*/prof/node*/` 为剖析，
  `*/diff-*.txt` 为 jeprof 差分）。

### 3.3 基线（9b75e13）结果，node2

N42_MEM 每 10 分钟：

| 分钟 | rss | allocated | committed | served | 未归因堆 | 块数 |
|---|---|---|---|---|---|---|
| 0 | 204 | 673 | 0 | 0 | 673 | 3 |
| 20 | 424 | 799 | 12 | 18 | 769 | 153 |
| 40 | 542 | 899 | 24 | 37 | 838 | 303 |
| 60 | 654 | 1003 | 36 | 55 | 912 | 453 |
| 70 | 670 | 1019 | 42 | 65 | 912 | 528 |
| 90 | 712 | 1057 | 54 | 83 | 920 | 678 |

未归因堆在第 60 分钟后从每 10 分钟 +36 MiB 变为基本不变。

jeprof 相邻 dump 差分（采样字节，MB）：

| 区间 | 总计 | `convert_payload_to_block` | `retain_gov5_served_block_unverified` | committed 环 `serialize` |
|---|---|---|---|---|
| 15→30 min | 81.5 | 53.5 | 11.3 | 9.9 |
| 30→45 min | 75.9 | 46.3 | 14.1 | 11.5 |
| 45→60 min | 98.1 | 50.5 | 19.2 | 8.2 |
| 60→75 min | 32.7 | 14.2 | 14.7 | 7.7 |
| 75→90 min | 29.8 | **−1.5** | 13.0 | 8.8 |
| 15→90 min | 318.0 | 163.0 | 72.3 | 46.0 |

（0→15 min 的差分里还有 545 MB 是 cross-block 执行缓存启动时的 `alloc_zeroed`，属于一次性分配，见 devlog-194。）

### 3.4 元凶与调用栈

主要增长来自 reth 引擎把 payload 解码成块时分配的交易向量：

```
reth engine tree thread
  EngineApiTreeHandler::on_engine_message → on_new_payload → try_insert_payload → insert_payload
    → validate_block_with_state
      → EthereumEngineValidator::convert_payload_to_block            (crates/ethereum/node/src/engine.rs)
        → reth_ethereum_payload_builder::validator::ensure_well_formed_payload
          → rayon from_par_iter / par_extend → Vec::reserve → finish_grow → malloc
```

分配点只说明"块在这里创建"。它被谁持有，由时间特征确定：

- 这个 `RecoveredBlock` 以 `Arc` 随 `CanonStateNotification` 发出。reth 节点构建器（`crates/node/builder/src/rpc.rs`）
  总会启动 `cache_new_blocks_task`，它把每个新规范块送进 **`EthStateCache`**
  （`crates/rpc/rpc-eth-types/src/cache/mod.rs`，`CacheAction::CacheNewCanonicalChain` → `on_new_block` →
  `full_block_cache.insert_at`），**不管有没有 RPC 客户端请求**，同时把块内交易哈希写进交易索引（上限 10 万）。
- 默认上限（`reth_rpc_server_types::constants::cache`）：1000 块 / 2 GiB、500 组收据 / 1 GiB、1000 个 BAL / 500 MiB，
  另有 `DEFAULT_CACHE_IDLE_TIMEOUT` = **1 小时**无命中即过期。
- 8 s slot 下一小时约 450 块，低于 1000 块；1200 tx 的块按 reth 估算远低于 2 GiB。所以真正起作用的是一小时过期：
  缓存一直涨到持有最近一小时的块，然后每进一块过期一块——正是第 60 分钟起 `convert_payload_to_block` 差分归零的原因。
- 其他持有者不符合：reth 引擎内存树在 `persistence_threshold = 0` 下持久化后即释放；n42 的 committed 环、served 缓存
  保存的是自己的编码副本（上面单独列出的 `serialize`、`retain_gov5_served_block_unverified`）。

每块成本：1200 tx 的块约 0.45 MB（53.5 MB / 15 min / 约 112 块，采样估计），约 375 B/tx。
一小时平台 ≈ 450 × 块大小：1200 tx/slot 约 0.2–0.24 GiB（本轮未归因堆 +239 MiB）；8000 tx/slot 约 1.5–1.8 GiB（A/B 的 +1.8 GiB）。
收据缓存同样由规范通知填充，但很小：reth 估算约 45 KB/块（1200 笔转账），一小时约 20 MiB，在剖析中表现为 `execute_transactions` 的几 MB；BAL 缓存为 0。

### 3.5 其余增长（已有上限）

- `retain_gov5_served_block_unverified`（网络层 served 缓存，1024 块且 256 MiB）：1200 tx/slot 约 0.12 MiB/块，约 2.3 小时
  到 1024 块上限（约 126 MiB）。
- committed 环（`CommittedBlock` 信封，`drain_h2_v4_bound_blocks` → `serialize`，256 MiB 预算）：约 0.08 MiB/块，
  约 3200 块（7 小时）填满。mem7 中 committed_block_mib 在 2702 块到 255 后 allocated 不再增长。

这两项是 mem7 "增长率下降但不为零"的长尾，按设计在 6–7 小时后平台。

## 4. 修复：给 RPC 状态缓存设 N42 字节预算

### 4.1 设计

- reth 的缓存参数都有 CLI（`--rpc-cache.max-blocks-bytes` 等）和全局默认值 `DefaultRpcServerArgs`，N42 已在
  `main.rs` 里用它设置 RPC 默认值，所以不需要 reth 补丁。
- 在 `DefaultRpcServerArgs` 上加 `.with_rpc_state_cache(n42_rpc_state_cache_defaults())`：
  - `max_blocks_bytes` 2 GiB → **64 MiB**；
  - `max_receipts_bytes` 1 GiB → **32 MiB**；
  - 块数上限、1 小时过期、BAL、交易哈希索引等保持 reth 默认。
- 为什么是字节预算而不是缩短过期时间：缩短过期只改变平台出现的时间，平台高度仍随块大小线性变化；字节预算与块大小无关。
- 为什么取 64/32 MiB：缓存只服务 RPC（区块浏览器、钱包查最近块），未命中会回落到数据库读，不影响共识与执行。
  64 MiB（按 reth 估算）在 1200 tx/slot 下仍约 200 块（约 30 分钟），8000 tx/slot 下约 30–40 块。考虑过 128/64 MiB，
  但按 reth 估算（见 4.3）在 1200 tx/slot 下约 400 块，接近一小时的量，在中等负载下根本不起作用。
- 运维可用 `--rpc-cache.max-blocks-bytes` 等覆盖。

### 4.2 实施

- `bin/n42-node/src/main.rs`：常量 `N42_RPC_BLOCK_CACHE_BYTES`、`N42_RPC_RECEIPT_CACHE_BYTES`，函数
  `n42_rpc_state_cache_defaults()`；测试 `rpc_state_cache_defaults_bound_block_and_receipt_bytes`（两个预算的值，以及其余字段与 reth 默认相同）。
- `bin/n42-node/Cargo.toml`：feature `jemalloc-prof`；`bin/n42-node/src/heap_profile.rs`。

### 4.3 修复组验证

修复组 F（同一 harness、同一负载、紧接基线之后运行，不并发；二进制同样带 `jemalloc-prof`，另开 `--metrics` 读 reth 缓存指标）。

reth 指标 `reth_rpc_eth_cache_memory_usage{cache="blocks"}`：第 28 分钟到达 64 MiB 预算（207 块，reth 估算约 323 KB/块），此后保持；
`cache="receipts"` 约 45 KB/块。按剖析的真实分配（约 0.45 MB/块）看，reth 的 `InMemorySize` 估算约为实际的 0.7 倍，
所以 64 MiB 预算实际约占 90–100 MiB 堆。（最初试的 128 MiB 预算按此估算在 1200 tx/slot 下约 400+ 块，接近一小时的量，
起不到作用，该组在第 6 分钟中止，目录保留为 `F-aborted-128m/`。）

N42_MEM（node2），与基线对比（MiB）：

| 分钟 | 基线 rss | 基线未归因堆 | 修复 rss | 修复未归因堆 |
|---|---|---|---|---|
| 0 | 204 | 673 | 213 | 674 |
| 30 | 470 | 803 | 506 | 798 |
| 40 | 542 | 838 | 512 | 805 |
| 60 | 654 | 912 | 572 | 812 |
| 90 | 712 | 920 | 611 | 819 |

- 未归因堆：基线 +247 MiB，第 60 分钟起持平；修复 +144 MiB，第 30 分钟起持平。平台低约 100 MiB，提前半小时到达。
- 四个节点第 90 分钟 RSS：基线 714–727 MiB，修复 609–639 MiB。RssFile 两组都约 71 MiB 不变。
- jeprof 15→90 min：`convert_payload_to_block` 基线 163.0 MB，修复 41.5 MB；45 分钟后的每个 15 分钟区间都在 ±10 MB 内。
- 块数两组相同（686 块，90 分钟）。

8000 tx/slot 下同一预算把这部分从约 1.8 GiB 压到约 0.1 GiB（按每块估算推算，未单独跑）。

## 5. 结论

1. **持续增长的主因（devlog-194 之后）**：reth `EthStateCache` 收下每一个规范块并保留一小时。它不是无界的，负载开始
   一小时后平台；平台高度 ≈ 450 块 × 块大小（1200 tx/slot 约 0.24 GiB，8000 tx/slot 约 1.8 GiB）。
   N42 默认预算 64/32 MiB 后，1200 tx/slot 下平台降约 100 MiB 并在 30 分钟到达，8000 tx/slot 下省约 1.7 GiB。
   不需要 reth 补丁。
2. **其余长尾**：网络层 served 缓存（1024 块/256 MiB）与 committed 环（256 MiB）按设计继续填，1200 tx/slot 下约每分钟
   +1.9 MiB，分别在约 2.3 小时、约 7 小时后封顶（合计 ≤ 512 MiB）。mem7 中 committed 环在 2702 块封顶后 allocated
   不再增长，证实了这一点。
3. **非堆部分**：RocksDB memtable（补丁 20 后 ≤ 512 MiB，此前 mem7 在 420–570 MiB 波动）与约 71 MiB 文件页；QMDB 活叶树
   随状态规模增长（约 200 B/条目，devlog-194 第 6 节）是唯一按设计不封顶的结构。
4. 按以上上限推算，1200 tx/slot 稳态 RSS 约在 7 小时后平台；mem7 结束时（约 2.8 GiB）已基本到顶，打上本修复与补丁 20
   后预计再低约 0.3–0.5 GiB。

## 6. 测试

- `cargo clippy -p n42-node-bin --all-targets -- -D warnings`，以及加 `--features jemalloc-prof`：通过。
- `cargo test -p n42-node-bin --bin n42-node`：25 个通过（含新增 1 个）。
- `cargo clippy --all-targets -- -D warnings`（全 workspace）：通过（仅 vendored `proptest-arbitrary-interop` 有一个既有的 unused import 警告，非本改动）。

## 7. 后续

1. 建议在 N42_MEM 的 `structures=` 里加 `rpc_cache_blocks` / `rpc_cache_block_mib`：EthStateCache 不对外暴露，
   目前只能开 `--metrics` 读 `reth_rpc_eth_cache_memory_usage`。
2. 若要让非 RPC 验证者完全不缓存，可在不开 HTTP/WS 的节点上把 `max_blocks` 设 0；本轮未做：gas oracle（`eth_gasPrice`）、
   fee history、`eth_getLogs` 过滤器都经这个缓存读块，关掉后它们每次都回落到数据库，需先评估。
3. served 缓存与 committed 环的长尾（第 3.5 节）若要更快平台，可再降预算；目前合计 ≤ 512 MiB，符合设计。
