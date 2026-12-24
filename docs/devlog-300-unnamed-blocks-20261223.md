# devlog-300: at most one block per view is executed before anything names it (Profile 1)

**Purpose.** A block may be executed before its proposal arrives, which saves time. How many such blocks a view may bring is bounded here.

**Rule.** *Near* views go from the engine's current one to the end of the next tenure. A block is *named* when its hash stands in the first
proposal of its view whose signature was checked (also while that is held for a near later view), in a verified certificate, or as the parent of
a block that a certificate names, and so on down. A proposal does not name its block's parent; its justify
is that parent's certificate (the vote rule asks for exactly that) and names it. For each near view one unnamed block is executed, the first that passes the gate; no unnamed block of another view is. A named
block is executed whatever its header's view.

The rule holds for every Profile-1 node: validator, one that catches up or abstains, and the keyless follower. The observer mode doesn't start on Profile 1.

**Implementation** (`orchestrator/unnamed.rs`).
- `take_received_block` stands between the header gate and the import. One unnamed block runs at a time; others that have their view's place queue.
- A pushed block's view is read from its admitted header. The genesis block is admitted by hash but names no view: block data and Gov5 bodies with number 0 are refused.
- A second block of a view waits: 2 per view, 16 in all, the farthest view gives way. A dropped one is in no list of refused hashes and is
  fetched by hash once it is named. A waiting block fetches nothing, not its parent either.
