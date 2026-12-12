#!/usr/bin/env python3
"""Rebuild the existing simulator graph after the pilot Swift body edit."""

import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import time

from ios_package_inventory import application


def compile_app(citrus, output, name):
    start = time.monotonic()
    log = output / f'{name}.json'
    with log.open('wb') as stream:
        subprocess.run([str(citrus), '--json', 'ios', 'compile', str(output / 'plan.json'),
                        '--root', str(output / 'stage'), '--jobs', '2'], stdout=stream, check=True)
    elapsed = time.monotonic() - start
    report = json.loads(log.read_bytes())['ios']
    return {**{field: report[field] for field in ('built', 'reused', 'cache_bytes', 'evicted')},
            'elapsed_seconds': elapsed}


def main():
    citrus, output = map(Path, sys.argv[1:])
    spec = importlib.util.spec_from_file_location('swift_pilot', Path(__file__).with_name('swift-pilot.py'))
    pilot = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(pilot)
    name, expected, replacements = pilot.SCENARIOS['body']
    source = Path(name)
    original = source.read_bytes()
    edit = original.replace(expected.encode(), replacements[0].encode())
    stage = output / 'stage'
    if edit == original or original.count(expected.encode()) != 1 or not source.samefile(stage / source):
        raise ValueError(f'Cannot run the pilot edit through the staged source {source}')
    prime = compile_app(citrus, output, 'prime')
    warm = compile_app(citrus, output, 'warm')
    if warm['built']:
        raise RuntimeError('The unedited simulator graph was not warm')
    try:
        source.write_bytes(edit)
        changed = compile_app(citrus, output, 'edited')
        if changed['built'] == 0:
            raise RuntimeError('The edited Swift input did not invalidate any actions')
        ipa, = (stage / 'bazel-out').rglob('Telegram.ipa')
        inventory = application(ipa)
        if len(inventory['extensions']) != 2 or inventory['bundle_id'] != 'org.example.TelenokCI':
            raise RuntimeError('The edited build has an unexpected application inventory')
        with ipa.open('rb') as stream:
            checksum = hashlib.file_digest(stream, 'sha256').hexdigest()
    finally:
        source.write_bytes(original)
    report = {'edited_file': name, 'prime': prime, 'warm': warm, 'body_edit': changed,
              'ipa_sha256': checksum, 'application': inventory}
    (output / 'replay.json').write_text(json.dumps(report, indent=2) + '\n')
    print(json.dumps(report, indent=2))


if __name__ == '__main__':
    main()
