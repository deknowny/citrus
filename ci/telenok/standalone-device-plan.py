import importlib.util
import json
import os
from pathlib import Path
import sys


capture, output = map(Path, sys.argv[1:])
spec = importlib.util.spec_from_file_location('planning', Path(__file__).with_name('device-native-plan.py'))
planner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(planner)
settings = json.loads((capture / 'capture.json').read_text())
cpus = [option for option in settings['options'] if option.startswith('--ios_multi_cpus=')]
assert cpus == ['--ios_multi_cpus=arm64'] and '--apple_generate_dsym' in settings['options']
assert not settings.get('local_signing_configuration')
graph = planner.ActionGraph(json.loads((capture / 'aquery.json').read_text()))
planner.PHASES['resources'] -= planner.PHASES['provisioning']
plan = planner.stage_plan(graph, None, output / 'stage', set(), Path(os.environ['DEVELOPER_DIR']),
                          phases=('swift', 'clang', 'resources'), app_target=settings['target'], sdk_platform='iPhoneOS')
outputs = {name for row in plan['actions'] for name in row['outputs']}
assert not any(Path(name).suffix in {'.ipa', '.mobileprovision'} for name in outputs)
assert not any(name.endswith('.dSYM') for name in outputs)
assert any(name.endswith('.swiftmodule') for name in outputs)
assert any(name.endswith('.modulemap') for name in outputs) and any(name.endswith('.metallib') for name in outputs)
(output / 'plan.json').write_text(json.dumps(plan))
