import hashlib
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import time


def main(reference, output):
    spec = importlib.util.spec_from_file_location("plan", Path(__file__).with_name("ios-native-plan.py"))
    plan = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(plan)
    icon = Path("Telegram/Telegram-iOS/Telenok.icon")
    output.mkdir()
    files = [source.relative_to(reference) for source in (reference / icon).rglob("*") if source.is_file()]
    for kind in ("symlink", "materialized"):
        for path in files:
            plan.stage_input(path, reference, output / kind, {}, materialize=kind == "materialized")
    report = {}
    for kind, source in (("original", reference), ("symlink", output / "symlink"),
                         ("materialized", output / "materialized"), ("original-repeat", reference)):
        destination = output / f"{kind}-output"
        destination.mkdir()
        start = time.monotonic()
        process = subprocess.run([
            "/usr/bin/xcrun", "--sdk", "iphonesimulator", "actool", "--compile", str(destination),
            "--errors", "--warnings", "--notices",
            "--output-format", "human-readable-text", "--platform", "iphonesimulator",
            "--minimum-deployment-target", "15.0", "--compress-pngs", "--app-icon", "Telenok",
            "--target-device", "iphone", "--target-device", "ipad",
            "--output-partial-info-plist", str(destination / "Info.plist"), str(source / icon),
        ], stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        (output / f"{kind}.log").write_bytes(process.stdout)
        report[kind] = {"seconds": time.monotonic() - start, "status": process.returncode, "files": {
            str(path.relative_to(destination)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in destination.rglob("*") if path.is_file()
        }}
        car = destination / "Assets.car"
        if car.is_file():
            with (output / f"{kind}-catalog.json").open("wb") as stream:
                subprocess.run(["/usr/bin/xcrun", "assetutil", "--info", str(car)], stdout=stream, check=False)
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    assert report["symlink"]["status"] and b"must be a regular file" in (output / "symlink.log").read_bytes()
    assert report["original"]["status"] == report["materialized"]["status"] == report["original-repeat"]["status"] == 0
    assert report["original"]["files"] == report["materialized"]["files"]


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
