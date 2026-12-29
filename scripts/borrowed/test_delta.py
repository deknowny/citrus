"""The difference of a snapshot, put together by the very lines of native.sh."""
import os
import random
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
import delta  # noqa: E402

NATIVE = (Path(__file__).parent / "native.sh").read_text()
UNPACK = re.search(r'^if \[ -f "\$input/base\.pack" \].*?^fi$', NATIVE, re.M | re.S)[0]
CHECK = 'echo "$head" >.git/shallow\ngit update-ref --no-deref HEAD "$head"\ngit read-tree -mu HEAD\ntest "$(git rev-parse HEAD)" = "$head"\n'
TREE = "git read-tree HEAD\ngit update-index --refresh >&2\n"


class Delta(unittest.TestCase):
    def setUp(self):
        self.assertIn(CHECK, NATIVE)
        self.assertIn(TREE, NATIVE)
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.repo = self.dir / "repo"
        subprocess.run(["git", "init", "-q", self.repo], check=True)
        noise = random.Random(247)
        (self.repo / "папка с пробелом").mkdir()
        self.write("video.bin", noise.randbytes(300_000))
        self.write("code.rs", "".join(f"line {noise.random()}\n" for _ in range(20_000)).encode())
        self.write("папка с пробелом/a.txt", b"one\n")
        self.base = self.commit()
        self.tool = self.blob(noise.randbytes(200_000))
        self.write("code.rs", (self.repo / "code.rs").read_bytes() + b"fn added() {}\n")
        self.write("папка с пробелом/b.txt", b"two\n")
        (self.repo / "папка с пробелом/a.txt").unlink()
        self.head = self.commit()

    def write(self, name, data):
        (self.repo / name).write_bytes(data)

    def blob(self, data):
        return delta.git(self.repo, "hash-object", "-w", "--stdin", input=data).decode().strip()

    def commit(self):
        delta.git(self.repo, "add", "-A")
        delta.git(self.repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false", "commit", "-qm", "x")
        return delta.git(self.repo, "rev-parse", "HEAD").decode().strip()

    def unpack(self, tree, base=None, between=""):
        with tempfile.TemporaryDirectory(dir=self.dir) as where:
            given, work = Path(where, "input"), Path(where, "tree")
            given.mkdir()
            work.mkdir()
            (given / "tree.pack").write_bytes(tree)
            if base is not None:
                (given / "base.pack").write_bytes(base)
            script = f"set -euo pipefail\ngit init -q\n{UNPACK}\n{CHECK}{between}\n{TREE}git cat-file blob {self.tool} >../tool\n"
            done = subprocess.run(["/bin/bash", "-c", script], cwd=work, capture_output=True, text=True,
                                  env={"PATH": os.environ["PATH"], "HOME": where, "input": str(given), "head": self.head})
            files = {str(p.relative_to(work)): p.read_bytes() for p in work.rglob("*") if p.is_file() and ".git" not in p.parts}
            return done, files

    def expected(self):
        return {str(p.relative_to(self.repo)): p.read_bytes() for p in self.repo.rglob("*") if p.is_file() and ".git" not in p.parts}

    def test_base_and_difference_are_the_whole_snapshot(self):
        base = delta.whole(self.repo, self.base, [self.tool])
        small = delta.difference(self.repo, self.head, self.base, [self.tool], [self.tool])
        done, files = self.unpack(small, base)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(files, self.expected())
        self.assertLess(len(small), 2_000)
        self.assertGreater(len(base), 500_000)

    def test_extra_object_the_base_lacks_travels_with_the_difference(self):
        done, _ = self.unpack(delta.difference(self.repo, self.head, self.base, [self.tool]), delta.whole(self.repo, self.base))
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_whole_snapshot_still_goes_alone(self):
        done, files = self.unpack(delta.whole(self.repo, self.head, [self.tool]))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(files, self.expected())

    def test_difference_without_or_with_another_base_never_passes_for_a_snapshot(self):
        small = delta.difference(self.repo, self.head, self.base, [self.tool])
        self.assertNotEqual(self.unpack(small)[0].returncode, 0)
        other = delta.pack(self.repo, [self.tool])
        self.assertNotEqual(self.unpack(small, other)[0].returncode, 0)

    def test_damaged_or_cut_pack_is_refused(self):
        base = delta.whole(self.repo, self.base, [self.tool])
        small = delta.difference(self.repo, self.head, self.base, [self.tool], [self.tool])
        self.assertEqual(self.unpack(small, base)[0].returncode, 0)
        for name, tree, shared in (("tree", small, base), ("base", small, base)):
            for cut in (True, False):
                bad = bytearray(tree if name == "tree" else shared)
                if cut:
                    del bad[len(bad) // 2:]
                else:
                    bad[len(bad) // 2] ^= 1
                done, _ = self.unpack(bytes(bad), base) if name == "tree" else self.unpack(small, bytes(bad))
                self.assertNotEqual(done.returncode, 0, (name, cut))

    def test_snapshot_without_one_of_its_files_is_refused(self):
        blob = delta.git(self.repo, "rev-parse", f"{self.head}:video.bin").decode().strip()
        objects = delta.listed(self.repo, self.head)
        del objects[blob]
        self.assertNotEqual(self.unpack(delta.pack(self.repo, [f"{o} {p}" for o, p in objects.items()]))[0].returncode, 0)

    def test_checkout_that_is_not_the_tree_is_refused(self):
        whole = delta.whole(self.repo, self.head, [self.tool])
        self.assertEqual(self.unpack(whole)[0].returncode, 0)
        for harm in ("printf x | dd of=video.bin bs=1 seek=1000 conv=notrunc 2>/dev/null", "rm code.rs", "chmod +x code.rs"):
            done, _ = self.unpack(whole, between=harm)
            self.assertNotEqual(done.returncode, 0, harm)

    def test_submodules_and_links_pass_the_check(self):
        (self.repo / "link").symlink_to("code.rs")
        (self.repo / "forks/ios").mkdir(parents=True)
        delta.git(self.repo, "update-index", "--add", "--cacheinfo", f"160000,{self.base},forks/ios")
        self.head = self.commit()
        self.assertIn(b"160000 commit", delta.git(self.repo, "ls-tree", "-r", self.head))
        done, _ = self.unpack(delta.difference(self.repo, self.head, self.base, [self.tool]), delta.whole(self.repo, self.base))
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_shared_snapshot_refuses_a_tag(self):
        delta.git(self.repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid", "tag", "-am", "x", "one-job")
        tag = delta.git(self.repo, "rev-parse", "one-job").decode().strip()
        with self.assertRaises(ValueError):
            delta.whole(self.repo, self.base, [tag])


if __name__ == "__main__":
    unittest.main()
