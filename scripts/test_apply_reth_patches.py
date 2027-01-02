import hashlib
import json
import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


SCRIPT = Path(__file__).with_name("apply-reth-patches.sh").resolve()
PATCH_NAMES = (
    "reth-qmdb-state-reader",
    "reth-n42-perf",
    "reth-payload-transactions-root",
    "reth-gov5-cached-state-root",
    "reth-engine-state-provider-factory",
    "reth-cached-execution-refusal",
    "reth-native-import-path",
    "reth-executed-block-inbox",
    "reth-engine-tree-state-constructor",
    "reth-engine-execution-state-adapter",
    "reth-receipt-root-task-guard",
    "reth-cached-execution-skip-tx-conversion",
    "reth-pre-canonical-block-state",
    "reth-payload-cache-recent-outputs",
    "reth-inserted-block-cache-skip",
    "reth-insert-executed-stage-timers",
    "reth-parallel-account-history",
    "reth-sorted-tx-hashes",
    "reth-sf-parallel-finalize",
    "reth-rocksdb-memtable-history",
    "reth-sealed-header-stored-hash",
    "reth-p1-logs-bloom",
    "reth-blockhash-unknown-is-error",
    "reth-missing-bytecode-is-error",
    "reth-static-file-unfinished",
    "reth-ethereum-head-moves-back",
    "reth-rpc-cache-canonical-transaction",
    "reth-ethereum-rpc-answers",
    "reth-engine-access-list-rules",
    "reth-synchronous-root-hashed-state",
    "reth-sparse-root-selfdestruct",
)


class ApplyRethPatchesTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.reth = self.root / "reth"
        self.reth.mkdir()
        self.patches = self.root / "patches"
        self.patches.mkdir()
        subprocess.run(["git", "init", "-q", str(self.reth)], check=True)
        subprocess.run(["git", "-C", str(self.reth), "config", "user.email", "test@example.invalid"], check=True)
        subprocess.run(["git", "-C", str(self.reth), "config", "user.name", "Test"], check=True)
        self.paths = {}
        for index, name in enumerate(PATCH_NAMES):
            path = self.reth / f"src/{index}.rs"
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"// upstream {index}\n")
            self.paths[name] = path
        subprocess.run(["git", "-C", str(self.reth), "add", "."], check=True)
        subprocess.run(["git", "-C", str(self.reth), "commit", "-qm", "base"], check=True)
        self.base = subprocess.check_output(["git", "-C", str(self.reth), "rev-parse", "HEAD"], text=True).strip()
        for index, name in enumerate(PATCH_NAMES):
            path = self.paths[name]
            original = path.read_text()
            path.write_text(original + f"// n42 patch {index}\n")
            diff = subprocess.check_output(["git", "-C", str(self.reth), "diff", "--", path.relative_to(self.reth).as_posix()], text=True)
            (self.patches / f"{name}.patch").write_text(diff)
            path.write_text(original)

    def tearDown(self):
        self.temp.cleanup()

    def invoke(self, *, base=None):
        env = os.environ.copy()
        env["N42_RETH_PATCH_DIR"] = str(self.patches)
        env["N42_RETH_BASE_REVISION"] = base or self.base
        env["N42_RETH_ADAPTED_REVISION"] = "adapted-revision-not-in-fixture"
        return subprocess.run(["bash", str(SCRIPT), str(self.reth)], env=env, text=True, capture_output=True)

    def contents(self):
        return {name: path.read_text() for name, path in self.paths.items()}

    def test_clean_base_applies_all_patches_and_second_run_is_idempotent(self):
        first = self.invoke()
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertTrue(all("// n42 patch" in body for body in self.contents().values()))
        second = self.invoke()
        self.assertEqual(second.returncode, 0, second.stderr)
        # A fully patched checkout is recognised as a whole series, not patch by patch.
        self.assertIn("already carries the full N42 patch series", second.stdout)
        self.assertTrue(all(body.count("// n42 patch") == 1 for body in self.contents().values()))

    def test_dependent_patch_series_is_preflighted_and_applied_in_order(self):
        path = self.paths[PATCH_NAMES[0]]
        original = path.read_text()
        path.write_text(original + "// perf prerequisite\n")
        first = subprocess.check_output(["git", "-C", str(self.reth), "diff", "--", path.relative_to(self.reth).as_posix()], text=True)
        (self.patches / f"{PATCH_NAMES[0]}.patch").write_text(first)
        subprocess.run(["git", "-C", str(self.reth), "add", str(path.relative_to(self.reth))], check=True)
        path.write_text(path.read_text() + "// transaction root extension\n")
        second = subprocess.check_output(["git", "-C", str(self.reth), "diff", "--", path.relative_to(self.reth).as_posix()], text=True)
        (self.patches / f"{PATCH_NAMES[1]}.patch").write_text(second)
        subprocess.run(["git", "-C", str(self.reth), "reset", "-q", "HEAD", "--", str(path.relative_to(self.reth))], check=True)
        path.write_text(original)

        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("// perf prerequisite", path.read_text())
        self.assertIn("// transaction root extension", path.read_text())

    def test_partial_series_stages_an_untracked_prerequisite_in_temporary_index(self):
        relative = Path("src/cache.rs")
        path = self.reth / relative
        path.write_text("// cached output\n")
        subprocess.run(["git", "-C", str(self.reth), "add", str(relative)], check=True)
        first = subprocess.check_output(["git", "-C", str(self.reth), "diff", "--cached", "--", str(relative)], text=True)
        (self.patches / f"{PATCH_NAMES[0]}.patch").write_text(first)
        subprocess.run(["git", "-C", str(self.reth), "reset", "-q", "HEAD", "--", str(relative)], check=True)
        path.unlink()

        path.write_text("// cached output\n")
        subprocess.run(["git", "-C", str(self.reth), "add", str(relative)], check=True)
        path.write_text("// cached output\n// transaction root extension\n")
        second = subprocess.check_output(["git", "-C", str(self.reth), "diff", "--", str(relative)], text=True)
        (self.patches / f"{PATCH_NAMES[1]}.patch").write_text(second)
        subprocess.run(["git", "-C", str(self.reth), "reset", "-q", "HEAD", "--", str(relative)], check=True)
        path.unlink()

        subprocess.run(["git", "-C", str(self.reth), "apply", str(self.patches / f"{PATCH_NAMES[0]}.patch")], check=True)
        self.assertFalse(subprocess.run(["git", "-C", str(self.reth), "ls-files", "--error-unmatch", str(relative)], capture_output=True).returncode == 0)
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(path.read_text(), "// cached output\n// transaction root extension\n")

    def invoke_copy(self, series):
        """The script in a repository whose lock names `series` (None: no lock)."""
        repo = self.root / "copy"
        (repo / "scripts").mkdir(parents=True)
        shutil.copy(SCRIPT, repo / "scripts" / SCRIPT.name)
        if series is not None:
            lock = {"patch_series": [{"name": name} for name in series]}
            (repo / "reth-source.lock").write_text(json.dumps(lock))
        env = os.environ | {"N42_RETH_PATCH_DIR": str(self.patches), "N42_RETH_BASE_REVISION": self.base}
        script = repo / "scripts" / SCRIPT.name
        return subprocess.run(["bash", str(script), str(self.reth)], env=env, text=True, capture_output=True)

    def test_a_lock_that_names_another_series_is_refused_without_changes(self):
        before = self.contents()
        result = self.invoke_copy([*PATCH_NAMES, "reth-only-in-the-lock"])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("differ", result.stderr)
        self.assertEqual(self.contents(), before)

    def test_a_missing_lock_is_named(self):
        before = self.contents()
        result = self.invoke_copy(None)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("reth-source.lock is missing", result.stderr)
        self.assertEqual(self.contents(), before)

    def test_the_same_series_in_the_lock_is_accepted(self):
        result = self.invoke_copy(PATCH_NAMES)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_check_only_refuses_an_extra_untracked_file(self):
        self.assertEqual(self.invoke().returncode, 0)
        env = os.environ | {
            "N42_RETH_PATCH_DIR": str(self.patches),
            "N42_RETH_BASE_REVISION": self.base,
            "N42_RETH_CHECK_ONLY": "1",
        }
        command = ["bash", str(SCRIPT), str(self.reth)]
        self.assertEqual(subprocess.run(command, env=env, capture_output=True).returncode, 0)
        (self.reth / "src/extra.rs").write_text("// not from a patch\n")
        self.assertNotEqual(subprocess.run(command, env=env, capture_output=True).returncode, 0)

    def test_unknown_descendant_is_refused_without_changes(self):
        subprocess.run(["git", "-C", str(self.reth), "commit", "--allow-empty", "-qm", "unknown change"], check=True)
        before = self.contents()
        result = self.invoke()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("exactly pinned base", result.stderr)
        self.assertEqual(self.contents(), before)

    def test_wrong_base_is_refused_without_changes(self):
        before = self.contents()
        result = self.invoke(base="deadbeef")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pinned base", result.stderr)
        self.assertEqual(self.contents(), before)

    def test_modified_context_is_refused_without_partial_changes(self):
        self.paths[PATCH_NAMES[1]].write_text("// incompatible source\n")
        before = self.contents()
        result = self.invoke()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.contents(), before)

    def test_missing_required_patch_is_refused_without_changes(self):
        (self.patches / f"{PATCH_NAMES[-1]}.patch").unlink()
        before = self.contents()
        result = self.invoke()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.contents(), before)

    def check(self, *, patch_set=None, drop_field=False):
        """Run check-reth-source.sh from a repository that holds the fixture."""
        repo = self.root / "repo"
        shutil.rmtree(repo, ignore_errors=True)
        (repo / "scripts").mkdir(parents=True)
        for name in ("apply-reth-patches.sh", "check-reth-source.sh"):
            shutil.copy(SCRIPT.with_name(name), repo / "scripts" / name)
        shutil.copytree(self.patches, repo / "patches")
        digest = hashlib.sha256(b"".join((self.patches / f"{name}.patch").read_bytes() for name in PATCH_NAMES))
        lock = {
            "upstream_tag": "v0",
            "upstream_commit": self.base,
            "adapted_commit": "adapted-revision-not-in-fixture",
            "patch_set_sha256": patch_set or digest.hexdigest(),
            "patch_series": [{"name": name, "commit": None} for name in PATCH_NAMES],
        }
        if drop_field:
            del lock["patch_set_sha256"]
        (repo / "reth-source.lock").write_text(json.dumps(lock))
        env = os.environ | {"N42_RETH_BASE_REVISION": self.base}
        result = subprocess.run(
            ["bash", str(repo / "scripts/check-reth-source.sh"), str(self.reth)], env=env, text=True, capture_output=True
        )
        return result, digest.hexdigest()

    def test_source_check_prints_the_patch_set_it_matched(self):
        self.assertEqual(self.invoke().returncode, 0)
        result, digest = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"{len(PATCH_NAMES)} patches, sha256 {digest}", result.stdout)

    def test_source_check_stops_at_another_patch_set_with_both_hashes(self):
        self.assertEqual(self.invoke().returncode, 0)
        result, digest = self.check(patch_set="0" * 64)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(digest, result.stderr)
        self.assertIn("0" * 64, result.stderr)
        result, _ = self.check(drop_field=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("patch_set_sha256", result.stderr)

    def test_the_lock_names_the_patches_of_this_repository(self):
        root = SCRIPT.parents[1]
        lock = json.loads((root / "reth-source.lock").read_text())
        names = [patch["name"] for patch in lock["patch_series"]]
        self.assertEqual(tuple(names), PATCH_NAMES)
        digest = hashlib.sha256(b"".join((root / f"patches/{name}.patch").read_bytes() for name in names))
        self.assertEqual(lock["patch_set_sha256"], digest.hexdigest())


if __name__ == "__main__":
    unittest.main()
