#!/opt/homebrew/bin/python3 -I
"""Host-only cargo and pnpm adapters, installed behind Citrus lane admission."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys

home = Path.home()
code = home / "Code"
lane = home / ".local/lib/citrus/lane"
tool = Path(sys.argv[0]).name
args = sys.argv[1:]
here = Path.cwd()
own = Path(sys.argv[0]).absolute().parent
search = os.pathsep.join(p for p in os.get_exec_path() if Path(p) not in (own, lane / "agent-bin"))
real = shutil.which(tool, path=search)
if not real:
    sys.exit(f"missing {tool}")


def direct():
    os.execv(real, [real, *args])


if not here.is_relative_to(code) or os.getenv("CITRUS_POOL_RUN") or os.getenv("CITRUS_HOST_CACHE_ACTIVE") == tool:
    direct()
parts = here.relative_to(code).parts
if (len(parts) < 2 or parts[0] not in {"garvis-wt", "telenok-wt", "telenok-fork-wt", "telenok-android-wt", "citrus-wt"}
        or parts[1] in {"mthell-ref", "docs-main", "claude-rel-kycok", "rel-main"}):
    direct()
tree = code / parts[0] / parts[1]
if not (tree / ".git").is_file():
    direct()
git = subprocess.run(["git", "rev-parse", "--show-toplevel", "--path-format=absolute",
                      "--git-common-dir", "--absolute-git-dir"], capture_output=True)
if git.returncode or len(git.stdout.splitlines()) != 3:
    direct()
root, common, admin = map(Path, os.fsdecode(git.stdout).splitlines())
if root != tree or (admin / "locked").exists() or common not in {
        code / name / ".git" for name in ("garvis", "telenok", "telenok-fork", "telenok-android", "citrus")}:
    direct()

if tool == "pnpm":
    # Reuse the host's populated store, including existing .modules.yaml references.
    if (next((x for x in args if x in {"i", "install", "fetch", "add", "run", "exec", "dlx", "--"}), "")
            in {"i", "install", "fetch", "add"}
            and not any(x.startswith(("--store-dir", "--package-import-method")) for x in args)
            and not os.getenv("npm_config_store_dir") and not os.getenv("pnpm_config_store_dir")):
        args[:0] = ["--store-dir", str(home / "Library/pnpm/store"), "--package-import-method=hardlink"]
    direct()

commands = {"build", "b", "check", "c", "test", "t", "run", "r", "bench", "clippy", "doc", "metadata"}
if (tool != "cargo" or not args or os.getenv("CARGO_TARGET_DIR") or os.getenv("CARGO_BUILD_TARGET_DIR")
        or os.getenv("RUSTC_WORKSPACE_WRAPPER") or any(x.startswith("--target-dir") for x in args)
        or next((x for x in args if not x.startswith(("+", "-"))), "") not in commands):
    direct()
# Resolve the toolchain in the caller's checkout, including a +toolchain override.
selector = [args[0]] if args[0].startswith("+") else []
version = subprocess.check_output([real, *selector, "--version", "--verbose"])
identity_dir = home / ".local/lib/citrus/space-reclaim/toolchains"
identity_dir.mkdir(mode=0o700, exist_ok=True)
identity = identity_dir / hashlib.sha256(version).hexdigest()
identity.touch(exist_ok=True)

# One target directory serves every checkout, and Cargo names a workspace crate the same in all of them and
# trusts file times: a checkout older than the last build took the library (build script, clippy verdict) of
# another one (22.12). Cargo hashes the path of the workspace wrapper into the names of workspace crates only,
# so a wrapper of its own gives each checkout its own crates while third-party ones stay shared.
space = home / ".local/lib/citrus/space-reclaim"
salt = space / "trees" / hashlib.sha256(os.fsencode(tree)).hexdigest()[:16] / "bin"
sysroot = Path(subprocess.check_output([shutil.which("rustc", path=search), *selector, "--print", "sysroot"], text=True).strip())


def put(name, text):
    path = salt / name
    if not path.exists() or path.read_text() != text:
        new = salt / f".{name}.{os.getpid()}"
        new.write_text(text)
        new.chmod(0o755)
        new.replace(path)
    return path


salt.mkdir(parents=True, exist_ok=True)
wrapper = [f"RUSTC_WORKSPACE_WRAPPER={put('workspace-rustc', '#!/bin/sh' + chr(10) + 'exec \"$@\"' + chr(10))}"]
verb = next(x for x in args if not x.startswith(("+", "-")))
if verb == "clippy":
    # cargo-clippy names the clippy-driver beside itself as the workspace wrapper, so it runs from the salt too.
    kit = salt.parent / f"clippy-{hashlib.sha256(version).hexdigest()[:16]}"
    (kit / "bin").mkdir(parents=True, exist_ok=True)
    if not (kit / "lib").is_symlink():
        try:
            (kit / "lib").symlink_to(sysroot / "lib")
        except FileExistsError:
            pass
    salt = kit / "bin"
    put("clippy-driver", f'#!/bin/sh\nexec "{sysroot}/bin/clippy-driver" "$@"\n')
    if not (salt / "cargo-clippy").exists():
        new = salt / f".cargo-clippy.{os.getpid()}"
        shutil.copy2(sysroot / "bin/cargo-clippy", new)
        new.replace(salt / "cargo-clippy")
    rest = args[len(selector):]
    at = rest.index("clippy")
    wrapper = [f"CARGO={sysroot}/bin/cargo", f"RUSTUP_TOOLCHAIN={sysroot.name}"]
    real, args = str(salt / "cargo-clippy"), ["clippy", *rest[:at], *rest[at + 1:]]

# The patched sources under vendor/ are path crates outside the workspace: their content is part of the key.
extra = []
vendored = sorted(f for d in (tree / "vendor").glob("*/") for f in d.rglob("*") if f.is_file() and ".git" not in f.parts)
if vendored:
    digest = hashlib.sha256()
    for f in vendored:
        digest.update(os.fsencode(f.relative_to(tree)) + b"\0" + hashlib.sha256(f.read_bytes()).digest())
    base = space / "vendored-base"  # what the directory without this input was built from
    if not base.exists() or base.read_text().strip() != digest.hexdigest():
        (space / "vendored").mkdir(exist_ok=True)
        mark = space / "vendored" / digest.hexdigest()
        mark.touch(exist_ok=True)
        extra = ["--input", str(mark)]

# Lease using the primary checkout as a stable key. The command still runs
# in the original worktree, so relative manifests and Cargo config resolve there.
old_pin = os.environ.get("CITRUS_NO_PIN")
os.chdir(common.parent)
os.environ["CITRUS_NO_PIN"] = "1"
os.environ["CITRUS_HOST_CACHE_ACTIVE"] = tool
os.environ.setdefault("SCCACHE_DIR", str(home / ".cache/sccache"))
os.environ.setdefault("CARGO_INCREMENTAL", "0")
restore = ["-u", "CITRUS_NO_PIN"] if old_pin is None else ["CITRUS_NO_PIN=" + old_pin]
citrus = str(lane / "citrus")
os.execv(citrus, [citrus, "cache", "run", "cargo", "--input", str(identity), *extra, "--", "/usr/bin/env", *restore, *wrapper,
                  "/bin/sh", "-c", 'cd "$1" || exit 1; shift; exec "$@"', "cargo-cache",
                  str(here), real, *args])
