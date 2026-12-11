#!/usr/bin/env python3
"""Compare compile-only iOS simulator subgraphs with warm caches under mac-xcode.

Run in a dedicated clean worktree after setup-worktree. Run Make.py query once
to prepare its build-input configuration repository and pinned Bazel binary.
The worktree and scratch directory are private to the run.
"""

import argparse
import copy
import hashlib
import json
import os
import re
from pathlib import Path
import signal
import statistics
import subprocess
import sys
import tempfile
import time

from bazel_action_graph import ActionGraph
from swift_app_graph import load_app_slice
from swift_artifact_check import check_artifacts

MODEL = "//submodules/TlkModel:TlkModel"
FILES = "//submodules/TlkFiles:TlkFiles"
MODULES = {MODEL: ("TlkModel", []), FILES: ("TlkFiles", [MODEL])}
EXTRA_MODULES = {
    f"//submodules/{name}:{name}": (name, [MODEL])
    for name in ("TlkFeedCore", "TlkProfile", "TlkStory")
}
SCENARIOS = {
    "body": (
        "submodules/TlkModel/Sources/TlkIdentifiers.swift",
        "return lhs.rawValue < rhs.rawValue",
        ("return rhs.rawValue > lhs.rawValue", "return (lhs.rawValue < rhs.rawValue)", "return !(rhs.rawValue <= lhs.rawValue)"),
    ),
    "leaf": (
        "submodules/TlkFiles/Sources/TlkTransferQueue.swift",
        "return lhs.rawValue < rhs.rawValue",
        ("return rhs.rawValue > lhs.rawValue", "return (lhs.rawValue < rhs.rawValue)", "return !(rhs.rawValue <= lhs.rawValue)"),
    ),
}

# These arguments name Bazel-owned outputs or compiler inputs materialized by
# Citrus from module edges. All other compiler flags come from the action.
OUTPUT_ARGUMENTS = {
    "-emit-module-path", "-emit-module-doc-path", "-emit-module-source-info-path",
    "-emit-objc-header-path", "-output-file-map", "-serialize-diagnostics-path",
    "-emit-dependencies-path", "-index-store-path", "-index-unit-output-path", "-emit-const-values-path",
    "-o", "-module-name", "-I", "-module-cache-path",
}
OUTPUT_FLAGS = {
    "-emit-module", "-emit-object", "-emit-objc-header", "-emit-dependencies",
    "-emit-module-source-info", "-serialize-diagnostics", "-c",
}
BAZEL_FLAGS = [
    "-c", "dbg", "--ios_multi_cpus=sim_arm64", "--apple_platform_type=ios",
    "--cpu=ios_sim_arm64", "--platforms=@build_bazel_apple_support//platforms:ios_sim_arm64",
    "--features=-swift.enable_vfsoverlays",
    "--features=-swift.use_global_module_cache",
    "--noremote_accept_cached", "--noremote_upload_local_results", "--remote_cache=", "--disk_cache=",
]


def run(command, *, capture=False, log=None):
    if log is not None:
        with log.open("wb") as stream:
            start = time.monotonic()
            result = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT)
            elapsed = time.monotonic() - start
        if result.returncode:
            raise RuntimeError(f"{command[0]} exited {result.returncode}; see {log}")
        return elapsed
    return subprocess.check_output(command, text=True) if capture else subprocess.run(command, check=True)


