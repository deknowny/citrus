#!/usr/bin/env python3
"""Check configured Citrus action groups against a warm unsigned Bazel app."""

import argparse
from collections import Counter
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import sys
import time
from zipfile import ZipFile

from bazel_action_graph import ActionGraph
from ios_debug_swiftmodule import debugger_paths_match
from ios_linker_stubs import equivalent_objc_stubs
from ios_package_inventory import application, extensions
from ios_simulator_seal import catalog_seal_matches


spec = importlib.util.spec_from_file_location("native_plan", Path(__file__).with_name("ios-native-plan.py"))
native_plan = importlib.util.module_from_spec(spec)
spec.loader.exec_module(native_plan)


def timed(command, log):
    with log.open("wb") as stream:
        start = time.monotonic()
        result = subprocess.run(command, stdout=stream, stderr=subprocess.STDOUT)
        elapsed = time.monotonic() - start
    if result.returncode:
        raise RuntimeError(f"{command[0]} exited {result.returncode}; see {log.name}")
    return elapsed


def ipa_matches(reference, candidate):
    before = native_plan.artifact_contents(reference)
    after = native_plan.artifact_contents(candidate)
    if before == after:
        return True
    if before["execute_bits"] != after["execute_bits"]:
        return False
    old, new = before["entries"], after["entries"]
    differences = sorted(name for name in old.keys() | new.keys() if old.get(name) != new.get(name))
    return catalog_seal_matches(reference, candidate, differences)


def verify_fused_signing_recipe(plan, graph, reference, stage, target, comparisons):
    signer, = [action for action in plan["actions"] if action["label"] == target
               and action["outputs"][0].endswith(".ipa")]
    script = Path(signer["argv"][0]).relative_to(stage)
    result = comparisons[str(script)]
    if result["artifact_equal"]:
        raise ValueError(f"{target}: direct bundling did not change the signing recipe")
    bundle, = [action for action in graph.actions if graph.label(action) == target
               and action["mnemonic"] == "BundleApp"
               and any(path.name == "unprocessed_archive.zip" for path in graph.outputs(action))]
    tool, control = bundle["arguments"]
    if not tool.endswith("/bundletool/bundletool"):
        raise ValueError(f"{target}: unexpected Bazel bundling tool")
    expected = native_plan.direct_bundle_script((reference / script).read_bytes().decode(),
                                                sys.executable, "-B", control)
    if (result["reference_execute_bits"] == result["citrus_execute_bits"]
            and expected.encode() == (stage / script).read_bytes()):
        result["fused_signing_recipe_verified"] = True


def framework_stubs_match(path, result, reference, stage):
    located = Path(path)
    name = located.name
    original, built = reference / located, stage / located
    if name in {"TelegramUIFramework.zip", "unprocessed_archive.zip"}:
        if name == "unprocessed_archive.zip" and located.parent.name != "TelegramUIFramework-intermediates":
            return False
        binary = "TlkUI.framework/TlkUI"
        if result.get("different_entries") != [binary]:
            return False
        if result["reference_execute_bits"] != result["citrus_execute_bits"]:
            return False
        with ZipFile(original) as before, ZipFile(built) as after:
            return (before.getinfo(binary).external_attr == after.getinfo(binary).external_attr
                    and equivalent_objc_stubs(before.read(binary), after.read(binary)))
    if name not in {"TelegramUIFramework_bin", "TelegramUIFramework_lipobin.dylib"} and (
            name != "TlkUI" or located.parent.name != "TelegramUIFramework-intermediates"):
        return False
    if original.is_symlink() or built.is_symlink():
        if not original.is_symlink() or not built.is_symlink():
            return False
        if original.resolve().relative_to(reference.resolve()) != built.resolve().relative_to(stage.resolve()):
            return False
    elif result["reference_execute_bits"] != result["citrus_execute_bits"]:
        return False
    return equivalent_objc_stubs(original.read_bytes(), built.read_bytes())


