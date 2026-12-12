#!/usr/bin/env python3
"""Stage configured iOS action groups for Citrus."""

import argparse
import hashlib
import json
import os
import plistlib
from pathlib import Path
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import zipfile

from bazel_action_graph import ActionGraph
from ios_archive import archive_digest
from ios_catalog import catalog_digest
from ios_clang_modules import has_module_map, module_map
from ios_graph_snapshot import SWIFT_TL_SCHEMA, SWIFT_TL_SOURCE, SWIFT_TL_TARGET, load_simulator_capture
from ios_host_tools import download_action, genrule_command, host_download_name, host_tool_action
from ios_macho import object_digest
from ios_rust import CPP_TOOLCHAIN_SCRIPTS, archive_command, archive_invocation, installed_tools
from ios_swift_sources import captured_swift_sources, current_swift_sources, refresh_swift_sources, swift_source_label


PHASES = {
    "swift": {"SwiftCompile", "SwiftCompileModuleInterface"},
    "clang": {"CppCompile", "ObjcCompile", "SwiftPrecompileCModule"},
    "resources": {"AssetCatalogCompile", "MetalCompile", "MetallibCompile", "XibCompile", "CopyPng",
                  "CompileInfoPlist", "CompileRootInfoPlist", "CompilePlist", "CompileStrings", "IntentGenerate", "Genrule",
                  "ProcessEntitlementsFiles", "ProcessSimulatorEntitlementsFile", "ProcessDEREntitlements"},
    "link": {"CppArchive", "CppLink", "ObjcLink", "CcStrip", "Rustc", "ObjcBinarySymbolStrip",
             "FrameworkSymbolScan", "FrameworkExportedSymbols"},
    "dsyms": {"DsymDwarf", "CompileDSYMInfoPlist", "DSYMBundleCopy"},
    "bundles": {"BundleApp", "ProcessAndSign"},
    "ipa": {"BundleApp", "ProcessAndSign", "SwiftStdlibCopy"},
    "provisioning": {"ExtractFromProvisioningProfile", "ProcessEntitlementsFiles", "ProcessDEREntitlements"},
}
SIMULATOR_PHASES = tuple(phase for phase in PHASES if phase not in {"dsyms", "provisioning"})
GENERATORS = {"FileWrite", "TemplateExpand"}
LINK_ALIASES = {"Symlink", "SolibSymlink"}
BUILD_NUMBER_PLIST = "//Telegram:BuildNumberInfoPlist"
FRAMEWORK_STRIP_TOOL = "//Telegram:StripFramework"
APP_VERSION_PLIST = "//Telegram:VersionInfoPlist"
APP_VERSION_PATTERN = re.compile(r"[0-9]+(?:\.[0-9]+){1,2}")
SWIFT_TL_BINARY = ".citrus-host-tools/SwiftTL"
SWIFT_TL_FILE_COUNT = 44
SWIFT_DRIVER_INPUT = Path(".citrus-host-tools/swiftc")
BUNDLE_DIRECTORY_TOOL = Path(".citrus-host-tools/ios_bundle_directory.py")
SWIFT_WRAPPER_PREFIX = "-Xwrapped-swift="
SWIFT_DRIVER_WRAPPER_FLAGS = {
    "-bazel-target-label", "-file-prefix-pwd-is-dot", "-macro-expansion-dir",
}
APPLE_RULES = Path("build-system/bazel-rules/rules_apple")
APPLE_SUPPORT = Path("build-system/bazel-rules/apple_support")
EXTERNAL_SOURCES = {
    "apple_support+": APPLE_SUPPORT,
    "rules_apple+": APPLE_RULES,
    "rules_swift+": Path("build-system/bazel-rules/rules_swift"),
}
APPLE_CROSSTOOL_RULES = {
    "exec_wrapped_clang.target_config", "exec_wrapped_clang_pp.target_config",
    "exec_libtool.target_config", "generate_layering_check_modulemap",
}
APPLE_PYTHON_TOOL_IMPORTS = {
    "bundletool": (),
    "codesigningtool": ("wrapper_common",),
    "plisttool": (),
    "provisioning_profile_tool": (),
    "swift_stdlib_tool": ("bitcode_strip", "wrapper_common"),
    "xctoolrunner": ("wrapper_common",),
}
APPLE_CODESIGN_LABEL = "@@rules_apple+//tools/codesigningtool:codesigningtool"
IOS_SDKS = {"iPhoneSimulator": "ios_sim_arm64", "iPhoneOS": "ios_arm64"}
DEVICE_BUILD_PHASES = ("swift", "clang", "resources", "link", "dsyms")
DEVICE_PACKAGE_PHASES = ("bundles", "ipa", "provisioning")
SIGNING_SUFFIXES = {".mobileprovision", ".profile_metadata", ".entitlements"}


def sdk_action(graph, action, sdk_platform):
    environment = action_environment(action)
    if environment.get("APPLE_SDK_PLATFORM") == sdk_platform:
        return True
    return any(len(path.parts) > 1 and path.parts[0] == "bazel-out" and path.parts[1].startswith(IOS_SDKS[sdk_platform])
               for path in graph.outputs(action))


def action_environment(action):
    return {entry["key"]: entry.get("value", "") for entry in action.get("environmentVariables", [])}


def swift_tl_generator(graph, action):
    return action["mnemonic"] == "Genrule" and graph.label(action) == SWIFT_TL_TARGET


def swift_driver_invocation(graph, action):
    if action["mnemonic"] != "SwiftCompile":
        return None
    environment = action_environment(action)
    if environment.get("APPLE_SDK_PLATFORM") not in IOS_SDKS or "TOOLCHAINS" in environment:
        return None
    argv = graph.swift_argv(action)
    if argv[1:2] != ["swiftc"] or not argv[0].endswith("/tools/worker/worker"):
        return None
    wrapped = {arg.removeprefix(SWIFT_WRAPPER_PREFIX).split("=", 1)[0]
               for arg in argv[2:] if arg.startswith(SWIFT_WRAPPER_PREFIX)}
    if wrapped <= SWIFT_DRIVER_WRAPPER_FLAGS:
        return argv
    return None


