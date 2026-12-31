# Runbook draft: n42-26 version after the pin (committed-head rule + connection allowlist)

Not for the pin. Draft for the version that carries the committed-head rule (devlog-283) and the connection allowlist (devlog-284).

## No way back
There is no way back for this directory: every start that may sign marks `vote_log.bin` (devlog-308). Look at the length: 40 bytes are a marked log. A start that was refused by a check before the marker leaves none, and if `vote_log.bin` itself is lost the marker is lost with it; the rule holds then too. Do not cut the marker off and do not start an older version there. `vote_log.bin` must be a file, not a symbolic link. An all-zero log without a marker beside a snapshot counts as a lost record: start without a floor, the member abstains and collects one. If this version does not run in the directory, the member stays stopped until the chain's operations owner decides. "refusing to start: the vote log ... cannot be marked as started" is a disk error, or the file is a symbolic link: nothing was signed; mend it and start again.

The QMDB log is cut down at a start (devlog-309). After the line `cutting the QMDB log` there is no way back to the earlier program on this folder. The way back is an empty folder, the import again, and a floor above all that the key has signed. A copy of the folder is for looking at only and is never put back.

## A new chain whose members all stopped before the first signature
Look at the log first: a member whose first start had floor 0 and got as far as its marker (`N42STRN1` at the end of `vote_log.bin`) starts again without a flag, and so does the chain. If more than f members instead say "journal missing, no floor source, abstaining", no member can collect a floor: 2f+1 reports are needed and a member that waits sends none. The chain stands, nothing is signed, and a start with a floor is refused in these directories. Way out, only on the word of the chain's operations owner:
1. Stop every member, for good: no process and no copy of any key runs.
2. A chain that has a block: EVERY member takes a new data directory with ONE and the same import, whose head lies at or above every block that an old directory shows as committed. One common floor, above every view that any key signed in or reached, Timeouts included, and at least two above the highest certificate of the import. Every command has `--consensus.first-start-head NUMBER:HASH` of H, for this one start. H is the block that the CommitQC names on which the member is locked at this start: with a bundle the block AFTER its head, not the one the import ends at. A refusal names the number and hash that are wanted. The members then sign at once: the views up to the floor pass by timeouts, votes and proposals begin above it. What a key signed above that head counts no more.
3. Without the flag every member waits for a commit above the floor, so nobody makes one. The flag may also be used when only some members begin anew and the others go on in their old directories. All of this is shown and written down BEFORE the first start:
   - Every old directory of every key was read, those of members that go on too. C, the highest block that any of them shows as committed or as certified in round 2, is known, and it is H or stands on it. Each member that goes on holds C, with its certificate, as its lock or below its lock. A round-1 certificate above C is held by a member that goes on; otherwise stop and ask.
   - The members that go on are honest, whole and up, each in its own latest directory: never a copy, and none is replaced while this phase lasts.
   - So few get the flag that no quorum can form without EVERY member that goes on (7 members, quorum 5, two that go on: at most three get it). Nobody else signs: the rest is off, or waits with the floor alone.
   - Every old directory of a member that begins anew is sealed for good and its process is gone. One floor for all of them, above everything that any key may have signed.
   - The operations owner's written word names the head of the import, H (which goes into the command), C, the floor and the members.
   The phase ends with the first commit above the floor that ALL running members hold. From then on NOBODY gets the flag; members started later come after that, with the floor alone, and wait for a commit above it. If a member that goes on is lost, or a new one loses its directory, before that end: stop all and ask. The flag is given ONCE FOR EACH KEY: no second time, in no other directory, and to no other member in place of one. The program cannot check any of this. It looks at the own import, the head and its hash, the stored views and the own directory only. The same command again on a member's own record is harmless: the flag is left out with a warning.
   A start that was cut short may be repeated with it; a member that signs leaves it out with a warning.
