#!/usr/bin/env python3
"""Check configured Citrus action groups against a warm unsigned Bazel app."""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import statistics
import subprocess
import time

from bazel_action_graph import ActionGraph


spec = importlib.util.spec_from_file_location("native_plan", Path(__file__).with_name("ios-native-plan.py"))
native_plan = importlib.util.module_from_spec(spec)
spec.loader.exec_module(native_plan)


def timed(command, log):
    with log.open("wb") as stream:
        start = time.monotonic()
        result = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT)
        elapsed = time.monotonic() - start
    if result.returncode:
        raise RuntimeError(f"{command[0]} exited {result.returncode}; see {log.name}")
    return elapsed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", required=True, type=Path)
    parser.add_argument("--citrus", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--phase", action="append", choices=native_plan.PHASES)
    args = parser.parse_args()
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        parser.error("run on an isolated GitHub-hosted machine")
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    inputs = json.loads((args.capture / "capture.json").read_text())
    graph = ActionGraph(json.loads((args.capture / "aquery.json").read_text()))
    version = json.loads(Path("versions.json").read_text())["bazel"].split(":")[0]
    bazel = Path(f"build-input/bazel-{version}-darwin-arm64").resolve(strict=True)
    binary = args.citrus.resolve(strict=True)
    if inputs["target"] != "//Telegram:Telegram" or "--//Telegram:disableProvisioningProfiles" not in inputs["options"]:
        raise ValueError("the phase comparison requires the captured unsigned simulator configuration")
    startup = [str(bazel), f"--output_base={output / 'bazel'}"]
    flags = [*inputs["options"], "--jobs=2", "--local_resources=memory=4096", "--remote_cache=", "--disk_cache="]
    baseline = [*startup, "build", inputs["target"], *flags]
    developer = os.environ.get("DEVELOPER_DIR") or subprocess.check_output(
        ["/usr/bin/xcode-select", "-p"], text=True
    ).strip()
    phases = args.phase or list(native_plan.PHASES)
    results, replacements = {}, {}
    try:
        initial = timed(baseline, output / "prime-bazel.log")
        reference = Path(subprocess.check_output([*startup, "info", "execution_root"], text=True).strip())
        print(f"Bazel simulator app ready in {initial:.1f} seconds", flush=True)
        for phase in phases:
            stage = output / f"stage-{phase}"
            result = {}
            results[phase] = result
            try:
                plan = native_plan.stage_plan(
                    graph, reference, stage, set(), Path(developer), [phase], replacements
                )
                plan_path = output / f"plan-{phase}.json"
                plan_path.write_text(json.dumps(plan, indent=2) + "\n")
                candidate = [
                    "/usr/bin/env", "CITRUS_NO_PIN=1", str(binary), "--json", "ios", "compile",
                    str(plan_path), "--root", str(stage), "--cache", str(output / "cache"), "--jobs", "2",
                ]
                prime = timed(candidate, output / f"prime-{phase}.log")
                measurements = {"bazel_app": [], "citrus_phase": []}
                for index in range(3):
                    pairs = [("bazel_app", baseline), ("citrus_phase", candidate)]
                    if index % 2:
                        pairs.reverse()
                    for name, command in pairs:
                        measurements[name].append(timed(command, output / f"{phase}-{name}-{index}.log"))
                comparisons = native_plan.compare(plan, reference, stage)
                exact = {name for name, match in comparisons.items() if match["artifact_equal"]}
                (output / f"parity-{phase}.json").write_text(json.dumps(comparisons, indent=2) + "\n")
                result.update(
                    actions=len(plan["actions"]), first_citrus_s=prime, outputs=len(comparisons),
                    matched=len(exact), warm=measurements,
                    median={name: statistics.median(values) for name, values in measurements.items()},
                )
                # Only equal outputs may feed the next action group.
                replacements.update((Path(name), stage / name) for name in exact)
            except (ValueError, RuntimeError, subprocess.SubprocessError, OSError) as error:
                result["error"] = str(error)
            print(f"{phase} {json.dumps(result)}", flush=True)
            (output / "report.json").write_text(json.dumps({
                "bazel_app_prime_s": initial, "configuration": inputs, "phases": results,
            }, indent=2) + "\n")
        if any("error" in step or step["matched"] != step["outputs"] for step in results.values()):
            raise SystemExit("phase parity is incomplete; see report.json")
    finally:
        subprocess.run([*startup, "shutdown"], stdout=subprocess.DEVNULL, check=False)


if __name__ == "__main__":
    main()
