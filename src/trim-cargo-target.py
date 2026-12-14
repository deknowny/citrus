"""Trim idle Cargo artifacts in the shared Docker volume."""
import os
from pathlib import Path
import re
import shutil
import stat
import sys


def inventory(path):
    entries = {}
    pending = [path]
    while pending:
        path = pending.pop()
        info = path.lstat()
        entries[path] = info
        if stat.S_ISDIR(info.st_mode):
            pending.extend(path.iterdir())
    return entries


def blocks(info):
    return info.st_blocks * 512


def usage(entries):
    return sum({(info.st_dev, info.st_ino): blocks(info) for info in entries.values()}.values())


def candidates(entries):
    # Discover native, cross-compiled and nested Cargo targets (including the
    # bootstrap target at the volume root). lstat keeps symlinked trees out.
    profiles = {
        path.parent for path, info in entries.items()
        if path.name in (".fingerprint", "deps", "incremental")
        and stat.S_ISDIR(info.st_mode)
    }
    groups = {}
    aliases = {}
    fingerprints = {}
    for path, info in entries.items():
        relative = []
        ancestor = path
        while ancestor not in profiles and ancestor != ancestor.parent:
            relative.append(ancestor.name)
            ancestor = ancestor.parent
        if ancestor not in profiles or not relative:
            continue
        category = relative[-1]
        if len(relative) == 1 and stat.S_ISREG(info.st_mode):
            if info.st_nlink > 1:
                aliases.setdefault((ancestor, info.st_dev, info.st_ino), []).append(path)
            continue
        if len(relative) < 2:
            continue
        child = relative[-2]
        root = ancestor / category / child
        if category == "incremental":
            key = (ancestor, category, child)
        else:
            if category == "build" and len(relative) >= 3 and re.fullmatch(r"[0-9a-f]{16}", relative[-3]):
                # Newer Cargo keeps each unit's output and fingerprint in
                # build/<package>/<hash>, including regular library builds.
                artifact = relative[-3]
                root /= artifact
                fingerprint = root / "fingerprint"
                if fingerprint in entries:
                    fingerprints.setdefault((ancestor, artifact), set()).add(fingerprint)
            else:
                hashes = re.findall(r"-([0-9a-f]{16})(?=[.-]|$)", child)
                if not hashes:
                    continue
                artifact = hashes[-1]
            if category == ".fingerprint":
                fingerprints.setdefault((ancestor, artifact), set()).add(root)
                continue
            if category not in ("deps", "build", "examples"):
                continue
            key = (ancestor, "artifact", artifact)
        groups.setdefault(key, []).append((path, info, root))

    ordered = []
    for (profile, category, key), files in groups.items():
        roots = {root for _, _, root in files}
        # Cargo can hard-link a hashed executable to its public filename.
        newest = -1
        for path, info, _ in files:
            if not stat.S_ISDIR(info.st_mode):
                newest = max(newest, info.st_atime_ns, info.st_mtime_ns)
            for alias in aliases.get((profile, info.st_dev, info.st_ino), ()):
                roots.add(alias)
                alias_info = entries[alias]
                newest = max(newest, alias_info.st_atime_ns, alias_info.st_mtime_ns)
        invalidated = fingerprints.get((profile, key), set()) if category == "artifact" else set()
        ordered.append((category != "incremental", newest, sorted(roots), sorted(invalidated)))
    return sorted(ordered)


def trim(root, cap, reclaim):
    entries = inventory(root)
    before = usage(entries)
    limit = min(cap, max(0, before - reclaim))
    if before <= limit:
        return before, before, limit

    ordered = candidates(entries)
    by_root = {}
    remaining_links = {}
    for path, info in entries.items():
        inode = (info.st_dev, info.st_ino)
        remaining_links[inode] = remaining_links.get(inode, 0) + 1
        by_root.setdefault(path.parent, []).append(path)

    def removed_bytes(path):
        info = entries.pop(path, None)
        if info is None:
            return 0
        inode = (info.st_dev, info.st_ino)
        remaining_links[inode] -= 1
        freed = blocks(info) if remaining_links[inode] == 0 else 0
        for child in by_root.pop(path, ()):
            freed += removed_bytes(child)
        return freed

    used = before
    for _, _, roots, invalidated in ordered:
        if used <= limit:
            break
        # Invalidate first so an interrupted sweep leaves Cargo able to rebuild.
        for path in invalidated + roots:
            info = entries.get(path)
            if info is None:
                continue
            if stat.S_ISDIR(info.st_mode):
                shutil.rmtree(path)
            else:
                path.unlink()
            used -= removed_bytes(path)
    return before, usage(inventory(root)), limit


if __name__ == "__main__":
    before, after, limit = trim(Path(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3]))
    print(before, after, limit)
