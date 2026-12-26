"""Mac host maintenance. Run from a stable install under the space-reclaim lane."""
import argparse
import contextlib
from datetime import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

# Paths no guard may delete: ~/.config/citrus/protected-paths. Without this host file nothing is removed.
sys.path.insert(0, os.path.expanduser("~/.local/lib/citrus/protected"))
try:
    import disk_protected
    disk_protected.install()
    GUARDED = True
except ModuleNotFoundError:
    GUARDED = False

HOME = Path.home()
CODE = HOME / "Code"
REPOS = ("garvis", "telenok", "telenok-fork", "telenok-android", "citrus")
ROOTS = {CODE / (repo + "-wt") for repo in REPOS}
PROTECTED = {"docs-main", "claude-rel-kycok", "rel-main", "mthell-ref"}
BAZEL = HOME / "Library/Caches/bazel" / ("_bazel_" + HOME.name)
SLOTS = HOME / ".cache/citrus/agent/slots"
GIB = 1024**3


def log(action, **info):
    print(json.dumps(dict(time=time.time(), action=action, **info), default=str), flush=True)


def run(*cmd, cwd=None, check=True):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, check=check, timeout=300,
                          env={**os.environ, "GIT_OPTIONAL_LOCKS": "0", "GIT_TERMINAL_PROMPT": "0"})


def size(path):
    return int(run("du", "-skx", path).stdout.split()[0]) * 1024


def busy(path):
    # lsof reports 1 and no diagnostics when the selection is empty.
    files = run("lsof", "-nP", "-Fn", "+D", path, check=False)
    return files.returncode != 1 or bool(files.stdout or files.stderr)


def referenced(path):
    commands = run("ps", "-axww", "-o", "command=").stdout
    return bool(re.search(re.escape(os.fsencode(path)) + rb"""(?=[/\s"':,]|$)""", commands))


def missing(path):
    try:
        path.lstat()
    except FileNotFoundError:
        return True
    return False


def in_scope(path):
    return path.parent in ROOTS and path.name not in PROTECTED and path.resolve() == path


def retired_slot_name(name, digest):
    return re.fullmatch(rf"(?:\.retired-{digest}-\d+|{digest}\.retired-\d+)", name)


def orphan(base, apply):
    marker = base / "DO_NOT_BUILD_HERE"
    if (base.resolve() != base or base.is_mount() or marker.is_symlink() or not marker.is_file()
            or not (base / "execroot").is_dir()):
        return
    workspace = Path(marker.read_text().strip())
    if not workspace.is_absolute() or not missing(workspace):
        return
    digest = hashlib.md5(os.fsencode(workspace)).hexdigest()
    retired = retired_slot_name(base.name, digest)
    if retired:
        if not (workspace.is_relative_to(SLOTS) and workspace.resolve() == workspace
                and re.fullmatch(r"[a-f0-9]{16}/\d+/tree", str(workspace.relative_to(SLOTS)))):
            return
    elif base.name != digest or not in_scope(workspace):
        return
    if time.time() - base.stat().st_mtime < 1800:
        return
    total = size(base)
    if not apply:
        log("orphan", path=base, workspace=workspace, bytes=total)
        return
    with contextlib.ExitStack() as stack:
        def acquire(path, lock):
            if path.resolve() != path or not path.is_file():
                raise ValueError("invalid lock")
            handle = stack.enter_context(path.open("r+"))
            lock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)

        if retired:
            acquire(workspace.parent.with_suffix(".lock"), fcntl.flock)
        acquire(base / "lock", fcntl.lockf)
        # Exclude only our own lock descriptor. Reject open files at any depth.
        handles = run("lsof", "-nP", "-Fpn")
        if handles.stderr:
            raise ValueError("incomplete lsof")
        pid = None
        for line in handles.stdout.splitlines():
            if line.startswith(b"p"):
                pid = int(line[1:])
            if line.startswith(b"n/"):
                path = Path(os.fsdecode(line[1:]))
                if pid == os.getpid() and path == base / "lock":
                    continue
                if path == base or base in path.parents or path == workspace or workspace in path.parents:
                    log("busy", path=base)
                    return
        if (referenced(base) or referenced(workspace) or not missing(workspace)
                or marker.read_text().strip() != str(workspace)):
            return
        # Some Bazel directories are read-only. Never chmod hardlinked files.
        for folder, dirs, files in os.walk(base, followlinks=False):
            if os.path.ismount(folder):
                raise ValueError("unexpected mount in output base")
            if not os.access(folder, os.W_OK):
                os.chmod(folder, 0o700, follow_symlinks=False)
        shutil.rmtree(base)
        log("removed", kind="bazel", path=base, workspace=workspace, bytes=total)


