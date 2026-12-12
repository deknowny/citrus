import json
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import time


capture_path, output = map(Path, sys.argv[1:])
capture = json.loads(capture_path.read_text())
options = capture['options']
assert capture['target'] == '//Telegram:Telegram' and '--ios_multi_cpus=sim_arm64' in options
assert any(option == '-c' and value == 'opt' for option, value in zip(options, options[1:]))
assert capture['commit'] == subprocess.check_output(['git', 'rev-parse', 'HEAD'], text=True).strip()
version = json.loads(Path('versions.json').read_text())['bazel'].split(':')[0]
bazel = Path(f'build-input/bazel-{version}-darwin-arm64').resolve(strict=True)
output.mkdir()
command = [bazel, f'--output_base={output.parent / "optimized-bazel"}', 'build', capture['target'],
           *options, '--jobs=2', '--local_resources=memory=4096', '--remote_cache=', '--disk_cache=']
times = []
for index in range(4):
    start = time.monotonic()
    with (output / f'bazel-{index}.log').open('wb') as log:
        subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, check=True)
    times.append(time.monotonic() - start)
shutil.copyfile(Path('bazel-bin/Telegram/Telegram.ipa'), output / 'Telegram.ipa')
report = {'cold_seconds': times[0], 'warm_seconds': times[1:], 'warm_median_seconds': statistics.median(times[1:])}
(output / 'timings.json').write_text(json.dumps(report, indent=2) + '\n')
print(json.dumps(report, indent=2))
