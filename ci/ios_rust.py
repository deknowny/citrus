"""Use the pinned Rust toolchain for the two iOS static libraries."""

from pathlib import Path
import re
import subprocess


RUST_ARCHIVES = {
    "//submodules/tlottie:tlottie_archive",
    "//third-party/telenok-relay:telenok_relay_ffi_archive",
}
WRAPPER_FLAGS = (
    "--subst", "pwd=${pwd}", "--subst", "exec_root=${exec_root}", "--subst", "output_base=${output_base}", "--",
)
CPP_TOOLCHAIN_SCRIPTS = {
    Path("external/rules_cc+/cc/private/toolchain/build_interface_so"),
    Path("external/rules_cc+/cc/private/toolchain/link_dynamic_library.sh"),
}


def archive_invocation(graph, action):
    if action["mnemonic"] != "Rustc" or graph.label(action) not in RUST_ARCHIVES:
        return None
    arguments = graph.argv(action)
    if len(arguments) < 9 or tuple(arguments[1:8]) != WRAPPER_FLAGS or Path(arguments[8]).name != "rustc":
        raise ValueError(f"{graph.label(action)}: unsupported Rust wrapper arguments")
    compiler = arguments[8:]
    if "--crate-type=staticlib" not in compiler:
        return None
    root = Path(next(arg.removeprefix("--sysroot=") for arg in compiler if arg.startswith("--sysroot=")))
    linker = Path(next(arg.removeprefix("--codegen=linker=") for arg in compiler
                       if arg.startswith("--codegen=linker=")))
    wrapper = Path(arguments[0])
    toolchain_repository = root.parent.name
    replaced = {path for path in graph.inputs(action)
                if toolchain_repository in path.parts or path.parent == linker.parent or path in CPP_TOOLCHAIN_SCRIPTS
                or path in (wrapper, wrapper.with_suffix(".runfiles"))}
    return compiler, replaced


def installed_tools(checkout, tools_env):
    manifest = (checkout / "MODULE.bazel").read_text()
    pin = re.search(r'^\s*versions\s*=\s*\[\s*"([0-9]+\.[0-9]+\.[0-9]+)"\s*\]', manifest, flags=re.MULTILINE)
    if pin is None:
        raise ValueError("the iOS Rust toolchain version is missing from MODULE.bazel")
    rustc = subprocess.check_output(
        ["rustup", "which", "rustc", "--toolchain", pin[1]], text=True,
    ).strip()
    libtool = subprocess.check_output(
        ["/usr/bin/xcrun", "--find", "libtool"], env=tools_env, text=True,
    ).strip()
    return (Path(rustc), Path(libtool))


def archive_command(configured, tools, stage, env):
    rustc, libtool = tools
    sysroot = rustc.parent.parent
    target = next(arg.removeprefix("--target=") for arg in configured if arg.startswith("--target="))
    target_libs = sysroot / "lib/rustlib" / target / "lib"
    if not target_libs.is_dir():
        raise ValueError(f"the pinned Rust toolchain is missing target {target}")
    tool_inputs = {
        Path(".citrus-host-tools") / target: target_libs,
        Path(".citrus-host-tools/libtool"): libtool,
    }

    def expand(argument):
        return (argument.replace("${pwd}", str(stage)).replace("${exec_root}", str(stage))
                .replace("${output_base}", str(stage.parent)))

    argv = [str(rustc)]
    arguments = iter(configured[1:])
    for argument in arguments:
        if argument == "-L":
            next(arguments)
            argv.extend(("-L", str(target_libs)))
        elif argument.startswith("--sysroot="):
            argv.append(f"--sysroot={sysroot}")
        elif argument.startswith("--codegen=linker="):
            argv.append(f"--codegen=linker={libtool}")
        else:
            argv.append(expand(argument))
    env.update((key, expand(value)) for key, value in env.items())
    return argv, tool_inputs