def sweep_bazel(apply):
    for base in sorted(BAZEL.glob("*")):
        if re.fullmatch(r"[a-f0-9]{32}", base.name) or retired_slot_name(base.name, r"[a-f0-9]{32}"):
            try:
                orphan(base, apply)
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                log("skip", path=base, reason=str(error))


def git(repo, *args):
    return run("git", "-C", repo, *args).stdout


def inventory(repo):
    rows = git(repo, "worktree", "list", "--porcelain", "-z")
    for record in rows.split(b"\0\0"):
        fields = {}
        for item in os.fsdecode(record).split("\0"):
            name, _, value = item.partition(" ")
            fields[name] = value
        if "worktree" in fields and "HEAD" in fields and "locked" not in fields:
            path = Path(fields["worktree"])
            branch = fields.get("branch", "")
            if in_scope(path) and branch.split("/")[-1] not in PROTECTED and path.is_dir():
                yield path, (fields["HEAD"], branch)


def default_ref(repo, fetch):
    if fetch:
        out = git(repo, "ls-remote", "--symref", "origin", "HEAD").splitlines()
        head = next(row for row in out if row.startswith(b"ref: refs/heads/"))
        name = os.fsdecode(head.split()[1])[11:]
        git(repo, "fetch", "-q", "--no-tags", "--no-recurse-submodules", "origin",
            f"refs/heads/{name}:refs/remotes/origin/{name}")
        return "refs/remotes/origin/" + name
    return os.fsdecode(git(repo, "symbolic-ref", "refs/remotes/origin/HEAD")).strip()


def merged(repo, state, ref):
    head, branch = state
    return bool(branch and ref and branch != "refs/heads/" + ref.removeprefix("refs/remotes/origin/")
                and run("git", "-C", repo, "merge-base", "--is-ancestor", head, ref,
                        check=False).returncode == 0)


def idle(tree, hours):
    # Include hidden files and generated output. Ignore index refreshes by status.
    gitdir = Path(os.fsdecode(git(tree, "rev-parse", "--absolute-git-dir")).strip())
    for name in ("HEAD", "logs/HEAD", "index.lock"):
        path = gitdir / name
        if path.exists() and (name == "index.lock" or time.time()-path.stat().st_mtime <= hours*3600):
            return False
    return not run("find", "-x", tree, "-mmin", f"-{hours*60+1}", "-print", "-quit").stdout


def clean(tree):
    if git(tree, "status", "--porcelain", "-z", "--untracked-files=all", "--ignore-submodules=none"):
        return False
    # Git would silently remove ignored local credentials and configuration too.
    ignored = git(tree, "ls-files", "-z", "--others", "--ignored", "--exclude-standard")
    candidates = set()
    for row in ignored.split(b"\0"):
        if not row:
            continue
        rel = Path(os.fsdecode(row))
        if rel.parent.name == "__pycache__" and rel.suffix == ".pyc":
            continue
        candidate = next((p for p in (tree / rel, *(tree / rel).parents)
                          if tree in p.parents and (p.name in OUTPUTS or p.name.startswith("bazel-"))), None)
        if candidate is None:
            return False
        candidates.add(candidate)
    return all(safe_output(tree, path) for path in candidates)


OUTPUTS = {"target", "node_modules", ".next", "DerivedData"}
PRIVATE = re.compile(r"(^\.env($|\.)|\.pem$|\.key$|\.p12$|\.db$|\.sqlite3?$|^\.git$|^secrets$|^PG_VERSION$)", re.I)


