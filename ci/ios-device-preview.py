#!/usr/bin/env python3
"""Inventory packaging and dSYM recipes from an analyzed device graph."""

import argparse
import json
from pathlib import Path

from bazel_action_graph import ActionGraph


def inventory(capture):
    settings = json.loads((capture / "capture.json").read_text())
    options = settings["options"]
    cpus = [option for option in options if option.startswith("--ios_multi_cpus=")]
    if cpus != ["--ios_multi_cpus=arm64"] or "--apple_generate_dsym" not in options:
        raise ValueError("capture must include the arm64 device and dSYM flags")
    graph = ActionGraph(json.loads((capture / "aquery.json").read_text()))
    packaging = []
    debug_symbols = []
    for action in graph.actions:
        outputs = sorted(
            str(path) for path in graph.outputs(action)
            if len(path.parts) > 1 and path.parts[0] == "bazel-out" and path.parts[1].startswith("ios_arm64-")
        )
        if not outputs:
            continue
        record = {
            "label": graph.label(action),
            "mnemonic": action["mnemonic"],
            "outputs": outputs,
        }
        if action["mnemonic"] in {"BundleApp", "ProcessAndSign", "SwiftStdlibCopy"}:
            packaging.append(record)
        if any(".dSYM" in path or "_dsyms/" in path for path in outputs):
            debug_symbols.append(record)
    if not any(
        action["label"] == settings["target"] and action["mnemonic"] == "ProcessAndSign"
        and any(path.endswith(".ipa") for path in action["outputs"])
        for action in packaging
    ):
        raise ValueError("configured graph has no IPA recipe")
    if not debug_symbols:
        raise ValueError("configured graph has no dSYM recipes")
    return {"counts": graph.inventory(), "packaging": packaging, "debug_symbols": debug_symbols}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture", type=Path)
    args = parser.parse_args()
    print(json.dumps(inventory(args.capture), indent=2))


if __name__ == "__main__":
    main()
