# devlog-206：Profile 1 AM39——configDigest、整数与键规则（2026-11-29）

分支 `feat/am39-config-rules`（基于 main 77423f2），**只建分支、不开 PR、不合并**：当前矩阵的创世文件 `extraData`
仍为空，gov5（`feat/am39-config-digest`）与 n42-rs 同样把 AM39 留在分支上，等矩阵结束后统一重生成 V1/V8 与矩阵创世再合并。

## 背景

标准 AM39（n42-rs c3f84299c `docs/MIXED_PRODUCTION_STANDARD.md`）：Profile 1 的共识配置（validators、leaderTenure、
epochLength、timeouts、blockIntervalMs、committeePool、forks、reward）此前不进入创世头，两个配置不同的节点有相同的
chainId / 创世哈希 / fork digest / 签名域，直到某个值第一次起作用才分叉（mxd1/mxd2 的 epochLength 20/21 同一创世哈希）。
AM39 规定创世 `extraData = configDigest = keccak256("N42P1CFG" ‖ 0x01 ‖ fields)`，于是创世哈希、握手与所有签名域都绑定了配置。
随后 n42-58 的裁决补充了整数与键规则（规则 1/2/3）和规则 3a（alloc 地址、storage 槽按值比较）。

## 设计决策

1. **检查顺序**：文件字节层面的键/字面量规则（重复键、大小写变体、3a、> 2^53-1 的数字字面量）最先，在任何结构解码之前
   （与 gov5 `CheckProfile1GenesisJSON` 一致，serde_json 的 `Value` 会静默保留重复键中的一个）；随后 P4（封闭键表、
   各字段 JSON 类型、A8 奖励规则）；P4 通过后才计算 digest（presence → 编码）；最后 `extraData` 必须恰为 32 字节且等于 digest。
   满足标准中 n42-26 提出的“P4 先行”——两个客户端不会在 digest 一致但是否加载不一致的情况下分歧。
2. **P4 不放宽**：P4 对 `chainId`、hotstuff 各 u64 字段要求 JSON number、fork 字段要求 JSON number 0、`devBlockReward`
   要求十进制字符串（AM8）。AM39 的“number 或 hex/decimal 字符串表示同一整数”只用于 digest 编码器本身（标准原文：参考脚本
   接受两种写法是便利，不是更宽松的 P4）。`devBlockReward` 在 P4 中新增规范性检查：不允许前导零（"00" 拒绝）。
   `blobSchedule` 在 P4 中仍是可选键（V8 `allowed-keys.json` 如此），AM39 的 presence 检查使其事实上必填，且只允许
   `cancun`/`prague`/`osaka` 三个键；P4 不对其子字段定类型，所以 blob 子字段按 AM39 规则 1/2 接受 number 或规范字符串。
3. **规则 1（规范整数）只作用于 digest 表字段**，与 gov5 相同；顶层 header 字段（nonce、timestamp、gasLimit 等）与 alloc
   余额不在 digest 中（由创世哈希/stateRoot 直接绑定），仍按 alloy 的解析。规则 2（数字字面量 ≤ 2^53-1）作用于整个文件。
4. **规则 3 的“规范命名的键”**：顶层（gov5 列表 ∪ alloy Genesis 字段）、`config`（P4 键表）、`config.hotstuff`、
   `committeePool`、`validators[]`、`blobSchedule` 及其三个子对象、alloc 账户（balance/code/nonce/storage/secretKey）。
   alloc 地址与 storage 槽键是数据，不做大小写变体检查，改由规则 3a 按值比较。
5. **规则 3a**：alloc 键去掉可选 `0x`/`0X` 前缀后若为 40 位 hex，按小写比较；storage 键去前缀后 1..=64 位 hex，左补零到
   32 字节比较。格式不对的键按原文比较（alloy 解析时本身会拒绝）。