def artifact(tree, path):
    if path.parent.resolve() != path.parent or tree not in path.parents or path.is_mount():
        return False
    if path.is_symlink():
        return (path.parent == tree and path.name.startswith("bazel-")
                and Path(os.readlink(path)).is_relative_to(BAZEL)
                and ".." not in Path(os.readlink(path)).parts
                and "execroot" in Path(os.readlink(path)).parts)
    if path.name not in OUTPUTS or not path.is_dir():
        return False
    if path.name == "target":
        return (path.parent / "Cargo.toml").is_file() and (path / "CACHEDIR.TAG").is_file()
    if path.name == "node_modules":
        return (path.parent / "package.json").is_file()
    if path.name == ".next":
        return (path.parent / "package.json").is_file() and any(
            (path / name).exists() for name in ("cache", "types", "server", "static", "BUILD_ID"))
    return any((path / name).is_dir() for name in ("Build", "Index.noindex", "ModuleCache.noindex"))


def safe_output(tree, path):
    if not artifact(tree, path):
        return False
    rel = str(path.relative_to(tree))
    if git(tree, "--literal-pathspecs", "ls-files", "-z", "--", rel):
        return False
    if run("git", "-C", tree, "check-ignore", "-q", "--", rel, check=False).returncode:
        return False
    if any((p / ".git").exists() for p in path.parents if tree in p.parents):
        return False
    if not path.is_symlink():
        def fail(error):
            raise error
        for folder, dirs, files in os.walk(path, onerror=fail, followlinks=False):
            if any(PRIVATE.search(name) for name in dirs + files):
                return False
            if any(os.path.ismount(Path(folder) / name) for name in dirs if not (Path(folder) / name).is_symlink()):
                return False
    return True


def outputs(tree):
    # Prune outputs and Git metadata during discovery.
    listing = run("find", "-x", tree, "(", "-name", ".git", "-o", "-name", "secrets",
                  "-o", "-name", "telenok-config", ")", "-prune", "-o",
                  "(", "-name", "target", "-o", "-name", "node_modules", "-o", "-name", ".next",
                  "-o", "-name", "DerivedData", "-o", "-name", "bazel-*", "-type", "l",
                  ")", "-prune", "-print0").stdout
    for row in listing.split(b"\0"):
        if row:
            path = Path(os.fsdecode(row))
            if artifact(tree, path):
                yield path


def sweep_outputs(repo, tree, state, apply):
    def stable():
        return (in_scope(tree) and dict(inventory(repo)).get(tree) == state
                and git(tree, "rev-parse", "HEAD").strip().decode() == state[0])

    if referenced(tree) or not (tree / ".git").is_file() or (tree / ".git").is_symlink():
        return
    paths = list(outputs(tree))
    if not paths or not idle(tree, 6):
        return
    batch = [(p, size(p), p.lstat().st_ino) for p in paths if safe_output(tree, p)]
    if not batch or busy(tree) or referenced(tree) or not stable() or not idle(tree, 6):
        return
    for path, total, inode in batch:
        if path.lstat().st_ino != inode or not stable() or not safe_output(tree, path):
            break
        if apply:
            if path.is_symlink():
                path.unlink()
            else:
                shutil.rmtree(path)
        log("removed" if apply else "candidate", kind=path.name, path=path, bytes=total)


def sweep(apply):
    repos = [CODE / name for name in REPOS if (CODE / name / ".git").is_dir()]
    others = [CODE / "telenok-miniapp", CODE / "telenok-public-snapshot",
              CODE / "garvis/.git/worktrees/docs-main/modules/forks/telenok-ios",
              CODE / "telenok-fork/.git/modules/submodules/TgVoipWebrtc/tgcalls"]
    for repo in repos + [p for p in others if p.is_dir() and p.resolve() == p]:
        try:
            trees = list(inventory(repo))
        except (OSError, subprocess.SubprocessError) as error:
            log("skip", path=repo, reason=str(error))
            continue
        for tree, state in trees:
            try:
                sweep_outputs(repo, tree, state, apply)
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                log("skip", path=tree, reason=str(error))



DAY = 86400
LANDED = {"merged", "releasing", "released", "release_failed"}
SETTLED = {"failed", "conflict", "cancelled", *LANDED}


def queue_entries(repo):
    return json.loads(run("citrus", "queue", "--json", "list", "--all", cwd=repo).stdout)["queue"]


