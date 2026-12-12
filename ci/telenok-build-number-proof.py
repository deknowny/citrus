import json
from pathlib import Path, PurePosixPath
import plistlib
import sys
import zipfile

output, number = Path(sys.argv[1]), sys.argv[2]
ipa, = (output / 'stage' / 'bazel-out').rglob('Telegram.ipa')
with zipfile.ZipFile(ipa) as archive:
    manifests = {}
    for name in archive.namelist():
        path = PurePosixPath(name)
        if path.name == 'Info.plist' and path.parent.suffix in {'.app', '.appex'}:
            plist = plistlib.loads(archive.read(name))
            manifests[str(path.parent)] = {
                'bundle_id': plist['CFBundleIdentifier'], 'build': plist['CFBundleVersion'],
            }
assert len(manifests) == 3 and all(manifest['build'] == number for manifest in manifests.values()), manifests
build = json.loads((output / 'number-build.json').read_text())['ios']
rebuilt = [action['label'] for action in build['actions'] if not action['hit']]
assert '//Telegram:BuildNumberInfoPlist' in rebuilt
report = {'build_number': number, 'outputs': manifests, 'citrus': {
    'built': build['built'], 'reused': build['reused'], 'elapsed_seconds': build['seconds'], 'rebuilt_labels': rebuilt,
}}
(output / 'version-proof.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
