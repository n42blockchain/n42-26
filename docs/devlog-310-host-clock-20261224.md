# devlog-310: a line that names the host's clock

A Profile-1 block whose time is more than two seconds ahead of the local clock
is refused on every live road, with a general line for each block and road. An
operator could not tell from it that the clock of the host is wrong.

- One WARN in a view says so, for the block that the verified proposal of the
  current view names: view, hash, header time, how far it was ahead in ms, the
  bound, and "check this host's clock". Counter:
  `n42_profile1_early_proposals_total`.
- The refusal is remembered by hash until a proposal names the block (64
  places). Only a block whose header passed every other check, the leader's seal
  included, is remembered.
- The network layer drops a gossiped block that is ahead of the clock before
  the service sees it. The proposal then names a block that is not here, the
  service fetches it, and the refusal of the fetched copy gives the line.

Bounds and refusals are unchanged.
