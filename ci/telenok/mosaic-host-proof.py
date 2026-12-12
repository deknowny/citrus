import json
from pathlib import Path
import re
import statistics
import subprocess
import sys
import time

configuration, output = map(Path, sys.argv[1:])
output.mkdir()
package = Path("submodules/MosaicLayout")
manifest = package / "Package.swift"
tests = package / "Tests/MosaicLayoutTests.swift"
manifest_text = manifest.read_text()
target = '        .target(name: "MosaicLayout", path: "Sources"),\n'
assert manifest_text.count(target) == 1
manifest.write_text(manifest_text.replace(target, target
                    + '        .testTarget(name: "MosaicLayoutTests", dependencies: ["MosaicLayout"], path: "Tests"),\n'))
original = tests.read_text()
assert original.count("import Mulolumof\n") == 1
tests.write_text(original.replace("import Mulolumof\n", "#if SWIFT_PACKAGE\nimport MosaicLayout\n#else\nimport Mulolumof\n#endif\n"))
cases = set(re.findall(r"^\s*func (test\w+)\(", original, re.MULTILINE))
assert len(cases) == 6
swift = ["xcrun", "swift", "test", "--package-path", package, "--jobs", "2", "-Xswiftc", "-warnings-as-errors"]

label = "//submodules/MosaicLayout:MosaicLayoutTests"
with (output / "setup.log").open("wb") as stream:
    subprocess.run([sys.executable, "-u", "build-system/Make/Make.py", "build", "--unsignedSimulator",
                    "--analyzeOnly", "--configurationPath", configuration, "--configuration=debug_sim_arm64",
                    "--buildNumber=100000", "--target", label], check=True, stdout=stream, stderr=subprocess.STDOUT)
version = json.loads(Path("versions.json").read_text())["bazel"].split(":")[0]
bazel = Path(f"build-input/bazel-{version}-darwin-arm64").resolve(strict=True)
startup = [bazel, f"--output_base={output / 'bazel'}"]
commands = {"swiftpm": swift, "bazel": [*startup, "test", label, "--jobs=2", "--nocache_test_results",
                                      "--test_output=all", "--remote_cache=", "--disk_cache="]}


def timed(name, trial):
    log = output / f"{name}-{trial}.log"
    with log.open("wb") as stream:
        start = time.monotonic()
        subprocess.run(commands[name], check=True, stdout=stream, stderr=subprocess.STDOUT)
        elapsed = time.monotonic() - start
    text = log.read_text()
    assert all(f"{case}" in text for case in cases) and "Executed 6 tests, with 0 failures" in text, log
    return elapsed


try:
    prime = {name: timed(name, "cold") for name in commands}
    samples = []
    for trial in range(3):
        order = list(commands)
        if trial % 2:
            order.reverse()
        samples.append({name: timed(name, trial) for name in order})
    result = {"tests": sorted(cases), "cold_s": prime, "warm_samples_s": samples,
              "warm_median_s": {name: statistics.median(sample[name] for sample in samples) for name in commands}}
    print(json.dumps(result, indent=2))
    (output / "report.json").write_text(json.dumps(result, indent=2) + "\n")
finally:
    subprocess.run([*startup, "shutdown"], check=False, stdout=subprocess.DEVNULL)
