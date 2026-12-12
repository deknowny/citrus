import hashlib
import json
from pathlib import Path
import subprocess
import sys
import time


report = Path(sys.argv[1])
root = report / 'stage'
plan = json.loads((report / 'plan.json').read_text())
action, = [item for item in plan['actions'] if item['label'] == '//Telegram:TelegramUIFramework'
           and item['outputs'][0].endswith('/TelegramUIFramework_bin')]
output, = [root / name for name in action['outputs']]
saved = report / 'original-framework-link'


def digest(file):
    with file.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


output.replace(saved)
reference = digest(saved)
samples = []
try:
    for options in ([], ['-Wl,-print_statistics'], []):
        log = report / f'framework-link-{len(samples)}.log'
        with log.open('wb') as stream:
            started = time.monotonic()
            subprocess.run(['/usr/bin/time', '-lp', *action['argv'], *options], cwd=root, stdout=stream,
                           stderr=subprocess.STDOUT, env={'PATH': '/usr/bin:/bin:/usr/sbin:/sbin', **action['env']},
                           check=True, timeout=180)
            elapsed = time.monotonic() - started
        samples.append({'linker_flags': options, 'wall_seconds': elapsed, 'bytes': output.stat().st_size,
                        'sha256': digest(output), 'same_sha_as_citrus': digest(output) == reference,
                        'log': log.name})
        output.unlink()
finally:
    saved.replace(output)
summary = {'samples': samples, 'reference_sha256': reference, 'declared_input_count': len(action['inputs'])}
(report / 'framework-link-profile.json').write_text(json.dumps(summary, indent=2) + '\n')
print(json.dumps(summary, indent=2))
