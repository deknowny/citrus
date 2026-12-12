import json
import plistlib
import struct
import sys
import zipfile

from ios_linker_stubs import equivalent_objc_stubs, linked_image_layout


binary = "Payload/Telenok.app/Frameworks/TlkUI.framework/TlkUI"
resources = "Payload/Telenok.app/_CodeSignature/CodeResources"
with zipfile.ZipFile(sys.argv[1]) as first, zipfile.ZipFile(sys.argv[2]) as second:
    reference = first.read(binary)
    candidate = second.read(binary)
    assert equivalent_objc_stubs(reference, candidate), "the recorded linker mismatch did not pass"
    _, _, stubs, *_ = linked_image_layout(memoryview(candidate))
    offset, _, _, _, instruction = stubs[0]
    broken = bytearray(candidate)
    broken[64] ^= 1
    assert not equivalent_objc_stubs(reference, broken), "the comparison accepted a changed Mach-O header"
    broken[64] ^= 1
    pos = offset + instruction
    word, = struct.unpack_from("<I", broken, pos)
    struct.pack_into("<I", broken, pos, word ^ 0x400000)
    assert not equivalent_objc_stubs(reference, broken), "the comparison accepted a changed instruction"
    old = plistlib.loads(first.read(resources))
    new = plistlib.loads(second.read(resources))
    changed = {}
    for table in sorted(old.keys() | new.keys()):
        if old.get(table) == new.get(table):
            continue
        left, right = old[table], new[table]
        changed[table] = {key: (left.get(key), right.get(key)) for key in left.keys() | right.keys()
                          if left.get(key) != right.get(key)}
    print(json.dumps({"linker_stubs_equivalent": True, "changed_sealed_resources": changed},
                     default=lambda value: value.hex(), indent=2))
