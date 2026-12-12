#!/usr/bin/env python3
"""Compare iOS bundles, signatures and debug symbol coverage before cutover."""

import argparse
from contextlib import ExitStack
import hashlib
import json
from pathlib import Path, PurePosixPath
import plistlib
import posixpath
import re
import stat
import subprocess
import tempfile
import zipfile

from ios_catalog import catalog_digest


MACHO_MAGIC = {
    b"\xfe\xed\xfa\xce", b"\xce\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe", b"\xbe\xba\xfe\xca", b"\xca\xfe\xba\xbf", b"\xbf\xba\xfe\xca",
}
LOAD_COMMANDS = {
    "LC_BUILD_VERSION", "LC_VERSION_MIN_IPHONEOS", "LC_ID_DYLIB", "LC_LOAD_DYLIB",
    "LC_LOAD_WEAK_DYLIB", "LC_REEXPORT_DYLIB", "LC_LOAD_UPWARD_DYLIB", "LC_RPATH",
}
UUID = re.compile(r"^UUID: ([0-9A-Fa-f-]+) \(([^)]+)\)", re.MULTILINE)


def run(*command):
    result = subprocess.run(command, capture_output=True, check=True)
    return result.stdout


def unpack(archive, directory):
    # ditto preserves framework symlinks and Unix file mode bits.
    with zipfile.ZipFile(archive) as source:
        entries = set()
        links = set()
        for member in source.infolist():
            path = PurePosixPath(member.filename)
            if path.is_absolute() or ".." in path.parts or path in entries or not path.parts:
                raise ValueError(f"{archive.name}: invalid ZIP entry {member.filename!r}")
            entries.add(path)
            if stat.S_ISLNK(member.external_attr >> 16):
                value = source.read(member).decode("utf-8")
                destination = PurePosixPath(posixpath.normpath(str(path.parent / value)))
                if not value or destination.is_absolute() or ".." in destination.parts:
                    raise ValueError(f"{archive.name}: symlink escapes the archive at {path}")
                links.add(path)
        if any(any(parent in links for parent in path.parents) for path in entries):
            raise ValueError(f"{archive.name}: contains an entry below a symlink")
    run("/usr/bin/ditto", "-x", "-k", archive, directory)


def archive_root(path, stack):
    if path.is_dir():
        return path
    root = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="citrus-ios-artifact-")))
    unpack(path, root)
    return root


def parse_load_commands(text):
    result = []
    current = None
    for line in text.splitlines():
        key, *rest = line.strip().split(maxsplit=1) or [""]
        value = rest[0] if rest else ""
        if line.startswith("Load command"):
            current = None
        if key == "cmd" and value in LOAD_COMMANDS:
            current = {"command": value}
            result.append(current)
        if current is None:
            continue
        if key in {"name", "path"}:
            current[key] = value.rsplit(" (offset ", 1)[0]
        if key in {"platform", "minos", "sdk", "version", "current", "compatibility"}:
            current[key] = value
    return result


def macho(path):
    archs = run("/usr/bin/xcrun", "lipo", "-archs", path).decode().split()
    if not archs:
        raise ValueError(f"no Mach-O architecture for {path.name}")
    return {
        arch: {
            "load_commands": parse_load_commands(
                run("/usr/bin/xcrun", "otool", "-arch", arch, "-l", path).decode()
            ),
            "defined_symbols": sorted(run("/usr/bin/nm", "-arch", arch, "-g", "-j", "-U", path).decode().splitlines()),
            "text_sha256": text_digest(path, arch),
        }
        for arch in sorted(archs)
    }


def text_digest(path, arch):
    # otool's headerless section dump contains virtual addresses and data.
    # Code signature and UUID changes do not modify these instructions.
    command = ["/usr/bin/xcrun", "otool", "-arch", arch, "-X", "-s", "__TEXT", "__text", path]
    with subprocess.Popen(command, stdout=subprocess.PIPE) as process:
        digest = hashlib.file_digest(process.stdout, "sha256").hexdigest()
        if process.wait():
            raise subprocess.CalledProcessError(process.returncode, command)
    return digest


def digest(path):
    if path.suffix == ".car":
        return catalog_digest(path)
    if path.suffix == ".plist":
        with path.open("rb") as stream:
            value = plistlib.load(stream)
        data = plistlib.dumps(value, fmt=plistlib.FMT_BINARY, sort_keys=True)
        return hashlib.sha256(data).hexdigest()
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def uuids(path):
    return {f"{arch}:{uuid.upper()}" for uuid, arch in UUID.findall(
        run("/usr/bin/xcrun", "dwarfdump", "--uuid", path).decode()
    )}


def debug_symbols(directory, stack):
    if not directory:
        return None, {}
    root = archive_root(directory, stack)
    bundles = [root] if root.suffix == ".dSYM" else sorted(root.rglob("*.dSYM"))
    if not bundles or len({bundle.name for bundle in bundles}) != len(bundles):
        raise ValueError("expected uniquely named dSYM bundles")
    identifiers, artifacts = set(), {}
    for bundle in bundles:
        dwarf = bundle / "Contents/Resources/DWARF"
        binaries = [path for path in dwarf.iterdir() if path.is_file() and not path.is_symlink()]
        if not binaries or not (bundle / "Contents/Info.plist").is_file():
            raise ValueError(f"{bundle.name}: incomplete dSYM bundle")
        for binary in binaries:
            binary_identifiers = uuids(binary)
            if not binary_identifiers:
                raise ValueError(f"{bundle.name}/{binary.name}: missing dSYM UUID")
            identifiers.update(binary_identifiers)
        for path in sorted(bundle.rglob("*")):
            name = (Path(bundle.name) / path.relative_to(bundle)).as_posix()
            if path.is_symlink():
                artifacts[name] = {"symlink": path.readlink().as_posix()}
            elif path.is_file():
                with path.open("rb") as stream:
                    artifacts[name] = {"sha256": hashlib.file_digest(stream, "sha256").hexdigest()}
    return identifiers, artifacts


