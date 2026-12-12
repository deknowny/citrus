#!/usr/bin/env python3
"""Rebuild the existing simulator graph after the pilot Swift body edit."""

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import time

from bazel_action_graph import ActionGraph
from ios_graph_snapshot import load_simulator_capture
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
    parser = argparse.ArgumentParser(description=__doc__)
    for argument in ("citrus", "output", "capture", "configuration"):
        parser.add_argument(argument, type=Path)
    parser.add_argument("--relink", action="store_true", help="change compiled code as well as Swift source bytes")
    args = parser.parse_args()
    citrus, output, capture, configuration = args.citrus, args.output, args.capture, args.configuration
    graph_path = capture / 'aquery.json'
    graph = ActionGraph(json.loads(graph_path.read_text()))
    developer_dir = Path(os.environ['DEVELOPER_DIR'])
    spec = importlib.util.spec_from_file_location('swift_pilot', Path(__file__).with_name('swift-pilot.py'))
    pilot = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(pilot)
    name, expected, replacements = pilot.SCENARIOS['body']
    source = Path(name)
    original = source.read_bytes()
    replacement = "return lhs.rawValue > rhs.rawValue" if args.relink else replacements[0]
    edit = original.replace(expected.encode(), replacement.encode())
    stage = output / 'stage'
    if edit == original or original.count(expected.encode()) != 1 or not source.samefile(stage / source):
        raise ValueError(f'Cannot run the pilot edit through the staged source {source}')
    prime = compile_app(citrus, output, 'prime')
    warm = compile_app(citrus, output, 'warm')
    if warm['built']:
        raise RuntimeError('The unedited simulator graph was not warm')
    ipa, = (stage / 'bazel-out').rglob('Telegram.ipa')
    with ipa.open('rb') as stream:
        original_checksum = hashlib.file_digest(stream, 'sha256').hexdigest()
    try:
        source.write_bytes(edit)
        subprocess.run(['git', '-c', 'user.name=Citrus CI', '-c', 'user.email=citrus@example.invalid',
                        '-c', 'commit.gpgsign=false', 'commit', '--only', '-m', 'Measure an iOS Swift body edit', name],
                       check=True)
        edited_commit = subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
        load_simulator_capture(capture, graph, graph_path, configuration, developer_dir)
        changed = compile_app(citrus, output, 'edited')
        if changed['built'] == 0:
            raise RuntimeError('The edited Swift input did not invalidate any actions')
        inventory = application(ipa)
        if len(inventory['extensions']) != 2 or inventory['bundle_id'] != 'org.example.TelenokCI':
            raise RuntimeError('The edited build has an unexpected application inventory')
        with ipa.open('rb') as stream:
            checksum = hashlib.file_digest(stream, 'sha256').hexdigest()
        if args.relink and checksum == original_checksum:
            raise RuntimeError('Changing compiled code did not change the simulator IPA')
    finally:
        source.write_bytes(original)
    report = {'edited_file': name, 'edited_commit': edited_commit, 'prime': prime, 'warm': warm, 'body_edit': changed,
              'original_ipa_sha256': original_checksum, 'ipa_sha256': checksum, 'application': inventory}
    (output / 'replay.json').write_text(json.dumps(report, indent=2) + '\n')
    print(json.dumps(report, indent=2))


if __name__ == '__main__':
    main()