def compiler_flags(action, sources, sdk, developer_dir):
    # rules_swift's worker unquotes strings from Make.py's copt values.
    argv = [arg[1:-1] if arg.startswith('"') and arg.endswith('"') else arg for arg in ActionGraph.argv(action)]
    # The executable prefix is swift_worker [xcrun] swiftc. The first flag
    # starts the compiler's own arguments.
    if "-const-gather-protocols-file" in argv:
        position = argv.index("-const-gather-protocols-file")
        if argv[position - 1] != "-Xfrontend" or argv[position + 1] != "-Xfrontend":
            raise ValueError("unexpected constant extraction arguments")
        del argv[position - 1:position + 3]
    # These are Bazel's workspace and output roots. This graph has no
    # non-SDK Clang headers. Drop the whole forwarding pair.
    compile_roots = [flag for flag in argv if re.fullmatch(r"-iquotebazel-out/[^/]+/bin", flag)]
    for include in ("-iquote.", *compile_roots):
        if include in argv:
            position = argv.index(include)
            if argv[position - 1] != "-Xcc":
                raise ValueError(f"unexpected Clang include argument: {include}")
            del argv[position - 1:position + 1]
    flags = iter(argv[next(index for index, value in enumerate(argv) if value.startswith("-")):])
    result = []
    ordered_sources = []
    for flag in flags:
        if flag in OUTPUT_ARGUMENTS:
            value = next(flags)
            if flag == "-I" and not value.startswith("bazel-out/"):
                raise ValueError(f"unmodeled include path: {value}")
        elif flag.startswith("-Ibazel-out/"):
            continue
        elif flag in sources:
            ordered_sources.append(flag)
        elif flag in OUTPUT_FLAGS or flag.startswith("-Xwrapped-swift="):
            continue
        else:
            flag = flag.replace("__BAZEL_XCODE_SDKROOT__", sdk).replace(
                "__BAZEL_XCODE_DEVELOPER_DIR__", developer_dir
            )
            if "bazel-out/" in flag or "external/" in flag or flag.startswith("@"):
                raise ValueError(f"unmodeled compiler input: {flag}")
            result.append(flag)
    if "-sdk" not in result or "-target" not in result:
        raise ValueError("the SwiftCompile action did not declare -sdk and -target")
    triple = result[result.index("-target") + 1]
    if not triple.startswith("arm64-apple-ios") or not triple.endswith("-simulator"):
        raise ValueError(f"expected arm64 iOS simulator, got {triple}")
    if len(ordered_sources) != len(sources) or set(ordered_sources) != set(sources):
        raise ValueError("the SwiftCompile arguments differ from the declared Swift sources")
    return result, ordered_sources


def export_graph(aquery, developer_dir, modules_by_label):
    sdk = run(["/usr/bin/xcrun", "--sdk", "iphonesimulator", "--show-sdk-path"], capture=True).strip()
    xcode = run(["/usr/bin/xcodebuild", "-version"], capture=True)
    sdk_build = run(["/usr/bin/xcrun", "--sdk", "iphonesimulator", "--show-sdk-build-version"], capture=True).strip()
    compiler = Path(developer_dir) / "Toolchains/XcodeDefault.xctoolchain/usr/bin/swiftc"
    action_graph = ActionGraph(aquery)

    modules = []
    seen = set()
    for action in aquery["actions"]:
        label = action_graph.label(action)
        if label not in modules_by_label or label in seen:
            raise ValueError(f"unexpected compile graph: {label}")
        seen.add(label)
        name, deps = modules_by_label[label]
        declared = set(action_graph.inputs(action))
        package = Path(label.split(":")[0].removeprefix("//"))
        sources = sorted(str(item) for item in declared if item.suffix == ".swift" and item.is_relative_to(package))
        if not sources or any(not Path(source).is_file() for source in sources):
            raise ValueError(f"{label} lacks its checked-in Swift sources")
        imports = {item.stem for item in declared if item.suffix == ".swiftmodule"}
        expected = {modules_by_label[dependency][0] for dependency in deps}
        if imports != expected:
            raise ValueError(f"{label}: expected Swift imports {expected}, found {imports}")
        flags, sources = compiler_flags(action, sources, sdk, developer_dir)
        modules.append({"name": name, "label": label, "srcs": sources, "deps": deps, "flags": flags})
    if seen != set(modules_by_label):
        raise ValueError(f"incomplete compile graph: {seen}")
    return {
        "toolchain": {"swiftc": [str(compiler)], "identity": f"{xcode.strip()}\niOS SDK {sdk_build}"},
        "modules": modules,
    }


