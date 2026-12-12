import collections
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import sys


device, bundle, app_data, entitlements = sys.argv[1:]
with Path(entitlements).open('rb') as stream:
    groups = plistlib.load(stream).get('com.apple.security.application-groups', [])
roots = [Path(app_data)] if app_data else []
for group in groups:
    location = subprocess.run(['xcrun', 'simctl', 'get_app_container', device, bundle, group],
                              capture_output=True, text=True, timeout=15)
    if location.returncode == 0 and location.stdout.strip():
        roots.append(Path(location.stdout.strip()))
pattern = re.compile(r'SQLITE_[A-Z_]+|disk I/O error|database is locked|database or disk is full|'
                     r'readonly database|unable to open database file|PRAGMA journal_mode=WAL|'
                     r'out of memory|database disk image is malformed', re.IGNORECASE)
for root in roots:
    logs = [file for file in root.glob('**/logs/app-logs/*') if file.name.startswith(('log-', 'critlog-'))]
    counts = collections.Counter()
    for log in logs:
        if log.is_file() and log.stat().st_size <= 4 * 1024 * 1024:
            counts.update(match.group(0) for match in pattern.finditer(log.read_text(errors='replace')))
    print(f'app log files: {len(logs)}; free bytes: {shutil.disk_usage(root).free}')
    for phrase, occurrences in counts.most_common():
        print(phrase, occurrences)
