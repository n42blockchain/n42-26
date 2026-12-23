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

The gov5 head import (`--header`, chain 94) has the head's header only. It is not a bundle, so it is not refused; it
prints a warning with the two numbers. Before patch 23 such a node executed a BLOCKHASH of an older block to zero.

What that means for such a datadir (found by review, by reading; Profile 1 refuses this import and is not affected):

- If a block among the next 255 asks for a header it lacks, the node stops before that block for good. Nothing fills
  in headers below the head; range catch-up tries again after each cool-down, and a restart does not help. When that
  block is also the locked one, the journal replay refuses the start. It needs a new datadir from a later head.
- If more than f members start this way at the same head, one such transaction can stop the chain: their builders fail
  on it, and they cannot import it from another leader. Before, they agreed on the wrong zero. So start at most f
  members of a chain this way within 256 blocks, or use a checkpoint bundle. Not changed in the builder: skipping the
  transaction would help only where every leader lacks the header.

## Tests

- reth `evm/src/database.rs`: `None` and the zero hash are fatal errors. Both failed before the change.
- `crates/n42-node/tests/blockhash_unknown.rs`: reth's engine tree task with N42's validator, consensus and QMDB roots on a
  Profile-1 chain; the parallel import on a Cancun chain. A hash is hidden (absent, or zero), then restored. Three of
  the four tests failed before the change; the fourth guards numbers outside the window, which stay zero.
- `orchestrator/tests/blockhash.rs`, and one test in `p1_no_seal_before_propose.rs`: the roads above with an execution
  layer that gives the engine's literal answer. The observer's imports, the transaction-pool prewarm and the two
  start-up roads were checked by reading only.
- `bin/n42-node/src/cp1/tests.rs`: 255 headers, a gap, a header named twice, chains shorter than the window.

## On merge

The patch set has 23 patches, sha256 `5c997d971fe369068b6e60bf49211bcd1b30e9163571ba4530d4d458f9bcbe18`; the adapted source
listing is `d97d585c404b07f624b033d91de9a4f2a8fc074b1fc8a992a6dcc92585eab8af`. Its entry in `reth-source.lock` has no
commit, because the adapted branch no longer exists (devlog-281).

The shared adapted source and the lock must change together: `check-reth-source.sh` refuses 22 patches against the new
lock and 23 against the old one. A build of an older branch over the patched source gets the new behaviour as well, so a
pin that must stay as it was needs a source with 22 patches.
