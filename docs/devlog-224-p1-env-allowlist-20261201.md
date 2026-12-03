# devlog-224: V14-4, the Profile-1 environment allowlist (2026-12-01)

## 1. Why

The AM10 check refuses a fixed denylist: `PROFILE1_FORBIDDEN_ENV` plus the `N42_GOV5_` and `N42_REWARD_`
prefixes. An audit of the v1.3.1 pin 1e35881 (`/data/n42-build/audit-notes/devnet/n42-26-pin-1e35881-forbidden-modes.md`)
found that the n42-node process reads 153 `N42_*` names. 61 of them change execution, state, block building,
sync or keys, and 24 of those were live on a Profile-1 genesis. Examples:
- execution and state paths: `N42_FAST_TRANSFER`, `N42_PARALLEL_IMPORT`, `N42_QMDB_READS`;
- leader building: `N42_FAST_PROPOSE`, `N42_BUILD_ON_SEAL`;
- the bench ingest server;
- fault injection: `N42_QUALIFICATION_ABORT_AT`.

gov5 found the same gap in its client. n42-58 ruled (2026-12-01) that all three clients switch to an allowlist
on Profile 1, in every `node` mode and in init. The rule is V14-4 in the v1.4 spec.

## 2. Design

- `PROFILE1_ALLOWED_ENV` (n42-chainspec `profile1`) lists the accepted names, each with its reason. They cover
  keys, the follower switch, the data dir, the AM43 floor, transport, the HTTP RPC, the memory log, and
  `TWIG_NO_SIMD`. `TWIG_NO_SIMD` gives byte-identical hashes and was ruled in for the mxevm scalar leg.
- **Governed prefixes:** `N42_` and `TWIG_`. Any other name is not governed (`RUST_LOG`, `PATH`, …).
- **Matching:** names are compared as bytes, so a name that is not valid UTF-8 is caught too. Before this
  change such names were skipped. Values are not looked at.
- **The denylist stays.** Each of its names is still refused through the allowlist, and the refusal message
  also names the ones that set a consensus value the genesis owns (J4, AM10).
- **Where the check runs:**
  - `install_genesis_profile` (every `node` mode: validator, follower, keyless, observer);
  - the pre-run gate in `main` for every command that may open a datadir (`init`, `init-state`, `import`,
    `stage`, `db`, …), the same set the AM39 extraData check covers;
  - `n42-init-snapshot`, when its `--chain` is a Profile-1 genesis.

  All three run before any datadir is opened.
- **Left out on purpose** (each was in use or documented somewhere):
  - `N42_ALLOW_DETERMINISTIC_P2P`: weak, derivable identities. The e2e README follower table no longer offers
    it.
  - `N42_ADMIN_TOKEN` and `N42_OBSERVER_MODE`: already refused on Profile 1, so listing them would add
    nothing.
  - `N42_BLOCK_JOURNAL`: only `=0` meant anything, and that is refused.

## 3. Tests

`crates/n42-chainspec/tests/profile1_env_allowlist.rs` (6 tests):
- a member start, the exact environment of the n42-26 runner, is accepted;
- every allowed name is accepted, appears once, has a reason, and is not on the denylist;
- 36 names that were live at the pin are refused, each named in the error, while an allowed name beside it is
  not;
- every denylisted name and prefix is still refused, and the message carries the J4/AM10 part;
- an unknown `N42_*` or `TWIG_*` name is refused; `RUST_*`, `PATH`, lowercase names and near misses are not
  governed;
- a non-UTF-8 `N42_*` name is refused.

**Mutations, all caught and reverted:**

| Mutation | Failing tests |
|---|---|
| govern only `N42_GOV5_`/`N42_REWARD_` (the old prefix behaviour) | 4 |
| allow `N42_FAST_TRANSFER` | 1 |
| skip non-UTF-8 names | 1 |

**Manual binary check (debug build of this branch, `genesis-mxa1-am39.json`):**

| Command | Environment | Result |
|---|---|---|
| `n42-node init` | `N42_FAST_TRANSFER=1` | refused; no datadir created |
| `n42-node init` | `N42_DATA_DIR`, `TWIG_NO_SIMD` | genesis written |
| `n42-node node` | `TWIG_FOO=1` | refused |
| `n42-init-snapshot` | `N42_QMDB_READS=on` | refused before argument files are read |

## 4. Status and next

The branch is `feat/p1-env-allowlist` off main 8ea2823. It joins the next-pin list. Merge needs n42-58's
approval by sha.

The runbook keeps its own `/proc/<pid>/environ` and cmdline check for the pinned 1e35881, which has only the
denylist. rs writes that check from the audit file.

## 5. TWIG_NO_SIMD: value 1 only (n42-58, 2026-12-01)

`kernel()` in n42-twig-core tests only whether the variable is present, so `TWIG_NO_SIMD=0` selects the scalar
kernel too. `PROFILE1_ALLOWED_ENV_VALUES` now fixes its value to `1`, and any other value refuses the start.
`refuse_profile1_env` checks names first and values second (`refuse_profile1_env_vars`).

Test `twig_no_simd_is_accepted_only_as_1` covers `1` (accepted) against `0`, empty, `true`, `yes` and `1 `
(refused). Mutation: an empty value table fails it.
