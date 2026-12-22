# devlog-289: a view-0 justify is the genesis QC, over a child of genesis (2026-12-22)

## Problem

`process_proposal` skipped the signature check for any justify QC of view 0, taking it for the genesis QC. Above a
genesis lock the view comparison refuses such a proposal. With the lock still at genesis nothing did: a leader could
justify a block on any parent with a view-0 QC naming that parent, unsigned, and a follower voted. The buffer for
future proposals had the same exemption.

## Decision (coordinator ruling, 2026-12-22)

- `verify_justify` is the one check, for the current view and for the buffer: a justify of view 0 has the zero block hash
  and no signer, whatever the lock. Its signature bytes are not compared (the common rule of all clients).
- `extends_justify`: under the genesis QC the block's parent must be the genesis block. The engine knows the genesis
  hash on H2-v4 only (Profile 1 always runs it); the native and legacy profiles keep their rule (the parent is known).
  The CommitVote's ancestry check (`commit_vote_ancestry`) applies the same rule to a block whose parent it knows.

The genesis QC carries the zero block hash, not the genesis hash: gov5's `GenesisQC()`, n42-rs and this node all send
it that way, and a QC naming the genesis hash is refused like any other.

The H2-v4 decoder (`qc_from_h2`) is stricter, for every QC of a message: a view-0 QC with a hash, a signature or a
bitmap is refused, as n42-rs does (`NonGenesisViewZeroQc`). Done only after a view-1 proposal from each client's own
encoder showed the same bytes: view 0, hash length 32, the zero hash, signature length 0, bitmap length 0. Each client
decodes the other two's.

The engine itself still takes any view-0 QC as the high QC of a Timeout or a TC while the lock is at genesis
(`verify_embedded_qc`); it raises no lock and justifies no vote, and from the H2-v4 wire only the genesis QC arrives.

## A start from a CP1 bundle

The engine starts with the genesis lock; the first step of the run (`enter_start_view`) adopts the anchor Commit QC
before the loop reads a message, so the lock is the anchor's before the first commit. Members m5 and m6 of rehearsal B
(pin 675a9448, 2026-12-17) logged the adoption (view 1 to 14743523, lock 14743522) 8 and 6 ms after their vote floor line.

When the anchor QC was missing or did not verify, the node logged it and ran with the genesis lock: only then did the
gap matter to such a member. A Profile-1 start from a bundle now refuses instead (coordinator ruling): `main.rs` returns
an error when the record has no QC or does not bind, and the orchestrator stops the node when the engine does not adopt
it or its lock stays below the anchor. A start that restores a lock above genesis is unchanged. This replaces "the seeding never refuses a start" of
devlog-237.

The anchor used to be read only when there was neither a consensus journal nor a snapshot. Neither shows that the anchor
is still the lock after a restart:

- The vote floor is journalled before the anchor is adopted, so a first start refused or killed in between leaves a
  journal.
- A snapshot carries the durable lock (AM35), and the adoption does not raise it; the node's first CommitVote or
  commit does. Every restart before that restored the genesis lock, also after a start that had adopted the anchor (pin
  675a9448, throwaway chain: "CP1 anchor Commit QC adopted", then "recovered consensus state from snapshot view=6
  locked_qc_view=0").

The condition is now the restored lock itself: at genesis, the anchor is required. The restored view stays when it is
higher. The pin has the old condition; its operators check the lock in the log instead.

Consequence: a bundle whose anchor block lies beyond P+1 does not bind and no longer starts; the refusal says so.
gov5's exporter can write one (`FindAnchor`, read at 3fc75ccb and 0fe229ce4): it takes the lowest commit QC it holds
for a canonical block between P+1 and P+MaxAnchorAhead, so when no header or stored state carries the QC of P+1 the
anchor is a later block. `anchor_block_number` in the bundle's manifest shows it before the init.

Two more kinds of data directory are refused while their restored lock is still genesis: one whose record predates
`anchor_qc`, and one where reth's canonical block P+1 is not the anchor block. Both, like any refusal here, are recovered
by a new data directory from the bundle, with a vote floor above everything the key signed; the refusal says so. The
refusal of another canonical P+1 is deliberate: accepting the anchor there would rest on the recovery that moves the
consensus head back, which nobody has tried with a genesis lock. The refusal in `main.rs` comes after the floor is
journalled and the network is up, before anything is imported or signed; the orchestrator's stop after its last retry
can come after both.

## Not changed

- H2-v4 without Profile 1: a leader with the genesis lock still proposes on its execution head and votes for its own
  proposal without this check; followers refuse it. On Profile 1 the committed-head gate already stops such a proposal.

## Tests

`a_cp1_start_refuses_a_view_0_justify_before_the_first_commit` and
`a_cp1_anchor_below_the_restart_view_still_becomes_the_lock` record behaviour that held before this change. The Profile-1
stop is tested with a QC of the wrong domain, not with exhausted retries.


- `a_view_0_justify_other_than_the_genesis_qc_is_refused_whatever_the_lock`, `a_genesis_justify_votes_only_for_a_child_of_genesis`,
  `a_genesis_justify_links_a_commit_vote_only_to_a_child_of_genesis`
- `a_cp1_start_refuses_a_view_0_justify_before_the_first_commit`
- Real node, throwaway chain, frozen launcher (`floor-crash-26/anchor.sh`): a restart before the first commit, a first
  start killed once the floor is journalled, then a plain restart and a refloor. The pin runs each restart with the
  genesis lock; this branch adopts the anchor again in all of them
- `a_profile1_start_without_its_cp1_anchor_is_refused`, `a_bundle_start_needs_its_bound_anchor_qc`,
  `a_cp1_anchor_below_the_restart_view_still_becomes_the_lock`, `a_restart_before_the_first_commit_needs_the_cp1_anchor_again`
- `a_view_0_qc_in_any_other_form_is_refused`
- `a_view_1_proposal_carries_the_empty_genesis_qc` (prints the wire vector for the other clients)
- `an_empty_beacon_root_and_a_signed_view_0_qc_are_refused_before_the_vote` (header half, unchanged code)
- `odd_digit_storage_and_a_base_fee_over_u64_are_refused` (genesis parsing, unchanged code)
