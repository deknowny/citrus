import json
from pathlib import Path
import subprocess
import sys

from ios_package_inventory import application
from ios_swift_sources import TLK_MODEL, TLK_MODEL_SOURCES


capture, config, output = map(Path, sys.argv[1:])
citrus = capture / 'citrus-candidate'
planner = Path(__file__).with_name('ios-native-plan.py')
stage = output / 'stage'
source = TLK_MODEL_SOURCES / 'TlkMigrationProbe.swift'
source.write_text('public func citrusNativeSourceProbe(_ value: Int) -> Int { value + 1 }\n')
subprocess.run(['git', 'add', '--', source], check=True)
subprocess.run(['git', '-c', 'user.name=Citrus CI', '-c', 'user.email=citrus@example.invalid',
                'commit', '-m', 'Add a TlkModel source'], check=True)

output.mkdir()
plan = output / 'plan.json'
subprocess.run([sys.executable, planner, '--capture', capture, '--configuration', config,
                '--stage', stage, '--plan', plan], check=True)
actions = json.loads(plan.read_text())['actions']
module = [row for row in actions if row['label'] == TLK_MODEL]
compiler, = [row for row in module if '-emit-object' in row.get('argv', [])]
archive, = [row for row in module if row['outputs'][0].endswith('libTlkModel.a')]
compiled, = [name for name in compiler['outputs'] if name.endswith(source.name + '.o')]
assert str(source) in compiler['inputs'] and compiled in archive['inputs']

raw = subprocess.check_output([citrus, '--json', 'ios', 'compile', plan, '--root', stage, '--jobs', '2'])
(output / 'build-app.json').write_bytes(raw)
build = json.loads(raw)['ios']
symbols = subprocess.check_output(['/usr/bin/xcrun', 'nm', '-gU', stage / archive['outputs'][0]], text=True)
assert 'citrusNativeSourceProbe' in symbols, 'the new Swift source is missing from the static archive'
ipa, = (stage / 'bazel-out').rglob('Telegram.ipa')
inventory = application(ipa)
assert len(inventory['extensions']) == 2, inventory
report = {'source': str(source), 'compiled_object': compiled, 'inventory': inventory,
          'built': build['built'], 'reused': build['reused'], 'elapsed_seconds': build['seconds']}
(output / 'proof.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
