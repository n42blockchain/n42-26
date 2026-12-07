# devlog-253: Profile 1 — no N42 randomness precompile at 0x0302 (2026-12-06)

Ruling: coordinator GO, 2026-12-06. On Profile 1, `0x0302` is an ordinary
account in every respect: not in the precompile set, not pre-warmed (EIP-2929
cold), no special gas, not a precompile to any other check (EIP-7702
delegation, tracing, `eth_createAccessList`, `eth_estimateGas`, the pool).
N42-native chains keep the precompile.

Finding: n42-26 installed the randomness precompile on every chain
(`n42_precompiles` extended `Precompiles::base(spec)` with `0x0302`), while gov5
and n42-rs have nothing there on Profile 1 (19 precompiles on n42-26 against
18). Any CALL, STATICCALL, DELEGATECALL, value transfer, BALANCE or EXTCODE*
touching `0x0302` therefore diverged in gas, return data, receipts and state.
**Chain 94 (pin 2fb9dc3) carries this divergence latent**: no block has hit it
so far; the next pin (mx7702b / mxup) must include this change, which removes it.

## 1. Switch

- `N42EvmFactory` gains `no_randomness` (`without_randomness_precompile()`,
  `randomness_precompile()`); `precompiles(spec)` builds
  `n42_precompiles(spec, with_randomness)`. The leaked precompile-map cache is
  keyed by `(SpecId, with_randomness)`; without the flag the map is exactly
  `Precompiles::base(spec)`.
- `N42EvmConfig::with_evm_factory` (and so `N42EvmConfig::new`) strips the
  precompile from whatever factory it is given when
  `randomness_precompile_active(genesis)` is false, i.e. when the genesis
  declares `n42Profile` (`n42_chainspec::profile1::genesis_declares_profile`,
  the same predicate as `profile1_amsterdam_execution_at`). Note:
  `is_n42_native` is true for Profile 1 too, so it is not the predicate.
- Every EVM is made from that one factory: the import and payload-validator
  executors, the builders (`parallel_payload`, `parallel_build::batch_config`),
  the reth payload prewarm (its precompile cache wraps
  `evm_factory.precompiles(spec)`), RPC (`eth_call`, `eth_estimateGas`,
  `eth_createAccessList`, tracing, `eth_config`), the mobile packet generator,
  the mobile verifier, the QMDB replay tool and the benches.

Alternatives considered: a separate factory type for Profile 1 (more generic
plumbing through `EthEvmConfig<ChainSpec, F>` for no gain); deciding in
`precompiles(spec)` from the chain id (the factory does not see the genesis).

## 2. Every 0x0302 / precompile-address site

| Site | Treatment |
|------|-----------|
| `n42-execution/src/evm_factory.rs` (`n42_precompiles`) | the switch above |
| `n42-execution/src/direct_transfer.rs:530` `in_precompile_range` (<= 0x1ff or 0x0302) | kept: it only sends a transfer to evm2 instead of the batch fast path, which is correct on both chain kinds; comment added |
| `n42-execution/src/fast_transfer.rs:205` | asks `host.precompiles().contains(&to)`, so it follows the factory; nothing to do. Its `0x0302` test runs on a native chain spec |
| `parallel_build.rs:1442` test | native chain; unchanged |
| evm2 pre-warm (`warm_precompiles` from the provider) | follows the precompile set: `0x0302` is cold on Profile 1 (asserted) |
| EIP-7702 delegation to a precompile (evm2) | asks the host's precompile set; follows the factory |
| `evm2-inspectors` access list (`host.precompiles().addresses()`), 4byte tracer | follow the host; `eth_createAccessList` now lists `0x0302` on Profile 1 (tested) |
| reth `eth_config` (`evm.precompile_ids()`), `eth_simulateV1` precompile moves (`has_precompile`) | follow the EVM |
| reth patches (`patches/reth-*.patch`) | no precompile-address predicate (only the precompile cache map plumbing) |
| n42-node builders, RPC, `qmdb_replay_main.rs`, mobile packet loop | `N42EvmConfig::new(chain_spec)`: covered |
| n42-mobile `verify_block` / `verify_block_stream` | `N42EvmConfig::new(chain_spec)`: covered when the phone is given the Profile-1 chain spec |
| pool | no precompile check |

Gaps found on the way, not fixed here (mobile on Profile 1 is not wired up
yet): `n42-mobile-ffi` always verifies with `n42_dev_chainspec()`, and the
mobile packet carries the header as Ethereum RLP, which cannot encode a
Profile-1 header (`slotNumber` set, no `blockAccessListHash`): the phone's
`Header::decode` fails with `UnexpectedLength`.

## 3. Vectors and tests

