"""Compare Xcode asset catalogs without their generated Icon Composer names."""

import hashlib
import json
from pathlib import Path
import re
import struct
import subprocess


ICON_NAME = re.compile(
    r"(.+)_[0-9A-F]{8}(?:-[0-9A-F]{4}){3}-[0-9A-F]{12}-[0-9]+-[0-9A-F]{16}(\.png)"
)
CSI_NAME_START = 40
CSI_NAME_END = CSI_NAME_START + 128


def icon_blocks(data):
    if not data.startswith(b"BOMStore\x00\x00\x00\x01") or len(data) < 32:
        raise ValueError("unsupported asset catalog BOM header")
    index_start, index_size = struct.unpack_from(">II", data, 16)
    if index_size < 4 or index_start + index_size > len(data):
        raise ValueError("asset catalog block index is out of bounds")
    count, = struct.unpack_from(">I", data, index_start)
    if count > (index_size - 4) // 8:
        raise ValueError("asset catalog block index is truncated")
    result = {}
    for offset, size in struct.iter_unpack(">II", data[index_start + 4:index_start + 4 + count * 8]):
        if not size:
            continue
        if offset + size > len(data):
            raise ValueError("asset catalog block is out of bounds")
        if size < CSI_NAME_END or data[offset:offset + 8] != b"ISTC\x01\x00\x00\x00":
            continue
        name = data[offset + CSI_NAME_START:offset + CSI_NAME_END].split(b"\0", 1)[0].decode("utf-8", "replace")
        if ICON_NAME.fullmatch(name):
            digest = hashlib.sha256()
            digest.update(data[offset:offset + CSI_NAME_START])
            digest.update(data[offset + CSI_NAME_END:offset + size])
            result.setdefault(name, set()).add(digest.hexdigest())
    return result


def canonical_catalog(data, info):
    blocks = icon_blocks(data)
    header, *renditions = info
    header = {key: value for key, value in header.items() if key != "Timestamp"}
    records = []
    for rendition in renditions:
        name = rendition.get("RenditionName", "")
        match = ICON_NAME.fullmatch(name) if rendition.get("AssetType") == "Icon Image" else None
        if match:
            payloads = blocks.get(name, set())
            if len(payloads) != 1:
                raise ValueError(f"cannot verify compressed rendition for {name}")
            # The assetutil digest covers the generated file name too. Hash
            # the full CSI record, excluding only that fixed-width name.
            rendition = {**rendition, "RenditionName": "".join(match.groups()),
                         "SHA1Digest": next(iter(payloads))}
        records.append(json.dumps(rendition, sort_keys=True))
    return header, sorted(records)


def catalog_digest(path):
    path = Path(path)
    info = subprocess.check_output(["/usr/bin/xcrun", "assetutil", "--info", path])
    canonical = canonical_catalog(path.read_bytes(), json.loads(info))
    return hashlib.sha256(json.dumps(canonical, sort_keys=True).encode()).hexdigest()
