"""Measure identical deterministic checks in independent checkout directories."""
import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import statistics
import struct
import subprocess
import sys
import tempfile
import time

# Run the actual transport policy tests, then produce a fixed-size test artifact.
command = """import hashlib, pathlib, subprocess, sys
subprocess.run([sys.executable, "-I", "inputs/test-cas-actions.py"], check=True)
seed = pathlib.Path("inputs/cas-actions.py").read_bytes()
pathlib.Path('generated').mkdir()
pathlib.Path('generated/table').write_bytes(hashlib.shake_256(seed).digest(1 << 20))
"""


def clone_id(path):
    # sys/attr.h: ATTR_CMNEXT_CLONEID with FSOPT_ATTR_CMN_EXTENDED.
    attr = struct.pack("=HHIIIII", 5, 0, 0, 0, 0, 0, 0x100)
    buf = ctypes.create_string_buffer(12)
    if ctypes.CDLL(None).getattrlist(os.fsencode(path), attr, buf, len(buf), 0x20):
        raise RuntimeError("APFS clone IDs unavailable")
    return struct.unpack("=IQ", buf.raw)[1]


def measure(args, root, cached):
    durations = []
    hits = 0
    files = []
    env = dict(os.environ, CITRUS_NO_PIN="1", CITRUS_WORKTREE_CACHE=str(root / "cas"))
    # Host flags irrelevant to this isolated Python command.
    for name in ("RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CFLAGS CXXFLAGS LDFLAGS SWIFTFLAGS "
                 "SDKROOT DEVELOPER_DIR MACOSX_DEPLOYMENT_TARGET NODE_OPTIONS").split():
        env.pop(name, None)
    for index in range(args.copies):
        cwd = root / str(index)
        cwd.mkdir(parents=True)
        (cwd / "inputs").mkdir()
        for name in ("test-cas-actions.py", "cas-actions.py"):
            (cwd / "inputs" / name).write_bytes(Path(__file__).with_name(name).read_bytes())
        argv = ["python3", "-I", "-c", command]
        if cached:
            step = [args.binary.resolve(), "cache", "step", "--input", "inputs", "--output",
                    "generated", "--toolchain", "cpython-%d.%d" % sys.version_info[:2]]
            if index == 0 and args.export:
                step.extend(["--export", args.export.resolve()])
            if index == 0 and args.remote:
                step.extend(["--import", args.remote.resolve(), "--manifest-sha256", args.pin])
            argv = step + ["--"] + argv
        start = time.perf_counter()
        run = subprocess.run(argv, cwd=cwd, env=env, stderr=subprocess.PIPE, text=True)
        durations.append((time.perf_counter() - start) * 1000)
        if run.returncode:
            raise RuntimeError(run.stderr)
        if cached:
            expected = "local" if index else ("remote" if args.remote else "miss")
            if "Citrus CAS " + expected not in run.stderr:
                raise RuntimeError(run.stderr)
            hits += int(expected != "miss")
        file = cwd / "generated/table"
        seed = (cwd / "inputs/cas-actions.py").read_bytes()
        assert hashlib.shake_256(seed).digest(1 << 20) == file.read_bytes()
        files.append(file)
    files.extend(root.glob("cas/*/blobs/*"))
    result = dict(copies=args.copies, hits=hits, total_ms=round(sum(durations), 1),
                  median_ms=round(statistics.median(durations), 2), first_ms=round(durations[0], 2))
    if sys.platform == "darwin":
        ids = {clone_id(path) for path in files}
        # All files are byte-identical with no subsequent writes.
        result.update(distinct_clone_ids=len(ids), payload_MiB=len(ids))
        if len(ids) != (1 if cached else args.copies):
            raise RuntimeError(result)
    print("CAS" if cached else "before", json.dumps(result), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--copies", type=int, default=100)
    parser.add_argument("--export", type=Path)
    parser.add_argument("--remote", type=Path)
    parser.add_argument("--pin")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as temp:
        for enabled in (False, True):
            measure(options, Path(temp) / str(enabled), enabled)