4. A chain without a block: floor 0 in new directories, and only if no key ever signed anything on it, Timeouts included, and that is proved for EVERY member: zeros in `vote_log.bin` alone prove nothing, since a lost log is made anew with zeros; the node logs of ALL starts since the genesis must be there and show no vote, no proposal, no commit vote and no Timeout, and no directory, disk or host was replaced meanwhile. If nobody can prove it, only a new genesis is safe.

## A chain with void views (devlog-317)
The operations owner's written word may name a range of views without certificates: `--consensus.void-views <H number>:<H hash>:<L>:<F>`. `H` is the start head, `L` the view of the CommitQC on it, `F` the vote floor.
1. EVERY node of the chain gets the same value at the first start of its new directory: members, those that come later, followers, nodes that serve a range. A member gets the floor `F` too.
2. Compare the line `void views <L+1> to <F> after head <number>:<hash>` of every node with the written word, letter for letter, before the next node starts. "was not checked" or "is not here yet" behind it is no fault: this store cannot show the head.
3. Later starts need no flag: the value is in `void_views.txt`. It is never changed and never removed.
4. `void views: refused <n> certificates or blocks` (WARN, once a minute) names a peer that sends something of the range: look at that node's value. Nothing is to be done here.
5. A start that is refused with "Nothing was changed here" leaves the directory as it was.

## A member that hears its own key
`this key has signed elsewhere; look for a second process or a copied directory` (ERROR): a message with a true signature of this member's key came in, of a view above everything that this directory can have signed. The member signs nothing from then on and waits for a commit above that view, over restarts too; a floor in the command does nothing. Find the other process or the copy first and stop it for good. The end of the wait does not show that it has ended: two processes that sign the same bytes, or whose messages do not come in, are not noticed. Nor is another block for a view that this member signed in BEFORE its last start: the blocks signed for are known only to the process that signed, the vote log has the views alone. One key, one running process.

## The halts of one node, and what is left without their file
| Halt | Without `profile1_halt.json` |
|---|---|
| A fork: two committed blocks in conflict | Halted all the same (`profile1_halt_final.json`), the file is written again. |
| The own execution differs from a committed block or refuses it | The same. This directory never signs again. After the cause is found: a new directory. |
| The own key signed two blocks in one view | The same. If the node stopped before either file was written, the member waits for a commit above everything it knew, and signs again after that. |
| The own key was heard elsewhere for the second time | The member waits for a commit above the highest such message; the next one after its return halts again. |

Nobody takes a file away without the written word of the chain's operations owner. Before a member comes back after one of the last two, the other process or copy is found and stopped for good, and nothing in this node shows that it was.

## R10 — divergence flag (coordinator ruling 2026-12-16, verbatim)
`committed_head.DIVERGED.json` beside `committed_head.bin` means this validator saw a VERIFIED commit that conflicts with its committed head and has stopped voting and proposing. It is treated as a divergence report:
1. Do not delete the flag, do not restart-loop, do not rebuild yet; copy the flag, the marker, `waiting_commits.bin`, the vote journal and the node log off the datadir first.
2. Report at once to the chain's operations owner — removing the flag is the owner's decision, never the operator's alone and never an automated step.
3. Compare the flag's two blocks and its CommitQC with the committed chain of at least 2f+1 other validators (5 of 7), by hash at both heights.
4. Not after a found fork (next section; then no other directory is started with this key). If only this node's own data is wrong, which the owner decides after step 3: the node starts in a new data directory under R5 (floor: at or above ALL of the view after a timeout of N, N + one leader tenure, one above every view found for this key in any record, log or message, every floor ever given to this key, and the view of an entry without a certificate; N is the highest view shown by at least 2f+1 OTHER members, that of their highest certificate included; one member at a time), and the flag goes with the old datadir; it is not removed in place.
5. If two conflicting commits both verify: this is a safety failure — no validator is restarted, rebuilt or upgraded, all evidence is kept, and the owner decides.

A single node's flag does not by itself halt the others; the instruction is to freeze changes.

### The lines of a stop
These ERROR lines name a node that has stopped signing for good, or that must not be restarted now. An alarm looks for each of them. The texts are the constants of `stop_lines.rs`.

