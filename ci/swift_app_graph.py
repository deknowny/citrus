"""Find the dependency-closed Swift slice reachable from the simulator app."""

from collections import Counter
import json
from pathlib import PurePosixPath

from bazel_action_graph import ActionGraph


C_FAMILY_INPUTS = {".h", ".hh", ".hpp", ".inc", ".modulemap", ".pcm", ".pch"}


def option(argv, arg):
    if arg in argv and argv.index(arg) + 1 < len(argv):
        return argv[argv.index(arg) + 1]
    return None


def describe_swift_action(graph, action):
    argv = graph.argv(action)
    triple = option(argv, "-target")
    if not triple or not triple.startswith("arm64-apple-ios") or not triple.endswith("-simulator"):
        return None, "outside the arm64 iOS simulator configuration"

    inputs = graph.input_ids(action)
    inputs_by_path = {graph.artifact(artifact_id): artifact_id for artifact_id in inputs}
    sources = [PurePosixPath(arg) for arg in argv if arg.endswith(".swift") and not arg.startswith("-")]
    if not sources or any(
        path not in inputs_by_path or inputs_by_path[path] in graph.producers
        or path.parts[0] in ("bazel-out", "external")
        for path in sources
    ):
        return None, "generated or undeclared Swift sources"
    if any(
        path.suffix in C_FAMILY_INPUTS
        and not (
            path.name == "layering_check.modulemap"
            and path.parent.name == "crosstool"
            and path.parent.parent.name.startswith("apple_support+")
        )
        for path in inputs_by_path
    ):
        return None, "declared Clang inputs"
    if any(flag in ("-load-plugin-library", "-load-plugin-executable", "-external-plugin-path",
                    "-import-objc-header") for flag in argv):
        return None, "compiler plugin or bridging header"
    if "-plugin-path" in argv and not option(argv, "-plugin-path").startswith("__BAZEL_XCODE_DEVELOPER_DIR__/"):
        return None, "compiler plugin outside Xcode"
    if any(flag in ("-wmo", "-whole-module-optimization") for flag in argv):
        return None, "whole-module compilation"

    outputs = list(graph.outputs(action))
    if any(path.suffix == ".h" for path in outputs):
        return None, "generated Objective-C header"
    output = [path for path in outputs if path.suffix == ".swiftmodule"]
    module = option(argv, "-module-name")
    if len(output) != 1 or module != output[0].stem:
        return None, "nonstandard Swift module output"
    imports = [
        graph.producers.get(inputs_by_path[path], [])
        for path in inputs_by_path
        if path.suffix == ".swiftmodule"
    ]
    if any(len(producers) != 1 for producers in imports):
        return None, "imported Swift module has no unique producer"
    dependencies = {producers[0] for producers in imports}
    return {
        "module": module, "dependencies": dependencies, "sources": len(sources), "triple": triple,
    }, None


def load_app_slice(path):
    graph = ActionGraph(json.loads(path.read_text()))
    candidates = {}
    excluded = Counter()
    libraries = {
        (graph.label(action), action.get("configurationId"))
        for action in graph.actions
        if action["mnemonic"] == "CppArchive"
        and any(path.suffix == ".a" for path in graph.outputs(action))
    }
    for index, action in enumerate(graph.actions):
        if action["mnemonic"] != "SwiftCompile":
            continue
        description, reason = describe_swift_action(graph, action)
        if reason:
            excluded[reason] += 1
        else:
            label = graph.label(action)
            if (label, action.get("configurationId")) in libraries:
                candidates[index] = (label, description)
            else:
                excluded["no configured static library output"] += 1

    label_counts = Counter(label for label, _ in candidates.values())
    module_counts = Counter(item["module"] for _, item in candidates.values())
    selected = {
        index for index, (label, item) in candidates.items()
        if label_counts[label] == 1 and module_counts[item["module"]] == 1
    }
    excluded["ambiguous configured Swift action"] = len(candidates) - len(selected)
    while True:
        eliminated = {index for index in selected if not candidates[index][1]["dependencies"] <= selected}
        if not eliminated:
            break
        selected -= eliminated
        excluded["depends on Swift modules outside the slice"] += len(eliminated)
    dependencies = set().union(*(candidates[index][1]["dependencies"] for index in selected))
    roots = sorted(candidates[index][0] for index in selected - dependencies)
    modules = {
        label: (description["module"], sorted(candidates[dep][0] for dep in description["dependencies"]))
        for index in sorted(selected)
        for label, description in (candidates[index],)
    }
    return roots, modules, {
        **graph.inventory(),
        "swift_slice_modules": len(modules),
        "swift_slice_targets": sorted({candidates[index][1]["triple"] for index in selected}),
        "swift_slice_sources": sum(candidates[index][1]["sources"] for index in selected),
        "swift_slice_roots": roots,
        "swift_exclusions": dict(sorted((reason, count) for reason, count in excluded.items() if count)),
    }
