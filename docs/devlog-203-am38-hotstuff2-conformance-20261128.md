# Devlog 203：AM38 HotStuff-2 一致性修订（n42-26 实现）

日期：2026-11-28　分支：`fix/am38-n42-26`（基于 main 76dc0b1）　状态：本地提交，未合并，等待 owner 对 AM38 的裁决

AM38 来自 n42-58 对 HotStuff-2 论文（eprint 2023/397）的独立复核：无安全性缺陷，一项活性风险（D1 "隐藏锁"）和六处标准沉默或自相矛盾的地方。本次在 n42-26 落实第 1、6、9 项；其余项 n42-26 现状已满足或不在本次范围。

## 1. 设计决策

### 1.1 第 1 项：每个通过验证的 QC 都采纳为 highQC / lock

n42-26 只有一个 `RoundState::locked_qc`，同时充当 lock 与 highQC，`update_locked_qc` 只按 view 单调抬升。原先有三处验证过（或可验证）的 QC 没有被采纳：

| 消息 | 原行为 | 现行为 |
|---|---|---|
| 当前 view 的 Timeout | QC 只进 TimeoutCollector，等 TC 形成才采纳 | 发送者签名与内嵌 QC 验证通过后立即 `update_locked_qc` |
| view ≤ 当前 view 的 NewView | 整条丢弃 | 先做廉价判断（TC high QC 不高于本地 lock 则直接返回），否则按当前 NewView 同样的规则验证 TC 与 high QC，通过则采纳；view 不变；验证失败仍返回 `Ok`（与原来一样不当作错误） |
| decide.view < 当前 view 的 Decide | 验证前即忽略 | 同样先做廉价判断，再验证 CommitQC（view、块哈希、法定人数、聚合签名），通过则采纳为 lock；不重新提交、不回退 view、不动 `last_committed_qc` |

替代方案：为 highQC 单独开一个变量（与 lock 分开）。不采用：标准第 5 项说 lock 就是已验证的最高 PrepareQC 的块，n42-26 一直把 CommitQC 也当 lock（`Round::commit`），分成两个变量要改快照格式与所有投票规则，收益为零。

Timeout 的 QC 只在 `qc.view <= 当前 view` 时采纳。高于当前 view 的已验证 QC 只可能由拜占庭成员附带；采纳后内存 lock 高于当前 view，`ConsensusSnapshot::validate` 会拒写快照（`locked_qc.view > current_view`）。这类 QC 原本就走 QC 跳转路径（未来消息），保持不变。

stale NewView 的 TC 验证用 `known_validator_set_for_view`（严格查找），历史 epoch 未知时不验证、不采纳。

#### 中途抬锁的安全性与 AM35 持久化（已核对，不是假设）

- 投票规则用 `locked_qc`：`is_safe_to_vote` 要求 `justify.view >= locked.view`，lock 抬高只会让投票更严格，安全。
- 持久锁只在两处写：`persist_before_commit_vote`（R2 投票前，写的是**当时的内存 lock**，并把 lock 指向的块一起 `ensure_block_durable`）和 `advance_durable_lock_on_commit`。因此任何中途抬起的 lock，只要之后被某个 CommitVote "用到"，就一定先经 `record_lock` 落盘，再记 R2、再签名——第 11 项（持久锁 ≥ 每个已发 CommitVote 的锁）成立。
- 进一步：view v 的 CommitVote 只在收到 view v 的 PrepareQC 后发出，`process_prepare_qc` 先把 lock 抬到 PrepareQC(v)。新增的三条采纳路径的 QC 都 ≤ v（Timeout 有 `<= view` 守卫；stale NewView 的 high QC ≤ tc.view < nv.view ≤ v；stale Decide 的 view < v），所以 CommitVote 时 lock 仍是 PrepareQC(v)（同一块），不会因为抬锁而多出一个可能缺块的持久化目标、拖住 R2。
- 快照仍只存 `durable_locked_qc`，不受内存抬锁影响。
- 测试 `am38_lock_raised_mid_view_is_persisted_before_the_commit_vote` 用记录型 vote log 证明顺序：`lock:5` 在 `commit:5` 之前，`durable_locked_qc.view >= 4`。

### 1.2 第 9 项：持久化当前 view 与 `c`，重启后的提案下限

