import hashlib
import json
from pathlib import Path
import statistics
import subprocess
import sys
import time


tools, output = map(Path, sys.argv[1:])
stage = output / 'stage'
plan = output / 'plan.json'
receipts = stage / '.citrus-ios-state' / 'receipts-v2.json'
versions = {'baseline': tools / 'citrus-baseline', 'candidate': tools / 'citrus'}
ipa, = stage.glob('bazel-out/**/bin/Telegram/Telegram.ipa')


def ipa_digest():
    with ipa.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def check(builder):
    started = time.monotonic()
    raw = subprocess.check_output([versions[builder], '--json', 'ios', 'compile', plan, '--root', stage, '--jobs', '2'])
    elapsed = time.monotonic() - started
    report = json.loads(raw)['ios']
    assert report['built'] == 0 and all(row['kept_outputs'] for row in report['actions']), (builder, report['built'])
    assert report['cache_bytes'] > 0, 'use the same managed artifact store as the app build'
    return {'wall_seconds': elapsed, 'engine_seconds': report['seconds'], 'actions': report['reused'],
            'cache_bytes': report['cache_bytes']}


before = ipa_digest()
for builder in versions:
    check(builder)
state = json.loads(receipts.read_text())
file_count = len(state['files'])
file_bytes = sum(Path(filename).stat().st_size for filename in state['files'])
state['files'] = {}
fixed_receipts = json.dumps(state)
samples = {builder: [] for builder in versions}
for index in range(3):
    order = list(versions)
    if index % 2:
        order.reverse()
    for builder in order:
        receipts.write_text(fixed_receipts)
        samples[builder].append(check(builder))
assert before == ipa_digest()
result = {'samples': samples, 'median_wall_seconds': {builder: statistics.median(row['wall_seconds'] for row in runs)
                                                      for builder, runs in samples.items()}, 'ipa_sha256': before,
          'files_rehashed': file_count, 'bytes_rehashed': file_bytes}
(output / 'file-receipts-proof.json').write_text(json.dumps(result, indent=2) + '\n')
print(json.dumps(result, indent=2))
