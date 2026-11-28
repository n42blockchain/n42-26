# devlog-202：Profile 1 B1 祖先检查——本地历史缺口不是矛盾（2026-11-28）

## 背景

n42-rs 在 AM37 中发现 F8 第二部分：一个没有块 B 的成员把 B 的所有子块当作 B1 违规（"embedded QC block is not an ancestor"）拒绝，
从未去拉 B，一直卡住。对照 n42-26 main 703a756：

- 父块未知：`Profile1ImportGate::admit` 返回 `ParentUnknown`（可重试，不进拒绝缓存），Gov5 入口拉父块，正确。
- 父块已知、中间祖先未知：`is_ancestor` 走到未收录的头部就返回 false，变成 `Invalid(Qc)` 并写进 `refused`，永久拒绝。
  每个收录的头部都对着已收录的父块检查过，所以唯一的缺口是重启：gate 只用创世块和持久化头 seed，头的祖先不在。
  之后若某块嵌入的 CommitQC 指向持久化头以下的块（提交落后时可能），该块会被永久拒绝。e2e 中尚未出现，但与 n42-rs 同形。

## 设计

采用 gov5 的规则：只有正面矛盾才拒绝。

- `b1_ancestry(lookup, parent_hash, target) -> B1Ancestry { Ancestor, NotAncestor, Undecided(missing) }`：
  - 走到 target：Ancestor。
  - 正面矛盾：target 头部已收录且走到其高度或更低仍未遇到（同高度不同哈希），或走到创世块：NotAncestor。
  - 走到未收录的头部，或超过 256 层：Undecided（返回缺口哈希）。
- `admit` 对 Undecided 返回新的 `Profile1Refusal::AncestryUnknown { hash, missing }`：可重试，不缓存，块留给之后的拉取/补块。
- 启动时 gate 额外 seed 持久化头以下 256 个规范祖先（`profile1_gate_ancestors`，从 reth 读，零 registry root 的 24 元素形式哈希须等于规范哈希），
  重启后的第一批块的祖先检查不会停在头上。

## 测试

- `b1_ancestry_refuses_only_on_a_positive_contradiction`：完整链上的祖先/同高度旁支/未知 QC 块；去掉头以下历史后未知 QC 块为 Undecided、旁支仍为矛盾。
- `cargo test -p n42-consensus-service`（393）、`cargo test -p n42-node-bin --bin n42-node`（25）通过，clippy 无警告。

## 后续

- 与 #64 一起进最终 AM37：15 个整组 kill、落后成员、F8 sibling 与 extend-B 两种结局。
