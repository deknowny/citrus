"""Install the Mac Home policy as the current user, independently of this checkout."""
import os
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile

home = Path.home()
src = Path(__file__).resolve().parent
citrus = home / ".local/lib/citrus/lane/citrus"
dest = home / ".local/lib/citrus/space-reclaim"
label = "local.machome.citrus-space-reclaim"
domain = f"gui/{os.getuid()}"
plist = home / f"Library/LaunchAgents/{label}.plist"
log = home / "Library/Logs/citrus-space-reclaim.log"
python = "/opt/homebrew/bin/python3"
if sys.platform != "darwin" or not all(os.access(p, os.X_OK) for p in (citrus, python)):
    sys.exit("Install the Mac Citrus lane and Homebrew Python first")


def write(path, data, mode=0o644):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as handle:
        handle.write(data)
        os.fchmod(handle.fileno(), mode)
    os.replace(handle.name, path)


(dest / "bin").mkdir(parents=True, exist_ok=True)
for name in ("cargo", "pnpm"):
    write(dest / "bin" / name, (src / "host-cache.py").read_bytes(), 0o755)
for name in ("space-reclaim.py", "host-cache.zsh"):
    write(dest / name, (src / name).read_bytes())
entry = '[[ ! -r "$HOME/.local/lib/citrus/space-reclaim/host-cache.zsh" ]] || . "$HOME/.local/lib/citrus/space-reclaim/host-cache.zsh"'
for name in (".zshenv", ".zprofile"):
    rc = home / name
    if not rc.exists() or entry not in rc.read_text().splitlines():
        with rc.open("a") as out:
            print("\n" + entry, file=out)

def install(suffix, schedule, *args):
    name = label + suffix
    path = plist.with_name(name + ".plist")
    job = dict(Label=name, WorkingDirectory=str(home / "Code"),
               EnvironmentVariables=dict(PATH=f"{home}/.local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                                         CITRUS_NO_PIN="1"),
               ProgramArguments=[str(citrus), "lane", "run", "space-reclaim", "--priority", "owner-build",
                                 "--", "/usr/bin/nice", "-n", "15", python, "-I", str(dest / "space-reclaim.py"),
                                 "--apply", *args],
               StandardOutPath=str(log), StandardErrorPath=str(log), **schedule)
    write(path, plistlib.dumps(job))
    subprocess.run(["plutil", "-lint", path], check=True)
    subprocess.run(["launchctl", "bootout", f"{domain}/{name}"], capture_output=True)
    subprocess.run(["launchctl", "bootstrap", domain, path], check=True)


install("", {"StartInterval": 3600}, "--warn-gib", "100")
install("-events", {"StartInterval": 300, "RunAtLoad": True}, "--worktree-events")
install("-daily", {"StartCalendarInterval": {"Hour": 4, "Minute": 30}}, "--worktree-daily")
# These two earlier sweepers omitted either the age guard or the merge requirement.
for old in ("merged-worktree-cleanup", "worktree-gc"):
    service = f"{domain}/local.machome.{old}"
    subprocess.run(["launchctl", "disable", service], check=True)
    subprocess.run(["launchctl", "bootout", service], capture_output=True)
print(plist)
