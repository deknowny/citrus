#!/usr/bin/env python3
"""Stage configured Clang and Clang module jobs for Citrus."""

import argparse
import hashlib
import json
from pathlib import Path
import subprocess

from bazel_action_graph import ActionGraph


COMPILE = {"CppCompile", "ObjcCompile", "SwiftPrecompileCModule"}


def simulator_compile(graph, action):
    if action["mnemonic"] not in COMPILE:
        return False
    environment = {entry["key"]: entry.get("value", "") for entry in action.get("environmentVariables", [])}
    if environment.get("APPLE_SDK_PLATFORM") == "iPhoneSimulator":
        return True
    return any("-apple-ios" in arg and arg.endswith("-simulator") for arg in graph.argv(action))


def compile_slice(graph, labels):
    eligible = {
        index for index, action in enumerate(graph.actions)
        if simulator_compile(graph, action)
    }
    selected = {
        index for index in eligible
        if not labels or graph.label(graph.actions[index]) in labels
    }
    missing = labels - {graph.label(graph.actions[index]) for index in selected}
    if missing:
        raise ValueError(f"no configured simulator compile actions for {sorted(missing)}")
    pending = list(selected)
    while pending:
        for artifact in graph.input_ids(graph.actions[pending.pop()]):
            producers = graph.producers.get(artifact, [])
            if len(producers) == 1 and producers[0] in eligible and producers[0] not in selected:
                selected.add(producers[0])
                pending.append(producers[0])
    return sorted(selected)


def link_input(relative, reference, stage):
    source = reference / relative
    if not source.exists():
        raise ValueError(f"Bazel did not materialize {relative}")
    destination = stage / relative
    if destination.exists():
        if destination.resolve() != source.resolve():
            raise ValueError(f"conflicting staged input {relative}")
        return
    for parent in destination.parents:
        if parent == stage:
            break
        if parent.is_symlink():
            raise ValueError(f"cannot add {relative} under an existing input symlink")
    destination.parent.mkdir(parents=True, exist_ok=True)
    destination.symlink_to(source)


def stage_plan(graph, reference, stage, labels, developer_dir):
    selected = compile_slice(graph, labels)
    if not selected:
        raise ValueError("the configured simulator graph contains no selected compile actions")
    staged_outputs = {
        output for index in selected for output in graph.outputs(graph.actions[index])
    }
    tools_env = {"PATH": "/usr/bin:/bin", "DEVELOPER_DIR": str(developer_dir)}
    sdk = subprocess.check_output(
        ["/usr/bin/xcrun", "--sdk", "iphonesimulator", "--show-sdk-path"],
        env=tools_env, text=True,
    ).strip()
    actions = []
    inputs_to_stage = set()
    for index in selected:
        action = graph.actions[index]
        argv = graph.argv(action)
        program = Path(argv[0])
        inputs = set(graph.inputs(action))
        if not program.is_absolute():
            inputs.add(program)
            argv[0] = str(stage / program)
        env = {entry["key"]: entry.get("value", "") for entry in action.get("environmentVariables", [])}
        env.update(DEVELOPER_DIR=str(developer_dir), SDKROOT=sdk)
        inputs_to_stage.update(inputs - staged_outputs)
        actions.append({
            "label": graph.label(action),
            "argv": argv,
            "env": env,
            "inputs": sorted(map(str, inputs)),
            "outputs": sorted(map(str, graph.outputs(action))),
        })

    stage.mkdir(mode=0o700)
    for artifact in sorted(inputs_to_stage, key=lambda path: (len(path.parts), path)):
        link_input(artifact, reference, stage)
    xcode = subprocess.check_output(
        ["/usr/bin/xcodebuild", "-version"],
        env=tools_env,
        text=True,
    ).strip()
    (stage / ".citrus-ios-stage").write_text("configured iOS native actions\n")
    return {"toolchain": f"{developer_dir}\n{xcode}", "actions": actions}


def object_symbols(path):
    output = subprocess.check_output(["/usr/bin/nm", "-g", "-j", "-U", path], text=True)
    return sorted(line for line in output.splitlines() if line and not line.endswith(":"))


def pcm_info(path, root, action):
    argv = action["argv"]
    output = subprocess.check_output(
        ["/usr/bin/xcrun", "swift-frontend", "-dump-pcm", str(path.relative_to(root)), "-o", "-",
         "-target", argv[argv.index("-target") + 1], "-sdk", action["env"]["SDKROOT"]],
        cwd=root, env={**action["env"], "PATH": "/usr/bin:/bin"}, text=True,
    )
    lines = [line.strip() for line in output.splitlines()]
    names = [line for line in lines if line.startswith("Module name:")]
    if not names:
        raise ValueError(f"no module name in {path}")
    return names


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").digest()


def compare(plan, reference, stage):
    checks = {}
    for action in plan["actions"]:
        for name in action["outputs"]:
            source, built = reference / name, stage / name
            if not source.is_file() or not built.is_file():
                raise ValueError(f"missing compiler output {name}")
            result = {"sha256_equal": digest(source) == digest(built)}
            if source.suffix == ".o":
                result["defined_symbols_equal"] = object_symbols(source) == object_symbols(built)
            elif source.suffix == ".pcm":
                result["module_names_equal"] = pcm_info(source, reference, action) == pcm_info(built, stage, action)
            checks[name] = result
    return checks


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aquery", type=Path, required=True)
    parser.add_argument("--reference", type=Path, required=True, help="warm Bazel's execution_root")
    parser.add_argument("--stage", type=Path, required=True)
    parser.add_argument("--plan", type=Path, required=True)
    parser.add_argument("--label", action="append", default=[], help="select one or more configured action labels")
    parser.add_argument("--compare", action="store_true", help="compare the already built stage")
    args = parser.parse_args()
    reference = args.reference.resolve(strict=True)
    stage = args.stage.resolve()
    if args.compare:
        checks = compare(json.loads(args.plan.read_text()), reference, stage)
        print(json.dumps(checks, indent=2))
    else:
        developer_dir = Path(subprocess.check_output(["/usr/bin/xcode-select", "-p"], text=True).strip())
        graph = ActionGraph(json.loads(args.aquery.read_text()))
        plan = stage_plan(graph, reference, stage, set(args.label), developer_dir)
        args.plan.write_text(json.dumps(plan, indent=2) + "\n")


if __name__ == "__main__":
    main()
