# devlog-295: an unknown BLOCKHASH stops the execution (2026-12-22)

## Problem

reth's `StateProviderDatabase` made zero of a block hash that the node does not hold
(`crates/evm/evm/src/database.rs`, `unwrap_or_default`). The EVM asks its database only for numbers inside the 256-block
window, where every block has a hash, so zero is always a wrong answer: the block executes to another state than on every
other node. Under deferred execution the node then files a wrong own result for the block. evm2's contract for
`Database::get_block_hash` asks for an error.

A node can lack such a hash after a start from a snapshot that did not bring every ancestor header.

## Decision: one reth patch, no wrapper here

`patches/reth-blockhash-unknown-is-error.patch` is patch 23. All roads that execute a block build a
`StateProviderDatabase`: the engine (serial, block access list, prewarm, transaction-pool prewarm), the payload builders,
the follower's parallel import, the mobile packet and the replay tools.

A wrapper in this repository would leave roads out. The state adapter (`n42_state`) is the reader that RPC and
`mobile_packet::state_is_at` use too, and they rely on `Ok(None)`. The EVM factory sees the hash only after `None` became
zero. The readers are unchanged; only what execution makes of `None` changed.

The zero hash counts as unknown as well. A snapshot import writes placeholder headers below its lowest real header, and
their stored hash is zero, so the reader answers `Some(0)` for them.

The error is `ProviderError::HeaderNotFound(number)`. It is fatal for evm2, so it becomes `BlockExecutionError::Internal`
and not a validation error.

## What each road does with the error

| Road | Result |
| --- | --- |
| engine `newPayload` | an error answer; the block is not put on the invalid list; the engine task goes on; the same payload is valid later |
| prewarm and speculative workers | their result is not taken over; the validation meets the same error |
| parallel import | declined, no output filed; the engine executes the block (on Profile 1 it declines every block anyway: Amsterdam rules) |
| live block data | nothing reported imported, so no Round-1 vote; the data stays for the commit, whose import tries again |
| committed block | outcome "syncing": catch-up; the E12 check has nothing to say |
| sync response, ancestry release | not imported, not remembered as bad; taken when it comes again |
| range catch-up | the batch ends before the block; it is fetched again; after three failures the client stops for its cool-down |
| Profile-1 deferred check | runs no EVM; without the parent's result it answers "retry" and there is no vote |
| payload builder | the build fails; the transaction is not dropped as invalid |
| leader's own validation | no proposal, no copy leaves the node |

reth needed no further change: `on_insert_block_error` returns a non-validation error before it reaches
`invalid_headers.insert`.

Two start-up roads end the process on any execution error, as before this change. The journal replay refuses to start when
a block that the lock or the commit needs cannot be executed after five tries. The authenticated replay plan
(`N42_GOV5` history) returns its error. Neither was changed.

RPC changes too: `eth_call` that asks for an unknown hash inside its window gets an error instead of zero, for example
with a block-number override far above the head.

## Snapshot import

`check_anchor` already refused a bundle whose header chain is short or broken, but did not say what was missing. It now
counts first: block P+1 may ask for P-255..=P (1..=P on a shorter chain, block 0 is the genesis), and the refusal names the
number found, the number needed and the lowest missing block.

### The gov5 head import (`--header`, chain 94)

It used to write the head's header only, so the first block that asked for an older hash stopped such a node for good:
nothing fills in headers below the head, catch-up tries again after each cool-down, and a restart does not help. With
more than f members in that state one transaction can stop the chain (before patch 23 they agreed on the wrong zero).
Profile 1 refuses this import and was never affected. Now:

- `--ancestor-headers FILE` takes gov5's canonical header RLPs, one hex string per line, in any order: every block
  max(1, N-255)..=N-1 for head N. Each is decoded and must re-encode to itself, and they must link by hash up to the
  head's parent. They are stored with their real hash and are found by hash. They get no body indices, unlike the
  ancestors of a bundle: their bodies are unknown, and JSON-RPC must not show them as empty blocks.
- Without the file, with a header missing, or with a broken link, the init is refused before the datadir is touched. The
  message has the number found, the number needed, the range, the lowest missing block and the way out.
- `--allow-missing-ancestor-headers` goes on without them, with a warning. It is for a node that does not vote.
- An init on a datadir that is already at the head compares the stored hashes too: a datadir written without the
  ancestors does not get them later, and says so.

### A node that may vote does not start on such a datadir

`n42_node::header_window`. A node that is neither an observer nor a follower reads the stored hashes of max(1, H-255)..=H
for its head H and refuses to start when one is absent or zero. There is no marker: datadirs of the old import are
caught, and the check passes by itself once the head is 255 blocks past the import.

