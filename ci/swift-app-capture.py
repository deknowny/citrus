#!/usr/bin/env python3
"""Capture the configured unsigned arm64 iOS simulator app actions."""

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
    parser.add_argument("--output", required=True, type=Path, help="new directory for the raw action graph")
    args = parser.parse_args()
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        parser.error("run on an isolated GitHub-hosted machine")
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    # Let Make.py prepare the unsigned configuration and resolve the exact
    # flags of the app build. Analysis leaves every build action unexecuted.
    with (output / "make.log").open("wb") as stream:
        subprocess.run(
            [sys.executable, "-u", "build-system/Make/Make.py",
             "--bazelArguments=--experimental_repository_cache_hardlinks --disk_cache= --remote_cache=",
             "build", "--unsignedSimulator", "--analyzeOnly",
             "--configurationPath", str(args.configuration.resolve(strict=True)),
             "--configuration=debug_sim_arm64", "--buildNumber=100000", "--target=//Telegram:Telegram"],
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
    with (output / "aquery.json").open("wb") as stream, (output / "aquery.log").open("wb") as log:
        subprocess.run(command, stdout=stream, stderr=log, check=True)
    (output / "capture.json").write_text(json.dumps({
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
        "target": "//Telegram:Telegram",
        "build": [*invoked[:index], "build", "//Telegram:Telegram", *options],
    }, indent=2) + "\n")


if __name__ == "__main__":
    main()
