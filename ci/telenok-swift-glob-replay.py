import json
from pathlib import Path
import subprocess
import sys

from bazel_action_graph import ActionGraph
from ios_swift_sources import captured_swift_sources, swift_source_directory, swift_source_label


capture, config, output = map(Path, sys.argv[1:])
citrus = capture / 'citrus-profile'
planner = Path(__file__).with_name('ios-native-plan.py')
stage = output / 'stage'
module = 'HexColor'
label = swift_source_label(module)
source = swift_source_directory(module) / 'TlkMigrationProbe.swift'
source.write_text('public func citrusGlobSourceProbe(_ value: Int) -> Int { value + 1 }\n')
subprocess.run(['git', 'add', '--', source], check=True)
subprocess.run(['git', '-c', 'user.name=Citrus CI', '-c', 'user.email=citrus@example.invalid',
                'commit', '-m', 'Add a HexColor source'], check=True)

graph = ActionGraph(json.loads((capture / 'aquery.json').read_text()))
source_maps = captured_swift_sources(graph, Path.cwd())
assert {'TlkModel', 'TlkFiles', 'TlkFeedCore', 'HexColor', 'UrlEscaping'} <= source_maps.keys()
output.mkdir()
plan = output / 'plan.json'
subprocess.run([sys.executable, planner, '--capture', capture, '--configuration', config,
                '--stage', stage, '--plan', plan], check=True)
recipes = json.loads(plan.read_text())
actions = recipes['actions']
archive_index, = [index for index, row in enumerate(actions)
                  if row['label'] == label and Path(row['outputs'][0]).name == f'lib{module}.a']
producers = {Path(path): index for index, action in enumerate(actions) for path in action['outputs']}
pending = [archive_index]
needed = {archive_index}
while pending:
    index = pending.pop()
    for path in map(Path, actions[index]['inputs']):
        producer = next((producers[parent] for parent in (path, *path.parents) if parent in producers), None)
        if producer is not None and producer not in needed:
            needed.add(producer)
            pending.append(producer)
recipes['actions'] = [actions[index] for index in sorted(needed)]
plan.write_text(json.dumps(recipes))

raw = subprocess.check_output([citrus, '--json', 'ios', 'compile', plan, '--root', stage, '--jobs', '2'])
(output / 'build-glob.json').write_bytes(raw)
build = json.loads(raw)['ios']
archive = stage / actions[archive_index]['outputs'][0]
symbols = subprocess.check_output(['/usr/bin/xcrun', 'nm', '-gU', archive], text=True)
assert 'citrusGlobSourceProbe' in symbols, 'the archive is missing the new Swift source'
report = {'source': str(source), 'modules': {name: len(paths) for name, paths in source_maps.items()},
          'built': build['built'], 'reused': build['reused'], 'elapsed_seconds': build['seconds']}
(output / 'glob-proof.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
