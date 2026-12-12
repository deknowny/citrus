"""Describe the Mach-O inputs that affect simulator Swift runtime collection."""

import hashlib
import json
import os
from pathlib import Path
import struct
import sys


ARM64 = 0x0100000C
BUILD_VERSION = 0x32
IOS_SIMULATOR = 7
# The runtime collector reads linked libraries. The rules_apple wrapper also
# reads architectures and minimum OS versions. Preserve the remaining load
# commands unless they only describe code, symbols, offsets or signatures.
IMPLEMENTATION_COMMANDS = {
    0x02,  # LC_SYMTAB
    0x0B,  # LC_DYSYMTAB
    0x19,  # LC_SEGMENT_64
    0x1B,  # LC_UUID
    0x1D,  # LC_CODE_SIGNATURE
    0x1E,  # LC_SEGMENT_SPLIT_INFO
    0x22, 0x80000022,  # LC_DYLD_INFO, LC_DYLD_INFO_ONLY
    0x26,  # LC_FUNCTION_STARTS
    0x80000028,  # LC_MAIN
    0x29,  # LC_DATA_IN_CODE
    0x2B,  # LC_DYLIB_CODE_SIGN_DRS
    0x80000033,  # LC_DYLD_EXPORTS_TRIE
    0x80000034,  # LC_DYLD_CHAINED_FIXUPS
    0x36,  # LC_ATOM_INFO
    0x37,  # LC_FUNCTION_VARIANTS
    0x38,  # LC_FUNCTION_VARIANT_FIXUPS
}


def simulator_load_commands(stream):
    header = stream.read(32)
    if len(header) != 32 or header[:4] != b"\xcf\xfa\xed\xfe":
        return None
    cpu, _, kind, count, length, _, _ = struct.unpack_from("<7I", header, 4)
    if (cpu != ARM64 or kind not in {2, 6} or length > min(1 << 20, os.fstat(stream.fileno()).st_size - 32)
            or count > length // 8):
        return None
    commands = stream.read(length)
    if len(commands) != length:
        return None
    relevant = [header[:16], header[24:]]
    platforms = []
    cursor = 0
    for _ in range(count):
        if cursor + 8 > length:
            return None
        command, size = struct.unpack_from("<II", commands, cursor)
        if size < 8 or cursor + size > length:
            return None
        if command == BUILD_VERSION:
            if size < 24:
                return None
            platforms.append(struct.unpack_from("<I", commands, cursor + 8)[0])
        if command not in IMPLEMENTATION_COMMANDS:
            relevant.append(commands[cursor:cursor + size])
        cursor += size
    return b"".join(relevant) if cursor == length and platforms == [IOS_SIMULATOR] else None


def fingerprint(path):
    with path.open("rb") as stream:
        commands = simulator_load_commands(stream)
        if commands is not None:
            return {"load_commands": hashlib.sha256(commands).hexdigest()}
        stream.seek(0)
        digest = hashlib.sha256()
        while chunk := stream.read(1024 * 1024):
            digest.update(chunk)
        return {"file": digest.hexdigest()}


def main():
    output, *binaries = map(Path, sys.argv[1:])
    data = {str(path): fingerprint(path) for path in binaries}
    output.write_text(json.dumps(data, sort_keys=True) + "\n")


if __name__ == "__main__":
    main()
