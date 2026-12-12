#!/usr/bin/env python3
"""Capture iOS app actions through Make.py's analysis-only mode."""

import argparse
import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys

from bazel_action_graph import ActionGraph
from ios_graph_snapshot import graph_snapshot


def preview_profiles():
    # rules_apple checks for profile labels during device analysis. Empty
    # placeholders satisfy the labels without providing any signing material.
    provisioning = Path("build-input/configuration-repository/provisioning")
    labels = sorted(set(re.findall(
        r"@build_configuration//provisioning:([A-Za-z0-9_.-]+\.mobileprovision)",
        Path("Telegram/BUILD").read_text(),
    )))
    if not labels or list(provisioning.glob("*.mobileprovision")):
        raise ValueError("device preview requires the empty unsigned provisioning repository")
    for label in labels:
        (provisioning / label).touch(exist_ok=False)
    (provisioning / "BUILD").write_text(f"exports_files({json.dumps(labels)})\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--configuration", required=True, type=Path, help="Make.py configuration JSON")
    parser.add_argument("--sim-mode", choices=("debug", "release"), default="debug",
                        help="capture debug_sim_arm64 or the optimized release_sim_arm64 build")
    parser.add_argument("--reusable", action="store_true", help="record the inputs for replay without Bazel")
    parser.add_argument("--override-xcode-version", action="store_true", help="use the selected Xcode for both sides")
    device = parser.add_mutually_exclusive_group()
    device.add_argument("--device-preview", action="store_true", help="inspect arm64 and dSYM actions using placeholder profiles")
    device.add_argument("--signing-directory", type=Path, help="analyze the local App Store configuration with real profiles")
    parser.add_argument("--build-number", default=100000, type=int)
    parser.add_argument("--app-version")
    parser.add_argument("--output", required=True, type=Path, help="new directory for the raw action graph")
    args = parser.parse_args()
    if "heavy" not in os.environ.get("CITRUS_LANE", "").split(","):
        parser.error("run through citrus lane run heavy --priority agent-check")
    if args.signing_directory and not args.app_version:
        parser.error("--signing-directory requires the marketing version from the reference build")
    if args.reusable and (args.device_preview or args.signing_directory):
        parser.error("--reusable requires an unsigned simulator configuration")
    os.umask(0o077)
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    # Keep unsigned configuration generation for the public device preview.
    # Neither Make.py nor aquery executes any configured build action.
    xcode = ["--overrideXcodeVersion"] if args.override_xcode_version else []
    configuration = "release_sim_arm64" if args.device_preview else f"{args.sim_mode}_sim_arm64"
    signing = ["--unsignedSimulator"]
    bazel_options = "--experimental_repository_cache_hardlinks --disk_cache= --remote_cache="
    if args.signing_directory:
        configuration = "release_arm64"
        signing = ["--codesigningInformationPath", str(args.signing_directory.resolve(strict=True))]
        bazel_options += " --@build_bazel_rules_swift//swift:copt=-num-threads --@build_bazel_rules_swift//swift:copt=11"
    version = [f"--appVersion={args.app_version}"] if args.app_version else []
    with (output / "make.log").open("wb") as stream:
        subprocess.run(
            [sys.executable, "-u", "build-system/Make/Make.py", *xcode,
             f"--bazelArguments={bazel_options}", "build", "--analyzeOnly", *signing,
             "--configurationPath", str(args.configuration.resolve(strict=True)),
             f"--configuration={configuration}", f"--buildNumber={args.build_number}", *version, "--target=//Telegram:Telegram"],
            stdout=stream, stderr=subprocess.STDOUT, check=True,
        )
    lines = (output / "make.log").read_text().splitlines()
    invoked = shlex.split(lines[lines.index("TelegramBuild: running") + 1])
    index = invoked.index("build")
    options = [arg for arg in invoked[index + 1:] if arg not in ("--nobuild", "//Telegram:Telegram")]
    if args.device_preview:
        # Bazel concatenates repeated CPU flags. Replace the simulator CPU,
        # otherwise rules_apple can still package the simulator slice.
        options = [arg for arg in options if not arg.startswith("--ios_multi_cpus=")
                   and arg != "--//Telegram:disableProvisioningProfiles"]
        options += ["--ios_multi_cpus=arm64", "--apple_generate_dsym", "--output_groups=+dsyms"]
        preview_profiles()
    command = [
        *invoked[:index], "aquery", "deps(//Telegram:Telegram)", *options,
        "--output=jsonproto", "--include_param_files", "--include_file_write_contents",
    ]
    graph_path = output / "aquery.json"
    with graph_path.open("wb") as stream, (output / "aquery.log").open("wb") as log:
        subprocess.run(command, stdout=stream, stderr=log, check=True)
    capture = {
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
        "target": "//Telegram:Telegram",
        "options": options,
        **({"local_signing_configuration": True} if args.signing_directory else {}),
        **({"preview": "device-with-placeholder-profiles"} if args.device_preview else {}),
    }
    if args.reusable:
        graph = ActionGraph(json.loads(graph_path.read_text()))
        developer_dir = os.environ.get("DEVELOPER_DIR") or subprocess.check_output(
            ["/usr/bin/xcode-select", "-p"], text=True,
        ).strip()
        capture["snapshot"] = graph_snapshot(graph, graph_path, args.configuration, developer_dir)
    (output / "capture.json").write_text(json.dumps(capture, indent=2) + "\n")


if __name__ == "__main__":
    main()
