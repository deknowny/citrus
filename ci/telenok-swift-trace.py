import copy
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

repo = Path(sys.argv[1])
scratch = Path(sys.argv[4])
scratch.mkdir()
scripts = Path(__file__).parent
spec = importlib.util.spec_from_file_location("pilot", scripts / "telenok-swift-pilot.py")
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)
binary = Path(sys.argv[2])
aquery = json.loads(Path(sys.argv[3]).read_text())
for name in ("TlkModel", "TlkFiles"):
    source = Path("submodules") / name / "Sources"
    shutil.copytree(repo / source, scratch / source)
os.chdir(scratch)
developer_dir = os.environ["DEVELOPER_DIR"]
base = pilot.export_graph(aquery, developer_dir, pilot.MODULES)
for key, extra in (("default", []), ("explicit", ["-explicit-module-build"])):
    variant = copy.deepcopy(base)
    toolchain = variant["toolchain"]
    toolchain["swiftc"] = [
        sys.executable, str(scripts / "swift-profile.py"),
        *toolchain["swiftc"], str(scratch / f"trace-{key}"),
    ]
    toolchain["flags"] = ["-driver-batch-count", "1", *extra]
    toolchain["share_module_cache"] = True
    for module in variant["modules"]:
        module["incremental"] = True
    graph = scratch / f"graph-{key}.json"
    graph.write_text(json.dumps(variant))
    command = [
        "/usr/bin/env", "CITRUS_NO_PIN=1", str(binary), "--json", "swift", "build",
        str(graph), pilot.FILES, "--out", str(scratch / f"out-{key}"),
        "--cache", str(scratch / f"cache-{key}"),
    ]
    pilot.run(command, log=scratch / f"prime-{key}.log")
    for scenario, (source, old, edits) in pilot.SCENARIOS.items():
        path = Path(source)
        original = path.read_text()
        assert original.count(old) == 1
        try:
            path.write_text(original.replace(old, edits[0]))
            pilot.run(command, log=scratch / f"{scenario}-{key}.log")
        finally:
            path.write_text(original)
        pilot.run(command, log=scratch / f"reset-{scenario}-{key}.log")
