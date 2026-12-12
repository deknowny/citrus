import hashlib
import importlib.util
import json
from pathlib import Path
import stat
import subprocess
import sys
import time


citrus, output = map(Path, sys.argv[1:])
spec = importlib.util.spec_from_file_location('swift_pilot', Path(__file__).with_name('swift-pilot.py'))
pilot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pilot)
name, old, replacements = pilot.SCENARIOS['body']
path = Path(name)
original = path.read_bytes()
source = original.decode()
stage = output / 'stage'
plan = output / 'plan.json'
assert source.count(old) == 1 and path.samefile(stage / path)
actions = json.loads(plan.read_text())['actions']
collector, = [action for action in actions if action['outputs'][0].endswith('/swiftlibs')]
collector_output = collector['outputs'][0]
manifest, = [stage / action['outputs'][0] for action in actions if action['label'] == '//Telegram:SwiftRuntimeInputs']
original_manifest = json.loads(manifest.read_text())
assert len(original_manifest) == 4 and all('load_commands' in role for role in original_manifest.values()), original_manifest


def files(directory):
    result = {}
    for member in sorted(directory.rglob('*')):
        if member.is_file():
            with member.open('rb') as stream:
                result[member.relative_to(directory).as_posix()] = [
                    hashlib.file_digest(stream, 'sha256').hexdigest(), stat.S_IMODE(member.stat().st_mode),
                ]
    return result


try:
    path.write_text(source.replace(old, replacements[-1]))
    raw = subprocess.check_output([citrus, '--json', 'ios', 'compile', plan, '--root', stage, '--jobs', '2'])
    (output / 'build-edit.json').write_bytes(raw)
    build = json.loads(raw)['ios']
    swift_runtime, = [item for item in build['actions'] if item['primary_output'] == collector_output]
    probe, = [item for item in build['actions'] if item['label'] == '//Telegram:SwiftRuntimeInputs']
    assert any(item['primary_output'].endswith('/TelegramUIFramework_bin') and not item['hit']
               for item in build['actions'])
    assert not probe['hit'] and swift_runtime['hit'] and json.loads(manifest.read_text()) == original_manifest

    standalone = output / 'fresh-swift-libraries'
    control = collector['argv'].copy()
    control[control.index('--output_path') + 1] = str(standalone)
    start = time.monotonic()
    subprocess.run(control, cwd=stage, env={'PATH': '/usr/bin:/bin:/usr/sbin:/sbin', **collector['env']}, check=True)
    fresh_seconds = time.monotonic() - start
    contents = files(standalone)
    assert files(stage / collector_output) == contents, 'cached libraries differ from fresh Swift runtime collection'
    report = {'built': build['built'], 'reused': build['reused'], 'app_seconds': build['seconds'],
              'probe_seconds': probe['execution_seconds'], 'collector_hit_seconds': swift_runtime['seconds'],
              'collector_fresh_seconds': fresh_seconds, 'equal_runtime_files': contents}
    (output / 'runtime-proof.json').write_text(json.dumps(report, indent=2) + '\n')
    print(json.dumps(report, indent=2))
finally:
    path.write_bytes(original)
