# devlog-317: a range of views without certificates, and three catch-up points

## The setting
`--consensus.void-views <H number>:<H hash>:<L>:<F>` names the views `L + 1` to `F` as void. `H` is the start head, `L` the view of the CommitQC on it, `F` the vote floor. One spelling only: decimal numbers without a leading zero, the hash with `0x` in lower case, `L < F`. It is for Profile-1 nodes: members, members that come later, followers, nodes that serve a range. All nodes of a chain get the same value.

Without the setting nothing changes.

## What is checked
- A QC or CommitQC of a void view is refused on every road: gossip, direct messages, requests and their answers, headers, view reports, view certificates, files. So is a message that carries one, and a single vote or commit vote of a void view.
- A block whose header view is void is refused, and so is a proposal of it and what builds on it. The own builder's block goes through the same check.
- Timeouts, NewViews and TCs of void views are valid as long as the high QC in them is of a view up to `L`.
- The check comes before the signature check where the view can be read before it. A refusal is no halt and no charge to the peer. It counts in `n42_void_views_refused_total`, and there is one WARN line a minute with the number, the last view and the peer.
- A range answer with something void in it says "this peer has nothing for it"; for ten minutes that peer's announced height is no aim above the refused one.

## The value on disk
It is written to `void_views.txt` beside the vote log, synced, before the network opens. Later starts read it from there and need no flag. Another value is refused; the file is never changed. Every start says `void views <L+1> to <F> after head <number>:<hash>`.

## What a start checks
- The floor in force is at least `F`; a floor given below it is refused.
- The head of `--consensus.first-start-head` is not below `H`, and at the same height it is the same block.
- With the setting taken for the first time: no file and no stored block of this directory is of a void view. Nothing is cleaned up; the start is refused.
- `H` and `L` against the store: checked when the store holds the head and its CommitQC; "is below this store and was not checked" when the store begins above it; "is not here yet" when it ends below it. In the last case the node checks both later: the header of the head must not be of a view above `L`, and a verified CommitQC on it must be of `L`. Otherwise the node stops; its last line names the setting and says that it needs a new data directory. When something was refused before the head was seen, the head is asked for by its hash, for with an `L` that is too low the blocks below it are refused, too.

## Three points of the catch-up
- The walk to missing blocks that stands at the same parent for a minute, with the execution head standing still, is an ERROR line once a minute.
- The commit in the header of a fetched block is placed against the committed head as soon as the header is here, not only when the block is checked.
- Blocks that link to the head are released when what is staged above them is an older branch: its lowest block names another parent than the linked block below it and is of an earlier view. On a gap, or under a later view, all waits as before; so it does when a block of that branch is locked, committed, waits for its commit or was named with a view that is no earlier, for a proposal alone also gives a block its view. What is dropped can be asked for again at once. The checks before a vote are unchanged.

## Not chosen
- A list of ranges: one is enough, and the refusals stay a comparison of two numbers.
- Strikes for the sender: a node without the setting sends these messages in good faith.
- Cleaning up a directory that holds something void: a new directory is the clear way.

## Tests
`protocol/void_views_tests.rs`, `message_checks.rs` (each road, and the shared vectors `testdata/void_views_vectors.json`), `service/block_topic.rs`, `void_views.rs`, `profile1_header.rs`, `range_catchup.rs`, `catchup_sibling.rs`, `found_fork.rs`.

Four real nodes from one import: four wrong first starts refused, blocks above the range on all four, `kill -9` of one and of all four and starts without the flag, another value and a lower floor refused; one hash per height, no key signed two blocks in a view. A member that starts late, below the head, with `L` too low by one and by three, with `F` below and above the true view, and with `L` too high: it stops each time; with the right `L` it catches up.

## State
Complete. Open: the mixed chain with the other clients.
