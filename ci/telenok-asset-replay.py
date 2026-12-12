import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import zipfile


asset = Path('Telegram/Telegram-iOS/Resources/NavigationBackArrowLight@2x.png')
capture, config, output = map(Path, sys.argv[1:])
citrus = capture / 'citrus-candidate'
planner = Path(__file__).with_name('ios-native-plan.py')


def build(name):
    stage = output / 'stage'
    plan = output / f'plan-{name}.json'
    subprocess.run([sys.executable, planner, '--capture', capture, '--configuration', config,
                    '--stage', stage, '--plan', plan], check=True)
    raw = subprocess.check_output([citrus, '--json', 'ios', 'compile', plan, '--root', stage, '--jobs', '2'])
    (output / f'build-{name}.json').write_bytes(raw)
    ipa, = (stage / 'bazel-out').rglob('Telegram.ipa')
    return ipa, json.loads(raw)['ios']


def packaged_image(ipa):
    with zipfile.ZipFile(ipa) as archive:
        entry, = [name for name in archive.namelist() if name.endswith('/' + asset.name)]
        return hashlib.sha256(archive.read(entry)).hexdigest()


output.mkdir()
before_ipa, before = build('before')
original = packaged_image(before_ipa)
shutil.rmtree(output / 'stage')
edited = output / asset.name
subprocess.run(['/usr/bin/sips', '--flip', 'horizontal', asset, '--out', edited], check=True)
asset.write_bytes(edited.read_bytes())
subprocess.run(['git', 'add', '--', asset], check=True)
subprocess.run(['git', '-c', 'user.name=Citrus CI', '-c', 'user.email=citrus@example.invalid',
                'commit', '-m', 'Change an existing simulator image'], check=True)
after_ipa, after = build('after')
replacement = packaged_image(after_ipa)
rebuilt = [action['label'] for action in after['actions'] if not action['hit']]
assert original != replacement, 'the IPA did not contain the new image'
assert '//Telegram:Lib' in rebuilt and 1 <= after['built'] < 50 and after['reused'] > 2500, rebuilt
report = {
    'asset': str(asset), 'before': original, 'after': replacement, 'rebuilt_labels': rebuilt,
    'before_seconds': before['seconds'], 'after_seconds': after['seconds'],
    'built': after['built'], 'reused': after['reused'],
}
(output / 'proof.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
