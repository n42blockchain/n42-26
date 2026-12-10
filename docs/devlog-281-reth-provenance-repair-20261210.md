# devlog-281: Reth source provenance after the lost git directory (2026-12-10)

## Incident
On 2026-12-10, a disk cleanup approved by the owner deleted `.artifacts/reth-upgrade-290`. That directory held the reth git directory, and both remaining reth trees were git worktrees of it:
- `.artifacts/pin-mx7702b/reth`: the clean build source, 1243a618;
- `.artifacts/reth-upgrade-2110/reth-worktree`.

The files survived, but both trees lost their git metadata. Builds were unaffected, because reth is a path dependency. Local CI's `reth source:` provenance line printed an empty id.

## What no longer exists
Commit `1243a6182c7b2a8d348243ded180e44c4ffa6589` (the adapted branch head) existed only in that git directory:
- no repository on this machine holds it;
- GitHub answers "not our ref".

`patches/reth-*.patch` are plain diffs with no commit metadata, so the 22 commits cannot be re-created under their original ids.

From now on, the reth build source is defined by content, not by a commit id: upstream `b9abbcc1b982755baa9021e6874e2e58936ca65f` plus the 22 patches in `reth-source.lock` order. The ordered patch set has sha256 `d4d197b589c765d9620279c470349e2603a03319506e85aa4f277990d4fb2fd1`.

References to 1243a618 in `reth-source.lock`, `scripts/apply-reth-patches.sh`, `CLAUDE.md` and older devlogs stay as historical ids.

## Repair (option A, ruled by n42-52; owner OK)
1. Rebuilt the tree as `git archive b9abbcc1` with the 22 patches applied in lock order. `diff -rq` against `.artifacts/pin-mx7702b/reth`: 0 differences, so the build source is byte-identical to b9abbcc1 + patches.
2. In `.artifacts/pin-mx7702b/reth`:
   - moved the dead `.git` link file aside;
   - ran `git init`;
   - fetched b9abbcc1 from github.com/paradigmxyz/reth (depth 1);
   - ran `git reset` (mixed) to it.

   No file was written. HEAD is now the real upstream b9abbcc1, and the 22 patches show as uncommitted changes: 33 modified files and 3 new ones. Nothing is ignored or untracked beyond them.
3. Proof:
   - The listing hash (sha256 over the sorted per-file sha256 of every file and symlink, `.git` excluded) was `5f798b103d5ec19934a7863b929cfc3e6e023cf3030869eeb9d2acc599fdae11` both before and after.
   - `scripts/check-reth-source.sh` passes: "Reth source matches the v2.11.0 N42 patch lock".
4. Local CI (`/data/n42-build/ci-local/run.sh`) now also prints `reth patchset: <sha256> listing: <sha256> check: pass|FAIL`. Expected values: patchset d4d197b5…2fd1, listing 5f798b10…ae11.
5. Pin binaries unchanged; nothing rebuilt:
   - n42-node `ce22684642ed…005d9`;
   - n42-init-snapshot `69edaed1c73e…96bd4d`.

## reth-upgrade-2110/reth-worktree (deleted with the owner's OK)
Compared before deletion against base and against the adapted tree. The worktree was base b9abbcc1 plus an older subset of the n42 patches, reformatted on 11-25 in a non-reth rustfmt style. It had no worktree-only n42 hunk, and it lacked the later patches:
- deferred logs bloom;
- RocksDB memtable usage;
- stored-hash header reads;
- the payload_validator cached-output branch.

Verdict: redundant. Evidence is in `/data/n42-build/reth-rebuild/VERDICT.txt`.

## Follow-ups
- `.artifacts/reth-upgrade-2110/reth`, the symlink that CLAUDE.md describes as the adapted source, now dangles. Builds use `.artifacts/pin-mx7702b/reth`. Updating CLAUDE.md, or re-pointing the link, is the owner's call.
