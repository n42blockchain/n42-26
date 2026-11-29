# devlog-205：AM38 第 6 项澄清——leader 发送时的 justify 与头部 view 约束（2026-11-29）

## 背景

标准对 AM38 第 6 项新增澄清：leader 必须用**实际发出的 justify**（在构造提案时读取）检查
`justify.view < header.view <= view`，失败则改为提新块；在"决定重提旧块"时做的检查不够，
因为第 1 项允许 lock 在不换 view 的情况下前移。gov5 的 bug（分支 `fix/am38-reproposal-recert`）：
leader 在 seal 时读 lock 并决定重提一个旧块（header.view 为更早的 view），之后一个迟到 Timeout
的 HighQC 以 q >= h 重新认证了父块，提案带着 `justify.view >= header.view` 发出，诚实投票者全部拒绝，该 view 超时。

## 结论：n42-26 不存在该缺口

检查对象为 origin/main `77423f2`。

1. **leader 从不重提已有块。** 唯一的 leader 提案入口是
   `ConsensusService::handle_payload_build_ready`（`crates/n42-consensus-service/src/orchestrator/mod.rs`，
   约 3147 行；提前构建经 `take_ahead_build` 也走这里）。区块总是在构建时以 `build_context.view`
   盖章 header view（Profile 1：`seal_built_payload_for_profile1(.., current_view = build_context.view, ..)`，
   `execution_bridge.rs` 约 2064 行；gov5 H2：`normalize_built_payload_for_gov5_h2`，约 2096 行）。
2. **发送时复核。** `handle_payload_build_ready` 在发送前把载荷的构建上下文与
   `required_payload_build_context()`（`execution_bridge.rs:720`，取**此刻**的 `engine.current_view()`
   与 `engine.locked_qc().block_hash`）比较，不等则丢弃并 `schedule_build_retry()`（即重新构建新块）。
   相等时同步调用 `engine.process_event(BlockReady)`，`on_block_ready`（`n42-consensus/src/protocol/proposal.rs`
   161 行）此刻才读 `round_state.locked_qc()` 作为 justify。两步在同一个同步调用里，中间没有 await，
   任何消息都插不进来。因此：header.view = 提案 view = v，justify 认证的块 = 父块。
3. **justify.view < v 恒成立。** lock 只经 `update_locked_qc` 上升；视图 ≥ v 的 QC 在当前 view
   只能通过 Timeout 的 high_qc（`timeout.rs:323`，限 `<= view`）进入。QC(v) 需要 view v 的 leader（本节点）
   已提案；而 `on_block_ready` 要求 `Phase::WaitingForProposal`（本 view 尚未提案）。更高 view 的 QC
   走 `try_qc_view_jump`，先换 view。重启后重复提案由 `proposal_floor`（AM38 第 9 项）及
   提案前持久化的 leader 自投票（`may_vote_in`）挡住。所以只要节点仍在 v 且未提案，`locked_qc.view < v`。
4. 迟到 QC 若以更高 view 重新认证**同一父块**（gov5 的情形），上下文仍匹配，发出的 justify 是新 QC(B, q)，
   q < v = header.view，约束成立；若 QC 认证的是**另一个块**，上下文不匹配，载荷丢弃并在新 lock 上重建，
   与澄清要求的"失败则提新块"一致。

## 实施

无生产代码改动。新增测试
`orchestrator::tests::am38_late_timeout_recertifying_parent_before_send_keeps_header_view_bound`
（`crates/n42-consensus-service/src/orchestrator/mod.rs`）：4 验证者，本节点（index 2）为 view 6 的 leader，
lock = QC(B, 3)，已开始在 B 上构建；在载荷就绪前，validator 3 的迟到 Timeout（view 6）携带 QC(B, 5)。
- 情形 1：lock 升到 5，view 不变；发出的提案 justify = QC(B, 5)，`check_profile1_header_view_bound(6, 5, 6)` 通过。
- 情形 2：迟到 QC 认证另一块 C，载荷不发、`next_build_at` 已排、新构建上下文为 (6, C)。

辅助函数：`am38_prepare_qc`（3/4 签名的 prepare 域 QC）、`am38_leader_of_view_6`、`am38_late_timeout`、`am38_sent_proposal`。
测试用 native 签名域；所测逻辑（lock 读取时机与上下文复核）与签名域无关。

## 问题与验证

- 没有可"修复前失败"的修复。改为做变异验证：
  (a) 去掉 `handle_payload_build_ready` 的上下文复核 → 情形 2 失败（在旧父块上发出提案）；
  (b) 让 `on_block_ready` 用 `durable_locked_qc`（模拟 justify 在更早时刻读取）→ 情形 1 失败。
  两项变异均已还原。
- `Phase` 不在 `n42_consensus` 根导出，需用 `n42_consensus::protocol::Phase`。
- `cargo test -p n42-consensus -p n42-consensus-service --lib`：308 + 406 通过；clippy（两 crate，`--all-targets -D warnings`）干净。只对新增片段做了 rustfmt。

## 状态

- [x] 代码路径审查，确认无缺口
- [x] 竞态确定性测试 + 变异验证
- [ ] PR 评审合并

## 后续

- 若将来 leader 引入"重提已有块"（例如 gov5 式在后续 view 重提锁定块），必须在 `on_block_ready`
  构造提案处用实际 justify 与该块的 header view 复核，失败则提新块；本测试应扩展覆盖该路径。