6. **n42Profile 的大小写变体**：`--chain` 解析器原来用 `contains_key("n42Profile")` 判断是否走 Profile-1 路径，
   `"N42Profile"` 会落到 reth 的以太坊解析器当普通链加载。现在 `raw_genesis_declares_profile` 对 `config`/`n42Profile`
   不区分大小写匹配，使变体进入 Profile-1 读取器并被规则 3 拒绝。
7. **pre-AM39 读取器**：V1–V11 等跨客户端向量的创世仍是空 `extraData`，按标准要等矩阵后统一重生成，本分支不改它们。
   新增 `profile1_chain_spec_pre_am39`（原行为：空 extraData，无 AM39 规则），只给这些向量测试用；节点路径（`--chain`
   解析器）只走 `profile1_chain_spec_from_text`。考虑过的替代：给测试创世补 digest——会改动 V1/V5/V7 钉住的哈希链，
   违背“矩阵后再重生成”。

## 实施

- `crates/n42-chainspec/src/profile1/am39.rs`（新）：
  - `profile1_config_digest(&Map) -> (B256, Vec<u8>)`：AM39 v1 字段表，无默认值，缺失或 null 字段报
    `refused: missing …`；`blobSchedule` 多余键报 `key "bpo1" refused`；u16 validator 计数、48 字节 blsKey、20 字节地址、
    32 字节 seed，字符串一字节长度 + ASCII。
  - `am39_uint(&Value, bits)` / `parse_canonical_uint_str`：规则 1 与宽度（u8/u64/u256）。
  - `check_profile1_extra_data(extra, digest)`：0/31/33 字节报 `got N bytes`，值不同报 `is not the configDigest`。
  - `check_profile1_genesis_text(&str)` / `check_profile1_genesis_value(&Value)`：serde `DeserializeSeed` + `Visitor`
    的 token 级扫描（带对象路径），重复键、大小写变体、3a、数字字面量；文本版还拒绝尾随数据。serde_json 未启用
    `arbitrary_precision`（数字经 visit_u64/i64/f64 到达），单元测试覆盖 2^53、负数、1e300、> u64 的字面量。
- `profile1/mod.rs`：`profile1_chain_spec_from_text`（节点入口）→ `profile1_chain_spec`（AM39 严格：值级键规则 → P4 →
  digest → extraData）；`profile1_chain_spec_pre_am39`；创世头的 `extraData` 改为取自文件（32 字节 digest），
  `check_profile1_header_fields` 接受 0（pre-AM39 向量）或 32 字节。
- `profile1/config.rs`：`parse_dev_block_reward` 规范性（无前导零），错误文本带 `string integer "…" is not canonical`。
- `bin/n42-node/src/chainspec_parser.rs`：读取文本并交给 `profile1_chain_spec_from_text`。
- `n42-consensus-service` `profile1_header_view`：块 0 一律为 view 0（创世不带 seal，extraData 现在是 32 字节 digest，
  原来以“空 extra”判定创世，会把 digest 当 seal 解析失败）。
- 测试调用点（n42-consensus、n42-consensus-service、n42-node tests、n42-chainspec tests）改用 `profile1_chain_spec_pre_am39`。
- 向量：gov5 83fe2597 `internal/testdata/profile1/am39/` 原样复制到 `crates/n42-chainspec/testdata/profile1/am39/`；
  参考脚本 n42-rs c3f84299c `scripts/p1-config-digest.py` 复制到 `scripts/`。

## 交叉核对

| 项 | 结果 |
|---|---|
| mxa1 / mxa1dep / mxa2 / mxa3 / mxa3r digest | `0x062330ca91e77245f8d629c1ceb3c7309bf2c765efe59a2a064aaf8156fca358`，779 字节 |
| mxd1 digest | `0x133acd14036c095908ef898daae688cb3e47e8054ee5dfc1c2f40b50cd51fb8e`，779 字节 |
| mxd2 digest | `0x9d4cddff7852cdbdeeaa8fbe8e9fa88c8fd46b2d454382ef32cdb45b2d97f8d3`，779 字节 |
| genesis-mxa1-am39 创世哈希 | `0xc9fbc5b65a59f60c2f814fd6c2fda63bdef50db70149a9658f2da863bbe3ab01`（= gov5 = n42-rs） |
| genesis-mxa1（空 extraData，pre-AM39 读取器） | `0x2e52b4efdb5c522b4cacfa9aa799c3c243f930169f4db8030edcfab89d05270e` |
| gov5 refused/ 15 个向量 | 全部拒绝，且错误文本都包含 gov5 `expected_errors.json` 的子串 |
| Python 参考脚本 | 8 个创世的 digest 与上表一致 |

