#!/usr/bin/env bash
# Require the local Reth source to match the pinned base plus every N42 patch.
set -euo pipefail

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_dir=$(cd -- "$script_dir/.." && pwd)
reth_dir=${1:-"$repo_dir/../reth"}
patch_dir="$repo_dir/patches"
lock_file="$repo_dir/reth-source.lock"

mapfile -t revisions < <(python3 - "$lock_file" <<'PY'
import json
import sys
from pathlib import Path

lock = json.loads(Path(sys.argv[1]).read_text())
print(lock["upstream_commit"])
print(lock["adapted_commit"])
print(len(lock["patch_series"]))
print(lock["upstream_tag"])
print(lock["patch_set_sha256"])
PY
)
base_revision=${revisions[0]}
adapted_revision=${revisions[1]}
expected_patch_count=${revisions[2]}
upstream_tag=${revisions[3]}
expected_patch_set=${revisions[4]:-}
if [[ -z "$expected_patch_set" ]]; then
    echo "Cannot read the Reth source lock $lock_file." >&2
    exit 1
fi
head=$(git -C "$reth_dir" rev-parse HEAD 2>/dev/null) || {
    echo "Reth source is not a Git checkout: $reth_dir" >&2
    exit 1
}
if [[ "$head" != "$base_revision" && "$head" != "$adapted_revision" ]]; then
    echo "Reth HEAD $head is not pinned base $base_revision or adapted revision $adapted_revision." >&2
    exit 1
fi

# This directory also holds patches for the sibling n42-rs repository.
# Only the Reth series participates in this source lock.
patch_files=("$patch_dir"/reth-*.patch)
if ((${#patch_files[@]} != expected_patch_count)); then
    echo "Expected $expected_patch_count Reth patches from $lock_file; found ${#patch_files[@]}." >&2
    exit 1
fi
# The lock names the patch set by content: the sha256 over the patch files in
# the lock's order.
patch_set=$(python3 - "$lock_file" "$patch_dir" <<'PY'
import hashlib
import json
import sys
from pathlib import Path

digest = hashlib.sha256()
for patch in json.loads(Path(sys.argv[1]).read_text())["patch_series"]:
    digest.update((Path(sys.argv[2]) / f"{patch['name']}.patch").read_bytes())
print(digest.hexdigest())
PY
) || {
    echo "Cannot hash the patch series that $lock_file names." >&2
    exit 1
}
if [[ "$patch_set" != "$expected_patch_set" ]]; then
    echo "The patches in $patch_dir have sha256 $patch_set; $lock_file names $expected_patch_set (patch_set_sha256)." >&2
    exit 1
fi
# The applier owns the patch order. In check-only mode it reverses the whole
# series against the tracked working tree and never modifies the source.
N42_RETH_CHECK_ONLY=1 bash "$script_dir/apply-reth-patches.sh" "$reth_dir"
echo "Reth source matches the $upstream_tag N42 patch lock: $expected_patch_count patches, sha256 $patch_set."
