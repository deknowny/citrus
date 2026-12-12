import importlib.util
import json
from pathlib import Path
import subprocess
import sys


citrus, output = map(Path, sys.argv[1:])
spec = importlib.util.spec_from_file_location('swift_pilot', Path(__file__).with_name('swift-pilot.py'))
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)
name, old, replacements = pilot.SCENARIOS['body']
path = Path(name)
original = path.read_bytes()
source = original.decode()
stage = output / 'stage'
assert source.count(old) == 1 and path.samefile(stage / path)
command = [citrus, '--json', 'ios', 'compile', output / 'plan.json', '--root', stage, '--jobs', '2']
samples = []
for index, replacement in enumerate(replacements):
    try:
        path.write_text(source.replace(old, replacement))
        raw = subprocess.check_output(command)
        (output / f'build-action-{index}.json').write_bytes(raw)
        report = json.loads(raw)['ios']
        misses = [action for action in report['actions'] if not action['hit']]
        assert misses and all('execution_seconds' in action and 'artifact_transfer_seconds' in action for action in misses)
        samples.append({'seconds': report['seconds'], 'built': report['built'], 'reused': report['reused'],
                        'misses': sorted(misses, key=lambda row: row['execution_seconds'], reverse=True)})
    finally:
        path.write_bytes(original)
    subprocess.run(command, stdout=subprocess.DEVNULL, check=True)
report = json.dumps(samples, indent=2) + '\n'
(output / 'actions-profile.json').write_text(report)
print(report)
