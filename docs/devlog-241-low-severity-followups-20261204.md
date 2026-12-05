# devlog-241: low-severity follow-ups (seal retry, TC lock order, Decide backpressure, logs)

Date: 2026-12-04. Follow-ups deferred from #115/#116/#117 and the epoch-flood
work (devlog-238).

## 1. Seal permit: a retry with a different QC

Test only, no bug. `h2_p1_a_retry_with_a_different_qc_is_not_sealed_again`
(crates/n42-consensus-service/src/orchestrator/tests/p1_no_seal_before_propose.rs)
seals view 2 with header QC A (the emit ends before the proposal), then
retries the emit in view 2 with QC B for the same built block and with QC C
for a rebuilt block. It first checks that two QCs seal the same payload to
two different headers, so the retry would sign a second header. Both
retries are refused at the seal permit (`AlreadySealed`), nothing is
published or proposed, and the view's mark stays on the first block. The
test harness `EmitRoute` gained a `header_qc` field.

## 2. TC path: persist before the lock moves

`advance_with_tc` (crates/n42-consensus/src/protocol/timeout.rs) updated the
in-memory lock to the TC's high QC and then, for the next leader, wrote the
view-entry record (fsync) before signing NewView. A failed write returned an
error with the lock already raised. The order is now: note the TC, offer it
as the entry certificate, make the entry durable (leader only, as before),
then update the lock and sign. This is the same order as the vote path
(`persist_before_commit_vote`). Non-leaders write nothing on this path, as
before. Test: `a_failed_entry_write_on_the_tc_path_leaves_the_lock`
(view_entry.rs). With a failing journal, the lock stays at 0, the view stays
at 1 and no NewView leaves. With a working journal, the TC entry is written,
then the lock moves to 2 and the view to 4.

## 3. The leader's Decide on a full priority channel

The leader's Decide (its commit broadcast) went out through
`broadcast_consensus` / `broadcast_h2_v4`, which `try_send` on the network
priority channel. On `ChannelFull` it was logged and dropped. The engine
side was already safe: `try_form_commit_qc` reserves its outputs first (devlog-238).
Now `handle_engine_output` keeps a copy of a Decide. When the broadcast fails
with `ChannelFull`, `broadcast_decide_reliably` spawns a task that sends it
with backpressure (`broadcast_consensus_reliable` / `broadcast_h2_v4_reliable`,
bounded by the network command timeout). The consensus loop does not wait.
The `ConsensusNetwork` trait gained the two reliable methods, with defaults
that fall back to the try variant (the follower wrapper still refuses). The
`NetworkHandle` adapter forwards them to its inherent backpressure methods.
Metric: `n42_decide_broadcast_backpressure_total`. Test:
`a_decide_on_a_full_priority_channel_is_sent_once_there_is_room`.

## 4. Status and logs

- executed_fields.rs `write_log`: a failed directory fsync after the rename
  was ignored. It is now an `ExecutedFieldsError::Io` on the directory. An
  empty parent means `.`.
- `install_executed_fields_log_pinned` logs an info line (path, size, pinned
  count) before it scans the log at start-up.
- `sync_epoch_side_effects` runs on every `ViewChanged`. When staging the
  scheduled next-epoch set failed, it warned on every view change. It now
  warns once per next epoch and logs the retries at debug. No unconditional
  warn on `ViewChanged` exists on main: the handler logs "view changed" at
  info.
- `n42_epoch_transitions_total` is renamed `n42_epoch_membership_changes_total`.
  Since devlog-238 the engine emits `EpochTransition` only when the
  membership changes, so the counter did not count epoch transitions. No
  dashboard in the repository used the old name.

## Status

All four items are done. `cargo clippy --all-targets -- -D warnings` is
clean, and `cargo test -p n42-consensus -p n42-consensus-service` passes.
