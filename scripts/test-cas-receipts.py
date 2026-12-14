import hashlib
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest

cas = runpy.run_path(str(Path(__file__).with_name("cas-actions.py")))


class SignedReceipts(unittest.TestCase):
    def test_signed_mac_receipt(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            directory = root / "export"
            results = directory / "results"
            results.mkdir(parents=True)
            path = results / ("a" * 64)
            path.write_bytes(b"fixture manifest")
            key = root / "mac"
            other = root / "other"
            for identity in (key, other):
                subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", identity],
                               check=True)
            pub, untrusted = (" ".join(p.with_suffix(".pub").read_text().split()[:2])
                              for p in (key, other))
            receipt = root / "receipt.json"
            signature = receipt.with_suffix(".json.sig")
            commit = "b" * 40
            cas["write_receipt"](receipt, directory, cas["MAC_PRINCIPAL"], commit, "c" * 32)
            subprocess.run(["ssh-keygen", "-Y", "sign", "-f", key, "-n", cas["RECEIPT_SCOPE"],
                            receipt], check=True, stderr=subprocess.PIPE)
            verify = cas["verify_mac"]
            claim = verify(receipt, signature, directory, commit, pub)
            self.assertEqual(claim["manifest_sha256"], hashlib.sha256(path.read_bytes()).hexdigest())
            with self.assertRaises(subprocess.CalledProcessError):
                verify(receipt, signature, directory, commit, untrusted)
            with self.assertRaises(ValueError):
                verify(receipt, signature, directory, "d" * 40, pub)
            path.write_bytes(b"changed")
            with self.assertRaises(ValueError):
                verify(receipt, signature, directory, commit, pub)
            receipt.write_bytes(receipt.read_bytes() + b"\n")
            with self.assertRaises(subprocess.CalledProcessError):
                verify(receipt, signature, directory, commit, pub)

    def test_receipt_requires_fresh_pass(self):
        with tempfile.TemporaryDirectory() as temp:
            receipt = Path(temp) / "receipt.json"
            for issued in (0, 4_000_000_000):
                receipt.write_text(f'{{"issued": {issued}, "result": "PASS"}}')
                with self.assertRaisesRegex(ValueError, "stale or future"):
                    cas["verify_claim"](receipt, Path(temp), "github-actions", "a" * 40, "1/1")


if __name__ == "__main__":
    unittest.main()
