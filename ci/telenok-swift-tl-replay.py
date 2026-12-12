import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys

from ios_graph_snapshot import SWIFT_TL_SOURCE, SWIFT_TL_TARGET


capture, config, output = map(Path, sys.argv[1:])
citrus = capture / 'citrus-candidate'
planner = Path(__file__).with_name('ios-native-plan.py')
compiler_label = '//build-system/SwiftTL:SwiftTL'
stage = output / 'stage'


def build(name):
    plan = output / f'plan-{name}.json'
    subprocess.run([sys.executable, planner, '--capture', capture, '--configuration', config,
                    '--stage', stage, '--plan', plan, '--phase', 'resources', '--label', SWIFT_TL_TARGET], check=True)
    actions = json.loads(plan.read_text())['actions']
    compiler, = [row for row in actions if row['label'] == compiler_label]
    generator, = [row for row in actions if row['label'] == SWIFT_TL_TARGET]
    raw = subprocess.check_output([citrus, '--json', 'ios', 'compile', plan, '--root', stage, '--jobs', '2'])
    (output / f'build-{name}.json').write_bytes(raw)
    digests = {name: hashlib.sha256((stage / name).read_bytes()).hexdigest() for name in generator['outputs']}
    return compiler['inputs'], digests, json.loads(raw)['ios']


output.mkdir()
before_inputs, before, baseline = build('before')
shutil.rmtree(stage)
source = SWIFT_TL_SOURCE / 'NativeReplay.swift'
source.write_text('func citrusNativeReplay(_ value: Int) -> Int { value + 1 }\n')
subprocess.run(['git', 'add', '--', source], check=True)
subprocess.run(['git', '-c', 'user.name=Citrus CI', '-c', 'user.email=citrus@example.invalid',
                'commit', '-m', 'Add a SwiftTL source'], check=True)
after_inputs, after, comparison = build('after')
assert set(after_inputs) - set(before_inputs) == {str(source)}, (before_inputs, after_inputs)
assert len(before) == 47 and before == after, 'generated API artifacts differ'
assert any(row['label'] == compiler_label and not row['hit'] for row in comparison['actions'])
report = {
    'added_source': str(source), 'generated_matches': len(after),
    'before_seconds': baseline['seconds'], 'after_seconds': comparison['seconds'],
    'built': comparison['built'], 'reused': comparison['reused'],
}
(output / 'proof.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
