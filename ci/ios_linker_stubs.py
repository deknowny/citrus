"""Verify the equivalent Objective-C import slots used by arm64 simulator stubs."""

import struct


STUBS = {b"__stubs": (12, 4), b"__objc_stubs": (32, 12)}


def linked_image_layout(image):
    if image[:8] != b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01":
        raise ValueError("expected an arm64 Mach-O image")
    count, size = struct.unpack_from("<II", image, 16)
    cursor = 32
    end = cursor + size
    if end > len(image) or count > size // 8:
        raise ValueError("invalid load command table")
    stubs, got, segment_index = [], None, 0
    uuid = signature = symbols = indirect = fixups = None
    for _ in range(count):
        command, length = struct.unpack_from("<II", image, cursor)
        if length < 8 or cursor + length > end:
            raise ValueError("invalid load command")
        if command == 0x19:
            segment = bytes(image[cursor + 8:cursor + 24]).rstrip(b"\0")
            sections, = struct.unpack_from("<I", image, cursor + 64)
            if length != 72 + 80 * sections:
                raise ValueError("invalid segment sections")
            for start in range(cursor + 72, cursor + length, 80):
                name = bytes(image[start:start + 16]).rstrip(b"\0")
                address, size, offset = struct.unpack_from("<QQI", image, start + 32)
                if segment == b"__TEXT" and name in STUBS:
                    stubs.append((offset, size, address, *STUBS[name]))
                if segment == b"__DATA_CONST" and name == b"__got":
                    index, = struct.unpack_from("<I", image, start + 68)
                    got = (address, size, offset, index, segment_index)
            segment_index += 1
        elif command == 0x1B and length == 24:
            uuid = cursor + 8
        elif command == 0x1D and length == 16:
            signature, size = struct.unpack_from("<II", image, cursor + 8)
            if signature < end or size == 0 or signature + size != len(image):
                raise ValueError("the code signature does not end at EOF")
        elif command == 0x2 and length == 24:
            symbols = struct.unpack_from("<4I", image, cursor + 8)
        elif command == 0xB and length == 80:
            indirect = struct.unpack_from("<2I", image, cursor + 56)
        elif command == 0x80000034 and length == 16:
            fixups = struct.unpack_from("<2I", image, cursor + 8)
        cursor += length
    if cursor != end or not all((stubs, got, uuid, symbols, indirect, fixups)):
        raise ValueError("missing linker stub information")
    addr, length, offset, index, segment = got
    start, size = fixups
    version, start_offset = struct.unpack_from("<II", image, start)
    starts = start + start_offset
    if version != 0 or not start < starts < start + size <= len(image):
        raise ValueError("invalid chained fixup table")
    segment_count, = struct.unpack_from("<I", image, starts)
    if segment >= segment_count:
        raise ValueError("missing GOT segment in chained fixups")
    segment_info = starts + struct.unpack_from("<I", image, starts + 4 * (segment + 1))[0]
    pointer_format, = struct.unpack_from("<H", image, segment_info + 6)
    if not starts < segment_info < start + size or pointer_format not in {2, 6}:
        raise ValueError("expected unauthenticated 64-bit chained GOT pointers")
    limit = signature if signature is not None else len(image)
    if offset + length > limit or any(off + n > limit or n % stride
                                      for off, n, _, stride, _ in stubs):
        raise ValueError("invalid linker section boundaries")
    return uuid, signature, stubs, (addr, length, offset, index), symbols, indirect


def binding(image, pointer, got, symbols, indirect):
    address, size, offset, index = got
    delta = pointer - address
    if not 0 <= delta <= size - 8 or delta % 8:
        raise ValueError("stub refers outside the GOT")
    indirect_offset, indirect_count = indirect
    slot = index + delta // 8
    if slot >= indirect_count:
        raise ValueError("stub refers outside the indirect symbol table")
    symbol, = struct.unpack_from("<I", image, indirect_offset + 4 * slot)
    symbol_offset, symbol_count, strings, string_size = symbols
    if symbol >= symbol_count:
        raise ValueError("stub refers outside the symbol table")
    string, kind, section, description, _ = struct.unpack_from("<IBBHQ", image, symbol_offset + 16 * symbol)
    expected = b"_objc_msgSend\0"
    if string + len(expected) > string_size or image[strings + string:strings + string + len(expected)] != expected:
        raise ValueError("changed stub does not bind _objc_msgSend")
    value, = struct.unpack_from("<Q", image, offset + delta)
    if not value >> 63:
        raise ValueError("the GOT entry is a rebase")
    return kind, section, description, value


def target_address(pc, adrp, ldr):
    if adrp & 0x9F00001F != 0x90000010 or ldr & 0xFFC003FF != 0xF9400210:
        raise ValueError("unexpected linker stub instructions")
    pages = (((adrp >> 5) & 0x7FFFF) << 2) | ((adrp >> 29) & 3)
    if pages >= 1 << 20:
        pages -= 1 << 21
    return (pc & ~4095) + pages * 4096 + ((ldr >> 10) & 0xFFF) * 8


def equivalent_objc_stubs(reference, candidate):
    if len(reference) != len(candidate):
        return False
    before, after = memoryview(reference), memoryview(candidate)
    try:
        uuid, signature, stubs, got, symbols, indirect = linked_image_layout(before)
        cursor = 0
        for start, end in sorted([(uuid, uuid + 16), *((offset, offset + size) for offset, size, *_ in stubs)]):
            if cursor > start or before[cursor:start] != after[cursor:start]:
                return False
            cursor = end
        if before[cursor:signature] != after[cursor:signature]:
            return False
        changed = False
        for offset, size, address, stride, load_position in stubs:
            for index in range(0, size, 4):
                first, = struct.unpack_from("<I", before, offset + index)
                second, = struct.unpack_from("<I", after, offset + index)
                if first == second:
                    continue
                if index % stride != load_position:
                    return False
                adrp, = struct.unpack_from("<I", before, offset + index - 4)
                pc = address + index - 4
                if (binding(before, target_address(pc, adrp, first), got, symbols, indirect)
                        != binding(before, target_address(pc, adrp, second), got, symbols, indirect)):
                    return False
                changed = True
        return changed
    except (ValueError, struct.error):
        return False
