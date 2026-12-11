import hashlib
import importlib.util
import json
import os
from pathlib import Path
import statistics
import subprocess
import sys
import time

from bazel_action_graph import ActionGraph


def main(snapshot, citrus, output):
    output.mkdir()
    workspace = output / "workspace"
    workspace.mkdir()
    with (output / "ibtool.log").open("wb") as log:
        subprocess.run([
            "/usr/bin/xcrun", "--sdk", "iphonesimulator", "ibtool", "--compile", workspace / "StartBoard.nib",
            "--minimum-deployment-target", "15.0", "--target-device", "iphone", "--target-device", "ipad",
            "--module", "Telegram", snapshot / "Telegram/Telegram-iOS/Base.lproj/StartBoard.xib",
        ], check=True, stdout=log, stderr=subprocess.STDOUT)
    (workspace / "MODULE.bazel").write_text('module(name = "nib_probe")\n')
    (workspace / "BUILD").write_text('load(":nib.bzl", "stage_nib")\nstage_nib(name = "nib", src = "StartBoard.nib")\n')
    (workspace / "nib.bzl").write_text('''
def _stage_nib(ctx):
    out = ctx.actions.declare_directory("StartBoard")
    ctx.actions.run_shell(
        mnemonic = "Genrule",
        inputs = [ctx.file.src],
        outputs = [out],
        arguments = [ctx.file.src.path, out.path],
        env = {"APPLE_SDK_PLATFORM": "iPhoneSimulator", "DEVELOPER_DIR": ctx.attr.developer_dir},
        command = 'mkdir -p "$2" && /bin/cp "$1" "$2/StartBoard.nib"',
    )
    return [DefaultInfo(files = depset([out]))]

stage_nib = rule(implementation = _stage_nib, attrs = {
    "src": attr.label(allow_single_file = True),
    "developer_dir": attr.string(default = "%s"),
})
''' % os.environ["DEVELOPER_DIR"])
    version, expected = json.loads((snapshot / "versions.json").read_text())["bazel"].split(":")
    bazel = output / "bazel"
    subprocess.run(["curl", "--fail", "--silent", "--show-error", "--location", "--retry", "3", "--output", bazel,
                    f"https://github.com/bazelbuild/bazel/releases/download/{version}/bazel-{version}-darwin-arm64"], check=True)
    if hashlib.sha256(bazel.read_bytes()).hexdigest() != expected:
        raise ValueError("unexpected Bazel checksum")
    bazel.chmod(0o700)
    startup = [str(bazel), f"--output_base={output / 'base'}"]
    baseline = [*startup, "build", "//:nib", "--jobs=2"]
    with (output / "prime-bazel.log").open("wb") as log:
        subprocess.run(baseline, cwd=workspace, check=True, stdout=log, stderr=subprocess.STDOUT)
    execution_root = Path(subprocess.check_output([*startup, "info", "execution_root"], cwd=workspace, text=True).strip())
    raw = subprocess.check_output([*startup, "aquery", "//:nib", "--output=jsonproto"], cwd=workspace)
    graph = ActionGraph(json.loads(raw))
    spec = importlib.util.spec_from_file_location("plan", Path(__file__).with_name("ios-native-plan.py"))
    plan_tool = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(plan_tool)
    stage = output / "stage"
    plan = plan_tool.stage_plan(graph, execution_root, stage, {"//:nib"}, Path(os.environ["DEVELOPER_DIR"]), ["resources"])
    plan_path = output / "plan.json"
    plan_path.write_text(json.dumps(plan))
    candidate = [str(citrus), "--json", "ios", "compile", str(plan_path), "--root", str(stage)]
    with (output / "prime-citrus.log").open("wb") as log:
        subprocess.run(candidate, check=True, stdout=log, stderr=subprocess.STDOUT)
    samples = {"bazel": [], "citrus": []}
    for index in range(3):
        pairs = [("bazel", baseline), ("citrus", candidate)]
        if index % 2:
            pairs.reverse()
        for name, command in pairs:
            with (output / f"{name}-{index}.log").open("wb") as log:
                start = time.monotonic()
                subprocess.run(command, cwd=workspace if name == "bazel" else None,
                               check=True, stdout=log, stderr=subprocess.STDOUT)
                samples[name].append(time.monotonic() - start)
    checks = plan_tool.compare(plan, execution_root, stage)
    report = {"artifacts": checks, "execute_bits": plan["actions"][0]["execute_bits"],
              "median": {name: statistics.median(values) for name, values in samples.items()}}
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    if not all(item["artifact_equal"] for item in checks.values()) or not report["execute_bits"]:
        raise ValueError("StartBoard output tree or captured modes differ")


if __name__ == "__main__":
    main(*(Path(value) for value in sys.argv[1:]))