def tool_wrapper_inputs(tool):
    return {Path(tool), Path(tool + ".runfiles")}


def apple_tool_name(program):
    name = Path(program).name
    expected = ("rules_apple+", "tools", name, name)
    if (name == "environment_plist" or name in APPLE_PYTHON_TOOL_IMPORTS) and Path(program).parts[-4:] == expected:
        return name
    return None


def apple_crosstool_rule(graph, action):
    repo, _, rule = graph.label(action).partition(":")
    return action["mnemonic"] == "Genrule" and repo == "@@apple_support+//crosstool" and rule in APPLE_CROSSTOOL_RULES


def codesign_program(graph, action):
    if action["mnemonic"] == "ProcessAndSign":
        return next((path for path in graph.inputs(action) if apple_tool_name(path) == "codesigningtool"), None)
    return None


def replaced_bootstrap_inputs(graph, action, swift_driver=True, apple_tools=True, rust=True):
    driver = swift_driver_invocation(graph, action) if swift_driver else None
    excluded = tool_wrapper_inputs(driver[0]) if driver else set()
    program, *_ = action.get("arguments") or ("",)
    if apple_tools and apple_tool_name(program):
        excluded.update(tool_wrapper_inputs(program))
    signer = codesign_program(graph, action) if apple_tools else None
    if signer:
        excluded.update(tool_wrapper_inputs(str(signer)))
    rust_command = archive_invocation(graph, action) if rust else None
    if rust_command:
        excluded.update(rust_command[1])
    return excluded


def archive_actions(graph, target, sdk_platform):
    return [
        (index, path) for index, action in enumerate(graph.actions)
        if graph.label(action) == target and action["mnemonic"] == "ProcessAndSign"
        and sdk_action(graph, action, sdk_platform)
        for path in graph.outputs(action) if path.suffix == ".ipa"
    ]


def app_dependency_actions(graph, target, native_swift_tl=False, native_swift_driver=False, native_apple_tools=False,
                           native_rust=False, sdk_platform="iPhoneSimulator"):
    final = [index for index, _ in archive_actions(graph, target, sdk_platform)]
    if len(final) != 1:
        raise ValueError(f"expected a single {sdk_platform} IPA action for {target}, found {len(final)}")
    seen = set()
    while final:
        index = final.pop()
        if index in seen:
            continue
        seen.add(index)
        action = graph.actions[index]
        if native_swift_tl and swift_tl_generator(graph, action):
            continue
        excluded = replaced_bootstrap_inputs(
            graph, action, swift_driver=native_swift_driver, apple_tools=native_apple_tools, rust=native_rust,
        )
        final.extend(producer for artifact in graph.input_ids(action)
                     if not excluded or graph.artifact(artifact) not in excluded
                     for producer in graph.producers.get(artifact, ()))
    return seen


def device_symbol_actions(graph, target):
    archives = archive_actions(graph, target, "iPhoneOS")
    if len(archives) != 1:
        raise ValueError(f"expected a single iPhoneOS IPA action for {target}, found {len(archives)}")
    symbol_root = archives[0][1].parent / "dSYMs"
    pending = [
        index for index, action in enumerate(graph.actions) if action["mnemonic"] == "DSYMBundleCopy"
        and any(symbol_root in path.parents for path in graph.outputs(action))
    ]
    if not pending:
        raise ValueError(f"no iPhoneOS dSYM bundles for {target}")
    selected = set(pending)
    while pending:
        action = graph.actions[pending.pop()]
        for artifact in graph.input_ids(action):
            path = graph.artifact(artifact)
            if path.suffix in SIGNING_SUFFIXES:
                raise ValueError(f"device dSYM action depends on signing material: {path}")
            for index in graph.producers.get(artifact, ()):
                if index not in selected and graph.actions[index]["mnemonic"] in PHASES["dsyms"]:
                    selected.add(index)
                    pending.append(index)
    return selected


def linker_filelists(graph, selected):
    lists = {}
    for index in selected:
        action = graph.actions[index]
        if action["mnemonic"] != "ObjcLink":
            continue
        argv = action.get("arguments", [])
        if "-filelist" not in argv:
            continue
        filelist = argv[argv.index("-filelist") + 1]
        for parameter in action.get("paramFiles", []):
            if parameter["execPath"] == filelist:
                lists[filelist] = "".join(f"{line}\n" for line in parameter["arguments"])
    return lists