def github_repo(repo):
    url = git(repo, "remote", "get-url", "origin").decode().strip()
    match = re.fullmatch(r"(?:git@github\.com:|https://github\.com/|ssh://git@github\.com/)"
                         r"([\w.-]+/[\w.-]+?)(?:\.git)?", url)
    return match[1] if match else None


def pull_requests(project, daily):
    if not project:
        return []
    args = ["--paginate", "--slurp"] if daily else []
    response = json.loads(run("gh", "api", *args,
                              f"repos/{project}/pulls?state=all&sort=updated&direction=desc&per_page=100").stdout)
    pages = response if daily else [response]
    return [dict(branch=pull["head"]["ref"], sha=pull["head"]["sha"],
                 repo=(pull["head"]["repo"] or {}).get("full_name"), closed=pull["closed_at"])
            for page in pages for pull in page]



def eligible(tree, state, entries, pulls, old_ref, since, daily):
    head, ref = state
    branch = ref.removeprefix("refs/heads/")
    if not branch or branch in {"main", "master"}:
        return None
    recent = [row for row in entries if row["branch"] == branch or row["worktree"] == str(tree)]
    latest = next(iter(recent), None)
    if (latest and latest["commit"] == head and latest["branch"] == branch
            and (latest["worktree"] == str(tree) or latest["worktree"].startswith("https://github.com/"))
            and (latest["state"] in LANDED or
                 # A cancelled entry usually means a new commit is coming: only the daily pass, after 3 days.
                 (daily and latest["state"] == "cancelled" and latest["note"] == "cancelled by its owner"))):
        ended = latest["ended"] or latest["updated"]
        if (latest["state"] != "cancelled" and ended >= since) or (daily and ended <= time.time() - 3 * DAY):
            return f'Citrus {latest["id"]} {latest["state"]}'
    if not any(not pull["closed"] for pull in pulls):
        for pull in pulls:
            if pull["sha"] == head:
                closed = datetime.fromisoformat(pull["closed"].replace("Z", "+00:00")).timestamp()
                if closed >= since or (daily and closed <= time.time() - 3 * DAY):
                    return "closed GitHub PR"
    if daily and old_ref:
        return "in origin default branch for 3 days"
    return None


def queued(tree, branch, entries):
    return any((row["branch"] == branch or row["worktree"] == str(tree))
               and (row["state"] not in SETTLED or row["state"] == "releasing"
                    or (row["state"] == "merged" and row["releases"])) for row in entries)


def bazel_busy(tree):
    # The server may hold only its output base open, with no files in the tree.
    bases = {BAZEL / hashlib.md5(os.fsencode(tree)).hexdigest()}
    for link in tree.glob("bazel-*"):
        if link.is_symlink():
            target = link.resolve()
            bases.update(p for p in (target, *target.parents) if (p / "server").is_dir())
    for base in bases:
        pid_file = base / "server/server.pid.txt"
        if pid_file.exists():
            pid = int(pid_file.read_text().strip())
            if pid <= 0:
                raise ValueError("invalid Bazel PID")
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                pass
            else:
                return True
        if base.is_dir() and referenced(base):
            return True
    return False


def remove_worktree(repo, tree, state, reason, apply, daily):
    common = Path(os.fsdecode(git(repo, "rev-parse", "--path-format=absolute", "--git-common-dir")).strip())
    lock = common / "citrus/queue-add.lock"
    lock.parent.mkdir(exist_ok=True)
    with lock.open("a") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        head, ref = state
        if dict(inventory(repo)).get(tree) != state or git(repo, "rev-parse", "--verify", ref).decode().strip() != head:
            return "checkout or branch changed", 0
        if queued(tree, ref.removeprefix("refs/heads/"), queue_entries(repo)):
            return "branch has an active Citrus entry", 0
        if daily and not idle(tree, 72):
            return "worktree active in the last 72 hours", 0
        if not clean(tree):
            return "local changes or ignored local files", 0
        if bazel_busy(tree) or referenced(tree) or busy(tree):
            return "live process, open file or Bazel server", 0
        total = size(tree)
        if apply:
            git(repo, "worktree", "remove", "--", tree)
        log("removed" if apply else "candidate", kind="worktree", path=tree, bytes=total, evidence=reason)
        return None, total