- The contents of a body are compared with the admitted header before anything executes them or
  judges the block by them (`ExecutionLayer::payload_is_its_block`: every field, the transactions root, the withdrawals' indices); the import of a committed block
  asks the same. Contents of another block give the place back, the block is asked for again if it is named, and what waits for it goes on waiting. Anything that was handed to the execution
  layer keeps its place, whatever comes of it. Cost: the payload is converted once more per block.
- No block starts before its parent. A named one whose parent runs (also as a background import) or waits for a run starts when that run has ended; an
  unnamed one stays queued while its parent runs, waits or is not here. The parent isn't fetched meanwhile, though a commit has taken its body out of the
  pending ones. The execution layer answers a child without its parent with Syncing, and nothing tells the vote rule when it executes such a child later.
- A Gov5 copy of a block that runs or waits here is dropped before its decode. A Gov5 body whose parent runs waits for that run instead of starting the
  reverse walk. A Gov5 body, asked for or not, that comes while other bytes under its hash wait or are looked at is kept (the first one) until that run ends, and taken if they are refused; a native one isn't kept and costs one fetch. A Gov5 body held for a parent that runs, or waits for a run, stays though its view passes; at most 32 are held.
- Held Gov5 bodies go on when the parent is named, its run ends or the view changes, at the end of that turn of the loop and not only with the next consensus message. When such a body is
  dropped, the note that its fetch is done goes too, here and in the network service (`RearmGov5BlockFetch`), so the block can be asked for at once. Undecided bodies are bounded
  (`orchestrator/unbound_bodies.rs`): 512 in all, 512 MiB in all and 320 MiB per sending peer, that is 8 and 5 largest blocks of 64 MiB. An unbound body gives way first, from the peer that holds the most, its oldest first; then bound ones, then those with a place, and bound ones
  of the current view last. A bound one is asked for again at once. The body that just came stays. Places: two bodies the current leader made for the current view, one it made for an earlier view (above the execution head, it may be proposed again), one of the next view from
  that view's leader. The header's seal tells a leader's body, outside Profile 1 the peer mapped to the leader. At most 2 checks of seals fail per peer and view, 8 per view in all; after that a body not yet checked has no place.
- A fetch command that finds the network's lane full is sent again after 250 ms, both the request and the word that a dropped body may be asked for again.
- Bounded by count: proposed blocks held for their parent (32), waiting blocks (16), blocks held for a run (32), Gov5 bodies kept beside native ones (one for each hash that runs or waits), and the catch-up buffer (2,048).
- Block bodies (`max_body_transactions`): a body has at most gas limit / 1,000 transactions, the limit being that of the chain's configuration (2,000,000 on a chain without one), and 65,536 rewards. Both are counted before the
  first entry is decoded, whichever way the body comes; a native payload has the same cap. Exceeding it says nothing about the block's validity.
- A block of the topic (`service/block_topic.rs`) is judged by its header first: gas limit of the chain, then beneficiary and seal of the leader of the header's own view; each header's seal is checked once (4,096 verdicts are kept). Then its body, with both roots. Refused otherwise. With an unknown member set it is ignored; on
  a node without member sets (an observer) it is handed up and not passed on; a node without sets says so at its start. A refused block costs its deliverer nothing but a count and at most one line a second.
- With the message checks on, blocks of the topic are judged on their four workers, at most two at a time, one seal at a time. They wait in a queue of their own for each peer that delivers them, and the peers are served in turn. A header with another gas limit or
  beneficiary, or a seal known to be wrong, takes no place. Beyond 256 blocks or 128 MiB (as received) that wait of a listed peer, or of all unlisted ones together, the block gives way and never the peer: it is ignored and counted (`n42_block_checks_dropped_total`),
  nothing is kept or noted of it, and the peer's votes, Timeouts and proposals are not touched. The bytes that wait are bounded by 128 MiB for each listed peer and 128 MiB for all unlisted ones together.
- Gossip gives no second copy of an ignored block. It is fetched by hash as soon as a proposal or a certificate names it, first from the peer that named it, then from the other validators, then from the others, each once, at once; the hash backs off between such rounds only. When a reply takes more than 1.5 s one other peer may be asked too, and one more each time all have been silent for 2 s, four at most; the first good reply is taken. A transfer has 30 s. A peer that has not got the block is told of while others are open, and the next is asked at once. A fetch of a block that came and is not judged yet waits
  for the verdict, at most 50 ms.
- A body that comes by hash: its header's hash and the number of its transactions and rewards are checked on the network's task, the rest on the block workers (at most two
  at once, before the blocks of the topic, one at a time for each hash). 256 MiB may wait; one beyond that ends as a failed fetch. The request stays open until the check is done.
- An unchecked body held here is decoded on the same workers when a peer asks for it by hash, once for all who wait, and answered afterwards. Of one peer eight requests may wait; one
  beyond that, and one that waited for two wrong bodies, is answered from the canonical blocks or as a miss. A block that passed the check of the topic is held as checked, in place of an
  unchecked one. So is one published here, in place of any other, and the last four of those give way to later own ones only. A second, different body for the hash waits beside the held one until that is decoded.
- What is not served from there comes from the canonical blocks, then from the block journal (`journal_bodies.rs`), which holds a block from before this node's R2 vote until the execution layer has persisted it. The journal's lock is held for the place of a record, not for its read. One read runs at a time.
  A listed peer, and all others together, may have four reads in a row and then one a second, and two requests in there at once; 16 in all, one beyond that is a miss at once. Without a member list or without the message checks every peer counts as a listed one. The two bodies read last stay in memory. The body is checked against the hash; a damaged record is a miss with one WARN and is not read again, one that could not be read is tried again when asked for. Ranges and headers never come from the journal.
- The checks of consensus messages and of blocks run on four threads of their own (`CheckThreads`), as many as run at the same time. Outside the message checks the signature check of a Timeout that came by request runs there too.
- A read of the canonical blocks and the journal for a request by hash has a place: four for a listed peer and four for all others together, 16 in all. A listed peer's request beyond that waits for its place, without a thread or a body, at most 5 s, and is a miss then; any other is a miss at once. Three of the 16 read at the same time, whatever the size of the blocks, at most two of a listed peer and one of the others together, so two are for listed peers at any time;
  the others wait for that too. A turn covers the read of the store and of the journal after it. When the read ends, so does the turn, whenever the stream goes on: the answer has its room at once, or the body is dropped and read once more when there is room for it; without room in time, or for a peer that is not listed, it is a miss, and while the room of those is full nothing is read for them. So no body that was read waits; one in memory waits for room at most 5 s. One above 64 MiB is a miss. Bodies in memory need neither: those of the serve cache and the journal's two read last, which are asked for before the canonical blocks. A connection has at most 100 streams by hash, in and out together, the library's default.
- The bytes of the answers by hash on their way, whatever they come from, are bounded: 897 MiB in all, 256 MiB for each listed peer and 128 MiB for all others together. While it is encoded an answer counts as the body and its encoded copy, afterwards as the copy, until it is
  written or its stream is given up, at the latest 30 s after the request. A block of 64 MiB fits into each share. A listed peer's answer waits for room, within the 5 s above; any other is a miss at once. Not counted there:
  the forms of a block during a read, about four times its size and five for one of the journal, of which one runs at a time (832 MiB for three of 64 MiB), the two journal bodies in memory (128 MiB), so about 1.8 GiB for answers by hash at most, derived; what the connection has taken over (about 10 MB each), the replies to this node's own requests and the leader's push.
- Blocks that wait in the consensus lane between the network and the engine, its backlog included, are bounded (`service/lane_blocks.rs`): 64 and 512 MiB in all, 16 and 128 MiB per peer. Those that were asked for count apart: 256 and 512 MiB. The first one of a peer always fits, so
  each listed peer can add one to the total; all unlisted peers count as one. The bound holds on Profile 1 only. A block beyond that is counted (`n42_network_lane_blocks_dropped_total`) and not handed up; it is fetched by hash when named. A fetched one is told of as a failed fetch, and the next peer is asked in the usual order. The backlog of the data lane is bounded by count: 8,192 events, and 2,048 more for peers that have places left.
- A block of the topic is ignored when its header's view lies outside the window: from 16 views (two tenures) under the highest commit verified here to 50 above the engine's view; after a restart the highest stored commit counts. So is one whose hash was passed on before, in whatever encoding, and a third one of its header view: two different ones of a view are passed on, counted after the whole check, with one WARN per view that names the leader;
  a block that came by a push or by hash first is still passed on once. This is asked before the block has a place. By hash and range such a block is still to be had.
- A range answer ends at 64 MiB of blocks and the reader stops there; its first two blocks go out whatever their size, since an asker may need a later block of the same answer to take one as final. In `/2` the bytes the asker names (64 MiB if none, 128 MiB at most) bound every block after the first, and END says
  BYTE_BUDGET with what was sent. An answer is read and encoded in parts, none ahead of the one being written. A part ends with the block that brings it to 8 MiB, or after 32 blocks, so a turn is short and reads by hash pass between two parts; two blocks of 64 MiB are two parts. A part has room for 64.5 MiB until its read ends, then for its
  encoded bytes until they are written: 903 MiB in all, 129 for each of up to six listed peers and for all others together, so each of six has room for two of the largest blocks at any time. A part takes one of the three turns
  of the reads by hash, so at most two of a listed peer and one of the others run, both kinds counted. Turns are given in the order they were asked for, and nobody waits for room or a slow line with one; a read of the journal may wait there for the one before it and an append.
  With six listed peers at most eight wait before a listed peer and three run, about four rounds (0.8 to 2 s with blocks of 64 MiB, derived). Range answers come to about 1.6 GiB at most, and with the answers by hash to about 2.7 GiB (897 and 903 MiB on their way, 832 for the reads, 128 for the journal bodies in memory), derived.
  A listed peer waits for the room and the turn of each part as long as its stream lasts. The others wait 5 s for a turn and for the room of the first two blocks, and have room for a later one at once or not at all;
  then they get the one block that was sent, or a refusal before the first; END says RATE_LIMITED where room or a turn is missing. Without a member list every peer counts as listed and no place is kept for members.
  A range request takes all blocks it asks for from its peer's quota (4,096, 1,024 more a second) at the start; when the answer and its last read are gone, however they end, those that were not sent go back. One at least stays taken.
- Ranges are served to a listed member within its own two streams; the eight in all are for the other peers.
- A wrong body leaves the hash as it was. The first Gov5 body kept beside native bytes gives way if it proves wrong when another comes. By hash the next peer is asked at once, each once a round, then the hash backs off. A range is asked of another peer at once. The one that sent the wrong
  body is asked last for ten minutes, for a range after 2 s, and is not excluded for it; ranges and fetches by hash each keep their own mark.
- What waits for the run of a held block goes when that block is dropped, and goes on when the catch-up executes that block (32 at most).
- A named block starts at once if its parent has run, otherwise after its held ancestors; a missing parent is fetched first if a certificate names it. A proposed block whose parent is
  neither here nor named waits, and goes on when a certificate names the parent or the parent's run ends. Names by descent have their own room. In the body caches an unnamed block makes room for
  a named one, never the other way round.
- The engine keeps the first signed proposal of each view from the current one on and reports its block when the view is near
  (`note_signed_proposal`). When a view is entered, that proposal is replayed before others of the view.
- Two different sealed headers of a view are kept with the time each was seen (64 pairs), one WARN and `n42_sealed_header_pairs_total`.
  Evidence only: an honest leader that builds anew seals twice.

- Outside Profile 1 no block waits. Three things act there too, for chains with Gov5 bodies: the bounds of the undecided bodies and which gives way first, blocks named by a view change
  are taken at once, and bodies whose binding came meanwhile are taken at the end of the loop's turn.

**Alternatives.** Telling other contents by the import's error text: the text differs by header profile. Executing nothing before the proposal: costs every block its head start. A cap on executions at once without one per view:
it bounds the load at a time, not the work.

**Left.** Which views were used is remembered for one
run of the node. Gov5 copies of blocks nobody named are held undecided (within the bounds above) and not executed; two of
them alone give no pair of sealed headers. This node's own blocks are not among the runs: a child that comes while one is still being imported starts beside it.
The look at the contents converts the payload once more before the import; it takes 0.8 ms for 1,200 transfers and 5.4 ms for 10,000 (medians of 50, release, `look_at_the_contents_of_a_full_block`, a machine with other load), off the loop. A block that the
execution layer answered with Syncing is taken again at its commit only.

**Tests.** `tests/profile1/unnamed.rs`, tests for the ruling's cases (a) to (p); (l) and (m) propose the last block only, and (k) measures no time from proposal to vote. (k), (n), (o), (p) and (a) with Gov5 bodies guard against too tight a rule and don't prove the bound. The execution layer of the tests answers Syncing for a block whose parent it has not finished. `deferred_check_speed.rs`: contents under another block's hash, against the real validator. `n42-node/tests/profile1_block_contents.rs`: the service with reth's engine validator and the node's deferred check; other rewards or transactions
under a block's own header, before or after the block: it is imported and voted for in its view.
