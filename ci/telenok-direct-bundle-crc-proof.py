import importlib.util
import json
from pathlib import Path
import statistics
import subprocess
import sys


capture, config, output = map(Path, sys.argv[1:])
citrus = capture / "citrus-profile"
planner_path = Path(__file__).with_name("ios-native-plan.py")
spec = importlib.util.spec_from_file_location("planning", planner_path)
planner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(planner)
stage = output / "stage"
plan = output / "plan.json"


def build(name):
    raw = subprocess.check_output([citrus, "--json", "ios", "compile", plan, "--root", stage, "--jobs", "2"])
    (output / f"build-{name}.json").write_bytes(raw)
    return json.loads(raw)["ios"]


output.mkdir()
subprocess.run([sys.executable, planner_path, "--capture", capture, "--configuration", config,
                "--stage", stage, "--plan", plan, "--fuse-simulator-bundle"], check=True)
build("prime")
recipes = json.loads(plan.read_text())
package, = [row for row in recipes["actions"] if row["label"] == "//Telegram:Telegram"
            and Path(row["outputs"][0]).name == "Telegram.ipa"]
script = str(Path(package["argv"][0]).relative_to(stage))
expanded, = [row["write"] for row in recipes["actions"] if row["outputs"] == [script]]
new = expanded["content"]
verify_line, = [line for line in new.splitlines() if ' --verify "$OUTPUT_PATH"' in line]
old = new.replace(verify_line, '  unzip -t -qq "$OUTPUT_PATH"')
trials = {"unzip": old, "zipfile": new}
samples = {name: [] for name in trials}
entries = {}

for index in range(3):
    order = list(trials)
    if index % 2:
        order.reverse()
    for name in order:
        expanded["content"] = trials[name]
        package["env"]["CITRUS_PACKAGING_PROOF"] = f"{name}-{index}"
        plan.write_text(json.dumps(recipes))
        report = build(f"{name}-{index}")
        action, = [action for action in report["actions"] if action["primary_output"] == package["outputs"][0]]
        assert not action["hit"] and "execution_seconds" in action
        samples[name].append({"package_seconds": action["execution_seconds"], "total_seconds": report["seconds"]})
        if name not in entries:
            ipa = stage / package["outputs"][0]
            entries[name] = planner.artifact_contents(ipa)

assert entries["unzip"] == entries["zipfile"], "the complete IPA entries differ"
report = {"entries_compared": len(entries["unzip"]["entries"]), "samples": samples,
          "package_median": {name: statistics.median(row["package_seconds"] for row in values)
                             for name, values in samples.items()}}
(output / "direct-bundle-crc-proof.json").write_text(json.dumps(report, indent=2) + "\n")
print(json.dumps(report, indent=2))