def paired_body_edit(baseline, candidate, reference, stage, ipa, output):
    scenario = importlib.util.spec_from_file_location("swift_pilot", Path(__file__).with_name("swift-pilot.py"))
    pilot = importlib.util.module_from_spec(scenario)
    scenario.loader.exec_module(pilot)
    name, expected, replacements = pilot.SCENARIOS["body"]
    source = Path(name)
    original_bytes = source.read_bytes()
    original = original_bytes.decode()
    if original.count(expected) != 1 or not source.samefile(stage / source):
        raise ValueError(f"the configured app does not directly consume the pilot edit in {source}")
    # Keep the verified stage warm while preventing an earlier workflow from
    # supplying the exact three edits we are timing.
    commands = {"bazel_app": baseline, "citrus_app": [*candidate, "--cache", str(output / "body-artifacts")]}
    rows = []
    for index, replacement in enumerate(replacements):
        order = list(commands) if index % 2 == 0 else list(reversed(commands))
        edited = original.replace(expected, replacement).encode()
        sample = {"source_sha256": hashlib.sha256(edited).hexdigest()}
        try:
            source.write_bytes(edited)
            for builder in order:
                sample[builder] = timed(commands[builder], output / f"body-{index}-{builder}.log")
            bazel_log = (output / f"body-{index}-bazel_app.log").read_text()
            if not re.search(r"\b[1-9]\d* worker\b", bazel_log) or any(
                marker in bazel_log for marker in ("disk cache hit", "remote cache hit")
            ):
                raise ValueError("Bazel did not compile the body edit with its warm workers")
            candidate_report = json.loads((output / f"body-{index}-citrus_app.log").read_text())["ios"]
            if candidate_report["built"] == 0:
                raise ValueError("Citrus did not build any actions for the body edit")
            if not ipa_matches(reference / ipa, stage / ipa):
                raise ValueError("simulator IPA differs after the body edit")
            sample["citrus_built"] = candidate_report["built"]
            sample["citrus_reused"] = candidate_report["reused"]
            rows.append(sample)
        finally:
            source.write_bytes(original_bytes)
        for builder in order:
            timed(commands[builder], output / f"reset-{index}-{builder}.log")
    return {"source": name, "samples": rows, "preparation": "retained stage, fresh cache for edited outputs", "median": {
        builder: statistics.median(row[builder] for row in rows) for builder in commands
    }}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", required=True, type=Path)
    parser.add_argument("--citrus", required=True, type=Path)
    parser.add_argument("--llvm-bcanalyzer", type=Path, help="verify the local debug Swift module's execroot paths")
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--bazel-output-base", type=Path, help="reuse a reference build from a previous run")
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument("--phase", action="append", choices=tuple(native_plan.PHASES))
    scope.add_argument("--combined", action="store_true", help="run all supported simulator IPA actions in one stage")
    parser.add_argument("--body-edit", action="store_true", help="measure the pilot Swift edit in the combined app")
    parser.add_argument("--fuse-simulator-bundle", action="store_true", help="measure direct assembly into the signing directory")
    args = parser.parse_args()
    if args.body_edit and not args.combined:
        parser.error("--body-edit requires --combined")
    if args.fuse_simulator_bundle and not args.combined:
        parser.error("--fuse-simulator-bundle requires --combined")
    if "heavy" not in os.environ.get("CITRUS_LANE", "").split(","):
        parser.error("run through citrus lane run heavy --priority agent-check")
    output = args.output.resolve()
    output.mkdir(mode=0o700)
    inputs = json.loads((args.capture / "capture.json").read_text())
    graph = ActionGraph(json.loads((args.capture / "aquery.json").read_text()))
    version = json.loads(Path("versions.json").read_text())["bazel"].split(":")[0]
    bazel = Path(f"build-input/bazel-{version}-darwin-arm64").resolve(strict=True)
    binary = args.citrus.resolve(strict=True)
    cpus = [option for option in inputs["options"] if option.startswith("--ios_multi_cpus=")]
    if (inputs["target"] != "//Telegram:Telegram" or cpus != ["--ios_multi_cpus=sim_arm64"]
            or "--//Telegram:disableProvisioningProfiles" not in inputs["options"]):
        raise ValueError("the phase comparison requires the captured unsigned simulator configuration")
    bazel_output = args.bazel_output_base.resolve() if args.bazel_output_base else output / "bazel"
    startup = [str(bazel), f"--output_base={bazel_output}"]
    flags = [*inputs["options"], "--jobs=2", "--local_resources=memory=4096", "--remote_cache=", "--disk_cache="]
    baseline = [*startup, "build", inputs["target"], *flags]
    developer = os.environ.get("DEVELOPER_DIR") or subprocess.check_output(
        ["/usr/bin/xcode-select", "-p"], text=True
    ).strip()
    phases = args.phase or ["resources", "swift", "clang", "link", "bundles", "ipa"]
    groups = [("app", tuple(native_plan.PHASES))] if args.combined else [(phase, [phase]) for phase in phases]
    for _, group in groups:
        selected = native_plan.action_slice(graph, set(), group, app_target=inputs["target"])
        filelists = native_plan.linker_filelists(graph, selected)
        for index in selected:
            action = graph.actions[index]
            if action["mnemonic"] in native_plan.GENERATORS and not native_plan.has_module_map(graph, action):
                native_plan.written_content(action, list(map(str, graph.outputs(action))), filelists)
    results, replacements, candidates = {}, {}, []
    try:
        initial = timed(baseline, output / "prime-bazel.log")
        reference = Path(subprocess.check_output([*startup, "info", "execution_root"], text=True).strip())
        print(f"Bazel simulator app ready in {initial:.1f} seconds", flush=True)
        for phase, group in groups:
            stage = output / f"stage-{phase}"
            result = {}
            results[phase] = result
            try:
                selected = native_plan.action_slice(graph, set(), group, app_target=inputs["target"])
                if not selected:
                    result["skipped"] = "no actions in the simulator IPA dependency graph"
                    continue
                result["actions"] = len(selected)
                if args.combined:
                    original = native_plan.app_dependency_actions(graph, inputs["target"])
                    native_tl = native_plan.app_dependency_actions(graph, inputs["target"], native_swift_tl=True)
                    native_swift = native_plan.app_dependency_actions(
                        graph, inputs["target"], native_swift_tl=True, native_swift_driver=True,
                    )
                    native_apple = native_plan.app_dependency_actions(
                        graph, inputs["target"], native_swift_tl=True, native_swift_driver=True,
                        native_apple_tools=True,
                    )
                    native = native_plan.app_dependency_actions(
                        graph, inputs["target"], native_swift_tl=True, native_swift_driver=True,
                        native_apple_tools=True, native_rust=True,
                    )
                    result["native_swift_tl_removed_actions"] = len(original - native_tl)
                    result["native_swift_driver_removed_actions"] = len(native_tl - native_swift)
                    result["native_apple_tools_removed_actions"] = len(native_swift - native_apple)
                    result["native_rust_removed_actions"] = len(native_apple - native)
                    remaining = native - set(selected)
                    result["bazel_bootstrap_actions"] = dict(sorted(Counter(
                        graph.actions[index]["mnemonic"] for index in remaining
                    ).items()))
                plan = native_plan.stage_plan(
                    graph, reference, stage, set(), Path(developer), group, replacements,
                    app_target=inputs["target"], fuse_bundle=args.fuse_simulator_bundle,
                )
                plan_path = output / f"plan-{phase}.json"
                plan_path.write_text(json.dumps(plan, indent=2) + "\n")
                candidate = [
                    "/usr/bin/env", "CITRUS_NO_PIN=1", str(binary), "--json", "ios", "compile",
                    str(plan_path), "--root", str(stage), "--jobs", "2",
                ]
                prime = timed(candidate, output / f"prime-{phase}.log")
                measurements = {"bazel_app": [], "citrus_phase": []}
                for index in range(3):
                    pairs = [("bazel_app", baseline), ("citrus_phase", candidate)]
                    if index % 2:
                        pairs.reverse()
                    for name, command in pairs:
                        measurements[name].append(timed(command, output / f"{phase}-{name}-{index}.log"))
                comparisons = native_plan.compare(plan, reference, stage)
                if args.fuse_simulator_bundle:
                    verify_fused_signing_recipe(plan, graph, reference, stage, inputs["target"], comparisons)
                if phase in ("bundles", "app"):
                    result["extensions"] = {}
                    for index in selected:
                        action = graph.actions[index]
                        if action["mnemonic"] != "ProcessAndSign" or graph.rule(action) != "ios_extension":
                            continue
                        archive, = graph.outputs(action)
                        baseline_extensions = extensions(reference / archive)
                        candidate_extensions = extensions(stage / archive)
                        if len(baseline_extensions) != 1 or baseline_extensions != candidate_extensions:
                            raise ValueError(f"{graph.label(action)}: extension inventory differs")
                        result["extensions"][graph.label(action)] = candidate_extensions
                if phase in ("ipa", "app"):
                    ipa, = [name for name in comparisons if name.endswith(".ipa")]
                    baseline_app, candidate_app = application(reference / ipa), application(stage / ipa)
                    if baseline_app != candidate_app:
                        raise ValueError(f"{ipa}: application or embedded extension inventory differs")
                    built_extensions = result.get("extensions", results.get("bundles", {}).get("extensions", {}))
                    embedded = {bundle["bundle_id"] for bundle in candidate_app["extensions"].values()}
                    for owner, inventory in built_extensions.items():
                        if not {bundle["bundle_id"] for bundle in inventory.values()} <= embedded:
                            raise ValueError(f"{ipa}: missing extension from {owner}")
                    result["ipa"] = candidate_app
                    match = comparisons[ipa]
                    if not match["artifact_equal"] and ipa_matches(reference / ipa, stage / ipa):
                        match["simulator_catalog_seal_verified"] = True
                if args.llvm_bcanalyzer:
                    for name, match in comparisons.items():
                        if (not match["artifact_equal"] and Path(name).name == "_LocalDebugOptions.swiftmodule"
                                and match["reference_execute_bits"] == match["citrus_execute_bits"]
                                and debugger_paths_match(reference / name, stage / name, reference, stage,
                                                         args.llvm_bcanalyzer.resolve(strict=True))):
                            match["debugger_paths_verified"] = True
                for name, match in comparisons.items():
                    if not match["artifact_equal"] and framework_stubs_match(name, match, reference, stage):
                        match["equivalent_framework_stubs_verified"] = True
                matched = {name for name, match in comparisons.items()
                           if (match["artifact_equal"] or match.get("simulator_catalog_seal_verified")
                               or match.get("debugger_paths_verified")
                               or match.get("fused_signing_recipe_verified")
                               or match.get("equivalent_framework_stubs_verified"))}
                (output / f"parity-{phase}.json").write_text(json.dumps(comparisons, indent=2) + "\n")
                result.update(
                    actions=len(plan["actions"]), first_citrus_s=prime, outputs=len(comparisons),
                    matched=len(matched), warm=measurements,
                    median={name: statistics.median(values) for name, values in measurements.items()},
                    citrus_cache_bytes=json.loads((output / f"{phase}-citrus_phase-2.log").read_text())["ios"]["cache_bytes"],
                )
                candidates.append((phase, candidate))
                # Only equal outputs may feed the next action group.
                replacements.update((Path(name), stage / name) for name in matched)
            except (KeyError, ValueError, RuntimeError, subprocess.SubprocessError, OSError) as error:
                result["error"] = str(error)
            finally:
                print(f"{phase} {json.dumps(result)}", flush=True)
                (output / "report.json").write_text(json.dumps({
                    "bazel_app_prime_s": initial, "configuration": inputs, "phases": results,
                }, indent=2) + "\n")
        if any("error" in step or step.get("matched") != step.get("outputs") for step in results.values()):
            raise SystemExit("phase parity is incomplete; see report.json")
        if args.body_edit:
            report_path = output / "report.json"
            report = json.loads(report_path.read_text())
            ipa, = [name for action in plan["actions"] for name in action["outputs"] if name.endswith(".ipa")]
            report["paired_warm_body_edit"] = paired_body_edit(baseline, candidate, reference, stage, ipa, output)
            report_path.write_text(json.dumps(report, indent=2) + "\n")
        if not args.combined and phases == ["resources", "swift", "clang", "link", "bundles", "ipa"]:
            total = {"bazel_app": [], "citrus_checkpoints": []}
            for index in range(3):
                order = [("bazel_app", [("app", baseline)]), ("citrus_checkpoints", candidates)]
                if index % 2:
                    order.reverse()
                for name, commands in order:
                    start = time.monotonic()
                    for phase, command in commands:
                        timed(command, output / f"paired-{name}-{phase}-{index}.log")
                    total[name].append(time.monotonic() - start)
            report_path = output / "report.json"
            report = json.loads(report_path.read_text())
            report["paired_warm_no_change"] = {
                "seconds": total,
                "median": {name: statistics.median(samples) for name, samples in total.items()},
                "remaining_inputs": "Bazel-generated bootstrap artifacts in the configured execroot",
            }
            report_path.write_text(json.dumps(report, indent=2) + "\n")
    finally:
        subprocess.run([*startup, "shutdown"], stdout=subprocess.DEVNULL, check=False)


if __name__ == "__main__":
    main()
