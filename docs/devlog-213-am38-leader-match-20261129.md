# devlog-213：AM38 item 6 澄清——提案者必须是区块的封装者（2026-11-29）

## 规则

协调方据 gov5 的发现给 AM38 item 6 增补：Profile-1 提案 P 仅当
`leader(header.view) == leader(P.view)` 时可投 Round-1 票，即区块由提案者本人构建并封装。
同一 leader 在其 tenure 内重提自己的区块（`header.view < P.view`）仍允许（见 orchestrator
`handle_h2_v4_gov5_block` 中 "A verified proposal can legitimately re-propose ..." 注释）。

## 修复前的状态

- 引擎验证提案签名者为 `leader(P.view)`（`n42-consensus/src/protocol/proposal.rs` InvalidProposer）。
- 导入门 B3/B2 把 coinbase 与封装签名绑定到 `leader(header.view)`（`profile1_header.rs` `validate_profile1_header`）。
- 投票门 `check_vote_view` 只查 `justify.view < header.view <= P.view`。

三者之间没有任何检查把 `leader(header.view)` 与 `leader(P.view)` 连起来：区间允许
`header.view < P.view`，当中可能换了 leader，于是 view v 的 leader 可以把前一位 leader
已封装的区块（只要 header.view 高于 justify.view）放进自己的提案并拿到投票。B2 不蕴含该规则。

## 设计与实施

- 在投票门（与 `check_vote_view` 同处）加一条检查，不动导入：导入判断的是区块本身，
  而该规则判断的是"这次提案"，同一区块可被其封装者在后续 view 合法重提。
- `profile1_header.rs`：新纯函数 `check_profile1_header_leader(header_view, proposal_view, validators, tenure)`，
  用 n42-consensus 的 `leader_index`（`(view / tenure) % n`），tenure 取导入门已解析的 genesis `LeaderSchedule`；
  新错误 `Profile1HeaderInvalid::HeaderLeader`，规则标签 `AM38-leader`，与 `HeaderViewBound` 一样非永久
  （拒的是提案，不是区块）。
- `Profile1ImportGate::check_vote_view` 先查区间，再查 leader 一致；`profile1_vote_allowed` 无需改动，
  拒绝经 `log_profile1_refusal(.., "round1_vote", ..)` 记录并弃权。
- 规则按字面实现为 leader 相等：n 个验证者轮转一圈后同一 leader 再次当值，若仍满足区间，
  重提也被允许（这仍是该 leader 自己封装的区块）。

## 测试

- 新增 `am38_header_leader_matches_the_proposal_leader`：tenure 1 下他人 leader 的区块（P.view = h+1..h+3）
  被拒、`header.view == P.view` 允许；把门的 tenure 改为 4 后同一 leader tenure 内重提（P.view = 3 > h = 2）
  允许、下一 tenure（P.view = 4）被拒；另覆盖纯函数边界。
- 原 `am38_header_view_bound_at_the_vote` 的"三 view 后重提"在 n = 4、tenure 1 下换了 leader，
  改为 h+4（同一 leader）。
- `cargo clippy -p n42-consensus-service -p n42-consensus --all-targets -D warnings` 通过；
  `cargo test -p n42-consensus-service --lib` 426 通过。

## 后续

- 混合轮次观察 `AM38-leader` 拒绝计数；n42-rs 标准文本落地后对照措辞（尤其轮转一圈后的同 leader 情形）。
