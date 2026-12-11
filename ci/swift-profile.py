"""Record Swift driver and frontend costs without changing output locations."""
import json
import os
from pathlib import Path
import resource
import shutil
import subprocess
import sys
import tempfile
import time

compiler, output, *args = sys.argv[1:]
if args == ["--version"]:
    os.execv(compiler, [compiler, *args])

root = Path(output)
root.mkdir(parents=True, exist_ok=True)
sample = Path(tempfile.mkdtemp(prefix="swift-", dir=root))
before = resource.getrusage(resource.RUSAGE_CHILDREN)
mode = "batch" if "-incremental" in args else ("objects" if "-c" in args else "module")
module = args[args.index("-module-name") + 1]
# Record the driver's job plan once. It would otherwise warm the filesystem
# ahead of each timed compile. This sample runs after the actual command.
stats = Path.cwd() / ".citrus-profile"
stats.mkdir(exist_ok=True)
started = time.perf_counter()
with (sample / "driver.log").open("w") as log:
    status = subprocess.run(
        [compiler, *args, "-driver-time-compilation", "-Xfrontend",
         "-stats-output-dir", "-Xfrontend", str(stats), "-driver-show-job-lifecycle",
         "-driver-show-incremental"],
        stdout=log, stderr=subprocess.STDOUT,
    ).returncode
wall = time.perf_counter() - started
after = resource.getrusage(resource.RUSAGE_CHILDREN)
if stats.exists():
    for path in stats.iterdir():
        shutil.move(path, sample / path.name)
    stats.rmdir()
(sample / "timing.json").write_text(json.dumps({
    "module": module, "mode": mode, "seconds": wall,
    "user_s": after.ru_utime - before.ru_utime,
    "system_s": after.ru_stime - before.ru_stime,
    "inblock": after.ru_inblock - before.ru_inblock,
    "oublock": after.ru_oublock - before.ru_oublock,
    "max_rss": after.ru_maxrss,
    "majflt": after.ru_majflt - before.ru_majflt,
    "minflt": after.ru_minflt - before.ru_minflt,
}) + "\n")
if os.environ.get("SWIFT_PROFILE_JOBS") == "1":
    with (sample / "jobs.txt").open("w") as log:
        subprocess.run([compiler, *args, "-driver-print-jobs"], stdout=log, stderr=log)
if status:
    sys.stderr.write((sample / "driver.log").read_text())
sys.exit(status)