## 测试

- `crates/n42-chainspec/tests/profile1_am39.rs`（8）：矩阵创世 digest、AM39 创世加载与哈希（含启动时由解析后 genesis
  重建的头）、pre-AM39 哈希与拒绝、gov5 refused 全集与映射、规则 3a（地址大小写、有无 0x、短/长槽）、规则 1/2
  全文件（alloc 外的字面量、blob 子字段、顶层/n42Profile 大小写变体）、number 与规范字符串同编码、宽度。
- `profile1::am39::tests`（5）：规范整数表、宽度、字面量扫描、键扫描、3a。
- `chainspec_parser` 测试（6）：AM39 文件得到标准创世哈希、V1（空 extraData）被拒、未知键、文件内重复键、`N42Profile`
  变体被拒而非按普通链加载、其它链不变。
- 改用 pre-AM39 读取器的套件：`n42-consensus` lib（308）、`n42-consensus --test profile1_v7`（6）、`n42-consensus-service` lib
  （405，7 ignored）、`n42-node` 的 profile1_vectors / profile1_import / profile1_deferred / deferred_check_speed 全部通过。
- `cargo clippy -p n42-chainspec -p n42-node-bin -p n42-consensus -p n42-consensus-service -p n42-node --all-targets -- -D warnings` 通过。

## 问题

- gov5 83fe2597 的 `duplicate_alloc_key` 是字面重复键；规则 3a（按值比较）在 gov5 该提交中尚未实现，本客户端已实现并以
  生成的变体测试覆盖。n42-rs c3f84299c 的参考脚本用 `int(v, 0)` 解析整数、`json.load` 合并重复键，并未实际执行规则 1/2/3/3a
  （标准第 4 条说它“applies the same rules”）；digest 结果不受影响。
- 共享 target 目录 `/data/n42-build/n42-26-reth20` 被同布局的其它 worktree 并发构建时，n42-chainspec 的 rlib 会被对方覆盖
  （同一 metadata 哈希），表现为 `unresolved import profile1_chain_spec_pre_am39`；touch 本 crate 源文件强制重编后通过。
- 一个 Value 级的入口无法看到字面重复键（serde_json 已合并），因此节点必须走文本入口；`profile1_chain_spec(&Value)` 的文档写明了这一点。

## 状态

- [x] configDigest 编码与校验、extraData 门
- [x] 规则 1、2、3、3a
- [x] gov5 向量复制与测试、参考脚本交叉核对
- [x] `--chain` 入口改为文本加载，`N42Profile` 变体不再绕过
- [ ] V1/V8/矩阵创世重生成（矩阵后，与 gov5/n42-rs 同步）
- [ ] V12 正式向量（含 3a 拒绝文件）

## 后续

矩阵结束后：重生成 V1/V8 与矩阵创世（`extraData` = digest），去掉测试中的 `profile1_chain_spec_pre_am39` 调用（或仅留给历史
向量），合并本分支，然后进行一轮混合运行。

## 第二轮（2026-11-29）：gov5 最终向量、标准终稿对齐

### 背景

- gov5 最终向量在 `feat/am39-config-digest` 45209592（18 个拒绝用例），新增 3 个规则 3a 用例：
  `alloc_address_case_variant`、`alloc_address_without_0x`、`storage_slot_short_long`。
- 标准终稿口径（协调者转达）：解析阶段允许空 `extraData`（V1–V11 可回放），`init` 与节点启动拒绝；节点启动时检查已存储
  的 0 号块头与配置。n42-rs origin/main 的标准文本（7403597a9 及以后）中 AM39 一节仍写“empty … refuses the start”，
  尚未写出“parse only”的字样，本轮按协调者转达的终稿口径实现。
