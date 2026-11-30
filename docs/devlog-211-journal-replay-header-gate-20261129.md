# devlog-211：AM35 日志重放被 Profile 1 头部门拒绝（parent_unknown）的重启 panic

日期：2026-11-29　分支：`fix/journal-replay-header`（基于 origin/main 287120b，未合并）

## 现象

4 验证者、Profile 1、2 秒 slot、`--engine.persistence-threshold 0`、约 200 tx/s 的 scratch 链（865ac27）。
整组 SIGKILL 后重启，个别节点 panic：

```
WARN persisted canonical marker differs from the QMDB-proven execution snapshot; ...
     persisted_canonical_number=16 ... snapshot_number=15 ... recovered_number=15
INFO profile 1 header gate seeded with the head's canonical ancestors seeded_ancestors=14
WARN profile 1: header refused; block not imported, not voted on hash=0xc8bf… path="block_journal_replay"
     rule="parent_unknown" refusal=profile 1: parent 0x40c2… of block 0xc8bf… has not been admitted
ERROR AM35: a journalled block the consensus state rests on could not be replayed; stopping … number=17 role="locked"
panic: AM35: journalled locked block 0xc8bf… (height 17) could not be replayed into the execution layer:
       Profile 1 refused its header; restore the execution layer or the journal before restarting
```

同一磁盘状态每次重启都以同样方式 panic。

## 复现

脚本位于 `/data/n42-build/replaypanic-n42-26/tools/`（`run4.sh` / `run5.sh`、`mkgen2.py` / `mkgen3.py`、`load3.sh`、`trigger.py`）。
链配置：m3d genesis，只改 chainId=4242、blockIntervalMs=2000、timestamp。负载为 faucet txflood `-count 200 -conc 1`，轮间隔 1 s。

| 运行 | 二进制 | 杀法 | 周期 | 结果 |
|------|--------|------|------|------|
| old2s-1/old2s-2 | 865ac27 | R2 行整组/单节点，重启后等 40 s 再布防，baseTimeout 6 s | 22 | 未复现 |
| oldC-1 | 865ac27 | 同上，加 Committed 行整组杀 | 16 | 未复现 |
| oldF-1 | 865ac27 | A、A、C（Committed 行），重启后 3 s 即布防 | 3 | **第 3 周期 node3 panic** |
| mainF-1 | main 287120b | 同 oldF-1 | 3 | **第 3 周期 node3 panic**（同样的 parent_unknown） |
| fixC-1 | a656bb0 + 修复（03ad2fa） | A、A、C×8，3 s 布防 | 10 | 10/10 重启干净；8 个周期、共 14 次节点重启出现快照滞后 WARN |

关键是“重启后立刻再杀”：共识快照的 execution-validated head 来不及追上 reth 已持久化的头。
8 秒 slot、长间隔时这种滞后很少见，所以 8 s 下没碰到；问题与 slot 长度、时钟都无关。

## 根因

1. `bin/n42-node/src/main.rs`（QMDB 恢复，约 3150–3205 行）：快照的 `execution_validated_head`（15）与 reth 已持久化
   的规范头（16）不一致时，把 `consensus_head` 回退到快照块 15，16 记入 `persisted_canonical_suffix`。
2. 同文件约 4398 行：Profile 1 头部门只用 `consensus_head`（15）及其以下 256 个规范祖先播种。
3. `journal_replay.rs`：重放按 reth 的持久化链（`is_persisted`，基于 `best_block_number`）判断。块 16 的记录被当作
   “已持久化”跳过并放进 `known`，但它的头部从未进门。
4. 被锁定的块 17（父为 16）走 `profile1_admit_hash` 时，门里没有 16，于是返回 `ParentUnknown`，
   `required` 中的 locked 块失败，节点停机。

头部规则本身（`validate_profile1_header` / `check_profile1_import_time`）不读时钟、不看当前 view，与此无关；
865ac27 → main 之间重放、日志和门播种代码均未改动，main 同样有此问题（mainF-1 已复现）。

## 修复

- `Profile1ImportGate::seed_persisted(hash, raw)`：对 reth 已持久化的块，与启动时播种的持久化头同等信任。
  要求 `raw` 是 24 元素头且 keccak 等于 `hash`，否则忽略。
- `journal_replay.rs`：跳过已持久化的记录时，用记录的原生头（或其 block data 里的 `native_header_rlp`）调用
  `seed_persisted`，与重放自身的 `known` 集合保持一致；取不到可用头时只打 warn，子块照旧失败关闭。
- `main.rs`：reth 持久化头高于回退后的共识头时，门的规范祖先播种到 reth 的持久化头为止
  （覆盖日志记录已被裁剪的情形）。正常情况下（两者相等）行为不变。

考虑过的替代：在门里对已持久化父块放宽 parent 检查——会让门对未知父块的语义变模糊，放弃；
只改 main.rs——启动播种难以做单元测试，而让重放侧与自己的 `known` 集合一致更直接；两层互补（main.rs 覆盖记录已被裁剪的情形），所以都做。

## 测试

- 新增 `orchestrator::tests::profile1::journal_replay_admits_a_child_of_a_persisted_block_above_the_seeded_head`：
  使用 V1 头部向量，门只有 genesis，日志里有块 1（reth 已持久化）和锁定块 2。去掉修复时失败，
  报错 “journalled locked block … could not be replayed …: Profile 1 refused its header”；加上修复后通过。
- `cargo clippy -p n42-consensus-service -p n42-node-bin --all-targets -- -D warnings` 通过。
- `cargo test -p n42-consensus-service --lib`：412 通过，0 失败，7 忽略。
- 端到端：`/data/n42-build/bin-v13-n42-26/n42-node-am39fix-03ad2fa`（a656bb0 + 本修复）跑 fixC-1，10 个周期全部干净重启。
  其中 14 次节点重启出现快照滞后，且都在回退头之上重放了锁定块（如持久化 19、回退到 15、replayed=5）。
  之后整组正常启动 90 s，4 个节点都到 56 号块，哈希一致。

## 后续

- 未修：fixC-1 中部分节点的快照 `execution_validated_head` 连续多次重启停在 15，链仍能推进，值得单独看快照写入时机。
- AM37 腿：整组在 R2 行杀两次、再在 Committed 行杀，重启后约 3 s 即再次布防；要求无 “could not be replayed”，
  且至少一次出现 “persisted canonical marker differs”。