def sweep_worktrees(apply, daily, since, runtime):
    total = removed = skipped = 0
    for name in REPOS:
        repo = CODE / name
        if not (repo / ".git").is_dir() or repo.resolve() != repo:
            continue
        try:
            entries = queue_entries(repo)
            project = github_repo(repo)
            try:
                pulls = pull_requests(project, daily)
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                log("skip-prs", path=repo, reason=type(error).__name__)
                pulls = []
                skipped += 1
            pr_branches = {}
            for pull in pulls:
                if pull["repo"] == project:
                    pr_branches.setdefault(pull["branch"], []).append(pull)
            old = ""
            if daily:
                try:
                    ref = default_ref(repo, True)
                    old = git(repo, "rev-list", "--first-parent", "-1", "--before=3 days ago", ref).decode().strip()
                except (OSError, StopIteration, subprocess.SubprocessError) as error:
                    log("skip-default-branch", path=repo, reason=type(error).__name__)
                    skipped += 1
            for tree, state in inventory(repo):
                branch = state[1].removeprefix("refs/heads/")
                old_ref = old and merged(repo, state, old)
                reason = eligible(tree, state, entries, pr_branches.get(branch, []), old_ref, since, daily)
                if not reason:
                    continue
                try:
                    skip, count = remove_worktree(repo, tree, state, reason, apply, daily)
                except (OSError, ValueError, subprocess.SubprocessError) as error:
                    skip, count = type(error).__name__, 0
                if skip:
                    log("skip-worktree", path=tree, reason=skip, evidence=reason)
                    skipped += 1
                else:
                    removed += 1
                    total += count
        except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
            log("skip-worktrees", path=repo, reason=type(error).__name__)
            skipped += 1
    summary = (f"Citrus worktree {'daily' if daily else 'events'}: "
               f"{removed} {'removed' if apply else 'eligible'}, {total / GIB:.2f} GiB, {skipped} skipped")
    if daily or removed or skipped:
        print(summary, flush=True)
    if daily and apply:
        (runtime / "worktree-report.txt").write_text(summary + "\n")


def check_space(threshold, notify):
    free = shutil.disk_usage(HOME).free
    log("low-space" if free < threshold * GIB else "space", free=free, threshold_gib=threshold)
    if notify and free < threshold * GIB:
        stamp = HOME / "Library/Logs/citrus-space-warning"
        if not stamp.exists() or time.time() - stamp.stat().st_mtime >= 3600:
            run("/usr/bin/osascript", "-e",
                f'display notification "Свободно {free/GIB:.1f} ГиБ, порог {threshold} ГиБ" with title "Citrus · Mac Home"')
            stamp.touch()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--apply", action="store_true")
    parser.add_argument("--reclaim-bazel-orphans", action="store_true")
    worktrees = parser.add_mutually_exclusive_group()
    worktrees.add_argument("--worktree-events", action="store_true")
    worktrees.add_argument("--worktree-daily", action="store_true")
    parser.add_argument("--warn-gib", type=int, default=100)
    args = parser.parse_args()
    if args.apply and not GUARDED:
        parser.error("~/.local/lib/citrus/protected/disk_protected.py is missing: nothing may be removed without it")
    if os.environ.get("CITRUS_LANE") != "space-reclaim" or os.getpriority(os.PRIO_PROCESS, 0) < 10:
        parser.error("use citrus lane run space-reclaim --priority owner-build -- nice -n 15 python3 -I ...")
    if args.worktree_events or args.worktree_daily:
        runtime = HOME / ".local/lib/citrus/space-reclaim"
        if args.apply:
            runtime.mkdir(parents=True, exist_ok=True)
        epoch = runtime / "worktree-events-start"
        since = epoch.stat().st_mtime if epoch.exists() else time.time()
        if args.apply and not epoch.exists():
            epoch.touch()
        sweep_worktrees(args.apply, args.worktree_daily, since, runtime)
        return
    try:
        if args.reclaim_bazel_orphans:
            sweep_bazel(args.apply)
        sweep(args.apply)
    finally:
        check_space(args.warn_gib, args.apply)


if __name__ == "__main__":
    main()