def action_slice(graph, labels, phases, app_target=None, sdk_platform="iPhoneSimulator", without_signing=False):
    available = (app_dependency_actions(graph, app_target, sdk_platform=sdk_platform)
                 if app_target else range(len(graph.actions)))
    if "dsyms" in phases:
        if not app_target or sdk_platform != "iPhoneOS":
            raise ValueError("the dsyms phase requires a configured iPhoneOS app target")
        available |= device_symbol_actions(graph, app_target)
    main = app_target or "//Telegram:Telegram"
    eligible = {
        index for index in available
        if sdk_action(graph, graph.actions[index], sdk_platform)
        and any(
            graph.actions[index]["mnemonic"] in PHASES[phase]
            and (phase != "bundles" or graph.label(graph.actions[index]) != main)
            and (phase != "ipa" or graph.label(graph.actions[index]) == main)
            for phase in phases
        )
    }
    if without_signing:
        eligible = {index for index in eligible if graph.actions[index]["mnemonic"] not in PHASES["provisioning"]}
    if "resources" in phases:
        eligible.update(
            index for index in available
            if graph.actions[index]["mnemonic"] == "Action"
            and graph.label(graph.actions[index]).endswith("//apple/internal:environment_plist_ios")
            and sdk_action(graph, graph.actions[index], sdk_platform)
        )
    if "link" in phases and labels:
        eligible.update(
            index for index in available
            if graph.label(graph.actions[index]) in labels
            and (host_tool_action(graph, graph.actions[index]) or apple_crosstool_rule(graph, graph.actions[index]))
        )
    selected = {
        index for index in eligible
        if not labels or graph.label(graph.actions[index]) in labels
    }
    missing = labels - {graph.label(graph.actions[index]) for index in selected}
    if missing:
        raise ValueError(f"no configured {sdk_platform} actions for {sorted(missing)}")
    release_link = any(graph.actions[index]["mnemonic"] == "ObjcBinarySymbolStrip" for index in selected)
    filelists = linker_filelists(graph, selected)
    if "link" in phases:
        # rules_apple connects a link result to consumers through one or more
        # symlinks. Include those aliases so consumers see the staged binary.
        generated = {
            artifact for index in selected for artifact in graph.actions[index].get("outputIds", [])
        }
        aliases = {
            index: graph.input_ids(graph.actions[index]) for index in available
            if graph.actions[index]["mnemonic"] in LINK_ALIASES
            and sdk_action(graph, graph.actions[index], sdk_platform)
        }
        while added := {index for index, inputs in aliases.items() if len(inputs) == 1 and inputs <= generated}:
            for index in added:
                del aliases[index]
                selected.add(index)
                generated.update(graph.actions[index].get("outputIds", []))
    pending = list(selected)
    while pending:
        action = graph.actions[pending.pop()]
        if swift_tl_generator(graph, action):
            continue
        excluded = replaced_bootstrap_inputs(graph, action)
        for artifact in graph.input_ids(action):
            if excluded and graph.artifact(artifact) in excluded:
                continue
            producers = graph.producers.get(artifact, [])
            if len(producers) != 1 or producers[0] in selected:
                continue
            index = producers[0]
            producer = graph.actions[index]
            if (
                index in eligible or apple_crosstool_rule(graph, producer) or has_module_map(graph, producer)
                or host_tool_action(graph, producer)
                or (producer["mnemonic"] == "Genrule" and graph.label(producer) == FRAMEWORK_STRIP_TOOL)
                or ((sdk_platform == "iPhoneOS" or release_link) and producer["mnemonic"] in LINK_ALIASES
                    and len(graph.input_ids(producer)) == 1)
                or (
                    producer["mnemonic"] in GENERATORS
                    and ("fileContents" in producer or "templateContent" in producer
                         or any(str(output) in filelists for output in graph.outputs(producer)))
                )
            ):
                selected.add(index)
                pending.append(index)
    return sorted(selected)


def device_build_actions(graph, target):
    selected = action_slice(graph, set(), DEVICE_BUILD_PHASES, target, sdk_platform="iPhoneOS", without_signing=True)
    if any(path.suffix in SIGNING_SUFFIXES for index in selected for path in graph.inputs(graph.actions[index])):
        raise ValueError("the iPhone compile graph depends on signing material")
    return selected


def written_content(action, outputs, filelists):
    if len(outputs) != 1:
        raise ValueError("the configured write must declare one output")
    if outputs[0] in filelists:
        return filelists[outputs[0]]
    if action["mnemonic"] == "FileWrite":
        return action["fileContents"]
    content = action["templateContent"]
    for substitution in action.get("substitutions", []):
        # Bazel's protobuf JSON omits empty replacement strings.
        content = content.replace(substitution["key"], substitution.get("value", ""))
    return content


def written_file(action, outputs, reference, filelists):
    content = written_content(action, outputs, filelists)
    executable = (bool((reference / outputs[0]).stat().st_mode & 0o111)
                  if reference is not None else content.startswith("#!"))
    return {"content": content, "executable": executable}


def build_number_plist(content, build_number):
    plist = plistlib.loads(content.encode())
    if not isinstance(plist, dict) or set(plist) != {"CFBundleVersion"}:
        raise ValueError("the captured build-number plist has changed format")
    old_number = plist.get("CFBundleVersion")
    if not isinstance(old_number, str) or not old_number.isascii() or not old_number.isdecimal():
        raise ValueError("the captured build-number plist has changed format")
    marker = f"<string>{old_number}</string>"
    if content.count(marker) != 1:
        raise ValueError("the captured build-number plist has no unique version field")
    return content.replace(marker, f"<string>{build_number}</string>", 1)


def swift_tl_actions(checkout, stage, outputs, tools_env):
    source_files = sorted(path.relative_to(checkout) for path in (checkout / SWIFT_TL_SOURCE).rglob("*.swift")
                          if path.is_file())
    if SWIFT_TL_SOURCE / "main.swift" not in source_files:
        raise ValueError(f"missing SwiftTL sources in {checkout}")
    if not (checkout / SWIFT_TL_SCHEMA).is_file():
        raise ValueError(f"missing {SWIFT_TL_SCHEMA} in {checkout}")
    generated = next((Path(name).parent for name in outputs if Path(name).name == "Api0.swift"), None)
    if generated is None:
        raise ValueError(f"{SWIFT_TL_TARGET}: missing configured Api0.swift output")
    expected = {generated / f"Api{index}.swift" for index in range(SWIFT_TL_FILE_COUNT)}
    fixtures = generated / "Tests/SchemaFixtures.swift"
    expected.update((generated / "TLApiSchemaData.swift", fixtures, fixtures.with_name("SchemaAccessorProbes.swift")))
    if set(map(Path, outputs)) != expected:
        raise ValueError(f"{SWIFT_TL_TARGET}: configured output list changed")
    swiftc = subprocess.check_output(["/usr/bin/xcrun", "--find", "swiftc"], env=tools_env, text=True).strip()
    sdk = subprocess.check_output(
        ["/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-path"], env=tools_env, text=True,
    ).strip()
    sources = list(map(str, source_files))
    compiler = {
        "label": "//build-system/SwiftTL:SwiftTL",
        "argv": [swiftc, "-sdk", sdk, "-module-name", "SwiftTL", "-swift-version", "5", "-O",
                 "-whole-module-optimization", "-j", "2", "-lz", *sources, "-o", SWIFT_TL_BINARY],
        "env": {"DEVELOPER_DIR": tools_env["DEVELOPER_DIR"]},
        "inputs": sources,
        "outputs": [SWIFT_TL_BINARY],
    }
    generator = {
        "label": SWIFT_TL_TARGET,
        "argv": [str(stage / SWIFT_TL_BINARY), str(SWIFT_TL_SCHEMA), str(generated),
                 f"--swift-file-count={SWIFT_TL_FILE_COUNT}", f"--schema-data-output={generated}",
                 f"--fixtures-output={fixtures}"],
        "inputs": [SWIFT_TL_BINARY, str(SWIFT_TL_SCHEMA)],
        "outputs": outputs,
        # Match the configured Genrule's output modes without reading Bazel's execroot.
        "execute_bits": dict.fromkeys(outputs, 0o111),
    }
    return (compiler, generator), {*source_files, SWIFT_TL_SCHEMA}


