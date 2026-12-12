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
    sections, commands, regions, locations = {}, {}, {}, {}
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
                address, length, offset = struct.unpack_from("<QQI", data, start + 32)
                flags, = struct.unpack_from("<I", data, start + 64)
                if flags & 0xFF in {1, 0xC, 0x12}:
                    continue
                tag = f"{segment},{section}"
                sections[tag] = (length, hashlib.sha256(data[offset:offset + length]).hexdigest())
                regions[tag] = (offset, offset + length)
                indirect_index, = struct.unpack_from("<I", data, start + 68)
                locations[tag] = (address, length, offset, indirect_index)
        if command == 0x1D:
            start, length = struct.unpack_from("<2I", data, cursor + 8)
            signature = (start, start + length)
        cursor += size
    assert cursor == 32 + command_size
    return data, sections, commands, regions, signature, locations


def stub_targets(binary, changed_words):
    data, _, commands, regions, _, locations = binary
    symbol_table, = [value for key, value in commands.items() if ":0x00000002:" in key]
    _, _, symoff, _, stroff, _ = struct.unpack("<6I", symbol_table)
    symbol_dynamic, = [value for key, value in commands.items() if ":0x0000000b:" in key]
    indirect_off, indirect_count = struct.unpack_from("<2I", symbol_dynamic, 56)
    result = {}
    for section, words in changed_words.items():
        vm, _, file_start, _ = locations[section]
        bindings = set()
        for relative, _, _ in words:
            old, ldr = struct.unpack_from("<2I", data, file_start + relative - 4)
            assert old & 0x9F00001F == 0x90000010 and ldr & 0xFFC003FF == 0xF9400210, (old, ldr)
            pages = (((old >> 5) & 0x7FFFF) << 2) | ((old >> 29) & 3)
            if pages >= 1 << 20:
                pages -= 1 << 21
            pointer = ((vm + relative - 4) & ~4095) + pages * 4096 + ((ldr >> 10) & 0xFFF) * 8
            for key, (address, length, file_offset, indirect_index) in locations.items():
                if address <= pointer < address + length:
                    index = indirect_index + (pointer - address) // 8
                    assert index < indirect_count
                    symbol_index, = struct.unpack_from("<I", data, indirect_off + index * 4)
                    assert symbol_index < 0x40000000
                    str_index, _, _, ordinal = struct.unpack_from("<IBBH", data, symoff + symbol_index * 16)
                    start = stroff + str_index
                    symbol = name(bytes(data[start:start+256]))
                    slot, = struct.unpack_from("<Q", data, file_offset + pointer - address)
                    bindings.add((key, pointer, symbol, ordinal, slot))
                    break
            else:
                raise ValueError(f"No section contains stub binding {pointer:#x}")
        result[section] = sorted(bindings)
    return result


def binary_report(ref, result):
    first, first_sections, first_commands, first_regions, first_sig, _ = ref
    second, second_sections, second_commands, second_regions, second_sig, _ = result
    common = min(len(first), len(second))
    first_difference = (None if first == second else
                        next((i for i in range(common) if first[i] != second[i]), common))
    command_differences = compare(first_commands, second_commands)
    section_differences = compare(first_sections, second_sections)
    differing_words = {}
    for section in section_differences:
        if first_regions.get(section) != second_regions.get(section):
            continue
        start, end = first_regions[section]
        words = [(offset - start, bytes(first[offset:offset+4]).hex(), bytes(second[offset:offset+4]).hex())
                 for offset in range(start, end, 4) if first[offset:offset+4] != second[offset:offset+4]]
        differing_words[section] = {"count": len(words), "first": words[:48]}
    excluded = {first_sig, *(first_regions[section] for section in differing_words)}
    for key in command_differences:
        if ":0x0000001b:" in key:
            offset = int(key.rsplit(":", 1)[-1])
            excluded.add((offset + 8, offset + 24))
    equal_after_exclusions = len(first) == len(second)
    cursor = 0
    for start, end in sorted(excluded):
        equal_after_exclusions &= first[cursor:start] == second[cursor:start]
        cursor = end
    equal_after_exclusions &= first[cursor:] == second[cursor:]
    return {
        "differing_words": differing_words,
        "stub_targets": {builder: stub_targets(binary, {
            section: values["first"] for section, values in differing_words.items()
        }) for builder, binary in (("bazel", ref), ("citrus", result))} if differing_words else {},
        "remaining_bytes_equal": equal_after_exclusions,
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
