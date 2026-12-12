import hashlib
import json
import struct
import sys
import zipfile


def compare(first, second):
    return [key for key in sorted(first.keys() | second.keys()) if first.get(key) != second.get(key)]


def name(raw):
    return raw.split(b"\0", 1)[0].decode("ascii")


def macho(reader, path):
    data = memoryview(reader.read(path))
    magic, _, _, _, count, command_size, _, _ = struct.unpack_from("<8I", data)
    assert magic == 0xFEEDFACF and 32 + command_size <= len(data)
    cursor = 32
    sections, commands, regions = {}, {}, {}
    signature = None
    for index in range(count):
        command, size = struct.unpack_from("<2I", data, cursor)
        assert size >= 8 and cursor + size <= 32 + command_size
        commands[f"{index}:{command:#010x}:{cursor}"] = bytes(data[cursor:cursor + size])
        if command == 0x19:
            segment = name(bytes(data[cursor + 8:cursor + 24]))
            count_sections, = struct.unpack_from("<I", data, cursor + 64)
            assert size == 72 + 80 * count_sections
            for index in range(count_sections):
                start = cursor + 72 + 80 * index
                section = name(bytes(data[start:start + 16]))
                length, offset = struct.unpack_from("<QI", data, start + 40)
                flags, = struct.unpack_from("<I", data, start + 64)
                if flags & 0xFF in {1, 0xC, 0x12}:
                    continue
                tag = f"{segment},{section}"
                sections[tag] = (length, hashlib.sha256(data[offset:offset + length]).hexdigest())
                regions[tag] = (offset, offset + length)
        if command == 0x1D:
            start, length = struct.unpack_from("<2I", data, cursor + 8)
            signature = (start, start + length)
        cursor += size
    assert cursor == 32 + command_size
    return data, sections, commands, regions, signature


def binary_report(ref, result):
    first, first_sections, first_commands, _, first_sig = ref
    second, second_sections, second_commands, _, second_sig = result
    common = min(len(first), len(second))
    first_difference = (None if first == second else
                        next((i for i in range(common) if first[i] != second[i]), common))
    command_differences = compare(first_commands, second_commands)
    section_differences = compare(first_sections, second_sections)
    return {
        "sizes": {"bazel": len(first), "citrus": len(second)},
        "first_difference": first_difference,
        "changed_load_commands": command_differences,
        "changed_sections": [{"name": section, "bazel": first_sections.get(section),
                              "citrus": second_sections.get(section)} for section in section_differences],
        "build_uuid": {
            "bazel": [command[8:].hex() for key, command in first_commands.items() if ":0x0000001b:" in key],
            "citrus": [command[8:].hex() for key, command in second_commands.items() if ":0x0000001b:" in key],
        },
        "code_signatures": {"bazel": first_sig, "citrus": second_sig},
    }


with zipfile.ZipFile(sys.argv[1]) as baseline, zipfile.ZipFile(sys.argv[2]) as candidate:
    paths = ["Payload/Telenok.app/Telenok", "Payload/Telenok.app/Frameworks/TlkUI.framework/TlkUI"]
    result = {path: binary_report(macho(baseline, path), macho(candidate, path)) for path in paths}
    print(json.dumps(result, indent=2))
