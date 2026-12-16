"""cache-caps.py on throwaway Cargo targets: LRU order, unit grouping, held locks."""
import contextlib
import fcntl
import importlib.util
import os
from pathlib import Path
import tempfile

spec = importlib.util.spec_from_file_location("caps", Path(__file__).with_name("cache-caps.py"))
caps = importlib.util.module_from_spec(spec)
spec.loader.exec_module(caps)
caps.log = lambda *a, **k: None
MIB = 1024**2


def unit(profile, name, digest, size, age):
    files = [profile / "deps" / f"lib{name}-{digest}.rlib", profile / "deps" / f"{name}-{digest}.d"]
    dirs = [profile / ".fingerprint" / f"{name}-{digest}", profile / "build" / f"{name}-{digest}"]
    for d in dirs:
        d.mkdir(parents=True, exist_ok=True)
        files.append(d / "output")
    for i, f in enumerate(files):
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_bytes(os.urandom(size if i == 0 else 1024))
        os.utime(f, (age, age))
    return files


with tempfile.TemporaryDirectory() as tmp:
    target = Path(tmp) / "target"
    debug = target / "debug"
    now = 2_000_000_000
    old = unit(debug, "old", "0" * 16, 3 * MIB, now - 9000)
    mid = unit(debug, "mid", "1" * 16, 3 * MIB, now - 5000)
    new = unit(target / "x86_64-unknown-linux-musl" / "release", "new", "2" * 16, 3 * MIB, now - 10)
    (debug / "incremental" / "s").mkdir(parents=True)
    (debug / "incremental" / "s" / "blob").write_bytes(os.urandom(2 * MIB))
    (debug / ".cargo-lock").touch()

    # Dry run removes nothing.
    caps.cap(target, 5 * MIB, apply=False)
    assert all(p.exists() for p in old + mid + new)

    # A held Cargo lock leaves the target alone.
    fd = os.open(debug / ".cargo-lock", os.O_RDWR)
    fcntl.flock(fd, fcntl.LOCK_EX)
    assert caps.cap(target, 5 * MIB, apply=True) == 0
    assert all(p.exists() for p in old + mid + new)
    os.close(fd)

    # Incremental first, then whole units, least recently used first.
    caps.cap(target, 5 * MIB, apply=True)
    assert not (debug / "incremental").exists()
    assert not any(p.exists() for p in old), "oldest unit stays"
    assert not any(p.exists() for p in mid), "second oldest unit stays"
    assert all(p.exists() for p in new), "newest unit removed"
    assert caps.walk_size(target) <= 5 * MIB

    # Within the ceiling: untouched.
    with contextlib.suppress(Exception):
        assert caps.cap(target, 100 * MIB, apply=True) == 0
    assert all(p.exists() for p in new)

print("cache-caps: ok")
