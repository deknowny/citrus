"""Regression tests for the Docker Cargo cache sweep."""
import os
from pathlib import Path
import runpy
import tempfile
import unittest

module = runpy.run_path(Path(__file__).resolve().parents[1] / "src/trim-cargo-target.py")
trim = module["trim"]
inventory = module["inventory"]
usage = module["usage"]
GIB = 1 << 30


class SweepTest(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def file(self, name, used=300, written=100):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(b"x" * (1 << 20))
        os.utime(path, (used, written))
        return path

    def test_caps_the_whole_volume_and_keeps_recent_dependency_groups(self):
        old = self.file("checks/a/cargo-target/debug/deps/libold-1111111111111111.rlib", 100)
        fresh = self.file("checks/a/cargo-target/debug/deps/libnew-2222222222222222.rlib")
        other = self.file("checks/b/cargo-target/arm64/ci/deps/libother-3333333333333333.rlib")
        incremental = self.file("fast/incremental/bootstrap/s-old/file", 400)
        fingerprint = self.file("checks/a/cargo-target/debug/.fingerprint/old-1111111111111111/lib-old")
        alias = old.parent.parent / "libold.rlib"
        alias.hardlink_to(old)
        protected = self.file("unrelated/data")

        before, after, cap = trim(self.root, 4 << 20, 0)
        self.assertGreater(before, cap)
        self.assertLessEqual(after, cap)
        for path in (old, incremental, fingerprint, alias):
            self.assertFalse(path.exists(), path)
        for path in (fresh, other, protected):
            self.assertTrue(path.is_file(), path)

    def test_sweeps_old_cargo_build_units_individually(self):
        old = self.file("checks/a/cargo-target/debug/build/crate/1111111111111111/out/lib.rlib", 100)
        fresh = self.file("checks/a/cargo-target/debug/build/crate/2222222222222222/out/lib.rlib")
        fingerprint = self.file("checks/a/cargo-target/debug/build/crate/1111111111111111/fingerprint/lib-crate", 100)
        alias = old.parents[4] / "libcrate.rlib"
        alias.hardlink_to(old)
        self.file("checks/a/cargo-target/debug/deps/.keep")

        # Include the directory blocks left after deleting the old unit. On
        # ext4 directories allocate space, unlike the usual APFS fixture.
        removed = old.parents[1]
        kept = {path: info for path, info in inventory(self.root).items()
                if path != alias and path != removed and removed not in path.parents}
        before, after, cap = trim(self.root, usage(kept), 0)
        self.assertGreater(before, cap)
        self.assertLessEqual(after, cap)
        self.assertFalse(old.exists())
        self.assertFalse(fingerprint.exists())
        self.assertFalse(alias.exists())
        self.assertTrue(fresh.is_file())

    def test_pressure_can_reclaim_below_the_normal_cap_and_skips_symlinks(self):
        old = self.file("checks/a/cargo-target/nested/debug/deps/libold-1111111111111111.rlib", 100)
        fresh = self.file("checks/b/cargo-target/debug/deps/libnew-2222222222222222.rlib")
        outside = tempfile.TemporaryDirectory()
        self.addCleanup(outside.cleanup)
        external = Path(outside.name) / "debug" / "incremental" / "keep"
        external.parent.mkdir(parents=True)
        external.write_text("external")
        (self.root / "linked").symlink_to(outside.name, target_is_directory=True)

        before, after, _ = trim(self.root, 12 * GIB, 0)
        self.assertEqual(before, after)
        before, after, _ = trim(self.root, 12 * GIB, 1 << 20)
        self.assertGreaterEqual(before - after, 1 << 20)
        self.assertFalse(old.exists())
        self.assertTrue(fresh.is_file())
        self.assertEqual(external.read_text(), "external")


if __name__ == "__main__":
    unittest.main()
