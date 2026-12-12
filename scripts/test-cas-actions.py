import hashlib
import io
from pathlib import Path
import runpy
import tempfile
import unittest
import zipfile

cas = runpy.run_path(str(Path(__file__).with_name("cas-actions.py")))


class Trust(unittest.TestCase):
    def test_only_main_ci(self):
        repo = {"full_name": "deknowny/citrus"}
        run = dict(repository=repo, head_repository=repo, event="push", head_branch="main",
                   path=".github/workflows/ci.yml", conclusion="success")
        self.assertTrue(cas["trusted"](run))
        for change in (dict(event="pull_request"), dict(head_branch="other"),
                       dict(head_repository={"full_name": "fork/citrus"}),
                       dict(path="other.yml"), dict(conclusion="failure")):
            self.assertFalse(cas["trusted"]({**run, **change}))

    def test_corrupt_archive_and_escaping_paths(self):
        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w") as archive:
            archive.writestr("../outside", b"data")
        data = buf.getvalue()
        with tempfile.TemporaryDirectory() as temp:
            for digest in ("wrong", hashlib.sha256(data).hexdigest()):
                with self.assertRaises(ValueError):
                    cas["unpack"](data, digest, Path(temp) / "export")
            self.assertFalse((Path(temp) / "outside").exists())


if __name__ == "__main__":
    unittest.main()
