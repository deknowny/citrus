import importlib.util
import json
from pathlib import Path
import shutil
import statistics
import subprocess
import sys


capture, config, output = map(Path, sys.argv[1:])
citrus = capture / 'citrus-profile'
planner_path = Path(__file__).with_name('ios-native-plan.py')
spec = importlib.util.spec_from_file_location('planning', planner_path)
planner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(planner)
stage = output / 'stage'
target = '//Telegram:Telegram'


def build(plan, name):
    raw = subprocess.check_output([citrus, '--json', 'ios', 'compile', plan, '--root', stage, '--jobs', '2'])
    (output / f'build-{name}.json').write_bytes(raw)
    return json.loads(raw)['ios']


def measure(kind):
    plan = output / f'plan-{kind}.json'
    flags = ['--fuse-simulator-bundle'] if kind == 'fused' else []
    subprocess.run([sys.executable, planner_path, '--capture', capture, '--configuration', config,
                    '--stage', stage, '--plan', plan, *flags], check=True)
    build(plan, f'{kind}-prime')
    recipes = json.loads(plan.read_text())
    package = [row for row in recipes['actions'] if row['label'] == target
               and Path(row['outputs'][0]).name in {'unprocessed_archive.zip', 'Telegram.ipa'}]
    assert len(package) == (1 if kind == 'fused' else 2), package
    primary = {row['outputs'][0] for row in package}
    samples = []
    for index in range(2):
        for action in package:
            action.setdefault('env', {})['CITRUS_PACKAGING_PROOF'] = f'{kind}-{index}'
        plan.write_text(json.dumps(recipes))
        report = build(plan, f'{kind}-{index}')
        actions = [row for row in report['actions'] if row['primary_output'] in primary]
        assert all(not row['hit'] and 'execution_seconds' in row for row in actions), actions
        samples.append({'execution_seconds': sum(row['execution_seconds'] for row in actions),
                        'total_seconds': report['seconds'], 'built': report['built'], 'actions': actions})
    ipa, = (stage / 'bazel-out').rglob('Telegram.ipa')
    artifacts = planner.artifact_contents(ipa)
    return artifacts, samples


output.mkdir()
original, original_samples = measure('original')
shutil.rmtree(stage)
fused, fused_samples = measure('fused')
old, new = original['entries'], fused['entries']
differences = sorted(path for path in old.keys() | new.keys() if old.get(path) != new.get(path))
report = {
    'entries_compared': len(old), 'different_entries': differences,
    'median_seconds': {'original': statistics.median(row['execution_seconds'] for row in original_samples),
                       'fused': statistics.median(row['execution_seconds'] for row in fused_samples)},
    'original': original_samples, 'fused': fused_samples,
}
(output / 'direct-bundle-proof.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
assert original == fused, differences
