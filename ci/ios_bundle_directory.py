"""Assemble a rules_apple bundle directly into the iOS signing directory."""

import json
import os
from pathlib import Path, PurePosixPath
import stat
import sys
import zipfile

from tools.bundletool.bundletool import Bundler


class BundleDirectory:
    def __init__(self, path):
        self.root = path.resolve(strict=True)
        if not self.root.is_dir() or any(self.root.iterdir()):
            raise ValueError(f"expected an empty bundle directory: {path}")

    def writestr(self, info, data):
        name = PurePosixPath(info.filename)
        if name.is_absolute() or not name.parts or ".." in name.parts:
            raise ValueError(f"invalid bundle entry {info.filename!r}")
        entry = self.root / name
        if entry.parent.resolve() != entry.parent or entry.is_symlink():
            raise ValueError(f"bundle entry goes through a symbolic link: {info.filename!r}")
        entry.parent.mkdir(parents=True, exist_ok=True)
        mode = info.external_attr >> 16
        if info.is_dir():
            entry.mkdir(exist_ok=True)
        elif stat.S_ISLNK(mode):
            target = Path(os.fsdecode(data))
            if target.is_absolute() or not (entry.parent / target).resolve().is_relative_to(self.root):
                raise ValueError(f"bundle link goes outside the bundle: {info.filename!r}")
            entry.symlink_to(target)
            return
        else:
            with entry.open("xb") as stream:
                stream.write(data.encode() if isinstance(data, str) else data)
        entry.chmod(stat.S_IMODE(mode))


def build_directory(control, destination):
    bundle = Bundler(control)
    writer = BundleDirectory(destination)
    root = control.get("bundle_path", "")
    for archive in control.get("bundle_merge_zips", []):
        path = os.path.normpath(os.path.join(root, archive["dest"]))
        bundle._add_zip_contents(archive["src"], path, writer, False)
    for file in control.get("bundle_merge_files", []):
        path = os.path.join(root, file["dest"])
        bundle._add_files(file["src"], path, file.get("executable", False), file.get("contents_only", False), writer, False)
    for archive in control.get("root_merge_zips", []):
        bundle._add_zip_contents(archive["src"], archive["dest"], writer, False)


def verify_archive(path):
    with zipfile.ZipFile(path) as archive:
        names = archive.namelist()
        if len(set(names)) != len(names):
            raise ValueError(f"{path}: duplicate ZIP entry")
        invalid = archive.testzip()
        if invalid is not None:
            raise ValueError(f"{path}: invalid CRC in {invalid}")


if __name__ == "__main__":
    command, destination = sys.argv[1:]
    if command == "--verify":
        verify_archive(Path(destination))
    else:
        build_directory(json.loads(Path(command).read_text()), Path(destination))