- 快照本就包含 view、持久锁、committed QC、`c` 与两个投票水位，但只在 commit / finalize / import / sync 批 / 关停时写。连续超时期间崩溃，重启回到旧 view 和旧 `c`。
- 新增 `ConsensusService::persist_view_change`（`orch/state_mgmt.rs`）：`ViewChanged` 时，若引擎当前 view 高于最近一次写入快照的 view（`persisted_view`，`AtomicU64`，所有成功写快照的路径都会更新它），就写一次快照（同一个 tmp + fsync + rename + 目录 fsync 路径，不保存 staking）。commit 推进的 view 已被 `BlockCommitted` 的快照覆盖（引擎同步推进后才处理输出），所以稳态出块不多写；只有 TC、NewView、f+1 timeout 加入、QC 跳转等无 commit 的换 view 才多一次小写入。
- 提案下限：引擎新增 `proposal_floor`，`set_proposal_floor(view)` 只升不降；`on_block_ready` 在 `view <= proposal_floor` 时不提案（也不做 leader 自投票）。`bin/n42-node/src/main.rs` 从快照恢复引擎后设置 `set_proposal_floor(snapshot.current_view)`。`with_recovered_state*` 构造函数本身不设下限，避免改变现有测试与工具的语义。
- 代价：重启的节点若恰是持久化 view 的 leader，该 view 需要超时离开（一次 pacemaker 超时）。这是标准原文 "does not propose in a view at or below its persisted current view" 的直接后果；原先只靠 leader 提案前 fsync 自投票间接保证（`may_vote_in`）。

### 1.3 第 6 项：header view 与提案 view（范围变更后实现）

最初指示不实现；协调方随后转达跨客户端规则（n42-rs 草案 main 3e01cfeb0）：`justify.view < header.view <= proposal.view`，header view 即 Profile-1 头 extraData 中的 view。重新提案保留旧头仍有效，只要 header view 高于新提案的 justify view。

- 上半部（`header.view <= proposal.view`）：`orch/mod.rs` 的 gov5 块入口原本就拒绝 header view 高于 H2 证书 view 的块，只补注释说明这是第 6 项的上半部。
- 下半部需要提案的 justify view，而 Vote 输出（线格式）不带它。引擎在 `send_vote` 时把 `(view -> (block, justify_view))` 记进 16 项 `BoundedFifoMap`（来源是 `PendingProposal` 新增的 `justify_view`），`round1_vote_justify_view(view, hash)` 供外层查询。
- `profile1_vote_allowed(hash, view)` 在 B4 时间检查之后调用 `Profile1ImportGate::check_vote_view(hash, view, justify_view)`，不满足即不发 R1 投票（与其他弃权相同：引擎已记录该 view 的投票，扣下即本 view 不投）。Profile 1 的 R1 投票都走执行门控，必有 pending 提案；查不到 justify view 时弃权并 warn。
- 新拒绝类型 `Profile1HeaderInvalid::HeaderViewBound`，rule id `AM38`；`is_permanent()` 对它返回 false（判的是这一次提案，不是块本身；`check_vote_view` 也不写 refused 缓存）。
- 非 Profile 1 链（gate 为 None）不受影响。
- 引擎另加 `#[doc(hidden)] note_round1_vote_justify_view`，供外层测试直接注入投票输出时补记 justify view（原有 `round1_vote_waits_until_the_header_time_is_near` 直接注入 Vote 输出，不经引擎投票；改后该测试也覆盖了"未记录 justify 不投 / header ≤ justify 不投 / 满足才投"三种情况）。

## 2. 实施细节

