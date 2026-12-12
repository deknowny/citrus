import copy
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import zipfile

from ios_catalog import catalog_digest
from ios_simulator_seal import catalog_seal_matches, executable_bytes

source, scratch = map(Path, sys.argv[1:])
app_path = 'Payload/Telenok.app'
app = scratch / app_path
subprocess.run(['/usr/bin/ditto', '-x', '-k', source, scratch], check=True)
manifest = plistlib.loads((app / 'Info.plist').read_bytes())
assert manifest['CFBundleIdentifier'] == 'org.example.TelenokCI'
executable = manifest['CFBundleExecutable']
assets = app / 'Assets.car'
expected = catalog_digest(assets)
# The BOM index and every rendition stay unchanged when the unused tail grows.
with assets.open('ab') as stream:
    stream.write(b'\0')
assert catalog_digest(assets) == expected, 'asset catalog canonical content changed'
subprocess.run(['/usr/bin/codesign', '--force', '--sign', '-', '--timestamp=none',
                '--preserve-metadata=entitlements,flags,identifier,requirements', app], check=True)
seal = '_CodeSignature/CodeResources'
changed = {f'{app_path}/{name}' for name in ('Assets.car', executable, seal)}
output = scratch / 'resealed.ipa'
with zipfile.ZipFile(source) as first, zipfile.ZipFile(output, 'w') as second:
    for member in first.infolist():
        entry = copy.copy(member)
        with second.open(entry, 'w', force_zip64=entry.file_size > zipfile.ZIP64_LIMIT) as destination:
            if entry.filename in changed:
                origin = (scratch / entry.filename).open('rb')
            else:
                origin = first.open(member)
            with origin:
                shutil.copyfileobj(origin, destination)
    code_entry = f'{app_path}/{executable}'
    reference_code = first.read(code_entry)
    candidate_code = (app / executable).read_bytes()
    assert reference_code != candidate_code
    assert executable_bytes(reference_code) == executable_bytes(candidate_code)
changed.remove(f'{app_path}/Assets.car')
assert catalog_seal_matches(source, output, sorted(changed)), 'ad-hoc catalog seal rejected'
assert not catalog_seal_matches(source, output, [*changed, f'{app_path}/Info.plist'])
print('Verified a real simulator IPA after changing and re-sealing an equivalent catalog')
