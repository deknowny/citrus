#!/usr/bin/env python3
"""Measure warm Bazel and Citrus on the same configured iOS targets."""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import statistics
import subprocess
import time

from bazel_action_graph import ActionGraph
from ios_host_tools import HOST_TOOLS


spec = importlib.util.spec_from_file_location("native_plan", Path(__file__).with_name("ios-native-plan.py"))
native_plan = importlib.util.module_from_spec(spec)
spec.loader.exec_module(native_plan)


def timed(command, log):
    with log.open("wb") as stream:
        start = time.monotonic()
        result = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT)
        elapsed = time.monotonic() - start
    if result.returncode:
        raise RuntimeError(f"{command[0]} exited {result.returncode}; see {log}")
    return elapsed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", type=Path, required=True)
    parser.add_argument("--citrus", type=Path, required=True)
    parser.add_argument("--target", action="append", required=True, help="configured Bazel target to compile")
    parser.add_argument("--phase", choices=native_plan.PHASES, default="clang")
    parser.add_argument("--device", action="store_true", help="compare Swift compilation for an arm64 iPhone")
    parser.add_argument("--only-targets", action="store_true", help="replay actions owned by the given targets")
    parser.add_argument("--ios-minimum-os", required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.device and args.phase != "swift":
        parser.error("--device requires --phase swift")
    if "heavy" not in os.environ.get("CITRUS_LANE", "").split(","):
        parser.error("run through citrus lane run heavy --priority agent-check")
    sdk_platform = "iPhoneOS" if args.device else "iPhoneSimulator"
    cpu = native_plan.IOS_SDKS[sdk_platform]
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    version = json.loads(Path("versions.json").read_text())["bazel"].split(":")[0]
    binary = Path(f"build-input/bazel-{version}-darwin-arm64").resolve(strict=True)
    startup = [str(binary), f"--output_base={output / 'bazel'}"]
    captured = json.loads(args.capture.read_text())["options"]
    swift_copt = "--@build_bazel_rules_swift//swift:copt="
    # The hermetic PCM provider invokes the driver directly. Keep each copt
    # value the same while removing Make.py's literal response-file quotes.
    flags = [
        *(swift_copt + arg.removeprefix(swift_copt)[1:-1]
          if arg.startswith(swift_copt + '"') and arg.endswith('"') else arg
          for arg in captured),
        "--apple_platform_type=ios", f"--cpu={cpu}",
        f"--platforms=@build_bazel_apple_support//platforms:{cpu}",
        f"--ios_minimum_os={args.ios_minimum_os}", "--jobs=2", "--disk_cache=", "--remote_cache=",
    ]
    if args.device:
        flags.append("--ios_multi_cpus=arm64")
    baseline = [*startup, "build", *args.target, *flags]
    candidate = [
        "/usr/bin/env", "CITRUS_NO_PIN=1", str(args.citrus.resolve(strict=True)), "--json",
        "ios", "compile", str(output / "plan.json"), "--root", str(output / "stage"),
        "--jobs", "2",
    ]
    developer = os.environ.get("DEVELOPER_DIR") or subprocess.check_output(
        ["/usr/bin/xcode-select", "-p"], text=True
    ).strip()
    try:
        # Keep the Bazel output base and its worker state warm. The action
        # graph captures the same flags as the timed builds below.
        mnemonics = set(native_plan.PHASES[args.phase])
        if args.phase != "clang":
            mnemonics.update(native_plan.GENERATORS)
        if HOST_TOOLS.intersection(args.target) or any(
            target.startswith("@@apple_support+//crosstool:") for target in args.target
        ):
            mnemonics.add("Genrule")
        query = f"mnemonic('({'|'.join(sorted(mnemonics))})',{' union '.join(f'deps({target})' for target in args.target)})"
        with (output / "aquery.json").open("wb") as stream, (output / "aquery.log").open("wb") as log:
            subprocess.run(
                [*startup, "aquery", query, *flags, "--output=jsonproto", "--include_param_files",
                 "--include_file_write_contents"],
                stdout=stream, stderr=log, check=True,
            )
        first_bazel = timed(baseline, output / "prime-bazel.log")
        reference = Path(subprocess.check_output([*startup, "info", "execution_root"], text=True).strip())
        graph = ActionGraph(json.loads((output / "aquery.json").read_text()))
        labels = set(args.target) if args.only_targets else set()
        plan = native_plan.stage_plan(
            graph, reference, output / "stage", labels, Path(developer), [args.phase], sdk_platform=sdk_platform,
        )
        (output / "plan.json").write_text(json.dumps(plan, indent=2) + "\n")
        first_citrus = timed(candidate, output / "prime-citrus.log")
        warm = {"bazel": [], "citrus": []}
        for index in range(3):
            order = [("bazel", baseline), ("citrus", candidate)]
            if index % 2:
                order.reverse()
            for name, command in order:
                warm[name].append(timed(command, output / f"warm-{name}-{index}.log"))
        artifacts = native_plan.compare(plan, reference, output / "stage")
        report = {
            "actions": len(plan["actions"]), "targets": args.target,
            "first_seconds": {"bazel": first_bazel, "citrus": first_citrus},
            "warm_seconds": warm,
            "warm_medians": {name: statistics.median(values) for name, values in warm.items()},
            "citrus_cache_bytes": json.loads((output / "warm-citrus-2.log").read_text())["ios"]["cache_bytes"],
            "artifacts": artifacts,
        }
        report_path = output / "report.json"
        report_path.write_text(json.dumps(report, indent=2) + "\n")
        if any(path.endswith(".pcm") and not entry["artifact_equal"] for path, entry in artifacts.items()):
            report["pcm_consumers"] = native_plan.verify_pcm_consumers(plan, reference, output / "stage")
        report_path.write_text(json.dumps(report, indent=2) + "\n")
        print(json.dumps({key: value for key, value in report.items() if key != "artifacts"}, indent=2), flush=True)
        if any(not entry.get("defined_symbols_equal", entry["artifact_equal"])
               for path, entry in artifacts.items() if not path.endswith(".pcm")):
            raise SystemExit("native artifacts differ; see report.json")
    finally:
        subprocess.run([*startup, "shutdown"], stdout=subprocess.DEVNULL, check=False)


if __name__ == "__main__":
    main()
