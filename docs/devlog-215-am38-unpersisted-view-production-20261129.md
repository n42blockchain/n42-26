# devlog-215：AM38 item 9 / E15——视图变更未落盘时拒绝在该视图出块（2026-11-29）

## 缺口

`persist_view_change`（`crates/n42-consensus-service/src/orchestrator/state_mgmt.rs`）在没有提交覆盖的
视图变更（TC、NewView、f+1 timeout join、QC 跳跃）后 fsync 写入 current view 与 `c`。
写入失败时原先只记 ERROR "failed to persist the view change" 后继续：引擎已在新视图 v，若本节点是 v 的
leader，仍会构建、封装并提案。重启后恢复到更低的视图，可能在同一 v 再提一个不同的块，即 E15 二重提案。

## 生产路径（修复前全部照常执行）

调用点：`consensus_loop.rs` `handle_view_changed` 中 `self.persist_view_change()`，其后同一函数里
leader 分支 `take_ahead_build(new_view)` 与 `begin_leader_build_wait` / `evaluate_leader_build_wait`
直接进入出块，失败与否不影响。

- 构建触发：`execution_bridge.rs` `do_trigger_payload_build_on`（`do_trigger_payload_build` 包装），
  来自 `schedule_payload_build`（含 fast-propose 立即构建）、`evaluate_leader_build_wait`、
  build 定时器、延迟 finalization 后 leader 立即构建、`build_ahead_on` 提前构建；
  它与 `build_on_output`（封装后的自有块输出上构建子块）是仅有的两个 `spawn_payload_resolve_task` 调用者。
- 封装/提案：`mod.rs` `handle_payload_build_ready` 是唯一向引擎送 `ConsensusEvent::BlockReady` 的地方，
  引擎 `proposal.rs` `on_block_ready` 是唯一签发 `Proposal` 的地方（`EngineOutput::BroadcastMessage(Proposal)`
  经 `handle_engine_output` → `broadcast_via_rotor`）。构建完成（block_ready_rx）与 `take_ahead_build`
  释放提前构建的 payload 都经它。
- 锁定块重提：本仓没有独立的 re-propose 路径；leader 总是在 LockedQC 父块上新建块，经上面同一入口。

## 设计

采用 gov5 方式（前进但拒绝生产），侵入最小：

- `ConsensusService` 新字段 `unpersisted_view: AtomicU64`（0 = 无）。`persist_view_change` 失败时
  `fetch_max(view)`。
- `note_persisted_view`（视图变更快照、提交快照、关机快照成功时都会调用）在已落盘视图 ≥ 记录值时清除记录。
- `refuse_unpersisted_production(view)`：记录存在且 `view <= 记录值` 时先重试一次 `persist_view_change`；
  重试成功则放行，否则记 WARN "view not persisted; refusing to produce in this view (AM38/E15)"
  （target `n42::cl::sync`，带 view 字段）、计数 `n42_unpersisted_view_production_refused_total`，返回拒绝。
- 闸门放在三处，覆盖全部生产路径：`do_trigger_payload_build_on`（目标视图 = ahead 上下文视图或当前视图；
  非 ahead 时 `schedule_build_retry`，2 s 后再试，即在本视图内周期性重试落盘）、`build_on_output`、
  `handle_payload_build_ready`（BlockReady 前的最后一道门）。
- 投票不受影响。未采用"留在旧视图"（n42-rs 方式）：需改动引擎视图推进，侵入更大。
  也未用引擎 `set_proposal_floor`：floor 只挡提案不挡构建，且不可撤销，无法支持重试成功后放行。

## 测试

- `am38_unpersisted_view_refuses_production_until_a_later_persist`：state_file 的父路径是普通文件，
  view 2 的落盘失败；`do_trigger_payload_build`、`build_on_output` 不构建，`handle_payload_build_ready`
  不出 Proposal。移除阻塞文件后 TC 进入 view 3，快照写入 view 3，构建与 Proposal(view 3) 恢复。
- `am38_unpersisted_view_produces_after_a_successful_retry`：同一 view 2 内磁盘恢复，
  `handle_payload_build_ready` 的重试写入成功，Proposal(view 2) 发出，快照 current_view = 2。
- 变异检查：去掉失败时的记录，两个测试均失败（"no build in view 2" 断言），确认修复前构建照常进行。
- `cargo clippy -p n42-consensus -p n42-consensus-service -p n42-node-bin --all-targets -- -D warnings` 通过；
  `cargo test -p n42-consensus-service --lib` 432 通过、7 忽略。

## 后续

- 无。若需要，可在节点指标面板加 `n42_unpersisted_view_production_refused_total` 告警。