def read_citrus_report(log):
    # The CLI writes per-step progress to stderr and its final JSON to stdout.
    text = log.read_text()
    return json.loads(text[text.index("{"):])["swift"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--citrus", type=Path, required=True, help="binary with the bounded Swift cache")
    parser.add_argument("--candidate", type=Path)
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--expanded", action="store_true")
    selection.add_argument("--app-actions", type=Path, help="full simulator aquery JSON from the same checkout")
    parser.add_argument("--variant", action="append", choices=("default", "explicit"))
    parser.add_argument("--diagnostics", action="store_true")
    parser.add_argument("--verify-artifacts", action="store_true", help="compare Swift module bytes and defined symbols")
    parser.add_argument("--bazel-local", action="store_true")
    parser.add_argument("--global-bazel-only", action="store_true",
                        help="compare incremental Citrus with the warm worker and shared Clang cache")
    parser.add_argument("--output", type=Path, required=True, help="new directory for private logs and the report")
    args = parser.parse_args()
    if args.global_bazel_only and (not args.candidate or args.bazel_local):
        parser.error("--global-bazel-only needs --candidate and cannot combine with --bazel-local")
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        parser.error("run on an isolated GitHub-hosted machine")
    if run(["git", "status", "--porcelain", "--untracked-files=no"], capture=True).strip():
        parser.error("tracked worktree must be clean")
    version = json.loads(Path("versions.json").read_text())["bazel"].split(":")[0]
    bazel = Path(f"build-input/bazel-{version}-darwin-arm64").resolve(strict=True)
    developer_dir = os.environ.get("DEVELOPER_DIR") or run(["/usr/bin/xcode-select", "-p"], capture=True).strip()
    os.environ["DEVELOPER_DIR"] = developer_dir
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    citrus = args.citrus.resolve(strict=True)
    candidate = args.candidate.resolve(strict=True) if args.candidate else None
    modules = MODULES | EXTRA_MODULES if args.expanded else MODULES
    roots = [FILES, *(EXTRA_MODULES if args.expanded else [])]
    app_inventory = None
    bazel_flags = BAZEL_FLAGS
    if args.app_actions:
        capture = json.loads(args.app_actions.with_name("capture.json").read_text())
        if capture.get("target") != "//Telegram:Telegram":
            parser.error("capture must come from the Telegram application target")
        # Top-level swift_library builds need the simulator platform
        # explicitly. Keep the app's compiler and configuration options.
        bazel_flags = [*capture["options"], *BAZEL_FLAGS]
        roots, modules, app_inventory = load_app_slice(args.app_actions)
        triples = app_inventory["swift_slice_targets"]
        if len(triples) != 1:
            parser.error(f"the selected libraries need one simulator target, found {triples}")
        minimum = triples[0].removeprefix("arm64-apple-ios").removesuffix("-simulator")
        bazel_flags.append(f"--ios_minimum_os={minimum}")
        if FILES not in modules or MODEL not in modules:
            parser.error("the application action graph omitted the established Swift pilot modules")
        (output / "application-inventory.json").write_text(json.dumps(app_inventory, indent=2) + "\n")
    bazel_targets = sorted(modules) if args.verify_artifacts else roots
    expression = " union ".join(f"deps({root})" for root in roots)
    def interrupt(signum, _frame):
        raise SystemExit(128 + signum)

    signal.signal(signal.SIGTERM, interrupt)
    with tempfile.TemporaryDirectory(prefix="swift-pilot-", dir=output) as temp:
        scratch = Path(temp)
        startup = [str(bazel), f"--output_base={scratch / 'bazel'}"]
        global_startup = (
            startup if args.global_bazel_only else [str(bazel), f"--output_base={scratch / 'bazel-global'}"]
        )
        local_startup = [str(bazel), f"--output_base={scratch / 'bazel-local'}"]
        try:
            aquery = run(
                startup + ["aquery", f"mnemonic(SwiftCompile,{expression})", *bazel_flags,
                           "--output=jsonproto", "--include_param_files"], capture=True
            )
            queried = json.loads(aquery)
            graph = export_graph(queried, developer_dir, modules)
            if app_inventory:
                triples = {module["flags"][module["flags"].index("-target") + 1] for module in graph["modules"]}
                if triples != set(app_inventory["swift_slice_targets"]):
                    raise ValueError(f"Bazel library targets use {triples}, expected {app_inventory['swift_slice_targets']}")
            if args.diagnostics:
                graph["toolchain"]["swiftc"] = [
                    sys.executable, str(Path(__file__).with_name("swift-pilot-profile.py").resolve()),
                    *graph["toolchain"]["swiftc"], str(output / "profile"),
                ]
            graph_path = scratch / "graph.json"
            graph_path.write_text(json.dumps(graph, indent=2))
            commands = {
                "bazel": startup + ["build", *bazel_targets, *bazel_flags],
                "citrus": ["/usr/bin/env", "CITRUS_NO_PIN=1", str(citrus), "--json", "swift", "build", str(graph_path), *roots,
                           "--out", str(scratch / "out"), "--cache", str(scratch / "cache")],
            }
            if args.global_bazel_only:
                commands = {}
            if candidate:
                commands["bazel-global"] = global_startup + [
                    "build", *bazel_targets, *(flag if flag != "--features=-swift.use_global_module_cache"
                                      else "--features=swift.use_global_module_cache" for flag in bazel_flags)
                ]
                if args.bazel_local:
                    commands["bazel-local"] = [
                        *local_startup, *commands["bazel-global"][2:], "--strategy=SwiftCompile=local",
                    ]
                for name, flags in {
                    "batch-default": ["-driver-batch-count", "1"],
                    "batch-explicit": ["-explicit-module-build", "-driver-batch-count", "1"],
                }.items():
                    if args.variant and name.removeprefix("batch-") not in args.variant:
                        continue
                    configured = copy.deepcopy(graph)
                    configured["toolchain"]["share_module_cache"] = True
                    configured["toolchain"]["flags"] = flags
                    for module in configured["modules"]:
                        module["incremental"] = True
                    configured_path = scratch / f"{name}.json"
                    configured_path.write_text(json.dumps(configured, indent=2))
                    commands[name] = [
                        "/usr/bin/env", "CITRUS_NO_PIN=1", str(candidate), "--json", "swift", "build",
                        str(configured_path), *roots, "--out", str(scratch / f"out-{name}"),
                        "--cache", str(scratch / f"cache-{name}"),
                    ]
            failures = {}
            for name, command in commands.items():
                try:
                    run(command, log=output / f"prime-{name}.log")
                    run(command, log=output / f"warm-{name}.log")
                except RuntimeError as error:
                    if not name.startswith("batch-"):
                        raise
                    failures[name] = str(error)
                    print(f"{name} could not prime; see the logs", flush=True)
            commands = {name: command for name, command in commands.items() if name not in failures}
            if candidate and not any(name.startswith("batch-") for name in commands):
                raise RuntimeError("no batch variant completed the priming build")

            swift_builder = "citrus" if "citrus" in commands else next(
                name for name in commands if name.startswith("batch-")
            )
            bazel_builder = "bazel-global" if args.global_bazel_only else "bazel"
            measurements = {}
            for name, (source, old, changes) in SCENARIOS.items():
                path = Path(source)
                original = path.read_text()
                if original.count(old) != 1:
                    raise ValueError(f"benchmark edit no longer matches exactly once in {source}")
                samples = []
                for index, replacement in enumerate(changes):
                    order = list(commands)
                    shift = index + (len(order) // 2 if name == "leaf" else 0)
                    order = order[shift % len(order):] + order[:shift % len(order)]
                    try:
                        path.write_text(original.replace(old, replacement))
                        row = {"source_sha256": hashlib.sha256(path.read_bytes()).hexdigest()}
                        for builder in order:
                            command = commands[builder]
                            if args.diagnostics and builder.startswith("bazel"):
                                command = [
                                    *command, f"--profile={output / f'{name}-{index}-{builder}.trace.gz'}",
                                    "--noslim_profile", "--experimental_collect_worker_data_in_profiler",
                                ]
                            log = output / f"{name}-{index}-{builder}.log"
                            row[builder] = run(command, log=log)
                            if builder in ("bazel", "bazel-global"):
                                summary = next(
                                    (line for line in log.read_text().splitlines() if " processes:" in line), ""
                                )
                                if not re.search(r"\b[1-9]\d* worker\b", summary):
                                    raise ValueError(f"{builder} did not compile the edit in a worker; see {log}")
                                if "disk cache hit" in summary or "remote cache hit" in summary:
                                    raise ValueError(f"{builder} retrieved a cached action; see {log}")
                        swift = read_citrus_report(output / f"{name}-{index}-{swift_builder}.log")
                        if swift.get("cache_bytes") is None:
                            raise ValueError("use a Citrus build with the bounded Swift cache")
                        row["citrus_hits"] = swift["hits"]
                        row["citrus_built"] = swift["built"]
                        row["citrus_hit_steps"] = sorted(
                            f"{step['module']}/{step['step']}" for step in swift["steps"] if step["outcome"] == "hit"
                        )
                        row["batch_reports"] = {
                            builder: read_citrus_report(output / f"{name}-{index}-{builder}.log")
                            for builder in order if builder.startswith("batch-")
                        }
                        samples.append(row)
                    finally:
                        path.write_text(original)
                    for builder in order:
                        run(commands[builder], log=output / f"reset-{name}-{index}-{builder}.log")
                measurements[name] = samples
            baseline = statistics.median(row[bazel_builder] for rows in measurements.values() for row in rows)
            pilot = statistics.median(row[swift_builder] for rows in measurements.values() for row in rows)
            model_path = Path(SCENARIOS["body"][0])
            model_source = model_path.read_text()
            artifact_checks = {}
            try:
                model_path.write_text(model_source + "\npublic func citrusPilotInterfaceProbe() -> Int { 1 }\n")
                for name, command in commands.items():
                    run(command, log=output / f"interface-{name}.log")
                interface_edit = read_citrus_report(output / f"interface-{swift_builder}.log")
                if args.verify_artifacts:
                    reference = global_startup if candidate else startup
                    execroot = Path(run([*reference, "info", "execution_root"], capture=True).strip())
                    for builder in commands:
                        if builder.startswith("batch-"):
                            artifact_checks[builder] = check_artifacts(
                                ActionGraph(queried), modules, execroot, scratch / f"out-{builder}"
                            )
                    if not candidate:
                        artifact_checks["citrus"] = check_artifacts(
                            ActionGraph(queried), modules, execroot, scratch / "out"
                        )
            finally:
                model_path.write_text(model_source)

            variants = {
                builder: {
                    "median_s": statistics.median(row[builder] for rows in measurements.values() for row in rows),
                    "body_median_s": statistics.median(row[builder] for row in measurements["body"]),
                    "leaf_median_s": statistics.median(row[builder] for row in measurements["leaf"]),
                }
                for builder in commands
            }
            if candidate:
                reference = min(baseline, variants["bazel-global"]["median_s"])
                expected_hits = {name for label, (name, _) in modules.items() if label != MODEL}
                changed_interface = {MODEL} | {label for label, (_, deps) in modules.items() if MODEL in deps}
                expected_rebuilds = {modules[label][0] for label in changed_interface}
                for builder, variant in variants.items():
                    if not builder.startswith("batch-"):
                        continue
                    variant["body_edit_reuses_dependents"] = all(
                        expected_hits.issubset({
                            step["module"]
                            for step in sample["batch_reports"][builder]["steps"]
                            if step["outcome"] == "hit"
                        })
                        for sample in measurements["body"]
                    )
                    interface = read_citrus_report(output / f"interface-{builder}.log")
                    variant["interface_edit_rebuilds_graph"] = expected_rebuilds == {
                        step["module"] for step in interface["steps"] if step["outcome"] == "built"
                    }
                    variant["improvement_vs_best_bazel"] = (reference - variant["median_s"]) / reference
                    variant["meets_20_percent"] = (
                        variant["improvement_vs_best_bazel"] >= 0.20
                        and variant["body_edit_reuses_dependents"]
                        and variant["interface_edit_rebuilds_graph"]
                        and (not args.verify_artifacts or artifact_checks[builder]["defined_symbols_equal"])
                        and not args.diagnostics
                    )
            report = {
                "commit": run(["git", "rev-parse", "HEAD"], capture=True).strip(),
                "toolchain": graph["toolchain"]["identity"],
                "citrus": run(["/usr/bin/env", "CITRUS_NO_PIN=1", str(citrus), "--version"], capture=True).strip(),
                "bazel_flags": bazel_flags,
                "roots": roots,
                "app_inventory": app_inventory,
                "diagnostic_instrumentation": args.diagnostics,
                "scenarios_seconds": measurements, "bazel_median_s": baseline, "citrus_median_s": pilot,
                "improvement": (baseline - pilot) / baseline, "meets_20_percent": pilot <= baseline * 0.8,
                "body_edit_reuses_dependent": all(
                    ({"TlkFiles/batch"} if args.global_bazel_only else {"TlkFiles/module", "TlkFiles/objects"})
                    .issubset(sample["citrus_hit_steps"])
                    for sample in measurements["body"]
                ),
                "interface_edit_rebuilds_both": {"TlkModel", "TlkFiles"}.issubset(
                    step["module"] for step in interface_edit["steps"] if step["outcome"] == "built"
                ),
                "variants": variants,
                "variant_failures": failures,
                "artifact_checks": artifact_checks,
                "disk_kib": {
                    name: int(run(["du", "-sk", str(scratch / name)], capture=True).split()[0])
                    for name in ("bazel", "out", "cache", "bazel-global", "bazel-local",
                                 *(f"{kind}-{builder}" for builder in commands if builder.startswith("batch-") for kind in ("out", "cache")))
                    if (scratch / name).is_dir()
                },
            }
            text = json.dumps(report, indent=2)
            (output / "report.json").write_text(text + "\n")
            print(json.dumps({"variants": variants, "disk_kib": report["disk_kib"]}, indent=2), flush=True)
        finally:
            if candidate:
                if args.bazel_local:
                    subprocess.run(local_startup + ["shutdown"], stdout=subprocess.DEVNULL, check=False)
                if global_startup != startup:
                    subprocess.run(global_startup + ["shutdown"], stdout=subprocess.DEVNULL, check=False)
            subprocess.run(startup + ["shutdown"], stdout=subprocess.DEVNULL, check=False)


if __name__ == "__main__":
    main()