def swift_driver_command(swiftc, configured, stage, developer_dir, sdk, env):
    argv = [swiftc]
    toolchain = str(Path(swiftc).parents[2])
    for arg in configured[2:]:
        if arg == SWIFT_WRAPPER_PREFIX + "-file-prefix-pwd-is-dot":
            argv.extend(("-file-prefix-map", f"{stage.resolve()}=."))
        elif arg.startswith(SWIFT_WRAPPER_PREFIX + "-macro-expansion-dir="):
            macro_dir = Path(arg.removeprefix(SWIFT_WRAPPER_PREFIX + "-macro-expansion-dir="))
            if not macro_dir.parts or macro_dir.is_absolute() or ".." in macro_dir.parts:
                raise ValueError(f"invalid Swift macro expansion path {macro_dir}")
            env["TMPDIR"] = str(macro_dir)
        elif not arg.startswith(SWIFT_WRAPPER_PREFIX):
            argv.append(arg.replace("__BAZEL_XCODE_DEVELOPER_DIR__", str(developer_dir))
                        .replace("__BAZEL_XCODE_SDKROOT__", sdk)
                        .replace("__BAZEL_SWIFT_TOOLCHAIN_PATH__", toolchain))
    if "TMPDIR" in env:
        # Citrus removes stale outputs before invoking the tool. Create the
        # macro expansion output directory at the same point as the worker.
        return ["/bin/sh", "-ec", 'mkdir -p "$TMPDIR"; exec "$@"', "swiftc", *argv]
    return argv


def apple_tool_command(name, argv, inputs, checkout, env):
    extension = ".sh" if name == "environment_plist" else ".py"
    tool = APPLE_RULES / "tools" / name / (name + extension)
    if not (checkout / tool).is_file():
        raise ValueError(f"missing checked out Apple tool {tool}")
    captured_source = Path("external", *Path(argv[0]).parts[-4:]).with_suffix(extension)
    inputs.difference_update(tool_wrapper_inputs(argv[0]) | {captured_source})
    sources = {tool}
    if name == "environment_plist":
        # The script writes BuildMachineOSBuild into the plist. Include it in
        # the action key when two runners use the same Xcode on different macOS builds.
        env["CITRUS_BUILD_MACHINE_OS_BUILD"] = subprocess.check_output(
            ["/usr/bin/sw_vers", "-buildVersion"], text=True,
        ).strip()
        launcher = ["/bin/bash"]
    else:
        env["PYTHONPATH"] = str(APPLE_RULES)
        launcher = [sys.executable, "-B"]
        for package in APPLE_PYTHON_TOOL_IMPORTS[name]:
            sources.update(path.relative_to(checkout) for path in
                           (checkout / APPLE_RULES / "tools" / package).glob("*.py"))
    inputs.update(sources)
    return [*launcher, str(tool), *argv[1:]], sources


def codesign_launcher(program, checkout):
    env = {}
    argv, sources = apple_tool_command("codesigningtool", [str(program)], set(), checkout, env)
    content = f'#!/bin/sh\nexport PYTHONPATH={shlex.quote(env["PYTHONPATH"])}\nexec {shlex.join(argv)} "$@"\n'
    return {
        "label": APPLE_CODESIGN_LABEL,
        "write": {"content": content, "executable": True},
        "inputs": [],
        "outputs": [str(program)],
    }, sources


def checkout_source(checkout, relative):
    if relative.parts[0] == "external":
        if len(relative.parts) > 2 and relative.parts[1] in EXTERNAL_SOURCES:
            return checkout / EXTERNAL_SOURCES[relative.parts[1]] / Path(*relative.parts[2:])
    elif relative.parts[0] != "bazel-out":
        return checkout / relative
    return None


def stage_input(relative, reference, stage, replacements, materialize=False, *, checkout=None):
    source = reference / relative if reference is not None else None
    for parent in (relative, *relative.parents):
        if parent in replacements:
            source = replacements[parent] / relative.relative_to(parent)
            break
    if source is None and checkout is not None:
        source = checkout_source(checkout, relative)
    if source is None or not source.exists():
        raise ValueError(f"missing compiler input {relative}")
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
    if materialize and source.is_file():
        shutil.copy2(source, destination)
    else:
        destination.symlink_to(source)