| 文件 | 内容 |
|---|---|
| `crates/n42-consensus/src/protocol/timeout.rs` | `process_timeout` 采纳当前 view Timeout 的 QC；`adopt_stale_new_view_qc` / `verify_stale_new_view` |
| `crates/n42-consensus/src/protocol/decision.rs` | `adopt_stale_decide_qc` / `verify_stale_decide` |
| `crates/n42-consensus/src/protocol/proposal.rs` | `on_block_ready` 提案下限；`PendingProposal.justify_view`；`send_vote` 记录 justify view |
| `crates/n42-consensus/src/protocol/state_machine.rs` | 字段 `proposal_floor`、`round1_vote_justify_views`；`set_proposal_floor` / `proposal_floor` / `round1_vote_justify_view`；AM38 测试 |
| `crates/n42-consensus-service/src/orchestrator/state_mgmt.rs` | `persist_view_change`、`note_persisted_view` |
| `crates/n42-consensus-service/src/orchestrator/consensus_loop.rs` | `handle_view_changed` 调 `persist_view_change`；投票门传入 `vote.view` |
| `crates/n42-consensus-service/src/orchestrator/mod.rs` | `persisted_view` 字段；`profile1_vote_allowed` 加第 6 项；注释；重启测试 |
| `crates/n42-consensus-service/src/profile1_header.rs` | `check_profile1_header_view_bound`、`check_vote_view`、`HeaderViewBound` |
| `bin/n42-node/src/main.rs` | 恢复后 `set_proposal_floor(snapshot.current_view)` |

无线格式变化，快照格式不变（仍 v5）。

## 3. 问题与解决

- `process_timeout` 中 `view_set` 借用 `self`，在其后直接 `update_locked_qc` 触发 E0502；把采纳移到 `n_validators` / `quorum_size` 计算之后。
- 立即调用的闭包会触发 clippy `redundant_closure_call`，改成两个 `verify_stale_*` 辅助方法。
- Profile 1 引擎测试需要 H2-v4 签名（Native 签名下 `SigningProfileUnreachable`），改用 `enable_test_h2` 与 `am33_qc`。
- `orchestrator::tests::profile1::round1_vote_waits_until_the_header_time_is_near` 在加了第 6 项后失败（注入的投票没有 justify 记录，按设计弃权），见上节，测试已更新。
- 触及的文件原本就不是 rustfmt 干净的；只格式化了本次新增的行，不做整文件格式化。

## 4. 测试与完成状态

新增测试：

- `n42-consensus`（`state_machine.rs` tests）：`am38_current_view_timeout_qc_is_adopted_before_a_tc`、`am38_timeout_with_forged_qc_is_not_adopted`、`am38_lock_raised_mid_view_is_persisted_before_the_commit_vote`、`am38_stale_new_view_high_qc_is_adopted_without_a_view_change`、`am38_stale_decide_commit_qc_is_adopted_without_recommit`、`am38_restart_never_proposes_at_or_below_the_persisted_view`、`am38_round1_vote_records_the_proposal_justify_view`
- `n42-consensus-service`：`profile1_header::tests::am38_header_view_bound_at_the_vote`（同块旧头在后续 view 重新提案可投；header.view ≤ justify.view 拒绝；header.view > proposal.view 拒绝）、`orchestrator::tests::am38_view_change_by_tc_persists_view_and_c_for_restart`（TC 换 view 立即落盘 view=3、c=2；从快照恢复后 view 3 不提案、TC 到 view 4 后提案）

| 项 | 状态 |
|---|---|
| 1 当前 view Timeout 的 QC | 完成 |
| 1 stale NewView 的 TC high QC | 完成 |
| 1 stale Decide 的 CommitQC | 完成 |
| 1 随取回的块一起送达的 QC | 未做：取块路径（range / by-hash / gov5 块）不经引擎，没有干净的挂点 |
| 6 `justify.view < header.view <= proposal.view` | 完成（Profile 1 投票门） |
| 9 换 view 时持久化 view 与 c | 完成 |
| 9 重启提案下限 | 完成 |

clippy `--all-targets -D warnings`、`cargo test -p n42-consensus`（含 integration_test）、`cargo test -p n42-consensus-service` 结果见提交说明 / 报告。

## 5. 后续

- 取回块携带 QC 的采纳（第 1 项最后一条）：需要在 range 追块 / by-hash 取块校验通过后把头中嵌入的 CommitQC 交给引擎（例如新增 `ConsensusEvent::VerifiedQc`），属于跨模块改动，待 owner 裁决后再做。
- 第 6 项只在 Profile 1 投票门执行；native（非 Profile 1）链没有带 view 的头，不适用。
- 提案下限带来的"重启 leader 多一次超时"需在 E9（kill/restart）门禁里确认可接受。
- AM38 门禁要求的混合轮（一个成员持有其他成员未见的锁、愈合后两个 view 内提交）需要矩阵代理，本次未跑。
