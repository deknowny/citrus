from collections import Counter
import copy
import importlib.util
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
from zipfile import ZipFile


capture, config, output, recipe = map(Path, sys.argv[1:])
sys.path.insert(0, str(recipe))
planner_path = Path(__file__).with_name('optimized-plan.py')
spec = importlib.util.spec_from_file_location('planning', planner_path)
planner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(planner)


def build(name, recipes):
    plan.write_text(json.dumps(recipes))
    raw = subprocess.check_output([capture / 'citrus', '--json', 'ios', 'compile', plan, '--root', stage, '--jobs', '2'])
    (output / f'build-{name}.json').write_bytes(raw)
    return json.loads(raw)['ios']


def packaged_entries(stage, filenames):
    results = {}
    for name in filenames:
        archive = stage / name
        results[name] = planner.artifact_contents(archive)
        with ZipFile(archive) as compressed:
            results[name]['entry_modes'] = {item.filename: item.external_attr for item in compressed.infolist()}

    ipa, = [name for name in filenames if name.endswith('.ipa')]
    with tempfile.TemporaryDirectory() as extraction:
        subprocess.run(['/usr/bin/ditto', '-x', '-k', stage / ipa, extraction], check=True)
        app, = (Path(extraction) / 'Payload').glob('*.app')
        subprocess.run(['/usr/bin/codesign', '--verify', '--deep', '--strict', app], check=True)
    return results


output.mkdir()
stage = output / 'stage'
plan = output / 'plan.json'
subprocess.run([sys.executable, planner_path, '--capture', capture, '--configuration', config,
                '--stage', stage, '--plan', plan], check=True)
common = json.loads(plan.read_text())
helper = stage / planner.BUNDLE_DIRECTORY_TOOL
helper.parent.mkdir(exist_ok=True)
shutil.copyfile(recipe / helper.name, helper)

# Use the production recipe unchanged for the baseline, and apply the fork's
# exact proposed transformation for the candidate on the same captured actions.
namespace = vars(planner).copy()
transformation = Path(__file__).with_name('fuse-embedded-bundles.py')
exec(compile(transformation.read_text(), str(transformation), 'exec'), namespace)
trials = {'application': copy.deepcopy(common), 'embedded': copy.deepcopy(common)}
planner.fuse_simulator_bundle(trials['application']['actions'], stage, '//Telegram:Telegram')
namespace['fuse_simulator_bundle'](trials['embedded']['actions'], stage, '//Telegram:Telegram')
assert len(trials['application']['actions']) - len(trials['embedded']['actions']) == 3

unsigned = {row['outputs'][0] for row in common['actions'] if row['outputs'][0].endswith('/unprocessed_archive.zip')}
signed = {row['outputs'][0] for row in common['actions'] if set(row['inputs']) & unsigned}
assert len(unsigned) == len(signed) == 4
scripts = Counter(row['label'] for row in common['actions'] if row['outputs'][0] in signed)
print('Populate the common stage', flush=True)
build('prime', trials['application'])

samples = {name: [] for name in trials}
archive_bytes = {}
run = os.environ['GITHUB_RUN_ID']
for index in range(3):
    order = list(trials)
    if index % 2:
        order.reverse()
    for name in order:
        recipes = trials[name]
        packaging = Counter()
        for row in recipes['actions']:
            if row['outputs'][0] in unsigned | signed:
                packaging[row['label']] += 1
                row['env']['CITRUS_PACKAGING_PROOF'] = f'{run}-{name}-{index}'
        measured = build(f'{name}-{index}', recipes)
        rebuilt = Counter(row['label'] for row in measured['actions'] if not row['hit'])
        assert packaging <= rebuilt <= packaging + scripts, (packaging, rebuilt)
        samples[name].append(measured['seconds'])
        if index == 0:
            archive_bytes[name] = sum((stage / row['outputs'][0]).stat().st_size for row in recipes['actions']
                                      if row['outputs'][0] in unsigned | signed)
            entries = packaged_entries(stage, signed)
            if name == 'application':
                baseline = entries
            else:
                assert entries == baseline, [path for path in signed if entries[path] != baseline[path]]
        print(name, measured['seconds'], flush=True)

result = {'seconds': samples, 'archive_bytes': archive_bytes, 'median': {key: statistics.median(values) for key, values in samples.items()},
          'entries_compared': {Path(path).name: len(row['entries']) for path, row in baseline.items()}}
(output / 'embedded-bundles.json').write_text(json.dumps(result, indent=2) + '\n')
print(json.dumps(result, indent=2))
