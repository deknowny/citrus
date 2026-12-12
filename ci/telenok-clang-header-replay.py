import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

from bazel_action_graph import ActionGraph
from ios_graph_snapshot import load_simulator_capture

capture, configuration, output = map(Path, sys.argv[1:])
citrus = capture / "citrus-profile"
planner = Path(__file__).with_name("ios-native-plan.py")
stage = output / "stage"
plan = output / "plan.json"
header = Path("submodules/TlkSqlite/Sources/CTlkSqlite/include/shim.h")
archive_name = "libTlkSqliteVFS.a"

output.mkdir()
subprocess.run(
    [sys.executable, planner, "--capture", capture, "--configuration", configuration, "--stage", stage, "--plan", plan],
    check=True,
)
recipes = json.loads(plan.read_text())
actions = recipes["actions"]
archive_index, = [index for index, row in enumerate(actions) if Path(row["outputs"][0]).name == archive_name]
producers = {Path(path): index for index, action in enumerate(actions) for path in action["outputs"]}
pending = [archive_index]
needed = {archive_index}
while pending:
    index = pending.pop()
    for path in map(Path, actions[index]["inputs"]):
        producer = next((producers[parent] for parent in (path, *path.parents) if parent in producers), None)
        if producer is not None and producer not in needed:
            needed.add(producer)
            pending.append(producer)
recipes["actions"] = [actions[index] for index in sorted(needed)]
assert any(str(header) in action["inputs"] for action in recipes["actions"] if "-emit-object" in action.get("argv", []))
plan.write_text(json.dumps(recipes))

def build(case):
    raw = subprocess.check_output([citrus, "--json", "ios", "compile", plan, "--root", stage, "--jobs", "2"])
    (output / f"build-{case}.json").write_bytes(raw)
    result = json.loads(raw)["ios"]
    with (stage / actions[archive_index]["outputs"][0]).open("rb") as stream:
        return {key: result[key] for key in ("built", "reused", "seconds")} | {
            "archive_sha256": hashlib.file_digest(stream, "sha256").hexdigest()
        }

graph_path = capture / "aquery.json"
graph = ActionGraph(json.loads(graph_path.read_text()))
developer_dir = Path(os.environ["DEVELOPER_DIR"])

baseline = build("original")
with header.open("a") as out:
    out.write("\n#undef SQLITE_OK\n#define SQLITE_OK 47\n")
subprocess.run(["git", "add", "--", header], check=True)
subprocess.run(["git", "-c", "user.name=Citrus CI", "-c", "user.email=citrus@example.invalid",
                "commit", "-m", "Change an existing SQLite Clang header"], check=True)
load_simulator_capture(capture, graph, graph_path, configuration, developer_dir)
changed = build("header-edit")
restored = build("warm")
assert changed["built"] > 0 and baseline["archive_sha256"] != changed["archive_sha256"], (baseline, changed)
assert restored["built"] == 0 and restored["archive_sha256"] == changed["archive_sha256"], (changed, restored)
report = {"header": str(header), "original": baseline, "header_edit": changed, "warm": restored}
(output / "header-proof.json").write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report, indent=2))
