"""Compare the defined symbols and module outputs of a Swift build slice."""

import subprocess


def defined_symbols(*paths):
    # Darwin nm uses -U to suppress undefined references and -j for names only.
    text = subprocess.check_output(["/usr/bin/nm", "-g", "-j", "-U", *paths], text=True)
    return {line for line in text.splitlines() if line and not line.endswith(":")}


def check_artifacts(action_graph, modules, execroot, output):
    module_outputs = {}
    for action in action_graph.actions:
        label = action_graph.label(action)
        if label not in modules:
            continue
        paths = [path for path in action_graph.outputs(action) if path.suffix == ".swiftmodule"]
        if len(paths) != 1 or label in module_outputs:
            raise ValueError(f"{label}: expected one Bazel Swift module output")
        module_outputs[label] = paths[0]

    checked = {}
    for label, (module, _) in modules.items():
        reference_module = execroot / module_outputs[label]
        candidate_module = output / module / "module" / reference_module.name
        reference_archive = reference_module.with_name(f"lib{label.rsplit(':', 1)[1]}.a")
        objects = sorted((output / module / "objects").glob("*.o"))
        if not reference_archive.is_file() or not objects:
            raise ValueError(f"{label}: missing Bazel archive or Citrus objects")
        baseline = defined_symbols(reference_archive)
        candidate = defined_symbols(*objects)
        checked[label] = {
            "defined_symbols": len(baseline),
            "missing_symbols": sorted(baseline - candidate),
            "extra_symbols": sorted(candidate - baseline),
            "module_bytes_equal": reference_module.read_bytes() == candidate_module.read_bytes(),
            "object_files": len(objects),
        }
    return {
        "modules": checked,
        "defined_symbols_equal": all(
            not report["missing_symbols"] and not report["extra_symbols"] for report in checked.values()
        ),
    }
