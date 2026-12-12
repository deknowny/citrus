"""Package the yasm executable used by libvpx."""

from pathlib import Path
import sys
import tarfile


source, output = map(Path, sys.argv[1:])
entry = tarfile.TarInfo("yasm")
entry.size = source.stat().st_size
entry.mode = 0o755
with tarfile.open(output, "w", format=tarfile.USTAR_FORMAT) as archive, source.open("rb") as binary:
    archive.addfile(entry, binary)
