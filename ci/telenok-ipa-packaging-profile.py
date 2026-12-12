import json
from pathlib import Path
import re
import shlex
import subprocess
import sys
import time


output = Path(sys.argv[1])
stage = output / 'stage'
plan = json.loads((output / 'plan.json').read_text())['actions']
action, = [entry for entry in plan if entry['outputs'][0].endswith('/Telegram.ipa')]
script = Path(action['argv'][0]).read_text()
assert 'unzip -t -qq' in script and 'readonly SHOULD_VERIFY=1' in script
measurements = []
for index in range(2):
    scratch = output / f'package-{index}'
    scratch.mkdir()
    profiled = script
    variables = {'OUTPUT_PATH': scratch / 'Telegram.ipa', 'WORK_DIR': scratch / 'work'}
    for name, value in variables.items():
        profiled, count = re.subn(rf'^readonly {name}=.*$', f'readonly {name}={shlex.quote(str(value))}',
                                 profiled, flags=re.MULTILINE)
        assert count == 1, (name, count)
    instrumented = scratch / 'package.sh'
    instrumented.write_text(profiled)
    started = time.monotonic()
    events = []
    with subprocess.Popen(['/bin/bash', '-x', instrumented, *action['argv'][1:]], cwd=stage,
                          env={'PATH': '/usr/bin:/bin:/usr/sbin:/sbin', **action['env']},
                          stderr=subprocess.PIPE, text=True) as process:
        for line in process.stderr:
            if line.startswith('+ '):
                events.append((time.monotonic() - started, line[2:].strip()))
        assert process.wait() == 0
    elapsed = time.monotonic() - started
    differences = [{'command': command, 'seconds': later - at}
                   for (at, command), (later, _) in zip(events, events[1:] + [(elapsed, '')])]
    measurements.append({'seconds': elapsed, 'operations': sorted(differences, key=lambda row: -row['seconds'])})
report = json.dumps(measurements, indent=2) + '\n'
(output / 'packaging-profile.json').write_text(report)
print(report)
