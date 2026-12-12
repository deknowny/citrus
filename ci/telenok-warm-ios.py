#!/usr/bin/env python3
"""Compare two Citrus builds on the same materialized simulator stage."""

import json
from pathlib import Path
import statistics
import subprocess
import sys
import time


def measure(binary, plan, stage, expected):
    start = time.monotonic()
    result = subprocess.run(
        [str(binary), "--json", "ios", "compile", str(plan), "--root", str(stage), "--jobs", "2"],
        stdout=subprocess.PIPE, check=True,
    )
    elapsed = time.monotonic() - start
    report = json.loads(result.stdout)["ios"]
    kept = sum(action["kept_outputs"] for action in report["actions"])
    if report["built"] or report["reused"] != expected or kept != expected:
        raise RuntimeError(f"{binary.name}: warm run changed the materialized stage")
    return {
        "wall_seconds": elapsed,
        "build_seconds": report["seconds"],
        "sum_key_seconds": sum(action["key_seconds"] for action in report["actions"]),
    }


def main():
    plan, stage, baseline, candidate = [Path(argument).resolve(strict=True) for argument in sys.argv[1:]]
    expected = len(json.loads(plan.read_text())["actions"])
    cases = {"reference": baseline, "candidate": candidate}
    for binary in cases.values():
        measure(binary, plan, stage, expected)
    samples = {name: [] for name in cases}
    for round_index in range(5):
        order = list(cases.items())
        if round_index % 2:
            order.reverse()
        for name, binary in order:
            samples[name].append(measure(binary, plan, stage, expected))
    medians = {
        name: {metric: statistics.median(sample[metric] for sample in values) for metric in values[0]}
        for name, values in samples.items()
    }
    print(json.dumps({"actions": expected, "medians": medians, "samples": samples}, indent=2))


if __name__ == "__main__":
    main()
