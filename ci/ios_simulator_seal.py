"""Verify the ad-hoc seal of a simulator IPA after catalog comparison."""

import hashlib
from pathlib import Path, PurePosixPath
import plistlib
import posixpath
import stat
import struct
import subprocess
import tempfile
from zipfile import ZipFile


def executable_bytes(image):
    if len(image) < 32 or image[:4] != b"\xcf\xfa\xed\xfe":
        return None
    count, size = struct.unpack_from("<II", image, 16)
    if size > len(image) - 32 or count > size // 8:
        return None
    cursor, end = 32, 32 + size
    signature = None
    for _ in range(count):
        if cursor + 8 > end:
            return None
        command, length = struct.unpack_from("<II", image, cursor)
        if length < 8 or cursor + length > end:
            return None
        if command == 0x1D:
            if length != 16 or signature is not None:
                return None
            offset, length_of_signature = struct.unpack_from("<II", image, cursor + 8)
            if offset < end or length_of_signature == 0 or offset + length_of_signature != len(image):
                return None
            signature = offset
        cursor += length
    return image[:signature] if cursor == end and signature is not None else None


def other_resources(package, app, resource_seal):
    catalog = package.read(str(app / "Assets.car"))
    seal = plistlib.loads(package.read(str(resource_seal)))
    for table in ("files", "files2"):
        entries = seal.get(table, {})
        record = entries.get("Assets.car")
        if table == "files":
            if record != hashlib.sha1(catalog).digest():
                return None
            del entries["Assets.car"]
        else:
            if not isinstance(record, dict) or record.get("hash2") != hashlib.sha256(catalog).digest():
                return None
            if "hash" in record and record["hash"] != hashlib.sha1(catalog).digest():
                return None
            entries["Assets.car"] = {key: value for key, value in record.items() if key not in {"hash", "hash2"}}
    return seal


def verified_signature(ipa, app):
    with ZipFile(ipa) as package:
        links = set()
        paths = []
        for member in package.infolist():
            path = PurePosixPath(member.filename)
            if not path.parts or path.is_absolute() or ".." in path.parts:
                raise ValueError(f"{ipa.name}: unsafe package path")
            paths.append(path)
            if stat.S_ISLNK(member.external_attr >> 16):
                target = package.read(member).decode("utf-8")
                resolved = PurePosixPath(posixpath.normpath(str(path.parent / target)))
                if not target or resolved.is_absolute() or ".." in resolved.parts:
                    raise ValueError(f"{ipa.name}: symlink escapes the package")
                links.add(path)
        if any(parent in links for path in paths for parent in path.parents):
            raise ValueError(f"{ipa.name}: package has a member below a symlink")
    with tempfile.TemporaryDirectory(prefix="citrus-simulator-seal-") as directory:
        bundle = Path(directory) / app
        subprocess.run(["/usr/bin/ditto", "-x", "-k", ipa, directory], capture_output=True, check=True)
        subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", bundle],
                       capture_output=True, check=True)
        description = subprocess.run(["/usr/bin/codesign", "--display", "--verbose=4", bundle],
                                     capture_output=True, text=True, check=True).stderr.splitlines()
        if "Signature=adhoc" not in description:
            return None
        flags = next((line.split(" flags=", 1)[1].split(" ", 1)[0] for line in description
                      if line.startswith("CodeDirectory ") and " flags=" in line), None)
        data = subprocess.run(["/usr/bin/codesign", "--display", "--entitlements", "-", "--xml", bundle],
                              capture_output=True, check=True).stdout
        return (flags, plistlib.loads(data) if data else {}) if flags else None


def catalog_seal_matches(reference, candidate, differences):
    seals = [PurePosixPath(name) for name in differences if name.endswith("/_CodeSignature/CodeResources")]
    if len(differences) != 2 or len(seals) != 1:
        return False
    seal, = seals
    app = seal.parent.parent
    if len(app.parts) != 2 or app.parts[0] != "Payload" or app.suffix != ".app":
        return False
    with ZipFile(reference) as before, ZipFile(candidate) as after:
        info = plistlib.loads(before.read(str(app / "Info.plist")))
        image = str(app / info["CFBundleExecutable"])
        if set(differences) != {image, str(seal)}:
            return False
        if any(before.getinfo(name).external_attr != after.getinfo(name).external_attr for name in differences):
            return False
        original = executable_bytes(before.read(image))
        if original is None or original != executable_bytes(after.read(image)):
            return False
        resources = other_resources(before, app, seal)
        if resources is None or resources != other_resources(after, app, seal):
            return False
    signature = verified_signature(reference, app)
    return signature is not None and signature == verified_signature(candidate, app)
