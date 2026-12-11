#!/usr/bin/env python3
"""Capture unsigned iOS app actions through Make.py's analysis-only mode."""

import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--configuration", required=True, type=Path, help="Make.py simulator configuration JSON")
    parser.add_argument("--override-xcode-version", action="store_true", help="use the selected Xcode for both sides")
    parser.add_argument("--device-preview", action="store_true", help="inspect release arm64 and dSYM actions, without signing")
    parser.add_argument("--output", required=True, type=Path, help="new directory for the raw action graph")
    args = parser.parse_args()
    if "heavy" not in os.environ.get("CITRUS_LANE", "").split(","):
        parser.error("run through citrus lane run heavy --priority agent-check")
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    # Keep unsigned configuration generation for the public device preview.
    # Neither Make.py nor aquery executes any configured build action.
    xcode = ["--overrideXcodeVersion"] if args.override_xcode_version else []
    configuration = "release_sim_arm64" if args.device_preview else "debug_sim_arm64"
    with (output / "make.log").open("wb") as stream:
        subprocess.run(
            [sys.executable, "-u", "build-system/Make/Make.py", *xcode,
             "--bazelArguments=--experimental_repository_cache_hardlinks --disk_cache= --remote_cache=",
             "build", "--unsignedSimulator", "--analyzeOnly",
             "--configurationPath", str(args.configuration.resolve(strict=True)),
             f"--configuration={configuration}", "--buildNumber=100000", "--target=//Telegram:Telegram"],
            stdout=stream, stderr=subprocess.STDOUT, check=True,
        )
    lines = (output / "make.log").read_text().splitlines()
    invoked = shlex.split(lines[lines.index("TelegramBuild: running") + 1])
    index = invoked.index("build")
    options = [arg for arg in invoked[index + 1:] if arg not in ("--nobuild", "//Telegram:Telegram")]
    if args.device_preview:
        # Bazel concatenates repeated CPU flags. Replace the simulator CPU,
        # otherwise rules_apple can still package the simulator slice.
        options = [arg for arg in options if not arg.startswith("--ios_multi_cpus=")]
        options += ["--ios_multi_cpus=arm64", "--apple_generate_dsym", "--output_groups=+dsyms"]
    command = [
        *invoked[:index], "aquery", "deps(//Telegram:Telegram)", *options,
        "--output=jsonproto", "--include_param_files", "--include_file_write_contents",
    ]
    with (output / "aquery.json").open("wb") as stream, (output / "aquery.log").open("wb") as log:
        subprocess.run(command, stdout=stream, stderr=log, check=True)
    (output / "capture.json").write_text(json.dumps({
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
        "target": "//Telegram:Telegram",
        "options": options,
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
