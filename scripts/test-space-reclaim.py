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
        self.age(3)
        self.assertTrue(gc.idle(self.tree, 2))
        self.assertFalse(gc.idle(self.tree, 6))
        gc.sweep_tree(self.repo, self.tree, self.state, self.ref, False)
        self.assertTrue(self.tree.exists())
        with patch.object(gc, "busy", return_value=True):
            gc.sweep_tree(self.repo, self.tree, self.state, self.ref, True)
            self.assertTrue(self.tree.exists())
        gc.sweep_tree(self.repo, self.tree, self.state, self.ref, True)
        self.assertFalse(self.tree.exists())
        self.assertTrue(gc.git(self.repo, "rev-parse", "topic"))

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
        gc.sweep_tree(self.repo, self.tree, self.state, None, True)
        self.assertTrue(target.exists())
        self.age()
        gc.sweep_tree(self.repo, self.tree, self.state, None, True)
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
            with patch.object(gc.os, "getpriority", return_value=15):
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
