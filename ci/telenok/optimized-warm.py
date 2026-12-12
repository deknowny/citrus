import json
from pathlib import Path
import statistics
import subprocess
import sys
import time

citrus, output = map(Path, sys.argv[1:])
command = [citrus, "--json", "ios", "compile", output / "plan.json", "--root", output / "stage", "--jobs", "2"]
samples = []
for _ in range(3):
    start = time.monotonic()
    report = json.loads(subprocess.check_output(command))["ios"]
    elapsed = time.monotonic() - start
    assert report["built"] == 0
    samples.append({"wall_seconds": elapsed, "plan_seconds": report["seconds"], "hits": report["reused"]})
result = {"samples": samples, "median_wall_seconds": statistics.median(row["wall_seconds"] for row in samples)}
print(json.dumps(result, indent=2))
(output / "warm.json").write_text(json.dumps(result, indent=2) + "\n")
