import hashlib
import json
from pathlib import Path
import re
import statistics
import subprocess
import sys
import time

from ios_archive import archive_digest

capture, configuration, output = map(Path, sys.argv[1:])
metadata = json.loads((capture / "capture.json").read_text())
header = Path("submodules/TlkSqlite/Sources/CTlkSqlite/include/shim.h")
label = "//submodules/TlkSqlite:TlkSqliteVFS"
archive_name = "libTlkSqliteVFS.a"
citrus = capture / "citrus-profile"
plan = output / "plan.json"
stage = output / "stage"
[relative_archive] = [row["outputs"][0] for row in json.loads(plan.read_text())["actions"]
                      if row["label"] == label and Path(row["outputs"][0]).name == archive_name]

with (output / "bazel-setup.log").open("wb") as stream:
    subprocess.run(
        [sys.executable, "-u", "build-system/Make/Make.py", "build", "--unsignedSimulator", "--analyzeOnly",
         "--configurationPath", configuration, "--configuration=debug_sim_arm64", "--buildNumber=100000",
         "--target", label],
        check=True, stdout=stream, stderr=subprocess.STDOUT,
    )

version = json.loads(Path("versions.json").read_text())["bazel"].split(":")[0]
binary = Path(f"build-input/bazel-{version}-darwin-arm64").resolve(strict=True)
startup = [binary, f"--output_base={output / 'bazel'}"]
swift_copt = "--@build_bazel_rules_swift//swift:copt="
flags = [
    *(swift_copt + arg.removeprefix(swift_copt)[1:-1]
      if arg.startswith(swift_copt + '"') and arg.endswith('"') else arg for arg in metadata["options"]),
    "--apple_platform_type=ios", "--cpu=ios_sim_arm64",
    "--platforms=@build_bazel_apple_support//platforms:ios_sim_arm64",
    "--ios_minimum_os=15.0", "--jobs=2", "--disk_cache=", "--remote_cache=", "--strategy=SwiftCompile=worker",
]
baseline = [*startup, "build", label, *flags]
candidate = [citrus, "--json", "ios", "compile", plan, "--root", stage, "--jobs", "2"]


def timed(command, path):
    with path.open("wb") as stream:
        start = time.monotonic()
        subprocess.run(command, check=True, stdout=stream, stderr=subprocess.STDOUT)
        return time.monotonic() - start


def instructions(path):
    command = ["/usr/bin/xcrun", "otool", "-arch", "arm64", "-X", "-s", "__TEXT", "__text", path]
    lines = subprocess.check_output(command, text=True).splitlines()
    result = [line for line in lines if re.match(r"^[0-9a-f]{8,}\s", line)]
    assert result, path
    return hashlib.sha256("\n".join(result).encode()).hexdigest()


original = subprocess.check_output(["git", "show", f"{metadata['commit']}:{header}"])
rows = []
try:
    timed(baseline, output / "bazel-prime.log")
    reference = Path("bazel-bin/submodules/TlkSqlite") / archive_name
    for index, value in enumerate((43, 49, 59)):
        patch = original + f"\n#undef SQLITE_OK\n#define SQLITE_OK {value}\n".encode()
        header.write_bytes(patch)
        commands = {"bazel": baseline, "citrus": candidate}
        order = list(commands)
        if index % 2:
            order.reverse()
        sample = {name: timed(commands[name], output / f"{name}-{index}.log") for name in order}
        before = (output / f"bazel-{index}.log").read_text()
        assert re.search(r"\b[1-9]\d* worker\b", before), "Bazel did not compile the edit with its warm worker"
        report = json.loads((output / f"citrus-{index}.log").read_text())["ios"]
        assert report["built"] > 0
        local = stage / relative_archive
        sample["citrus_actions_built"] = report["built"]
        sample["archive_equal"] = archive_digest(reference) == archive_digest(local)
        sample["instructions_equal"] = instructions(reference) == instructions(local)
        sample["header_sha256"] = hashlib.sha256(patch).hexdigest()
        rows.append(sample)
finally:
    header.write_bytes(original)
    subprocess.run([*startup, "shutdown"], check=False, stdout=subprocess.DEVNULL)

assert len(rows) == 3
result = {"samples": rows, "median": {name: statistics.median(row[name] for row in rows)
                                    for name in ("bazel", "citrus")}}
output.joinpath("paired-header-report.json").write_text(json.dumps(result, indent=2) + "\n")
print(json.dumps(result, indent=2))
assert all(row["instructions_equal"] for row in rows), "Swift instructions differ between the archive builds"
