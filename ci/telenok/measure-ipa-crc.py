import json
from pathlib import Path
import shutil
import statistics
import struct
import subprocess
import sys
import time
import zipfile


def unzip(path):
    subprocess.run(["/usr/bin/unzip", "-t", "-qq", path], check=True)


def python_zipfile(path):
    with zipfile.ZipFile(path) as archive:
        names = archive.namelist()
        if len(set(names)) != len(names):
            raise ValueError(f"{path}: duplicate ZIP entry")
        invalid = archive.testzip()
        if invalid is not None:
            raise ValueError(f"{path}: invalid CRC in {invalid}")


def corrupt_data(source, destination):
    shutil.copyfile(source, destination)
    with zipfile.ZipFile(source) as archive:
        entry = max((entry for entry in archive.infolist() if entry.compress_type == zipfile.ZIP_STORED),
                    key=lambda entry: entry.file_size)
    with destination.open("r+b") as output:
        output.seek(entry.header_offset + 26)
        name_size, extra_size = struct.unpack("<HH", output.read(4))
        offset = output.tell() + name_size + extra_size + entry.file_size // 2
        output.seek(offset)
        byte = output.read(1)
        output.seek(offset)
        output.write(bytes([byte[0] ^ 1]))
    return entry.filename


root = Path(sys.argv[1])
ipa, = root.rglob("Telegram.ipa")
checks = [unzip, python_zipfile]
samples = {check.__name__: [] for check in checks}
for trial in range(6):
    for check in checks if trial % 2 == 0 else reversed(checks):
        start = time.monotonic()
        check(ipa)
        samples[check.__name__].append(time.monotonic() - start)

damaged = root / "bad-crc.ipa"
damaged_entry = corrupt_data(ipa, damaged)
for check in checks:
    try:
        check(damaged)
    except (ValueError, subprocess.CalledProcessError):
        continue
    raise RuntimeError(f"{check.__name__} accepted a corrupt archive")

print(json.dumps({"bytes": ipa.stat().st_size, "damaged_entry": damaged_entry, "seconds": samples,
                  "median": {name: statistics.median(values) for name, values in samples.items()}}, indent=2))