def direct_bundle_script(content, python, mode, control):
    unpack = 'unzip -qq -d "$WORK_DIR" "$UNPROCESSED_ARCHIVE_PATH"'
    test_archive = 'unzip -t -qq "$OUTPUT_PATH"'
    if content.count(unpack) != 1 or content.count(test_archive) != 1 or "readonly SHOULD_VERIFY=1\n" not in content:
        raise ValueError("the simulator signing recipe has changed")
    tool = [python, mode, str(BUNDLE_DIRECTORY_TOOL)]
    assemble = shlex.join([*tool, control]) + ' "$WORK_DIR"'
    verify = shlex.join([*tool, "--verify"]) + ' "$OUTPUT_PATH"'
    return (
        content.replace(unpack, assemble).replace(test_archive, verify)
        .replace("Verify the CRC checksums in the zip file by running unzip -t", "Verify the CRC of each archive entry")
    )


def fuse_simulator_bundle(actions, stage, target):
    bundle, = [row for row in actions if row["label"] == target and row["outputs"][0].endswith("/unprocessed_archive.zip")]
    signer, = [row for row in actions if row["label"] == target and row["outputs"][0].endswith(".ipa")]
    archive, = bundle["outputs"]
    if archive not in signer["inputs"] or any(archive in row["inputs"] for row in actions if row is not signer):
        raise ValueError("the unsigned application archive has another consumer")
    python, mode, tool, control = bundle["argv"]
    if mode != "-B" or not tool.endswith("/bundletool/bundletool.py"):
        raise ValueError("unexpected simulator bundle tool")
    script = Path(signer["argv"][0]).relative_to(stage)
    generated, = [row for row in actions if row["outputs"] == [str(script)] and "write" in row]
    generated["write"]["content"] = direct_bundle_script(
        generated["write"]["content"], python, mode, control,
    )
    inputs = (set(signer["inputs"]) - {archive}) | set(bundle["inputs"]) | {str(BUNDLE_DIRECTORY_TOOL)}
    signer["inputs"] = sorted(inputs)
    signer["env"] = {**bundle["env"], **signer["env"]}
    actions.remove(bundle)


def preserve_generated_resource_permissions(graph, selected, actions):
    """Match the bundle modes of resources materialized by Bazel actions."""
    resources = {
        path for index in selected if graph.actions[index]["mnemonic"] in PHASES["resources"]
        for path in graph.outputs(graph.actions[index])
    }
    writes = {name: action["write"] for action in actions if "write" in action for name in action["outputs"]}
    for index in selected:
        action = graph.actions[index]
        if action["mnemonic"] != "BundleApp":
            continue
        _, control = action["arguments"]
        generated = writes[control]
        contents = json.loads(generated["content"])
        changed = False
        for file in contents.get("bundle_merge_files", []):
            path = Path(file["src"])
            if not file.get("executable", False) and any(parent in resources for parent in (path, *path.parents)):
                file["executable"] = True
                changed = True
        if changed:
            generated["content"] = json.dumps(contents, separators=(",", ":"))


