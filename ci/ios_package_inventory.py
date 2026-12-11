"""Inspect iOS app extensions inside rules_apple ZIP and IPA outputs."""

from pathlib import PurePosixPath
import plistlib
from zipfile import ZipFile


def extensions(archive):
    with ZipFile(archive) as package:
        records = {}
        names = set(package.namelist())
        for name in sorted(names):
            path = PurePosixPath(name)
            if path.name != "Info.plist" or path.parent.suffix != ".appex":
                continue
            info = plistlib.loads(package.read(name))
            executable = info.get("CFBundleExecutable", "")
            if (
                not executable or PurePosixPath(executable).name != executable
                or str(path.parent / executable) not in names
            ):
                raise ValueError(f"{archive.name}: missing declared extension executable in {path.parent}")
            point = info.get("NSExtension", {}).get("NSExtensionPointIdentifier")
            if not point:
                raise ValueError(f"{archive.name}: missing extension point in {path.parent}")
            records[str(path.parent)] = {
                "bundle_id": info["CFBundleIdentifier"],
                "executable": executable,
                "minimum_os": info.get("MinimumOSVersion"),
                "extension_point": point,
            }
    return records


def application(archive):
    with ZipFile(archive) as package:
        names = set(package.namelist())
        manifests = [
            path for name in sorted(names) if (path := PurePosixPath(name)).name == "Info.plist"
            and len(path.parts) == 3 and path.parts[0] == "Payload" and path.parent.suffix == ".app"
        ]
        if len(manifests) != 1:
            raise ValueError(f"{archive.name}: expected a single application under Payload")
        manifest, = manifests
        info = plistlib.loads(package.read(str(manifest)))
        executable = info.get("CFBundleExecutable", "")
        if not executable or PurePosixPath(executable).name != executable or str(manifest.parent / executable) not in names:
            raise ValueError(f"{archive.name}: missing its declared app executable")
    children = extensions(archive)
    if any(PurePosixPath(path).parent != manifest.parent / "PlugIns" for path in children):
        raise ValueError(f"{archive.name}: extensions must be beneath the app's PlugIns directory")
    return {
        "bundle_id": info["CFBundleIdentifier"],
        "build": info["CFBundleVersion"],
        "executable": executable,
        "extensions": children,
    }
