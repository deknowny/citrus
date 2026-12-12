"""Check whether an unsigned simulator action graph can be reused."""

import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess


def file_digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def checkout_changes(graph):
    swift_sources = {
        str(path) for action in graph.actions if action["mnemonic"] == "SwiftCompile"
        for path in graph.inputs(action)
        if path.suffix == ".swift" and path.parts[0] in {"Telegram", "submodules"}
    }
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
            if str(path) in swift_sources and set(entry[:2].strip()) == {ord("M")}:
                # The captured compile action reads this existing source. Its
                # contents belong to the action key, not the configured graph.
                continue
            payload = file_digest(path)
        else:
            raise ValueError(f"cannot reuse a simulator graph with changed checkout entry {path}")
        changes[str(path)] = [mode, payload]
    return changes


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
    if (metadata.get("commit") != commit or metadata.get("target") != "//Telegram:Telegram"
            or cpus != ["--ios_multi_cpus=sim_arm64"] or "--//Telegram:disableProvisioningProfiles" not in options):
        raise ValueError("the capture must match this checkout and the unsigned simulator app")
    if metadata.get("snapshot") != graph_snapshot(graph, graph_path, configuration, developer_dir):
        raise ValueError("the simulator graph, configuration, Xcode or build definition has changed since capture")
    return metadata["target"]