`crates/n42-node/testdata/p1_no_0302/` (`p1_no_0302_vectors.json`, README,
SHA256SUMS): one block on gov5's standard genesis with 7 + 7 transactions,
CALL / STATICCALL / DELEGATECALL through caller contracts, a plain value
transfer, a call with the target in its access list, BALANCE and EXTCODEHASH
through probe contracts, against `0x0302` and against the control `0x0101`
(the first address above P256VERIFY `0x0100`, the highest of the 18 Profile-1
precompiles). Expected per transaction: status, gas used and its EIP-8037
split, return data, logs; per block: receipts root, QMDB root, QMDB writes,
post-state.

`crates/n42-node/tests/profile1_no_randomness_precompile.rs`:
- `p1_no_0302_vector_equals_this_node`: the file and SHA256SUMS equal this
  node's execution byte for byte (`N42_P1_NO0302_VECTORS_UPDATE=1` rewrites);
  the precompile set of the Profile-1 EVM equals `Precompiles::base(AMSTERDAM)`,
  18 entries `0x01`-`0x11` and `0x0100`;
- `p1_0302_behaves_like_the_control_address`: each `0x0302` transaction equals
  its `0x0101` twin; empty return data for the five call kinds; the value is
  credited to `0x0302`; the probes see balance 1,000,000,007 and
  `keccak256("")`;
- `p1_access_list_inspector_lists_0302`;
- `p1_mobile_verifier_agrees_with_the_node`: `verify_block_stream` on the
  node's read log computes the node's receipts root (the packet header leaves
  `slotNumber` out, see the gap above; SLOTNUM is the block number either way).

`evm_factory` unit tests: native sets still carry and pre-warm `0x0302`; the
stripped sets equal `Precompiles::base(spec)` for FRONTIER..AMSTERDAM, and
`0x0302` is cold.

Before the change (measured by forcing the precompile on): the `0x0302` CALL /
STATICCALL / DELEGATECALL used 2,797 gas less and returned 32 bytes, the value
transfer and access-list call 100 more with a 32-byte output, BALANCE and
EXTCODEHASH 2,900 less; receipts root `0x300b4459...6711` instead of
`0x4ed22fbb...23cb`.

Comment-only fix in `evm_config.rs`: n42-rs main gates the EIP-8282
builder-request calls too (`engine-types/src/n42_evm.rs`), so the old remark
that it makes them on Profile 1 was stale; test geneses may carry the
predeploy code, the calls stay off either way.

## 3a. Review follow-up: RPC and EIP-7702 tests

The independent review of #141 found no blockers and asked for RPC-level
evidence instead of the structural argument. Added to
`profile1_no_randomness_precompile.rs`:

- RPC, through reth's own helpers (no started node): `reth_rpc::EthApi` built
  as `N42EthApiBuilder` builds it (the node's `N42EvmConfig`, the N42 RPC
  converter `n42_receipt_converter`, a reth `Pool` over the node's validator)
  over a reth `MockEthProvider` holding the vector's Profile-1 genesis, and
  `reth_rpc::DebugApi` over it.
  - `p1_rpc_eth_call_to_0302_is_empty`: `eth_call` to `0x0302` with data, and
    through the STATICCALL caller, answer empty like `0x0101`; on the native
    dev chain the same call still answers 32 bytes;
  - `p1_rpc_estimate_gas_equals_the_control`: `eth_estimateGas` direct and
    through every caller and probe equals the `0x0101` twin;
  - `p1_rpc_create_access_list_lists_0302`: `create_access_list_at` (->
    `create_access_list_with`) lists `0x0302`, with the twin's gas;
  - `p1_rpc_call_tracer_shows_a_plain_call`: `debug_traceCall` with
    `callTracer`: one inner CALL to `0x0302`, no output, no error, gas equal
    to the twin's.
- EIP-7702 `p1_delegation_to_0302_behaves_like_the_control`: one type-4
  transaction delegates authority 1 to `0x0302` and authority 2 to `0x0101`
  (authorities chosen with equal zero-byte counts so their calldata costs
  the same); calls to each authority, direct and through the CALL caller,
  agree in status, gas and empty output.

Every one of these fails with the precompile forced on for Profile 1
(checked), so each is sensitive to the switch.

`direct_transfer::in_precompile_range` keeps `0x0302`: it only picks evm2
over the batch fast path, never a result, and the range already sends
`0x0101`-`0x01ff` to evm2 on every chain; the comment says why. The vector
file is unchanged (v1, `511f2efe...410d`, passed 14/14 byte-exact by gov5).

## 4. Status

- [x] switch, cache key, `randomness_precompile_active`
- [x] all sites audited
- [x] vectors, README, SHA256SUMS; four integration tests; unit tests
- [ ] in the mx7702b / mxup pin (coordinator)

## 5. Next

Independent review of the execution code; gov5 and n42-rs check the vector
file. Mobile on Profile 1 (chain spec in the FFI, Profile-1 header encoding in
packets) is separate work.
