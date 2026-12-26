"""Mac policy tests with local repositories and no network."""
import importlib.util
import os
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("reclaim", Path(__file__).with_name("space-reclaim.py"))
gc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gc)


class Reclaim(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        home = Path(tmp.name).resolve()
        self.repo = home / "repo"
        self.tree = home / "repo-wt" / "topic"
        gc.ROOTS = {self.tree.parent}
        gc.BAZEL = home / "bazel"
        gc.run("git", "init", "-q", "-b", "actions2", self.repo)
        (self.repo / ".gitignore").write_text("target/\n.env\nbazel-*\n")
        (self.repo / "Cargo.toml").touch()
        gc.git(self.repo, "add", ".")
        gc.git(self.repo, "-c", "user.name=Test", "-c", "user.email=test@example.org",
               "commit", "-qm", "base")
        self.ref = "refs/remotes/origin/actions2"
        gc.git(self.repo, "update-ref", self.ref, "HEAD")
        gc.git(self.repo, "symbolic-ref", "refs/remotes/origin/HEAD", self.ref)
        gc.git(self.repo, "worktree", "add", "-qb", "topic", self.tree)
        self.state = dict(gc.inventory(self.repo))[self.tree]

    def age(self, hours=7):
        stamp = time.time() - hours * 3600
        admin = Path(gc.git(self.tree, "rev-parse", "--absolute-git-dir").decode().strip())
        for p in (self.tree, *self.tree.rglob("*"), admin / "HEAD", admin / "logs/HEAD"):
            if p.exists():
                os.utime(p, (stamp, stamp), follow_symlinks=False)

    def test_merge_and_dry_run(self):
        self.assertEqual(gc.default_ref(self.repo, False), self.ref)
        self.assertFalse(gc.idle(self.tree, 2))
        self.age(73)
        self.assertTrue(gc.idle(self.tree, 72))
        def remove(apply):
            return gc.remove_worktree(self.repo, self.tree, self.state, "test", apply, True)

        with patch.object(gc, "queue_entries", return_value=[]):
            self.assertGreater(remove(False)[1], 0)
            self.assertTrue(self.tree.exists())
            with patch.object(gc, "busy", return_value=True):
                self.assertEqual(remove(True)[1], 0)
                self.assertTrue(self.tree.exists())
            with patch.object(gc, "bazel_busy", return_value=True):
                self.assertEqual(remove(True)[1], 0)
                self.assertTrue(self.tree.exists())
            self.assertGreater(remove(True)[1], 0)
        self.assertFalse(self.tree.exists())
        self.assertEqual(gc.git(self.repo, "rev-parse", "topic").decode().strip(), self.state[0])

    def test_queue_lifecycle_and_exact_head(self):
        row = dict(id="q", branch="topic", commit=self.state[0], worktree=str(self.tree),
                   state="cancelled", note="cancelled by its owner", ended=100, updated=100, releases="")
        def eligible(entry, daily=False):
            return gc.eligible(self.tree, self.state, [entry], [], False, 50, daily)

        # A cancelled entry waits for the next commit: never by event, by the daily pass after 3 days.
        fresh = dict(row, ended=time.time() - 2 * gc.DAY)
        self.assertIsNone(eligible(row))
        self.assertIsNone(eligible(fresh))
        self.assertIsNone(eligible(fresh, daily=True))
        self.assertEqual(eligible(row, daily=True), "Citrus q cancelled")
        self.assertIsNone(eligible(dict(row, note="replaced by newer head"), daily=True))
        self.assertIsNone(eligible(dict(row, commit="newer"), daily=True))
        self.assertEqual(eligible(dict(row, state="merged")), "Citrus q merged")
        self.assertTrue(gc.queued(self.tree, "topic", [dict(row, state="checking", commit="newer")]))
        self.assertTrue(gc.queued(self.tree, "topic", [dict(row, state="merged", releases="app")]))
        with patch.object(gc, "queue_entries", return_value=[dict(row, state="queued")]):
            self.assertEqual(gc.remove_worktree(self.repo, self.tree, self.state, "test", True, False)[1], 0)
            self.assertTrue(self.tree.exists())

    def test_closed_pr(self):
        pull = dict(sha=self.state[0], closed="2026-12-10T00:00:00Z")
        self.assertEqual(gc.eligible(self.tree, self.state, [], [pull], False, 1, False), "closed GitHub PR")
        self.assertIsNone(gc.eligible(self.tree, self.state, [], [pull, dict(pull, closed=None)], False, 1, False))
        self.assertIsNone(gc.eligible(self.tree, self.state, [], [dict(pull, sha="other")], False, 1, False))

    def test_locked_protected_and_dirty(self):
        for name in ("docs-main", "claude-rel-kycok"):
            self.assertFalse(gc.in_scope(self.tree.with_name(name)))
        for name in ("new", ".env", "Cargo.toml"):
            path = self.tree / name
            path.write_text("changed")
            self.assertFalse(gc.clean(self.tree))
            if name != "Cargo.toml":
                path.unlink()
        gc.git(self.repo, "worktree", "lock", self.tree)
        self.assertNotIn(self.tree, dict(gc.inventory(self.repo)))

    def test_real_cwd(self):
        here = Path.cwd()
        try:
            os.chdir(self.tree)
            self.assertTrue(gc.busy(self.tree))
        finally:
            os.chdir(here)

    def test_artifacts_only(self):
        target = self.tree / "target"
        target.mkdir()
        (target / "CACHEDIR.TAG").touch()
        (self.tree / "source").touch()
        self.age(4)
        gc.sweep_outputs(self.repo, self.tree, self.state, True)
        self.assertTrue(target.exists())
        self.age()
        gc.sweep_outputs(self.repo, self.tree, self.state, True)
        self.assertFalse(target.exists())
        self.assertTrue((self.tree / "source").is_file())

    def test_secrets_and_tracked_files(self):
        target = self.tree / "target"
        target.mkdir()
        (target / "CACHEDIR.TAG").touch()
        (target / ".env").touch()
        self.assertFalse(gc.safe_output(self.tree, target))
        (target / ".env").unlink()
        gc.git(self.tree, "add", "-f", "target/CACHEDIR.TAG")
        self.assertFalse(gc.safe_output(self.tree, target))

    def test_default_cleanup_keeps_bazel_output_bases(self):
        with patch.dict(os.environ, {"CITRUS_LANE": "space-reclaim"}):
            with patch.object(gc.os, "getpriority", return_value=15), patch.object(gc, "GUARDED", True):
                with patch.object(gc, "sweep"), patch.object(gc, "check_space"):
                    with patch.object(gc, "sweep_bazel") as bazel:
                        with patch("sys.argv", ["space-reclaim", "--apply"]):
                            gc.main()
                        bazel.assert_not_called()
                        with patch("sys.argv", ["space-reclaim", "--reclaim-bazel-orphans"]):
                            gc.main()
                        bazel.assert_called_once_with(False)

    def test_retired_slot_names(self):
        digest = "a" * 32
        self.assertTrue(gc.retired_slot_name(f".retired-{digest}-42", digest))
        self.assertTrue(gc.retired_slot_name(f"{digest}.retired-42", digest))
        self.assertFalse(gc.retired_slot_name(f"{digest}.retired-42.old", digest))
        self.assertFalse(gc.retired_slot_name(f"{'b' * 32}.retired-42", digest))

    def test_links_and_active_bazel_base(self):
        path = self.tree / "target"
        path.symlink_to(self.repo)
        self.assertFalse(gc.artifact(self.tree, path))
        base = gc.BAZEL / gc.hashlib.md5(os.fsencode(self.tree)).hexdigest()
        (base / "execroot").mkdir(parents=True)
        (base / "DO_NOT_BUILD_HERE").write_text(str(self.tree))
        (base / "lock").touch()
        os.utime(base, (1, 1))
        gc.orphan(base, True)
        self.assertTrue(base.exists())
        (base / "DO_NOT_BUILD_HERE").write_text(str(self.tree.with_name("missing")))
        gc.orphan(base, True)
        self.assertTrue(base.exists())


if __name__ == "__main__":
    unittest.main()