def describe(root, symbols, signed):
    app_directory = root.name.endswith(".app")
    if app_directory:
        apps = [root]
        paths = [root, *root.rglob("*")]
        root = root.parent
    else:
        apps = sorted(root.glob("Payload/*.app"))
        paths = root.rglob("*")
    if len(apps) != 1:
        raise ValueError("expected one main iOS application")
    app = apps[0]

    def archive_name(path):
        relative = path.relative_to(root)
        return str(Path("Payload") / relative if app_directory else relative)

    bundles = [app, *sorted(app.rglob("*.appex"))]
    executables = {}
    for bundle in bundles:
        with (bundle / "Info.plist").open("rb") as stream:
            name = plistlib.load(stream)["CFBundleExecutable"]
        if PurePosixPath(name).name != name or name in (".", ".."):
            raise ValueError(f"invalid executable name in {bundle.name}")
        executables[archive_name(bundle)] = bundle / name

    files, binaries, signatures = {}, {}, {}
    binary_uuids = {}
    for path in sorted(paths):
        relative = path.relative_to(root)
        name = archive_name(path)
        if "_CodeSignature" in relative.parts or path.name == "embedded.mobileprovision":
            continue
        if path.is_symlink():
            files[name] = {"symlink": path.readlink().as_posix()}
        elif path.is_file():
            with path.open("rb") as stream:
                magic = stream.read(4)
            executable_mode = path.stat().st_mode & 0o111
            if magic in MACHO_MAGIC:
                binaries[name] = {"architectures": macho(path), "execute_bits": executable_mode}
                if symbols is not None:
                    binary_uuids[name] = uuids(path)
            else:
                files[name] = {"sha256": digest(path), "execute_bits": executable_mode}
        else:
            files[name] = {"directory": True}

    for name, executable in executables.items():
        if archive_name(executable) not in binaries:
            raise ValueError(f"{name}: declared executable is not Mach-O")
        if symbols is not None:
            executable_uuids = binary_uuids[archive_name(executable)]
            if not executable_uuids or not executable_uuids <= symbols:
                raise ValueError(f"{name}: no matching dSYM for every executable architecture")
        if signed:
            bundle = executable.parent
            run("/usr/bin/codesign", "--verify", "--deep", "--strict", bundle)
            signed_entitlements = run("/usr/bin/codesign", "-d", "--entitlements", "-", "--xml", bundle)
            value = plistlib.loads(signed_entitlements) if signed_entitlements else {}
            signatures[name] = {"entitlements": value}
            profile = bundle / "embedded.mobileprovision"
            if profile.is_file():
                profile = plistlib.loads(run("/usr/bin/security", "cms", "-D", "-i", profile))
                signatures[name]["profile"] = {
                    key: profile[key]
                    for key in ("TeamIdentifier", "ApplicationIdentifierPrefix", "Entitlements",
                                "ProvisionsAllDevices", "ProvisionedDevices")
                    if key in profile
                }

    coverage = {}
    if symbols is not None:
        unmatched = symbols - set().union(*binary_uuids.values())
        if unmatched:
            raise ValueError(f"{len(unmatched)} dSYM architecture UUIDs have no corresponding Mach-O binary")
        coverage = {
            name: sorted(value.partition(":")[0] for value in matches & symbols)
            for name, matches in binary_uuids.items()
        }
    return {"files": files, "mach_o": binaries, "signatures": signatures, "debug_symbol_coverage": coverage}


def compare(first, second):
    return {
        category: {
            "missing": sorted(first[category].keys() - second[category].keys()),
            "added": sorted(second[category].keys() - first[category].keys()),
            "different": sorted(
                name for name in first[category].keys() & second[category].keys()
                if first[category][name] != second[category][name]
            ),
        }
        for category in first
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path)
    parser.add_argument("candidate", type=Path)
    parser.add_argument("--baseline-dsyms", type=Path)
    parser.add_argument("--candidate-dsyms", type=Path)
    parser.add_argument("--signed", action="store_true")
    args = parser.parse_args()
    if args.signed and not (args.baseline_dsyms and args.candidate_dsyms):
        parser.error("signed release parity requires both dSYM bundles")
    if bool(args.baseline_dsyms) != bool(args.candidate_dsyms):
        parser.error("provide both dSYM bundles when checking symbol coverage")
    with ExitStack() as stack:
        first = archive_root(args.baseline.resolve(strict=True), stack)
        second = archive_root(args.candidate.resolve(strict=True), stack)
        first_uuids, first_symbols = debug_symbols(args.baseline_dsyms, stack)
        second_uuids, second_symbols = debug_symbols(args.candidate_dsyms, stack)
        first_report = describe(first, first_uuids, args.signed)
        second_report = describe(second, second_uuids, args.signed)
        if args.baseline_dsyms:
            first_report["debug_symbols"] = first_symbols
            second_report["debug_symbols"] = second_symbols
        diff = compare(first_report, second_report)
    print(json.dumps(diff, indent=2))
    return int(any(names for category in diff.values() for names in category.values()))


if __name__ == "__main__":
    raise SystemExit(main())
