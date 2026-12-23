# n42-rs AM48 vote-order table (byte-exact copy)

The shared vote-order table of AM48 (sections 1.5a, 5a', 5b), n42-rs commit fa0ba9c98,
`crates/n42/h2-consensus/testdata/profile1/AM48/`. Views are abstract.

Copied: `vote_order.json` and `SHA256SUMS`, unchanged. Not copied: the `README.md` that `SHA256SUMS` lists too. Never
edit; the tests check `vote_order.json` by SHA-256 before they read it.

| rows | run by |
| --- | --- |
| `sign_rows` (16) | `src/protocol/am48_adoption_tests.rs` |
| `restart_rows` (10) | `src/protocol/am48_restart_tests.rs` |
| `merge_rows` (3) | `src/protocol/am48_restart_tests.rs` (view and entry), `../n42-consensus-service/tests/am48_vote_order_merge.rs` (watermarks) |

For `restart_committed_above_view_unverifiable` a client may refuse to start, or start without installing the
certificate; this node refuses on Profile 1's signing.

| SHA-256 | File |
| --- | --- |
| `a1138061a7e40e8f180648d56ee699747af4dfce9c5448aaaad4bf243b7f761b` | `vote_order.json` |
