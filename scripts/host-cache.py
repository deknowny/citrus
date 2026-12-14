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
        or any(x.startswith("--target-dir") for x in args)
        or next((x for x in args if not x.startswith(("+", "-"))), "") not in commands):
    direct()
# Resolve the toolchain in the caller's checkout, including a +toolchain override.
selector = [args[0]] if args[0].startswith("+") else []
version = subprocess.check_output([real, *selector, "--version", "--verbose"])
identity_dir = home / ".local/lib/citrus/space-reclaim/toolchains"
identity_dir.mkdir(mode=0o700, exist_ok=True)
identity = identity_dir / hashlib.sha256(version).hexdigest()
identity.touch(exist_ok=True)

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
os.execv(citrus, [citrus, "cache", "run", "cargo", "--input", str(identity), "--", "/usr/bin/env", *restore,
                  "/bin/sh", "-c", 'cd "$1" || exit 1; shift; exec "$@"', "cargo-cache",
                  str(here), real, *args])
