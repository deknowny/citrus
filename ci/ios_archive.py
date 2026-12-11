"""Compare Apple static archives without unreferenced ranlib alignment bytes."""

import os
import struct

from ios_macho import digest_without_ranges, swift_module_hash


def index_padding(stream):
    if stream.read(8) != b"!<arch>\n":
        return None
    header = stream.read(60)
    if not header.endswith(b"`\n"):
        return None
    name = header[:16].strip()
    member_size = int(header[48:58])
    if member_size > os.fstat(stream.fileno()).st_size - stream.tell():
        return None
    if name.startswith(b"#1/"):
        name_size = int(name[3:])
        if not 0 < name_size <= min(member_size, 64):
            return None
        name = stream.read(name_size).rstrip(b"\0")
        member_size -= name_size
    if name not in {b"__.SYMDEF", b"__.SYMDEF SORTED"} or member_size < 8:
        return None
    table_size, = struct.unpack("<I", stream.read(4))
    if not 0 < table_size <= member_size - 8 or table_size % 8:
        return None
    rows = struct.iter_unpack("<II", stream.read(table_size))
    last_string = max(index for index, _ in rows)
    string_size, = struct.unpack("<I", stream.read(4))
    if string_size != member_size - table_size - 8 or last_string >= string_size:
        return None
    start = stream.tell()
    stream.seek(last_string, os.SEEK_CUR)
    tail = stream.read(string_size - last_string)
    end = last_string + tail.index(b"\0") + 1
    if len(tail) != string_size - last_string or string_size != ((end + 7) & ~7):
        return None
    return start + end, string_size - end


def swift_member_hashes(stream):
    stream.seek(0)
    if stream.read(8) != b"!<arch>\n":
        return []
    end = os.fstat(stream.fileno()).st_size
    cursor = 8
    fingerprints = []
    while cursor < end:
        stream.seek(cursor)
        header = stream.read(60)
        if not header.endswith(b"`\n"):
            return []
        name, size = header[:16].strip(), int(header[48:58])
        start = stream.tell()
        if size < 0 or start + size > end:
            return []
        cursor = start + size + size % 2
        if name.startswith(b"#1/"):
            name_size = int(name[3:])
            if not 0 < name_size <= min(size, 4096):
                return []
            name = stream.read(name_size).rstrip(b"\0")
            start += name_size
            size -= name_size
        if name.endswith(b".swift.o"):
            fingerprint = swift_module_hash(stream, start, size)
            if fingerprint:
                fingerprints.append(fingerprint)
    return fingerprints if cursor == end else []


def archive_digest(path):
    with path.open("rb") as stream:
        try:
            padding = index_padding(stream)
            fingerprints = swift_member_hashes(stream)
        except (ValueError, struct.error):
            padding, fingerprints = None, []
        if padding:
            fingerprints.append(padding)
        return digest_without_ranges(stream, fingerprints)
