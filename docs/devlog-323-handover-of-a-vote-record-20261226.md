# devlog-323: a validator moves to a new directory with its vote record (2026-12-26)

A validator in a new data directory has a vote floor and no lock, so it waits until the others commit above the floor.
With a handover file from its old directory it takes the lock along: it signs again as soon as it holds the block of
that lock, and several members can move at the same time.

## Commands

1. Stop the member. `n42-node export-handover --chain G --member I --dir OLD --out FILE --log ...` checks, and with
   `--retire` writes the file and retires the old consensus directory. No node starts there again.
2. Fill a new data directory (import or sync) and start with `--consensus.handover FILE --consensus.handover-sealed OLD`
   and a vote floor that is at least the one the export prints. The same command again goes on where it stopped.
3. Take both flags out of the command once the member votes. Left in, a start says that the file is left out.

## Design

- **The note of the first start stands for the old logs.** With a whole `first_start.json` without a halt the export needs
  no log of the first start. The logs that there are should still be given: a wrong start head of the void views is in the
  log alone if the note could not be written then. A directory without the note needs every log.
- **One directory for one file.** The new directory gets a random token; the retired one gets the note of use
  (`handover-used`: file hash and token), written once with a hard link that cannot overwrite. A start whose token is
  not the noted one is refused: the file is dead, and what the key signed with it is not known.
- **The lock before the floor.** Order of the writes, each synced: `first_start.json` (kind `handover`),
  `handover_start.bin` (file hash, token, lock, highest view signed), the note of use, `locked_qc.bin`, the vote log. The vote log says that the
  member waits, with the floor, and names the reason `Handed`. Every later start of a member that waits so needs the lock
  that `handover_start.bin` names, or a higher one; otherwise the record counts as lost.
- **Nothing is signed while it waits**, Timeouts included. The wait ends when the lock's block was imported (or is
  persisted), is durable with its ancestors, and has its place on the committed chain. A commit above the floor ends it as
  well, and so does one above the handed lock whose block is here: it is a higher lock, and the floor stays. A message
  of the own key above the highest view that the file knows as signed leaves only a commit above the floor and above that
  message, whatever the floor is; `handover_start.bin` keeps that view.
- **After the wait** the floor and the lock are the member's own record, and the file is left out. A record that does not
  cover the file is refused.
- The blocks of the file go into the block journal, and its replay imports them like every journalled block. If the block
  below them is not there, the member asks its peers.
- Names and forms of the note of use and the reader of the other mark are those of n42-rs, so a file goes both ways.

- **Programs that do not know the mark** `handed_over`: the export also leaves an `epoch_schedule.json` that says "RETIRED",
  beside which no validator of a Profile-1 chain starts, and it refuses a directory in which another process has a file open.

## Limits

- Before the export switch off whatever starts the old member again (a systemd unit, a script). A program that
  does not know the mark ends there with "remove the file": don't.
- A member with a cut-off halt file (`profile1_halt*.json.tmp`) gets no file; it goes the way of a given vote floor.
- A copy of the retired directory made before its use, or of the new directory, cannot be told from the original. Never
  start a copy.
- Give exactly the least floor that the export prints. The start warns when the given one is higher. Once the lock has ended the wait, a message of this key from a
  view between the highest one that the file knows and the floor is not told from an old one; before that it bars the lock.
  Nothing here makes a second process with the key safe.
- Void views are not in the file: give the same `--consensus.void-views` (the start warns).
- On a chain without any commit the handed lock does not end the wait; such a chain is begun anew.

## Considered

- A flag instead of the reason in the wait record: an older program would have read the record as a plain floor. It
  refuses a reason that it does not know.
- Ending the wait at once with the lock: the member could then vote without being able to give the lock's block to others.
- Writing the lock into the vote log: one more form of a file that three readers know. The check at each start is enough.

## State

Done: export, start, the wait for the lock's block. Runs with seven members and test keys: one member moves; three at once; a
SIGKILL between the note of use and the first signature, then the same command; a second use of the file (refused); a start
in the retired directory (refused); to n42-rs and back, with two other members stopped so that the moved one's vote counts.
Open: a member without any commit on its chain, and one with a cut-off halt file, are not moved with a file.
