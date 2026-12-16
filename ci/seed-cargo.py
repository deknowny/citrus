#!/usr/bin/env python3
"""Supply the Cargo.lock hRust revision to an offline borrowed slot."""
import hashlib
import os
from pathlib import Path
import subprocess


def seed_hrust(root, cargo):
    commit = "909baeaab2a40a988b1313cf2d38a6fdfaf3c52b"
    if commit not in (root / "Cargo.lock").read_text(encoding="utf-8"):
        return
    blob = "d34e6a652f3f0399d720d7fa764a7d226c59ee78"
    expected = "4af169f21d0fadad9b85d3b8388bdbf099a96c93ccd8c3082c43ddcdd2c1d5bf"
    database = cargo / "git" / "db" / "hrust-99ec3f89f559a0b5"
    git = ["git", "-C", str(database)]
    if not database.exists():
        database.mkdir(parents=True)
        subprocess.run([*git, "init", "--bare", "--quiet"], check=True)
    identity = f"{commit}^{{commit}}"
    if subprocess.run([*git, "cat-file", "-e", identity], stderr=subprocess.DEVNULL).returncode == 0:
        return

    pack = subprocess.check_output(["git", "-C", str(root), "cat-file", "blob", blob])
    if hashlib.sha256(pack).hexdigest() != expected:
        raise RuntimeError("borrowed hRust Git pack checksum mismatch")
    subprocess.run([*git, "index-pack", "--stdin"], input=pack, stdout=subprocess.DEVNULL, check=True)
    subprocess.run([*git, "cat-file", "-e", identity], check=True)
    with (database / "shallow").open("a", encoding="ascii") as shallow:
        shallow.write(commit + "\n")
    subprocess.run([*git, "update-ref", "refs/heads/citrus-offline", commit], check=True)


if __name__ == "__main__":
    seed_hrust(Path.cwd(), Path(os.environ["CARGO_HOME"]))