- 参考脚本在 n42-rs main 37c70105a 变为严格（键范围与 3a），已重新复制。

### 设计与实施

1. **解析 vs 启动分层**：
   - `profile1_chain_spec(&Value)` / `profile1_chain_spec_from_text`：键与字面量规则、P4；`extraData` 非空时先算原始
     config 的 digest（在 alloy 解析之前，使 AM39 规则的拒绝不被 alloy 的类型错误掩盖），再要求等于 digest；空则放行。
   - `check_profile1_start_genesis(&Genesis)`：由**解析后的** config（alloy `ChainConfig` 序列化回 JSON，对 mxa1 往返
     得到相同 digest）计算 digest，要求 `extraData` 恰为该 32 字节值，空/其它长度/其它值拒绝。
   - `bin/n42-node` main：`Cli::parse()` 之后、`run` 之前，对 `node`、`init`、`init-state` 命令的 chain spec 调用
     `refuse_pre_am39_profile1_start`（reth `Commands::chain_spec()` 是公开的，钩子干净，不需要改 reth）；
     `install_genesis_profile` 也再调用一次。
   - **已存储 0 号块头检查**：`check_profile1_stored_genesis(stored_hash, &header0, digest, expected_hash)`，
     main 在 orchestrator 与 observer 两个启动点、建 Profile-1 header gate 之前从 reth provider 读 0 号块
     （`block_hash(0)` + `header_by_number(0)`），要求其 `extraData` 等于当前配置的 digest、哈希等于本配置的 Profile-1
     创世头哈希。n42-26 不单独存储 config（配置来自 `--chain`），所以“已存储 config”即启动时解析的配置；reth 启动时本身也
     比较创世哈希，这里补上按 digest 给出的明确拒绝原因。
2. **`profile1_chain_spec_pre_am39` 删除**：解析接受空 `extraData` 后，V1/V5/V7/V8/V11 等测试直接用
   `profile1_chain_spec`，且这些旧创世都通过 AM39 键/字面量规则（n42-chainspec V1/V8 套件 14 个、consensus、
   consensus-service、n42-node 套件全部通过）。
3. **3a 错误文本对齐 gov5**：`alloc: duplicate key "<后者>" refused: names the same address as "<前者>"`，storage 路径为
   `alloc.*.storage`（与 gov5 一致，地址与槽是数据，路径用 `*`）。
4. **`n42_chainspec_from_genesis`（lib.rs 的公开加载函数）**：原先会把 Profile-1 文件当普通以太坊创世加载，现在遇到
   `n42Profile` 改走 Profile-1 读取器并做启动检查。
5. **内置 spec 规则**（“AM39 built-in specs”）：n42-26 没有内置 Profile-1 spec；代码构造的 `n42_dev_chainspec*` 不含
   `n42Profile`。新增单元测试 `built_in_specs_are_not_profile1` 守住这一点。

### 结果

- 18 个 gov5 拒绝用例全部拒绝，错误文本都包含 `expected_errors.json` 的子串；`empty_extra_data` 在启动阶段拒绝，
  其余 17 个在解析阶段拒绝（测试中逐个断言阶段）。
- 参考脚本（n42-rs 37c70105a）：`--self-test` 通过；`--check` 对 genesis-mxa1-am39 通过；对 18 个拒绝文件全部以退出码 1
  失败；8 个创世的 digest 与 Rust 一致。
- 行为变化：`--chain` 解析接受空 `extraData`（旧哈希不变，例如 V1 `0x188e9d93…90dc`），但 `node`/`init`/`init-state`
  拒绝；非空且错误的 `extraData` 在解析阶段即拒绝；节点启动额外核对已存储 0 号块头。

## 第三轮（2026-11-29）：按“Where each check runs”核对顺序

