# devlog-301: `latest` between a commit and its forkchoice update

**Problem.** On chain 1210 a member of n42-26 sometimes answered `eth_blockNumber` with a height many blocks back. The
orchestrator publishes a committed head before the forkchoice update that makes it canonical in reth. A request in that gap
kept "the last head resolved", and that was the head of the last REQUEST: after a minute without requests, about 8 blocks
back. Not a consensus matter; no wrong block was named, only an old one.

**Change.** `CommittedHeadHandle` remembers the last 64 published heads. While the newest is not canonical yet, `latest` is
the newest earlier one of those 64 that is; it still never moves back. Considered and dropped: a task that resolves every head when it is
published (a second place that decides `latest`, and it needs the same wait for reth), and publishing after the forkchoice
update (`safe` and `finalized` would then run ahead of `latest`, E14).

**Subscriptions.** The same gap delayed `newHeads` and `logs`: nothing woke the feed after the forkchoice update, so a
block reached a subscriber only with the next commit. The feed now looks again after 50 ms, then after twice as long each time
up to 1 s, until the published head is canonical, at whatever height. (The first form waited until `latest` named it; a late
background import can publish a block below `latest`, and the feeds would have looked, with a warning each time, until the next
commit. Such a late head is now not published either.) And a block committed just after the subscription's answer was sometimes skipped: the start is now read before
the answer.

**Tests.** `new_heads_do_not_wait_for_the_next_commit`, `new_heads_started_before_the_forkchoice_update_get_that_block`,
`a_published_head_below_latest_is_not_waited_for`, `between_a_commit_and_its_forkchoice_update_latest_is_the_block_before`. Also the empty lists of a LOG0 and of a
receipt without logs in `eth_getBlockReceipts` and in a `logs` subscription: they stay `[]`.they stay `[]`.

**Limit.** The numbers are those of a mock chain in the test; the fault was seen on 1210, the change has not run on a fleet.
