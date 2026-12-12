import json
from pathlib import Path, PurePosixPath
import plistlib
import sys
import zipfile

output, number, version = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
ipa, = (output / 'stage' / 'bazel-out').rglob('Telegram.ipa')
with zipfile.ZipFile(ipa) as archive:
    manifests = {}
    for name in archive.namelist():
        path = PurePosixPath(name)
        if path.name == 'Info.plist' and path.parent.suffix in {'.app', '.appex'}:
            plist = plistlib.loads(archive.read(name))
            manifests[str(path.parent)] = {
                'bundle_id': plist['CFBundleIdentifier'], 'build': plist['CFBundleVersion'],
                'version': plist['CFBundleShortVersionString'],
            }
assert len(manifests) == 3 and all(manifest['build'] == number and manifest['version'] == version
                                   for manifest in manifests.values()), manifests
build = json.loads((output / 'number-build.json').read_text())['ios']
rebuilt = [action['label'] for action in build['actions'] if not action['hit']]
assert '//Telegram:VersionInfoPlist' in rebuilt and '//Telegram:BuildNumberInfoPlist' not in rebuilt
report = {'build_number': number, 'app_version': version, 'outputs': manifests, 'citrus': {
    'built': build['built'], 'reused': build['reused'], 'elapsed_seconds': build['seconds'], 'rebuilt_labels': rebuilt,
}}
(output / 'version-proof.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
