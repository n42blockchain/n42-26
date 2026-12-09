# devlog-273: AM42 receiver, certificate bitmap widths after the committee lookup (2026-12-09)

## 1. Ruling

n42-52 (2026-12-09, confirmed to the coordinator): a certificate's signer-bitmap width against the set size is
a committee-dependent check. For a Timeout on `/rpc/consensus_msg/1` it comes after the committee lookup and
the sender-index check (devlog-271) and before the signature-check slot:

- the HighQC's signer-bitmap width, and for a present HighTC its own width and its HighQC's, differ from the
  size of the committee that governs the Timeout's view: 1;
- committee for the view unknown: 2 (unchanged, the lookup comes first);
- another kind: not judged (dropped with 0 as before);
- the 1 is not held against the peer beyond its own rate-limit entry: the certificates are not covered by
  the Timeout's signature.

The ready receiver's order is now: rate limit, decode + stateless AM36 (1), committee lookup (2), sender
index (1), certificate widths (1), verify slot (2), BLS (1).

V13 step `certificate_bitmap_width_is_a_committee_check` (rs e48ae738c) found the gap: n42-26 answered 0.

## 2. Width

`signer_bitmap_width` reads the u16 count field, 0 for the empty field. The decoder (`validate_h2_bitmap`)
already requires the exact length and zero padding, so this equals the length of the bitmap the engine gets
(`h2_bridge::h2_bitmap_to_native`), which `collect_signer_keys` / `resolve_qc_validator_set` compare with the
set size. Same definition as the engine; nothing new is accepted or refused at decode.

A HighQC for view 0 is not judged (`qc_width_fits`): the engine's `verify_embedded_qc` takes a view-0 QC
whatever its bitmap while its own lock is at genesis, and the receiver has no lock to look at. Without this,
the canonical genesis HighQC (empty bitmap) of V13's own `timeout` message would be refused.

## 3. Where the receiver is now stricter than the engine (by the ruling)

- A Timeout's HighTC: `h2_bridge` drops it (`high_tc` is not carried into the native `TimeoutMessage`), so
  the engine never looks at it. A Timeout from a gov5/rs member with a wrong-width HighTC is now answered 1
  where the engine would have taken the Timeout. n42-26 itself always sends `high_tc: None`.
- The committee used is the one for the Timeout's view (`Committees::for_view`); the engine checks a QC
  against the set of the QC's own view. On Profile 1 (one set, AM5) the two are the same set.

## 4. Peer penalty

None on this path. The service's `/rpc/consensus_msg` handler answers through `answer_consensus_msg`, which
only counts `n42_consensus_msg_requests_total{result,stage}`, logs at debug and sends the byte; no gossip
validation result, no peer score, no disconnect anywhere in `handle_consensus_msg_event` /
`finish_consensus_msg`. The receiver keeps only the request's rate-limit entry; test
`a_width_refusal_costs_the_peer_one_request_only` shows the same peer's fitting Timeout for the same view is
taken once the window has passed. The answer is counted with stage "admit", as the sender-index 1 is since
#161 (before #161 that 1 came from the signature check and was counted as "checked").

## 5. Change

`crates/n42-network/src/consensus_msg.rs`: `signer_bitmap_width`, `qc_width_fits`,
`certificates_fit_committee` (pub, `true` for another kind), `ConsensusMsgReceiver::certificate_width_mismatch`
(counts and returns 1), one check in `receive` after `sender_in_committee`; module, `RESULT_INVALID` and
`receive` doc comments list the step. Engine, gossip and service untouched.

## 6. Tests

- `a_certificate_not_the_committees_width_is_answered_one_before_a_slot`: the V13 Timeout with genesis HighQC,
  width-n HighQC, width-n HighTC (with a width-n or genesis HighQC): 0 after the signature check. HighQC n-1 or
  n+1, HighTC n-1, HighTC's HighQC n+1, HighTC n+8: 1 with 0 and 32 slots free, no check, counters [0,1,0],
  entry kept; 2 with the committee unknown. A NewView with a 3-wide TC: 0, no check.
- `a_width_refusal_costs_the_peer_one_request_only`.
- `certificates_fit_committee_widths`.

Mutations (throwaway worktree, not committed), each failing a test: check removed; no genesis exemption
(also fails V13 and the existing order tests); HighTC width not judged; HighTC's HighQC not judged; another
kind judged; the check moved after the slot; the mismatch answered 2.

`cargo test -p n42-network`: 377 passed, 0 failed. `cargo clippy -p n42-network --all-targets -D warnings`:
clean.

## 7. Next

V13 at rs e48ae738c (all 28 steps) is vendored on top of this branch in devlog-274.