n42-rs main 的 AM39 第 2 条终稿：`init` 及所有从创世文件初始化 datadir 的命令须在打开任何 datadir 之前拒绝空/错误的
`extraData`；节点启动须在 engine 与 RPC 启动之前核对已存储 0 号块头。

- **问题**：上一轮把 0 号块头检查放在 orchestrator/observer 启动点（`on_node_started` 之内），那时 reth 的 engine
  与 RPC 已经起来，不满足 (b)。
- **0 号块头检查移到 `on_component_initialized`**：reth `EngineNodeLauncher` 的顺序是打开数据库 → `with_genesis`
  （新 datadir 写入创世、已有 datadir 比较创世哈希）→ 构建组件 → `on_component_initialized` → 启动 add-ons（RPC）→
  启动共识 engine → `on_node_started`。钩子拿到 `node.provider`，检查失败返回错误，launch 中止，engine 与 RPC 不会启动。
  原先两处启动点的调用删除。
- **命令范围**：reth 中凡以 `AccessRights::RW` 打开环境的命令都会对新 datadir 写入创世（`init_genesis_with_settings`）：
  `node`、`init`、`init-state`、`import`、`import-era`、`stage`、`prune`、`db`（部分子命令）、`download`。
  `Cli::parse()` 之后、`run` 之前，对带 Profile-1 chain spec 的所有命令执行检查，只豁免从不以 RW 打开的
  `dump-genesis`、`p2p`、`export-era`、`re-execute`（`db` 子命令的读写权限在 reth 内部私有，整体纳入）。
  因为在命令运行前检查，早于任何 datadir 打开。

## 共享向量按原文回放（2026-12-23，仅测试）

设计：测试读向量文件里的 `steps`、`error`、`outcome`，不再只比较用例名与接受/拒绝；手抄的表换成文件本身并校验 sha256；
只打印的结果改为断言；缺语料在要求语料的环境里算失败。未改生产代码。

- V6（`crates/n42-consensus-service/tests/profile1_v6.rs`）：`round1_gate`、`round1_refused_block`、`round2_gate`、
  `lock_moves_to_higher_justify` 按原步骤回放，引擎与节点一致地要求 deferred check。唯一允许的差异：Round-1 票还要等本节点自己导入该块，
  即“最迟在自己导入之后投 1 票”。19 个用例都核对 `input`、`steps`、`outcome`；错误文字不同的 8 个集中在 `OUR_ERRORS` 一张表里。
  未核对：`round1_refused_block` 的日志与计数器（引擎之外）。
- AM48 `vote_order.json`（`crates/n42-consensus/testdata/profile1/rs/AM48/`）：16 行签名、10 行重启、3 行合并全部由文件驱动，
  含 `round1_not_current_view`；水位合并在真实的 vote log 上做。`restart_committed_above_view_unverifiable` 允许两种结果，本节点拒绝启动。
- V5 的 `vote` 拒绝用文件的 `nowUnix` 判断，V1 的同名用例要求正是该错误；未知的 `check` 值使测试失败。
- 奖励向量的 8 个 `refusedConfigs` 逐个改在创世上，各以对应原因被拒。
- CP1 next-block v2/v3：在 `state.jsonl` 与 `qmdb.bin` 上执行 P+1，`parent_post_state_root`、`expected_p1_execution` 五个字段及 P+2 携带的值一致。
- r5 的 171 条导入结果每次都跑并断言（debug 约 95 秒）；子进程 panic 不再算作“拒绝”。
- `N42_REQUIRE_CORPORA=1` 时，`N42_GOV5_ECRECOVER_CORPUS`、`N42_PRECOMPILE_VECTORS`、`N42_PRECOMPILE_VECTORS_EXTRA`
  任一未设即失败。
- 新引擎测试：锁在 PrepareQC(16) 的成员拒绝视图 24 中基于 QC(8) 的提案；收到该块经验证的 PrepareQC(24) 后锁为 24，投一张 CommitVote、不投 Round-1 票，
  已执行则立即投，否则执行后投。

结果：没有一条向量变红。
