"""Check whether an unsigned simulator action graph can be reused."""

import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess

from ios_swift_sources import captured_swift_sources, source_module


def file_digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


CLANG_HEADERS = {".h", ".hh", ".hpp", ".hxx", ".inc", ".inl", ".ipp"}
CLANG_SOURCES = {".c", ".cc", ".cpp", ".cxx", ".m", ".mm"}

EDITABLE_INPUT_TYPES = {
    "SwiftCompile": {".swift"} | CLANG_HEADERS,
    "CppCompile": CLANG_SOURCES | CLANG_HEADERS,
    "ObjcCompile": CLANG_SOURCES | CLANG_HEADERS,
    "SwiftPrecompileCModule": CLANG_HEADERS,
    "MetalCompile": CLANG_HEADERS,
    "AssetCatalogCompile": {".png", ".jpg", ".jpeg"},
    "CopyPng": {".png"},
}
SWIFT_TL_TARGET = "//submodules/TelegramApi:TelegramApiGenerated"
SWIFT_TL_SOURCE = Path("build-system/SwiftTL/Sources/SwiftTL")
SWIFT_TL_SCHEMA = Path("submodules/TelegramApi/swift_scheme.tl")


def captures_swift_tl(graph):
    return any(action["mnemonic"] == "Genrule" and graph.label(action) == SWIFT_TL_TARGET for action in graph.actions)


def swift_tl_source(path):
    return path.suffix == ".swift" and path.is_relative_to(SWIFT_TL_SOURCE)


def editable_inputs(graph):
    return {
        str(path) for action in graph.actions if (types := EDITABLE_INPUT_TYPES.get(action["mnemonic"]))
        for path in graph.inputs(action)
        if path.suffix in types and path.parts[0] in {"Telegram", "submodules"}
    }


def checkout_changes(graph):
    editable = editable_inputs(graph)
    native_swift_tl = captures_swift_tl(graph)
    status = subprocess.check_output(
        ["git", "status", "--porcelain=v1", "-z", "--untracked-files=all", "--no-renames", "--ignore-submodules=none"],
    )
    changes = {}
    for entry in status.split(b"\0"):
        if not entry:
            continue
        path = Path(os.fsdecode(entry[3:]))
        if not path.exists() and not path.is_symlink():
            changes[str(path)] = None
            continue
        mode = path.lstat().st_mode
        if stat.S_ISLNK(mode):
            payload = os.readlink(path)
        elif stat.S_ISREG(mode):
            native_input = native_swift_tl and (swift_tl_source(path) or path == SWIFT_TL_SCHEMA)
            if ((str(path) in editable or native_input) and set(entry[:2].strip()) == {ord("M")}
                    and same_tracked_mode(path, mode)):
                # The captured action reads this existing regular file. Its
                # contents belong to the action key, not the configured graph.
                continue
            payload = file_digest(path)
        else:
            raise ValueError(f"cannot reuse a simulator graph with changed checkout entry {path}")
        changes[str(path)] = [mode, payload]
    return changes


def same_tracked_mode(path, current_mode):
    tracked_mode = subprocess.check_output(
        ["git", "--literal-pathspecs", "ls-tree", "--format=%(objectmode)", "HEAD", "--", str(path)],
        text=True,
    ).strip()
    return tracked_mode == ("100755" if current_mode & stat.S_IXUSR else "100644")


def same_configured_sources(captured_commit, current_commit, graph):
    if captured_commit == current_commit:
        return True
    if not isinstance(captured_commit, str) or not re.fullmatch(r"[a-f0-9]{40}|[a-f0-9]{64}", captured_commit):
        return False
    diff = subprocess.run(
        ["git", "diff", "--raw", "--no-ext-diff", "--no-renames", "--ignore-submodules=none",
         "-z", captured_commit, current_commit, "--"],
        capture_output=True,
    )
    if diff.returncode:
        return False
    entries = diff.stdout.rstrip(b"\0").split(b"\0") if diff.stdout else []
    editable = editable_inputs(graph)
    native_swift_tl = captures_swift_tl(graph)
    source_sets = captured_swift_sources(graph, Path.cwd())
    for metadata, path in zip(entries[::2], entries[1::2], strict=True):
        before, after, _, _, status = metadata.removeprefix(b":").split()
        name = os.fsdecode(path)
        source = Path(name)
        native_source = native_swift_tl and swift_tl_source(source)
        # The native SwiftTL recipe enumerates its own source directory.
        if native_source and (status, before, after) in {(b"A", b"000000", b"100644"), (b"D", b"100644", b"000000")}:
            continue
        module_sources = source_sets.get(source_module(source))
        if module_sources:
            if status == b"A" and after == b"100644" and name not in module_sources:
                continue
            if status == b"D" and before == b"100644" and name in module_sources:
                continue
        content_edit = name in editable or native_source or (native_swift_tl and source == SWIFT_TL_SCHEMA)
        if status != b"M" or before != after or before not in {b"100644", b"100755"} or not content_edit:
            return False
    return True


def graph_snapshot(graph, graph_path, configuration, developer_dir):
    config = json.loads(configuration.read_text())
    ignored = subprocess.check_output(
        ["git", "ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--",
         "Telegram", "submodules", "third-party", "build-system"],
    )
    ignored_paths = sorted(
        name for name in ignored.split(b"\0") if name and not name.endswith((b".pyc", b"/.DS_Store"))
    )
    ignored_build_files = {
        str(path): file_digest(path) for name in ignored_paths
        if (path := Path(os.fsdecode(name))).name == "BUILD" or path.suffix in {".bazel", ".bzl"}
    }
    return {
        "version": 1,
        "graph_sha256": file_digest(graph_path),
        "configuration_sha256": hashlib.sha256(json.dumps(config, sort_keys=True).encode()).hexdigest(),
        "xcode": subprocess.check_output(
            ["/usr/bin/xcodebuild", "-version"],
            env={**os.environ, "DEVELOPER_DIR": str(developer_dir)}, text=True,
        ).strip(),
        "changes": checkout_changes(graph),
        "ignored_paths_sha256": hashlib.sha256(b"\0".join(ignored_paths)).hexdigest(),
        "ignored_build_files": ignored_build_files,
    }


def load_simulator_capture(capture, graph, graph_path, configuration, developer_dir):
    metadata = json.loads((capture / "capture.json").read_text())
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    options = metadata.get("options", [])
    cpus = [option for option in options if option.startswith("--ios_multi_cpus=")]
    if (metadata.get("target") != "//Telegram:Telegram" or cpus != ["--ios_multi_cpus=sim_arm64"]
            or "--//Telegram:disableProvisioningProfiles" not in options):
        raise ValueError("the capture must describe the unsigned simulator app")
    if not same_configured_sources(metadata.get("commit"), commit, graph):
        raise ValueError("the checkout has changed graph inputs or is missing the captured commit")
    if metadata.get("snapshot") != graph_snapshot(graph, graph_path, configuration, developer_dir):
        raise ValueError("the simulator graph, configuration, Xcode or build definition has changed since capture")
    return metadata["target"]