def stage_plan(graph, reference, stage, labels, developer_dir, phases=("clang",), replacements=None,
               app_target=None, sdk_platform="iPhoneSimulator", device_phase=None, build_number=None, app_version=None,
               reuse_capture=False, fuse_bundle=False):
    if device_phase:
        sdk_platform = "iPhoneOS"
    if device_phase == "build":
        selected = device_build_actions(graph, app_target)
    else:
        device_phases = {"package": DEVICE_PACKAGE_PHASES, "symbols": ("dsyms",)}
        selected = action_slice(graph, labels, device_phases.get(device_phase, phases), app_target, sdk_platform)
    if not selected:
        raise ValueError(f"the configured {sdk_platform} graph contains no selected actions")
    build_number_action = None
    if build_number is not None:
        number_actions = [index for index in selected if graph.label(graph.actions[index]) == BUILD_NUMBER_PLIST]
        if build_number < 1 or len(number_actions) != 1 or graph.actions[number_actions[0]]["mnemonic"] != "FileWrite":
            raise ValueError("a new build number requires the app's build-number plist action")
        build_number_action, = number_actions
    app_version_action = None
    if app_version is not None:
        version_actions = [index for index in selected if graph.label(graph.actions[index]) == APP_VERSION_PLIST]
        if not APP_VERSION_PATTERN.fullmatch(app_version) or len(version_actions) != 1:
            raise ValueError("a new app version requires the app's marketing-version plist action")
        app_version_action, = version_actions
        version_action = graph.actions[app_version_action]
        if (version_action["mnemonic"] != "Genrule" or
                [path.name for path in graph.outputs(version_action)] != ["VersionInfoPlist.plist"] or
                Path("versions.json") not in set(graph.inputs(version_action))):
            raise ValueError("the configured marketing-version plist action has changed")
    staged_outputs = {
        output for index in selected for output in graph.outputs(graph.actions[index])
    }
    signers = {
        signer for index in selected if (signer := codesign_program(graph, graph.actions[index]))
    }
    staged_outputs.update(signers)
    downloads = {
        path: name for index in selected if host_tool_action(graph, graph.actions[index])
        for path in graph.inputs(graph.actions[index]) if (name := host_download_name(path))
    }
    staged_outputs.update(downloads)
    tools_env = {"PATH": "/usr/bin:/bin", "DEVELOPER_DIR": str(developer_dir)}
    sdk = subprocess.check_output(
        ["/usr/bin/xcrun", "--sdk", sdk_platform.lower(), "--show-sdk-path"],
        env=tools_env, text=True,
    ).strip()
    actions = []
    inputs_to_stage = set()
    catalog_files = set()
    native_sources = set()
    swift_tl_staged = False
    sdk_aliases = set()
    swiftc = None
    rust_tools = None
    rust_tool_inputs = {}
    mac_sdk = None
    crosstool_sources = {}
    signer_inputs = {}
    checkout = Path.cwd()
    if downloads:
        manifest = (checkout / "MODULE.bazel").read_text()
        actions.extend(download_action(name, path, manifest) for path, name in sorted(downloads.items()))
    for signer in sorted(signers):
        wrapper, sources = codesign_launcher(signer, checkout)
        actions.append(wrapper)
        signer_inputs[signer] = sources
        native_sources.update(sources)
    filelists = linker_filelists(graph, selected)
    for index in selected:
        action = graph.actions[index]
        inputs = set(graph.inputs(action))
        if graph.label(action) == "//third-party/libvpx:libvpx_build":
            inputs = {path for path in inputs if ".git" not in path.parts}
        if action["mnemonic"] == "AssetCatalogCompile":
            # actool's Icon Composer reader requires regular files inside
            # .icon packages. Use the same layout for asset catalogs.
            catalog_files.update(path for path in inputs if any(
                parent.suffix in {".icon", ".xcassets"} for parent in path.parents
            ))
        outputs = sorted(map(str, graph.outputs(action)))
        if swift_tl_generator(graph, action):
            (compiler, generator), sources = swift_tl_actions(checkout, stage, outputs, tools_env)
            if not swift_tl_staged:
                actions.append(compiler)
                native_sources.update(sources)
                swift_tl_staged = True
            actions.append(generator)
            continue
        record = {"label": graph.label(action), "outputs": outputs}
        if index == app_version_action:
            content = plistlib.dumps({"CFBundleShortVersionString": app_version}).decode()
            record["write"] = {"content": content, "executable": False}
            inputs.clear()
        elif has_module_map(graph, action):
            output, = outputs
            record["write"] = {"content": module_map(graph.label(action), Path(output), checkout), "executable": True}
        elif action["mnemonic"] in GENERATORS:
            record["write"] = written_file(action, outputs, reference, filelists)
            if index == build_number_action:
                record["write"]["content"] = build_number_plist(record["write"]["content"], build_number)
        elif action["mnemonic"] in LINK_ALIASES:
            target, = inputs
            record["link"] = str(target)
        else:
            env = action_environment(action)
            if action["mnemonic"] in PHASES["link"] - {"Rustc"}:
                launched = graph.argv(action)
                inputs.difference_update(path for path in CPP_TOOLCHAIN_SCRIPTS
                                         if not any(str(path) in arg for arg in launched))
            signer = codesign_program(graph, action)
            if signer:
                inputs.discard(Path(str(signer) + ".runfiles"))
                inputs.discard(Path("external/rules_apple+/tools/codesigningtool/codesigningtool.py"))
                inputs.update(signer_inputs[signer])
                env["CITRUS_CODESIGN_PYTHON"] = sys.version
            if apple_crosstool_rule(graph, action):
                if mac_sdk is None:
                    mac_sdk = subprocess.check_output(
                        ["/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-path"], env=tools_env, text=True,
                    ).strip()
                env.update(DEVELOPER_DIR=str(developer_dir), SDKROOT=mac_sdk)
                root = Path("external/apple_support+")
                crosstool_sources.update((path, checkout / APPLE_SUPPORT / path.relative_to(root)) for path in inputs)
            elif env.get("APPLE_SDK_PLATFORM"):
                # Bazel's Apple wrapper resolves these for Apple tool
                # actions. Generic Genrules configure their own SDK.
                env.update(DEVELOPER_DIR=str(developer_dir), SDKROOT=sdk)
            driver = swift_driver_invocation(graph, action)
            rust = archive_invocation(graph, action)
            if rust:
                configured, replaced = rust
                if rust_tools is None:
                    rust_tools = installed_tools(checkout, tools_env)
                argv, tool_inputs = archive_command(configured, rust_tools, stage, env)
                rust_tool_inputs.update(tool_inputs)
                inputs.difference_update(replaced)
                native_sources.update(path for path in inputs if path.parts[0] not in {"external", "bazel-out"})
                inputs.update(tool_inputs)
            elif driver:
                if swiftc is None:
                    swiftc = subprocess.check_output(
                        ["/usr/bin/xcrun", "--find", "swiftc"], env=tools_env, text=True,
                    ).strip()
                inputs.difference_update(tool_wrapper_inputs(driver[0]))
                inputs.add(SWIFT_DRIVER_INPUT)
                argv = swift_driver_command(swiftc, driver, stage, developer_dir, sdk, env)
                version = env.get("XCODE_VERSION_OVERRIDE", "").replace(".", "_")
                sdk_aliases.add(f"__bazel_developer_dir_{version}" if version else "__bazel_developer_dir")
            else:
                argv = graph.swift_argv(action) if action["mnemonic"] in PHASES["swift"] else graph.argv(action)
                if action["mnemonic"] == "Genrule":
                    argv = genrule_command(argv, inputs)
                if host_tool_action(graph, action):
                    native_sources.update(path for path in inputs if path.parts[0] == "third-party")
                apple_tool = apple_tool_name(argv[0])
                if apple_tool:
                    argv, sources = apple_tool_command(apple_tool, argv, inputs, checkout, env)
                    native_sources.update(sources)
                else:
                    program = Path(argv[0])
                    if not program.is_absolute():
                        inputs.add(program)
                        argv[0] = str(stage / program)
            output_modes = {}
            if reference is not None:
                for name in outputs:
                    original = reference / name
                    files = original.rglob("*") if original.is_dir() and not original.is_symlink() else (original,)
                    for path in files:
                        if path.is_file() and not path.is_symlink():
                            output_modes[str(path.relative_to(reference))] = stat.S_IMODE(path.stat().st_mode) & 0o777
            elif graph.label(action) == FRAMEWORK_STRIP_TOOL:
                output_modes = dict.fromkeys(outputs, 0o555)
            record.update(argv=argv, env=env, output_modes=output_modes)
        inputs_to_stage.update(path for path in inputs
                               if not any(parent in staged_outputs for parent in (path, *path.parents)))
        record["inputs"] = sorted(map(str, inputs))
        actions.append(record)

    if reuse_capture:
        planned_labels = {action["label"] for action in actions}
        for module, captured_sources in captured_swift_sources(graph, checkout).items():
            label = swift_source_label(module)
            if label not in planned_labels:
                continue
            current_sources = current_swift_sources(checkout, module)
            if set(current_sources) == captured_sources.keys():
                continue
            if reference is not None:
                raise ValueError(f"{label}: stage without a reference execroot after changing the source list")
            refresh_swift_sources(actions, module, captured_sources, current_sources)
            inputs_to_stage.difference_update(map(Path, captured_sources.keys() - set(current_sources)))
            inputs_to_stage.update(map(Path, set(current_sources) - captured_sources.keys()))

    stage.mkdir(mode=0o700)
    if reference is None and sdk_platform == "iPhoneSimulator":
        preserve_generated_resource_permissions(graph, selected, actions)
    if fuse_bundle:
        fuse_simulator_bundle(actions, stage, app_target)
        tool = stage / BUNDLE_DIRECTORY_TOOL
        tool.parent.mkdir(exist_ok=True)
        shutil.copyfile(Path(__file__).with_name(tool.name), tool)
    for artifact in sorted(native_sources):
        stage_input(artifact, checkout, stage, {})
    for artifact in sorted(inputs_to_stage - native_sources - {SWIFT_DRIVER_INPUT} - rust_tool_inputs.keys(),
                           key=lambda path: (len(path.parts), path)):
        if artifact in crosstool_sources:
            stage_input(artifact, checkout, stage, crosstool_sources)
        else:
            stage_input(artifact, reference, stage, replacements or {}, materialize=artifact in catalog_files,
                        checkout=checkout)
    if swiftc is not None:
        (stage / SWIFT_DRIVER_INPUT.parent).mkdir(parents=True, exist_ok=True)
        (stage / SWIFT_DRIVER_INPUT).symlink_to(swiftc)
    for relative, source in sorted(rust_tool_inputs.items()):
        (stage / relative.parent).mkdir(parents=True, exist_ok=True)
        (stage / relative).symlink_to(source)
    for name in sorted(sdk_aliases):
        (stage / name).symlink_to(developer_dir, target_is_directory=True)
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