- It runs before the node command, on a read-only open of the database and the static files, so before the vote log, the
  floor request and the engine. reth's builder does not give out the database it opens; hence the extra open, which is
  closed again before reth opens it.
- H is the `Finish` checkpoint, the block reth starts from. An append syncs the static files before the database commit,
  and an unwind cuts them after it, so the headers reach H. If they do not, H is where they end: reth unwinds to there.
- A file or a database that cannot be read as a crash left it does not refuse the start. The check then runs after reth has
  repaired the datadir, before the engine and consensus start. It also runs there when the repair changed the head. In
  this one case the vote log file and a floor request can exist already; nothing has been signed.

## Tests

- reth `evm/src/database.rs`: `None` and the zero hash are fatal errors. Both failed before the change.
- `crates/n42-node/tests/blockhash_unknown.rs`: reth's engine tree task with N42's validator, consensus and QMDB roots on a
  Profile-1 chain; the parallel import on a Cancun chain. A hash is hidden (absent, or zero), then restored. Three of
  the four tests failed before the change; the fourth guards numbers outside the window, which stay zero.
- `orchestrator/tests/blockhash.rs`, and one test in `p1_no_seal_before_propose.rs`: the roads above with an execution
  layer that gives the engine's literal answer. The observer's imports, the transaction-pool prewarm and the two
  start-up roads were checked by reading only.
- `bin/n42-node/src/cp1/tests.rs`: 255 headers, a gap, a header named twice, chains shorter than the window.
- `scripts/test_apply_reth_patches.py`: `check-reth-source.sh` prints the patch set it matched and stops with both hashes
  at another one; the lock names the patches of this repository.
- `init_snapshot_tests.rs`: the head import on a small gov5 chain, each refusal with no datadir left behind, every hash
  read back, the switch; the start check on no datadir, genesis only, a short chain, a long chain, a bundle import, an old
  head import up to the block where it passes, and what a crash leaves.

## On merge

The patch set has 23 patches, sha256 `e39e134197b38a89ad82e15feff86b8964314508e5725378abe0791f0edd8eea`; the adapted source
listing is `cf8f8d01e6f4227adcdc0372602b10566ee5b7bc82f000d307a71bf71be271a6`. `reth-source.lock` has the first as
`patch_set_sha256`; `check-reth-source.sh` computes it from `patches/` and stops with both values when they differ. The
last patch has no commit in the lock, because the adapted branch no longer exists (devlog-281).

The patch adds the constant `reth_evm::database::UNKNOWN_BLOCK_HASH_IS_ERROR`, and `n42-node` asserts it at compile time.
A build against a source with 22 patches fails:

```
error[E0425]: cannot find value `UNKNOWN_BLOCK_HASH_IS_ERROR` in module `reth_evm::database`
```

The source with 22 patches (`.artifacts/pin-mx7702b/reth`) stays as it is for the pin 675a9448. The source of main is
`.artifacts/reth-p23/reth`, with the worktrees beside it. The other way round is not caught by the compiler: an older
branch builds over 23 patches and gets the new behaviour, but its `check-reth-source.sh` refuses that source.

## After the second review

- A database file without tables (a first start that died while it made them) no longer refuses the start; the check runs
  after reth has made them.
- `apply-reth-patches.sh` refuses when its list of patches and the lock's differ, and its check counts untracked files: a
  tree with an extra source file does not pass.

## Code the database does not hold is an error too (2026-12-24)

`patches/reth-missing-bytecode-is-error.patch` is patch 24. It closes the same gap for bytecode.

**What it changes.** An account names a code hash, and the database has no code under it.
`StateProviderDatabase` executed such an account as one without code. It takes a damaged database,
but the block then executed to another state than on every other node, and nothing said why. The read
is a fatal database error now and names the code hash. The hash of empty code and the zero hash name
no code: they still read as empty.

**The execution cache.** reth's cache kept the answer "no code" like any other. A block that failed on
missing code then failed again after the code was back, until the cache was replaced. Only code that
was found is kept now; the first version of the engine test found this.

**Alternative not taken.** Changing the readers to return the error: RPC and the network's code
requests also ask for hashes that need not exist, and `None` is the right answer there.

**Tests.** `n42-node/tests/blockhash_unknown.rs` takes the asker's code out of the database, with one
and with 40 asking transactions, with and without the prewarm workers' results: the answer is an error
naming the hash, twice; no root and no output are filed; the child is a block on an unknown parent;
and the same payload is valid once the code is back. The parallel import files nothing either. The
orchestrator's roads take any engine error alike (`orchestrator/tests/blockhash.rs`). reth's own unit
tests cover the adapter and the cache.

**Build.** `n42-node` asserts `MISSING_BYTECODE_IS_ERROR` at compile time, so a source with 23 patches
does not compile. `reth-source.lock` names 24 patches by content.