| Text in the log | What it means |
|---|---|
| `HALTED (E12):` | The node has halted, and says so each minute. The line says which halt it is: its own execution differs from what a committed block carries or refuses the block, a committed block conflicts with its committed chain, its key has signed elsewhere for the second time, or its key has signed two blocks in one view. |
| `starting HALTED (E12):` | The same, found at a start in `profile1_halt.json`. If the file cannot be read, the line says that. |
| `could not write the halt evidence; halting anyway` | Only this process knows of the halt. Do not stop it; free the disk. |
| `the halt evidence is still not written` | The same, a minute later. |
| `HALTED BY A FOUND FORK` | Next section. |
| `could not write the divergence flag or its evidence file` | Next section: do not stop the process; free the disk. |
| `could not write the evidence file` | A start found the flag of a fork but not the evidence beside it. It is halted all the same. |
| `FAILS its check now (corruption); the node stops` | A stored certificate is damaged. The next start refuses. |
| `the restore-corruption marker could not be written` | The same, but the next start would not refuse: do not start it. |
| `void views: the CommitQC of the start head is of view` | The setting `--consensus.void-views` names another view for the start head than its certificate has. This directory can follow no chain with it; a start goes the same way. |

For each: change nothing in the data directory, copy it and the log off, and ask the chain's operations owner. Whether and how the node comes back is the owner's decision.

### Halted by a found fork
The ERROR line "HALTED BY A FOUND FORK" stands in the log once, when the fork is found and at each start, and names the flag file and the evidence file, `fork-evidence.json` beside it. From then on the node signs nothing at all: no vote, proposal, Timeout or NewView, and no view report. It still receives, follows the others' certificates, serves blocks and answers queries, so a running process and a moving view are no sign that it takes part. Its execution head stays where it was; its own answers are no proof of which chain is right. `n42_committed_head_diverged` is 1.
1. Stop: change nothing on any validator, and restart none.
2. Delete, move and edit nothing: not the flag, nor `fork-evidence.json`, nor a `.tmp` of either, which counts at a start too. Copy the files off as in step 1 above, with `waiting_commits.bin` and any `waiting_commits.bin.unread*`.
3. Put no older copy of the data directory back.
4. Start no other directory with this node's key; step 4 above does not hold here.
5. Call the chain's operations owner.

Moving the flag does not end the halt: the next start halts by the evidence file, which holds both certificates. What happens to the evidence is the owner's decision, for all nodes together, after people have found which chain stands. A start that is refused with "could not read whether a fork was found" is a disk error, not a fork.

Where the halt does not carry over a restart by the flag alone:
- The line "could not write the divergence flag or its evidence file" means that only this process knows. It tries again every second and signs nothing meanwhile. Do not stop it; free the disk first.
- A node without a data directory for consensus files keeps no flag.
- A verified commit that waits for its header is in `locked_qc.bin` or `waiting_commits.bin` and is known after a restart. It is in memory only while the ERROR line "could not write the file of the waiting commits" stands: then a restart may not know it, and nothing is held for it. When it comes again with its header the node compares it, and halts if it is on another chain, also after a vote. So do not restart a node while the ERROR line about the pending commit stands (next paragraph).
- A verified commit whose header nobody serves gives no flag, unless a later commit's chain shows that it is on another one: votes and proposals wait, and the ERROR line about the pending commit says so (next paragraph).

Pending commit (n42-52 ruling 2026-12-17): the ERROR "a verified commit is pending ..." (the node waits to vote until it can place the commit against its committed head) lasting minutes is reported to the operations owner like a divergence report: steps 1-3 apply, nothing is deleted or restarted, and the owner decides. The ERROR "pending commits at their bound" means this node signs nothing until it is restarted; report it the same way before any restart.

