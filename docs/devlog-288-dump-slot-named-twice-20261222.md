# devlog-288: a storage slot named twice in the state dump is refused (2026-12-22)

## Problem

`state.jsonl` rows are parsed into a map with one value per slot. A row that names a slot twice loses one of the two
values without a word: the survivor is checked against the QMDB leaf, so the bundle was accepted whenever the survivor
was the committed value, and refused otherwise. No wrong state could be written, since every kept value is
authenticated, but the file is malformed and clients could disagree on whether it is valid.

## Decision

`read_dump` counts the storage entries a line writes and compares them with the slots parsed from it. Fewer slots than
entries means that a slot was named twice; the row is refused with its line number and address, before the row reaches
the check or the database. Both imports (`--cp1` and the gov5 state import) read through `read_dump`.

- Counting leaves the spelling of a key to the one parser: `0x1`-style and full-width names of one slot are caught too.
- Two equal values are refused as well: the exporter writes each slot once.
- Alternative: an own deserializer that refuses while it builds the map. It would have to copy alloy's key rules.
- Cost: each line with storage is scanned a second time. Not measured on a large dump.

## Tests

`a_storage_slot_named_twice_in_a_row_is_refused`: the committed value first, last and twice, the short spelling, a zero
slot twice, and the whole object twice (serde refuses that itself). It fails without the check.

## Status

Done. Nothing follows.