def verify_pcm_consumers(plan, reference, stage):
    producers = {
        output: action for action in plan["actions"] for output in action["outputs"]
        if output.endswith(".pcm")
    }
    inputs = {path for action in plan["actions"] for path in action["inputs"]}
    verified = {}
    with tempfile.TemporaryDirectory(prefix="citrus-pcm-consumers-") as directory:
        probe = Path(directory)
        header = probe / "Probe.h"
        modulemap = probe / "module.modulemap"
        # Compiling the leaf's consumer also loads its transitive PCM inputs.
        for path in sorted(producers.keys() - inputs):
            action = producers[path]
            command = action["argv"].copy()
            name_index = command.index("-module-name") + 1
            module = command[name_index]
            command[name_index] = "CitrusPCMProbe"
            modulemap.write_text(f'module CitrusPCMProbe {{ header "Probe.h" use {module} export * }}\n')
            original_map = command[-1]
            if not original_map.endswith(".modulemap"):
                raise ValueError(f"{module}: missing PCM module map")
            command[-1:] = [
                "-Xcc", f"-fmodule-map-file={original_map}",
                "-Xcc", f"-fmodule-file={module}={path}", str(modulemap),
            ]
            header.write_text(
                "#import <CoreData/CoreData.h>\ntypedef NSManagedObject *CitrusManagedObject;\n"
                if module == "CoreData" else f"@import {module};\n"
            )
            for label, root in (("bazel", reference), ("citrus", stage)):
                output = probe / f"{label}-{module}.pcm"
                command[command.index("-o") + 1] = str(output)
                subprocess.run(
                    command, cwd=root, env={"PATH": "/usr/bin:/bin", **action["env"]}, check=True,
                )
                if not output.is_file() or output.stat().st_size == 0:
                    raise ValueError(f"{label} {module}: compiler did not emit the consumer PCM")
            verified[path] = module
    return verified


def digest(path):
    if path.suffix == ".a":
        return archive_digest(path)
    if path.suffix == ".o":
        return object_digest(path)
    if path.suffix == ".car":
        return catalog_digest(path)
    if path.suffix == ".plist":
        with path.open("rb") as stream:
            value = plistlib.load(stream)
        return hashlib.sha256(plistlib.dumps(value, fmt=plistlib.FMT_BINARY)).hexdigest()
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def artifact_contents(path):
    if path.is_symlink():
        return {"link": str(path.readlink())}
    executable = stat.S_IMODE(path.stat().st_mode) & 0o111
    if path.is_dir():
        return {
            "children": {child.name: artifact_contents(child) for child in sorted(path.iterdir())},
        }
    if path.suffix in (".zip", ".ipa"):
        with zipfile.ZipFile(path) as archive:
            entries = {}
            for entry in archive.infolist():
                if entry.filename in entries:
                    raise ValueError(f"{path.name}: duplicate archive entry {entry.filename}")
                with archive.open(entry) as stream:
                    if entry.filename.endswith(".car"):
                        with tempfile.NamedTemporaryFile(suffix=".car") as catalog:
                            shutil.copyfileobj(stream, catalog)
                            catalog.flush()
                            file_digest = catalog_digest(catalog.name)
                    else:
                        file_digest = hashlib.file_digest(stream, "sha256").hexdigest()
                    entries[entry.filename] = (entry.external_attr >> 16, file_digest)
            return {
                "execute_bits": executable,
                "entries": entries,
            }
    return {"execute_bits": executable, "sha256": digest(path)}


