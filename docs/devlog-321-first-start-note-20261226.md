# devlog-321: a note of the first start and of every halt (2026-12-26)

A member's consensus directory now holds `first_start.json`. Whether a directory is whole was to be read from the log files of its whole life: the line of the first start, and no line of a halt. Log files are rotated away; the note stays.

## What it holds

A form version, the genesis hash, the public key, how the directory was first started (floor 0, a floor, no floor, or the whole chain from the head of an import), the time, the version of the program, and the halts. A BLAKE3 checksum goes over all of it.

## When it is written

- At the first start of a Profile-1 member, after the checks of the start and before anything else is written in the directory, so before the first signature and before the network opens. Written, synced, renamed, the directory synced. If that fails the node doesn't start.
- A directory that was in use without a note never gets one: nobody knows what happened in it. The line of the start says so.
- A stop between the note and the vote log leaves the note alone. The next start is then the first one; with another command it writes the note anew. The same holds while the floor of an earlier start was not yet held against the store.
- Each halt is added before its own file is written: the E12 halts, a found fork, a certificate that fails its check after a restore, the wrong start head of the void views, and an own message from elsewhere that could not be written into the vote log. If the note can't be written the halt goes on all the same, its own files are written, and the note is tried again where the halt tries its files again. A start that finds the files of a halt adds it if the note doesn't have it. The wrong start head has no file of its own: if the note can't be written then, only the log has it.

## What a later start does

The note must be of this chain and this key and must be whole, else the start is refused and nothing is changed. A noted halt alone refuses nothing: that is the task of the halt's own files.

The other files must never be deleted beside the note: with no halt in it the directory would look like one whose first start stopped right after the note.

If the halt's own files are written and only the note is not, the log says just that: a restart is halted then.

## Considered

- A second file for the halts: one file is one thing to check, and halts are rare.
- Writing the note at every start: it would then not say when the directory began.

Observers and followers write none: they sign nothing.

## State

Done. The reader of the note, a command that hands a member's record on, comes later.
