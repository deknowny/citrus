from collections import Counter
import hashlib
import json
from pathlib import PurePosixPath
import plistlib
import sys
import zipfile


def kind(path):
    if path.endswith(".metallib"):
        return "metallib"
    if path.endswith(".car"):
        return "asset catalog"
    if path.endswith(".plist"):
        return "plist"
    suffix = PurePosixPath(path).suffix
    return suffix or "no extension"


def digest(data):
    return hashlib.sha256(data).hexdigest()


with zipfile.ZipFile(sys.argv[1]) as before, zipfile.ZipFile(sys.argv[2]) as after:
    pairs = sorted(set(before.namelist()) & set(after.namelist()))
    changes = {}
    for path in pairs:
        left, right = before.getinfo(path), after.getinfo(path)
        if left.CRC == right.CRC and left.file_size == right.file_size and left.external_attr == right.external_attr:
            continue
        old, new = before.read(path), after.read(path)
        values = {
            "size": (len(old), len(new)),
            "modes": [oct(entry.external_attr >> 16) for entry in (left, right)],
            "sha256_equal": digest(old) == digest(new),
        }
        if path.endswith(".plist"):
            try:
                first, second = plistlib.loads(old), plistlib.loads(new)
                values["plist_keys_changed"] = sorted(name for name in first.keys() | second.keys()
                                                      if first.get(name) != second.get(name))
            except (plistlib.InvalidFileException, AttributeError):
                pass
        changes[path] = values
    mode_only = Counter(kind(path) for path, values in changes.items() if values["sha256_equal"])
    payload = Counter(kind(path) for path, values in changes.items() if not values["sha256_equal"])
    result = {
        "mode_only": dict(mode_only),
        "payload_also_differs": dict(payload),
        "missing": sorted(set(before.namelist()) - set(after.namelist())),
        "added": sorted(set(after.namelist()) - set(before.namelist())),
        "differences": changes,
    }
print(json.dumps(result, indent=2))
