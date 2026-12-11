# perf-only reth patches (perf/n42-26-e1 only)

Never part of the main patch set (`patches/reth-*.patch`, `reth-source.lock`); main's patch-set hash
is unchanged by anything here. Applied only to a separate copy of the adapted reth source
(`.artifacts/pin-e1b2/reth` = `.artifacts/pin-mx7702b/reth` + these patches), built from a worktree
under `.artifacts/pin-e1b2/`.

- `n42-26-bench-no-history-indices.patch`: with `N42_BENCH_NO_HISTORY_INDICES=1` (RULE-BREAKING bench
  switch; the node refuses it without `N42_BENCH_UNSAFE=1` and on a Profile-1 genesis) reth's
  persistence writes no account or storage history index into RocksDB. Historical state by block is
  then not served. Coordinator ruling 2026-12-11 (b2, only after b1 + a1′ legs showed persistence
  binding).