Five more ERROR lines name a wait or a file, not a found fork, and write no flag; report them the same way:
- "votes and proposals wait for this header" (at a start "no marker, no anchor and no commit on the stored chain"): the field `missing` names the header. The node asks its peers for it; votes go on when it is here. A node started from a snapshot without a certificate for its block also goes on with the first verified commit that a peer sends; if none comes, start it again from a snapshot that carries a certificate for its block (the line's field `remedy`).
- "the lock is of a higher view than a verified commit and its block is not above it": both blocks are named. All votes go on when a higher certificate takes the lock's place; report it at once, since two certificates disagree.
- "could not write the committed-head marker", then once a minute "a write of the committed-head marker failed": the field `error` says why. The node signs no vote and no proposal until it is restarted, also when a later write succeeds. Mend the disk first, then restart, unless one of the lines above stands too.
- "could not write the marker of the committed head before a later lock", once a minute: votes and proposals wait, and go on by themselves once the write succeeds. Mend the disk; no restart is needed.
- "the file of the waiting commits (waiting_commits.bin) cannot be read", at a start: the node goes on without it. Before another is written the file is read once more; if that fails too it is renamed to the name in the field `kept_as`. Keep it, and send it with the report.

Health of a 26 member on a mixed fleet (n42-52 ruling 2026-12-17, rehearsal B):
- A 26 member votes only after it has executed the block (import-gated vote; a permitted stricter local policy). The other clients vote before executing.
- So the max view in a 26 member's vote journal may lag the committed view. In rehearsal B, m6 voted in 275 of 784 follower views and m5 in 57 of 212. This is normal.
- The health signal is EL head = fleet head plus "Finalized" lines, never the member's own votes.
- WARN "a commit waits to be finalized for over a minute, and the later ones behind it": the line names the first waiting commit, its stage and how many wait behind it. Expected while a member catches up; if it stays when the member is at the head of the fleet, RPC shows old blocks: keep the log and report it.

## Connection allowlist (Profile-1 validators; devlog-284)
- `N42_PEER_ALLOWLIST_MEMBERS` = every validator as `<index>=<peer id>`, including this node; `N42_PEER_ALLOWLIST_EXTRA` = the operator's relays, followers and observers.
- A list requires `N42_P2P_KEY`. Give the key as `@file` (mode 0600, outside the datadir), never inline hex: an inline key gets a WARN at start.
- Before the start, every start-time ERROR under `n42::net::allowlist` must be cleared: a validator index without an entry, an entry that differs from the configured peer id, or a member with no dial address in `N42_TRUSTED_PEERS`.
- After the start, the ERROR "configured member unconnected for over a minute" names a validator index: check that member's peer id in every list.
- StarHub (R7): run a validator with `P_HUB=0` (the launcher passes it as `N42_STARHUB_PORT=0`), because phones belong on relays. No hub is created and no UDP port is bound; the node logs "mobile StarHub disabled (N42_STARHUB_PORT=0): no listener bound".
  - Do not leave `P_HUB` unset: the launcher refuses to start without it. Any other port starts the hub, and with a list on the node logs the ERROR "public endpoint on a validator".
  - This holds for main 1b3e2b57 or later, not for the pin 675a9448: the pin always starts the hub and gives 0 no special meaning. On the pin, `P_HUB` is a fixed free port below 32768 and the host firewall drops inbound UDP to it.
- mDNS and the DHT are switched off while the list is on.

## StarHub and validator duties (accepted by the coordinator 2026-12-16)
- No validator duty needs the hub: consensus and block production take no hub or phone-attestation input.
- Profile-1 rewards come from the genesis withdrawal source, not from phone attestations.
- With the hub off, a validator loses only its own attestation metrics, RPC fields and mobile evidence; those live on the relay.
- Relay shape: phones connect only to the relay's StarHub, and the relay builds packets from its own executed chain.

## Recorded with the allowlist approval (2026-12-16)
- Default off: every existing launcher passes an empty list.
- The allowlist is on main but in no pin set.
- Turning it on for n7 is an upgrade-runbook change; R7 stays until every validator runs it.
- The committed-head rule is Profile 1 only, and in no pin set until the real-data baseline.
