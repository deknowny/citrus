"""Least-recently-used ceilings for Mac Home's Cargo build caches (16.12).

Cargo target directories under ~/.cache/citrus and the merge-queue checkouts grew
without bound (rust-release-oci 16 GiB, three agent slots 22 GiB, queue target
17 GiB) and pushed the disk under the heavy lane's floor. Each directory listed in
CAPS stays under its ceiling:

* incremental sessions go first (pool checks build each commit once),
* then whole compilation units, least recently used first: every file of one
  `<crate>-<16 hex>` unit in deps/, .fingerprint/ and build/ together, so Cargo
  sees the unit as never built and rebuilds it on demand.

A directory is touched only while this process holds every Cargo build lock in it
(`<profile>/.cargo-lock`) and, for an agent slot, the slot's own lock: a running
build is skipped, and a build that starts meanwhile waits for the trim. Anything
that is not a Cargo target is reported, never removed.

Run: citrus lane run space-reclaim --priority owner-build -- nice -n 15 python3 -I cache-caps.py [--apply]
"""
import argparse
import contextlib
import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import time

HOME = Path.home()
GIB = 1024**3
CACHE = HOME / ".cache/citrus"
# (glob under HOME, ceiling in GiB). Slots: per slot; the agent runs up to three.
CAPS = (
    (".cache/citrus/agent/slots/*/*/cache/cargo-target", 6),
    (".cache/citrus/rust-release-oci", 10),
    (".cache/citrus/mthell-target", 3),
    (".cache/citrus/android-cargo-target", 3),
    (".cache/citrus/oci-prototype-target", 1),
    ("Code/*.citrus-queue/queue/target", 8),
)
UNIT = re.compile(r"^(?:lib)?[A-Za-z0-9_+.-]+?-([0-9a-f]{16})(?:[.-].*)?$")
PROFILE_PARTS = ("deps", ".fingerprint", "build", "incremental")


def log(action, **info):
    print(json.dumps(dict(time=time.time(), action=action, **info), default=str), flush=True)


def walk_size(path):
    total = 0
    for root, dirs, files in os.walk(path, followlinks=False):
        for name in files + dirs:
            with contextlib.suppress(OSError):
                total += os.lstat(os.path.join(root, name)).st_blocks * 512
    return total


def last_use(path):
    """Newest access or modification of any file under path (path itself if a file)."""
    newest = 0.0
    entries = [path] if not path.is_dir() or path.is_symlink() else []
    if not entries:
        for root, _, files in os.walk(path, followlinks=False):
            entries.extend(Path(root) / name for name in files)
    for entry in entries:
        with contextlib.suppress(OSError):
            st = entry.lstat()
            newest = max(newest, st.st_atime, st.st_mtime)
    return newest


def profiles(target):
    """<target>/<profile> and <target>/<triple>/<profile> directories Cargo built."""
    found = []
    for first in sorted(target.iterdir()) if target.is_dir() else []:
        if first.is_symlink() or not first.is_dir():
            continue
        if any((first / part).is_dir() for part in PROFILE_PARTS):
            found.append(first)
            continue
        for second in sorted(first.iterdir()):
            if (not second.is_symlink() and second.is_dir()
                    and any((second / part).is_dir() for part in PROFILE_PARTS)):
                found.append(second)
    return found


def try_lock(path, create):
    try:
        fd = os.open(path, os.O_RDWR | (os.O_CREAT if create else 0), 0o644)
    except OSError:
        return None
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        os.close(fd)
        return None
    return fd


@contextlib.contextmanager
def held(target):
    """Every lock that guards target, or None when one of them is taken."""
    fds = []
    try:
        locks = []
        slot = target.parent.parent
        if slot.parent.parent.name == "slots" and slot.name.isdigit():
            locks.append((slot.parent / f"{slot.name}.lock", True))
        locks += [(profile / ".cargo-lock", False) for profile in profiles(target)
                  if (profile / ".cargo-lock").exists()]
        for path, create in locks:
            fd = try_lock(path, create)
            if fd is None:
                yield None
                return
            fds.append(fd)
        yield fds
    finally:
        for fd in fds:
            os.close(fd)


def units(profile):
    """Unit hash -> paths of that unit in deps/, .fingerprint/ and build/."""
    groups = {}
    for part in ("deps", ".fingerprint", "build"):
        directory = profile / part
        if not directory.is_dir() or directory.is_symlink():
            continue
        for entry in directory.iterdir():
            match = UNIT.match(entry.name)
            if match:
                groups.setdefault((profile, match[1]), []).append(entry)
    return groups


def remove(path):
    if path.is_dir() and not path.is_symlink():
        shutil.rmtree(path, ignore_errors=True)
    else:
        with contextlib.suppress(FileNotFoundError):
            path.unlink()


def cap(target, ceiling, apply):
    used = walk_size(target)
    if used <= ceiling:
        log("within", path=target, bytes=used, cap=ceiling)
        return 0
    with held(target) as locks:
        if locks is None:
            log("busy", path=target, bytes=used, cap=ceiling)
            return 0
        before = used
        for profile in profiles(target):
            incremental = profile / "incremental"
            if used > ceiling and incremental.is_dir() and not incremental.is_symlink():
                freed = walk_size(incremental)
                if apply:
                    remove(incremental)
                used -= freed
        if used > ceiling:
            groups = {}
            for profile in profiles(target):
                groups.update(units(profile))
            ranked = sorted(groups.items(), key=lambda item: max(last_use(p) for p in item[1]))
            for _, paths in ranked:
                if used <= ceiling:
                    break
                freed = sum(walk_size(p) if p.is_dir() else p.lstat().st_blocks * 512 for p in paths)
                if apply:
                    for path in paths:
                        remove(path)
                used -= freed
        log("trimmed" if apply else "candidate", path=target, before=before, after=max(used, 0), cap=ceiling)
        return before - used


def report_other():
    known = {".cache/citrus/" + p.split("/")[2] for p, _ in CAPS if p.startswith(".cache/citrus/")}
    for entry in sorted(CACHE.iterdir()) if CACHE.is_dir() else []:
        rel = str(entry.relative_to(HOME))
        if entry.is_dir() and not entry.is_symlink() and rel not in known:
            log("uncapped", path=entry, bytes=walk_size(entry))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--report", action="store_true", help="also list uncapped ~/.cache/citrus entries")
    args = parser.parse_args()
    if args.apply and (os.environ.get("CITRUS_LANE") != "space-reclaim"
                       or os.getpriority(os.PRIO_PROCESS, 0) < 10):
        parser.error("use citrus lane run space-reclaim --priority owner-build -- nice -n 15 python3 -I ...")
    freed = 0
    for pattern, gib in CAPS:
        for target in sorted(HOME.glob(pattern)):
            if target.is_dir() and not target.is_symlink():
                try:
                    freed += cap(target, gib * GIB, args.apply)
                except OSError as error:
                    log("skip", path=target, reason=str(error))
    if args.report:
        report_other()
    log("done", freed=freed, free=shutil.disk_usage(HOME).free)


if __name__ == "__main__":
    main()
