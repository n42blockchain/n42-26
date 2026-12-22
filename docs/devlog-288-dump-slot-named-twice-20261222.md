# devlog-288: a storage slot named twice in the state dump is refused (2026-12-22)

## Problem

`state.jsonl` rows are parsed into a map with one value per slot. A row that names a slot twice loses one of the two
values without a word.

- `--cp1`: the survivor is checked against the QMDB leaf, so the bundle was accepted whenever the survivor was the
  committed value. No wrong state could be written, but clients could disagree on whether the file is valid.
- The gov5 state import checks no row against a tree, only the dump's root line: a wrong survivor would have been
  written. It also did not check the row order, so an account with two rows could name a slot in each. (By reading; the
  database effect was not run.)

## Decision

Both imports of `n42-init-snapshot` read through `read_dump`, which now refuses, with the line number and address and
before the row reaches the check or the database:

- a row with more storage entries than parsed slots, which means that a slot was named twice. Counting leaves the
  spelling of a key to the one parser, so `0x01` and the full-width name of one slot are caught too. Two equal values
  are refused as well: gov5's exporter writes each slot once;
- rows out of strictly ascending address order. `--cp1` had this check behind the reader and keeps it there.

Alternative: an own deserializer that refuses while it builds the map. It would have to copy alloy's key rules.

Cost: a second scan of each line with storage; 26 ms beside 1.04 s of parsing for a row of a million slots (synthetic,
release build, busy box).

Not covered: reth's own `n42-node init-state` has its own parser (refused on Profile 1).

## Tests

`a_storage_slot_named_twice_in_a_row_is_refused`: the committed value first, last and twice, the short spelling, a zero
slot twice, and the whole object twice (serde refuses that itself). It fails without the check.
`the_reader_refuses_a_slot_named_twice_in_one_row_or_two`: the reader alone, as the gov5 import uses it.

## Status

Done. Nothing follows.
