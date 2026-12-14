"""Reject Android tools that link or search outside the portable bundle via Homebrew."""

import argparse
import os
from pathlib import Path
import re
import struct
import subprocess


THIN = {b'\xfe\xed\xfa\xce', b'\xce\xfa\xed\xfe', b'\xfe\xed\xfa\xcf', b'\xcf\xfa\xed\xfe'}
FAT = {
    b'\xca\xfe\xba\xbe': '>III', b'\xbe\xba\xfe\xca': '<III',
    b'\xca\xfe\xba\xbf': '>IIQ', b'\xbf\xba\xfe\xca': '<IIQ',
}
ABSOLUTE_DEPENDENCY = re.compile(r'(?:/opt/homebrew|/usr/local)(?:/|$)')


def is_mach_o(path):
    with path.open('rb') as binary:
        magic = binary.read(4)
        if magic in THIN:
            return True
        layout = FAT.get(magic)
        if layout is None:
            return False
        size = os.fstat(binary.fileno()).st_size
        count = binary.read(4)
        first = binary.read(struct.calcsize(layout))
        if len(count) != 4 or len(first) != struct.calcsize(layout):
            return False
        order = 'big' if layout[0] == '>' else 'little'
        arch_count = int.from_bytes(count, order)
        table_end = 8 + arch_count * (32 if layout.endswith('Q') else 20)
        _, _, offset = struct.unpack(layout, first)
        if arch_count == 0 or not table_end <= offset <= size - 4:
            return False
        # Java class files also start with CAFEBABE. A fat Mach-O has a real slice.
        binary.seek(offset)
        return binary.read(4) in THIN


def find_mach_o(roots):
    def unreadable(error):
        raise error

    for root in roots:
        if not root.is_dir():
            raise SystemExit(f'Missing tool directory {root}')
        for directory, _, files in os.walk(root, onerror=unreadable):
            for name in files:
                path = Path(directory) / name
                if path.is_file() and not path.is_symlink() and is_mach_o(path):
                    yield path


def violations(option, paths):
    result = subprocess.run(['/usr/bin/otool', option, *paths], check=True, capture_output=True, text=True)
    binary = ''
    for line in result.stdout.splitlines():
        if line.endswith(':') and not line.startswith((' ', '\t')):
            binary = line[:-1]
        elif line.startswith((' ', '\t')):
            value = line.strip()
            if option == '-l':
                if not value.startswith('path '):
                    continue
                value = value.removeprefix('path ').split(' (offset ', 1)[0]
            else:
                value = value.split(' (compatibility version ', 1)[0]
            if ABSOLUTE_DEPENDENCY.search(value):
                yield f'{binary}: {value}'


def main(roots):
    paths = sorted(set(find_mach_o(roots)))
    if not paths:
        raise SystemExit('No Mach-O files found in Android tools')
    errors = []
    for offset in range(0, len(paths), 64):
        chunk = paths[offset:offset + 64]
        errors.extend(violations('-L', chunk))
        errors.extend(violations('-l', chunk))
    if errors:
        raise SystemExit('\n'.join(errors))
    print(f'{len(paths)} Mach-O files checked: no Homebrew or /usr/local dependencies')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('roots', type=lambda path: Path(path).resolve(), nargs='+')
    main(parser.parse_args().roots)