def binary_difference(source, built):
    position = 0
    with source.open("rb") as reference, built.open("rb") as candidate:
        while True:
            old, new = reference.read(64 * 1024), candidate.read(64 * 1024)
            if old != new:
                position += next((index for index, (a, b) in enumerate(zip(old, new)) if a != b),
                                 min(len(old), len(new)))
                break
            if not old:
                return None
            position += len(old)
    return {"first_different_byte": position, "reference_size": source.stat().st_size,
            "citrus_size": built.stat().st_size}


def compare(plan, reference, stage):
    checks = {}
    for action in plan["actions"]:
        for name in action["outputs"]:
            source, built = reference / name, stage / name
            if not built.exists():
                raise ValueError(f"missing compiler output {name}")
            if name == SWIFT_TL_BINARY or action["label"] == APPLE_CODESIGN_LABEL:
                # The host tool uses a different compiler recipe. Its generated
                # Swift sources are the artifacts consumed by the application.
                continue
            if not source.exists():
                raise ValueError(f"missing reference output {name}")
            if "link" in action:
                original_target = source.resolve(strict=True)
                replayed_target = built.resolve(strict=True)
                equal = (
                    source.is_symlink() and built.is_symlink()
                    and original_target.relative_to(reference.resolve()) == replayed_target.relative_to(stage.resolve())
                    and artifact_contents(original_target) == artifact_contents(replayed_target)
                )
                result = {"artifact_equal": equal}
            else:
                original, replayed = artifact_contents(source), artifact_contents(built)
                result = {"artifact_equal": original == replayed}
                if not result["artifact_equal"]:
                    for kind in ("children", "entries"):
                        if kind in original and kind in replayed:
                            old, new = original[kind], replayed[kind]
                            result["different_entries"] = sorted(
                                name for name in old.keys() | new.keys() if old.get(name) != new.get(name)
                            )[:20]
                if not result["artifact_equal"] and "execute_bits" in original and "execute_bits" in replayed:
                    result.update(
                        reference_execute_bits=original.pop("execute_bits"),
                        citrus_execute_bits=replayed.pop("execute_bits"),
                        payload_equal=original == replayed,
                    )
            if source.suffix == ".o":
                result["defined_symbols_equal"] = result["artifact_equal"] or object_symbols(source) == object_symbols(built)
            if result.get("payload_equal") is False and (source.suffix == ".a" or source.name.endswith("_bin")):
                result["binary_difference"] = binary_difference(source, built)
            checks[name] = result
    return checks


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    inputs = parser.add_mutually_exclusive_group(required=True)
    inputs.add_argument("--aquery", type=Path)
    inputs.add_argument("--capture", type=Path, help="directory of a reusable unsigned simulator capture")
    parser.add_argument("--configuration", type=Path, help="simulator configuration used for --capture")
    parser.add_argument("--build-number", type=int, help="set CFBundleVersion when reusing an unsigned simulator capture")
    parser.add_argument("--app-version", help="set CFBundleShortVersionString when reusing an unsigned simulator capture")
    parser.add_argument("--fuse-simulator-bundle", action="store_true", help="assemble the simulator bundle in its signing directory")
    parser.add_argument("--reference", type=Path, help="optional Bazel execution root for comparison")
    parser.add_argument("--stage", type=Path, required=True)
    parser.add_argument("--plan", type=Path, required=True)
    parser.add_argument("--phase", action="append", choices=SIMULATOR_PHASES,
                        help="configured action group (default: clang)")
    parser.add_argument("--app-target", help="limit the configured graph to inputs of this simulator IPA")
    parser.add_argument("--device-symbols", action="store_true", help="assemble iPhone dSYMs from built link outputs")
    parser.add_argument("--label", action="append", default=[], help="select one or more configured action labels")
    parser.add_argument("--compare", action="store_true", help="compare the already built stage")
    args = parser.parse_args()
    if args.capture and (not args.configuration or args.app_target):
        parser.error("--capture requires --configuration and takes the app target from the capture")
    if args.build_number is not None and (not args.capture or args.compare or args.build_number < 1):
        parser.error("--build-number requires a positive integer and a simulator capture to stage")
    if args.app_version is not None and (not args.capture or args.compare or not APP_VERSION_PATTERN.fullmatch(args.app_version)):
        parser.error("--app-version requires an X.Y or X.Y.Z version and a simulator capture to stage")
    if args.fuse_simulator_bundle and (not args.capture or args.reference or args.compare or args.phase or args.label):
        parser.error("--fuse-simulator-bundle requires a standalone full simulator capture")
    if args.device_symbols and (args.capture or args.compare or not args.app_target or not args.reference or args.label or args.phase):
        parser.error("--device-symbols requires --aquery, --app-target and --reference")
    reference = args.reference.resolve(strict=True) if args.reference else None
    stage = args.stage.resolve()
    if args.compare:
        if reference is None:
            parser.error("--compare requires --reference")
        checks = compare(json.loads(args.plan.read_text()), reference, stage)
        print(json.dumps(checks, indent=2))
    else:
        developer_dir = Path(os.environ.get("DEVELOPER_DIR") or subprocess.check_output(
            ["/usr/bin/xcode-select", "-p"], text=True,
        ).strip())
        graph_path = args.capture / "aquery.json" if args.capture else args.aquery
        graph = ActionGraph(json.loads(graph_path.read_text()))
        app_target = args.app_target
        phases = ("dsyms",) if args.device_symbols else args.phase or ("clang",)
        if args.capture:
            app_target = load_simulator_capture(args.capture, graph, graph_path, args.configuration, developer_dir)
            phases = args.phase or SIMULATOR_PHASES
        plan = stage_plan(
            graph, reference, stage, set(args.label), developer_dir, phases, app_target=app_target,
            device_phase="symbols" if args.device_symbols else None,
            build_number=args.build_number, app_version=args.app_version, reuse_capture=bool(args.capture),
            fuse_bundle=args.fuse_simulator_bundle,
        )
        args.plan.write_text(json.dumps(plan, indent=2) + "\n")


if __name__ == "__main__":
    main()
