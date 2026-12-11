"""Compare Mach-O object bytes without Swift's compilation fingerprint."""

import hashlib
import os
import struct


def swift_module_hash(stream, start, size):
    stream.seek(start)
    header = stream.read(32)
    if len(header) != 32 or header[:4] != b"\xcf\xfa\xed\xfe":
        return None
    file_type, count, length = struct.unpack_from("<III", header, 12)
    if file_type != 1 or length > size - 32 or count > length // 8:
        return None
    commands = stream.read(length)
    if len(commands) != length:
        return None
    cursor = 0
    sections = []
    for _ in range(count):
        if cursor + 8 > length:
            return None
        command, command_size = struct.unpack_from("<II", commands, cursor)
        if command_size < 8 or cursor + command_size > length:
            return None
        if command == 0x19 and command_size >= 72:
            section_count, = struct.unpack_from("<I", commands, cursor + 64)
            if 72 + section_count * 80 != command_size:
                return None
            for index in range(section_count):
                section = cursor + 72 + index * 80
                name = commands[section:section + 16].rstrip(b"\0")
                segment = commands[section + 16:section + 32].rstrip(b"\0")
                if (segment, name) != (b"__LLVM", b"__swift_modhash"):
                    continue
                data_size, offset = struct.unpack_from("<QI", commands, section + 40)
                if data_size != 16 or offset < length + 32 or offset + data_size > size:
                    return None
                sections.append((start + offset, data_size))
        cursor += command_size
    return sections[0] if cursor == length and len(sections) == 1 else None


def digest_without_ranges(stream, ranges):
    stream.seek(0)
    digest = hashlib.sha256()
    for offset, size in sorted(ranges):
        remaining = offset - stream.tell()
        if remaining < 0:
            raise ValueError("overlapping binary ranges")
        while remaining:
            chunk = stream.read(min(remaining, 1024 * 1024))
            if not chunk:
                raise ValueError("unexpected end of binary")
            digest.update(chunk)
            remaining -= len(chunk)
        digest.update(b"\0" * size)
        stream.seek(size, os.SEEK_CUR)
    return hashlib.file_digest(stream, lambda: digest).hexdigest()


def object_digest(path):
    with path.open("rb") as stream:
        section = swift_module_hash(stream, 0, path.stat().st_size)
        return digest_without_ranges(stream, [section] if section else [])
