"""Install cache-caps.py as a Mac Home job every 15 minutes (a busy slot is skipped; short runs catch it free)."""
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
label = "local.machome.citrus-cache-caps"
domain = f"gui/{os.getuid()}"
plist = home / f"Library/LaunchAgents/{label}.plist"
log = home / "Library/Logs/citrus-cache-caps.log"
python = "/opt/homebrew/bin/python3"
if sys.platform != "darwin" or not all(os.access(p, os.X_OK) for p in (citrus, python)):
    sys.exit("Install the Mac Citrus lane and Homebrew Python first")


def write(path, data, mode=0o644):
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as handle:
        handle.write(data)
        os.fchmod(handle.fileno(), mode)
    os.replace(handle.name, path)


dest.mkdir(parents=True, exist_ok=True)
write(dest / "cache-caps.py", (src / "cache-caps.py").read_bytes())
job = dict(Label=label, StartInterval=900, RunAtLoad=True, WorkingDirectory=str(home / "Code"),
           EnvironmentVariables=dict(PATH=f"{home}/.local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin",
                                     CITRUS_NO_PIN="1"),
           ProgramArguments=[str(citrus), "lane", "run", "space-reclaim", "--priority", "owner-build",
                             "--", "/usr/bin/nice", "-n", "15", python, "-I", str(dest / "cache-caps.py"),
                             "--apply"],
           StandardOutPath=str(log), StandardErrorPath=str(log))
write(plist, plistlib.dumps(job))
subprocess.run(["plutil", "-lint", plist], check=True)
subprocess.run(["launchctl", "bootout", f"{domain}/{label}"], capture_output=True)
subprocess.run(["launchctl", "bootstrap", domain, plist], check=True)
print(plist)
