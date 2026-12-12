#!/usr/bin/env python3
"""Capture the configured unsigned arm64 iOS simulator app actions."""

import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys

from bazel_action_graph import ActionGraph
from ios_graph_snapshot import graph_snapshot


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--configuration", required=True, type=Path, help="Make.py simulator configuration JSON")
    parser.add_argument("--sim-mode", choices=("debug", "release"), default="debug",
                        help="capture debug_sim_arm64 or the optimized release_sim_arm64 build")
    parser.add_argument("--reusable", action="store_true", help="record the inputs for replay without Bazel")
    parser.add_argument("--override-xcode-version", action="store_true", help="use the selected Xcode for both sides")
    parser.add_argument("--output", required=True, type=Path, help="new directory for the raw action graph")
    args = parser.parse_args()
    if "heavy" not in os.environ.get("CITRUS_LANE", "").split(","):
        parser.error("run through citrus lane run heavy --priority agent-check")
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    # Let Make.py prepare the unsigned configuration and resolve the exact
    # flags of the app build. Analysis leaves every build action unexecuted.
    xcode = ["--overrideXcodeVersion"] if args.override_xcode_version else []
    with (output / "make.log").open("wb") as stream:
        subprocess.run(
            [sys.executable, "-u", "build-system/Make/Make.py", *xcode,
             "--bazelArguments=--experimental_repository_cache_hardlinks --disk_cache= --remote_cache=",
             "build", "--unsignedSimulator", "--analyzeOnly",
             "--configurationPath", str(args.configuration.resolve(strict=True)),
             f"--configuration={args.sim_mode}_sim_arm64", "--buildNumber=100000", "--target=//Telegram:Telegram"],
            stdout=stream, stderr=subprocess.STDOUT, check=True,
        )
    lines = (output / "make.log").read_text().splitlines()
    invoked = shlex.split(lines[lines.index("TelegramBuild: running") + 1])
    index = invoked.index("build")
    options = [arg for arg in invoked[index + 1:] if arg not in ("--nobuild", "//Telegram:Telegram")]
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
