# devlog-212：B4 活跃接收点统一时间上界 `floor(now) + 2`（2026-11-29）

## 背景

n42-rs `docs/MIXED_PRODUCTION_STANDARD.md` B4 于 2026-11-29 澄清（来自 gov5 gossip 校验的发现：
gov5 的 gossip 校验丢弃 `header.time > now` 的块，提议者时钟快 1-2 s 就失去 gossip 投递，可能损失一个 view）：

- 每个活跃接收点——gossip 校验、提议投票门、活跃区块导入——使用同一上界 `header.time ≤ floor(now) + 2`，
  任何点都不得更严格。
- 历史导入、追块区间导入、AM35 日志重放不施加任何墙钟上界。

此前 n42-26 只有 Round-1 投票门（`check_profile1_vote_time`）检查该上界；导入门
`validate_profile1_header` / `check_profile1_import_time` 无时钟（正确）。

## 审计

| 接收点 | 位置 | 之前 | 之后 |
|---|---|---|---|
| gossip：gov5 `block` 主题（Profile 1，AM36） | `crates/n42-network/src/service.rs:2897` | 无上界 | `> floor(now)+2` → Ignore（不转发、不上交、不扣分） |
| gossip：H2-v4 / gov5 `hotstuff_consensus` 提议 | `service.rs:3112` `profile1_h2_verdict` | 无（提议只带 block_hash，无块头时间） | 不变（无可检查字段） |
| gossip：原生 block_announce / compact block / consensus 主题 | `gossipsub/handlers.rs` `validate_message_with_gov5_block_cap` | 无 | 不变：Profile 1 不订阅这些主题（`g2_topics`） |
| 活跃导入：原生块数据（BlockAnnouncement / block_direct） | `orchestrator/execution_bridge.rs:935` `handle_block_data`（`follower_import`） | 无（仅无时钟准入） | 准入后加 B4 活跃上界 |
| 活跃导入：gov5 块（父块即执行头，非追块） | `orchestrator/mod.rs:2546` `process_h2_v4_gov5_block`（`follower_import`） | 无 | 准入后加 B4 活跃上界 |
| Round-1 投票门 | `orchestrator/mod.rs:2139` → `consensus_loop.rs:166` | `floor(now)+2` | 不变，改用共享的 `live_time_bound` |
| 追块：反向遍历 / 区间导入 | `mod.rs:2340`、`range_import.rs:706`（`catchup`） | 无 | 不变 |
| BlockSync 同步导入 | `execution_bridge.rs:1449` `import_and_notify`（`sync_import`） | 无 | 不变 |
| AM35 日志重放 | `journal_replay.rs:175` | 无 | 不变 |
| 观察者（不投票的 follower） | `observer.rs:1039/1136/1263` | 无 | 不变：其提升到规范头以 Decide / commit QC 为准，属于已提交块导入 |

reth：`EthBeaconConsensus::validate_header` 的 `ALLOWED_FUTURE_BLOCK_TIME_SECONDS`（15 s）只在 Paris 之前的分支；
Profile 1 创世要求 `terminalTotalDifficultyPassed = true`，从 0 号块起即 post-merge，故 reth 在活跃导入和追块/重放上
都不施加未来上界。`N42Consensus::validate_header` 直接委托 inner；`validate_against_parent_timestamp` 的严格 `>`
已由 adapter 对 Profile 1 的相等时间戳放宽处理。

## 设计

- 上界只有一处定义：`n42_network::gossipsub::profile1::live_time_bound(now) = now + 2`
  （`LIVE_TIME_SLACK_SECS = 2`），`check_profile1_vote_time` 与 gossip 的 `block_time_verdict` 都用它。
  放在 n42-network 是因为 n42-consensus-service 依赖 n42-network，反之不行。
- gossip 拒收用 `Ignore`：块头比本地时钟快不是对端作恶，不扣分；块仍可经追块到达。
- 导入门新增 `check_live_time`（`check_vote` 改为调用它）、`admit_live_known`、`admit_live_block`：
  先做无时钟准入（块头进入 admitted 集合），再查活跃上界。`TimeFuture` 不写入 refused 缓存，
  `is_permanent()` 对它返回 false。于是同一块之后经追块（`admit` / `admit_raw`，无时钟）或时钟前进后
  再次活跃导入都能通过，不会被“毒化”；也不进入 bad_blocks。
- 编排器新增 `profile1_admit_live_hash` / `profile1_admit_live_block`，只替换两个活跃导入点；
  `profile1_admit_hash` / `profile1_admit_block`（追块、同步、重放使用）不变。

## 测试

- `n42-network` `gossipsub::profile1::tests::b4_gossip_time_bound_is_floor_now_plus_two`：+0/+1/+2 Accept，+3 Ignore。
- `n42-consensus-service` `profile1_header::tests`：
  - `b4_live_bound_is_floor_now_plus_two`：`check_profile1_vote_time` 在 +3 拒绝（`TimeFuture`，bound = now+2），+2/+1/+0 接受。
  - `b4_live_import_and_vote_share_the_bound`：注入时钟；活跃导入与投票门在 +3 拒绝（非永久），时钟前进后 +2/+1/+0 同一块接受。
  - `b4_catchup_admits_without_a_clock`：时钟为 0 时块头远在未来，活跃导入拒绝，追块准入接受；活跃拒绝后同一块追块仍可准入。
- `orchestrator::tests::profile1::round1_vote_waits_until_the_header_time_is_near` 随之调整：原测试在时钟为 0 时
  经 `handle_block_data` 活跃导入块 2，现在该路径受上界约束。改为：V1 向量的投票时钟（time − 3）下活跃导入拒绝，
  时钟到 time − 2 时同一块导入成功（未被毒化），再回到原有投票门断言。V1 向量中 “now = time − 3（导入接受）”
  的含义仍成立于无时钟的准入门（追块路径）。

## 状态与后续

- [x] gossip、活跃导入、投票门统一上界；追块/同步/重放无时钟
- [x] 单元测试；clippy（consensus-service、network、node-bin）与两 crate lib 测试通过
- 后续：混合轮次中观察 `n42_gov5_blocks_rejected_total{reason="time_future"}` 与
  `n42_profile1_header_refused_total{rule="B4"}`，确认时钟偏差 ≤ 2 s 的提议者不再丢 gossip。
