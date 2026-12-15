"""Build and sign a MacBook Docker relay release and its initial installer."""
import argparse
import base64
import hashlib
from pathlib import Path
import plistlib
import re
import shutil
import subprocess
import tarfile
import tempfile
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
ROOT = "/Library/CitrusDocker"
MANAGER = f"{ROOT}/managed/managed-relay.pl"
UPDATER = "local.citrus.borrowed.docker-relay-update"
RELAY = "local.citrus.borrowed.docker-relay"


def run(*args, **kwargs):
    return subprocess.check_output(args, **kwargs)


def write_plists(stage):
    relay = {
        "Label": RELAY,
        "ProgramArguments": ["/usr/bin/perl", MANAGER],
        "WorkingDirectory": "/",
        "LimitLoadToSessionType": "Aqua",
        "RunAtLoad": True,
        "KeepAlive": {"SuccessfulExit": False},
        "ThrottleInterval": 10,
        "StandardErrorPath": f"{ROOT}/run/relay.log",
        "StandardOutPath": f"{ROOT}/run/relay.log",
        "ProcessType": "Background",
    }
    updater = {
        "Label": UPDATER,
        "ProgramArguments": ["/usr/bin/perl", MANAGER, "--fetch"],
        "UserName": "citrus",
        "WorkingDirectory": "/",
        "RunAtLoad": True,
        "StartInterval": 120,
        "ProcessType": "Background",
    }
    (stage / "relay.plist").write_bytes(plistlib.dumps(relay))
    (stage / "updater.plist").write_bytes(plistlib.dumps(updater))


def build(commit, stage):
    (stage / "src").mkdir()
    source = run("git", "-C", REPO, "show", f"{commit}:src/borrowed_relay.rs")
    (stage / "src/borrowed_relay.rs").write_bytes(source)
    (stage / "src/main.rs").write_text(f"""mod borrowed_relay;

fn main() -> anyhow::Result<()> {{
    if std::env::args().nth(1).as_deref() == Some("--version") {{
        println!("citrus-relay {commit}");
        return Ok(());
    }}
    let code = borrowed_relay::serve()?;
    std::process::exit(code);
}}
""")
    # Keep the same direct dependencies as the Citrus checkout.
    import tomllib
    lock = tomllib.loads(run("git", "-C", REPO, "show", f"{commit}:Cargo.lock").decode())
    deps = {item["name"]: item["version"] for item in lock["package"]
            if item["name"] in ("anyhow", "libc", "serde_json", "tempfile")}
    cargo = '[package]\nname="citrus-relay"\nversion="0.1.0"\nedition="2024"\n[dependencies]\n'
    cargo += "".join(f'{name}="={version}"\n' for name, version in deps.items())
    (stage / "Cargo.toml").write_text(cargo)
    subprocess.run(["cargo", "test", "--offline", "--quiet"], cwd=stage, check=True)
    subprocess.run(["cargo", "build", "--offline", "--release", "--quiet"], cwd=stage, check=True)
    return stage / "target/release/citrus-relay"


def main(args):
    commit = run("git", "-C", REPO, "rev-parse", f"{args.commit}^{{commit}}").decode().strip()
    assert re.fullmatch(r"[a-f0-9]{40}", commit)
    args.output.mkdir(mode=0o755, parents=True, exist_ok=True)
    assert args.key.stat().st_mode & 0o077 == 0
    with tempfile.TemporaryDirectory(prefix="citrus-relay-package-") as work:
        stage = Path(work)
        build_root = stage / "build"
        build_root.mkdir()
        source = args.binary or build(commit, build_root)
        binary = stage / "citrus-relay"
        shutil.copy2(source, binary)
        run("/usr/bin/codesign", "--force", "--sign", "-", binary)
        run("/usr/bin/codesign", "--verify", "--strict", binary)
        assert "Mach-O 64-bit executable arm64" in run("/usr/bin/file", "-b", binary).decode()
        assert run(binary, "--version").decode().strip() == f"citrus-relay {commit}"
        data = binary.read_bytes()
        generation = args.generation or time.time_ns() // 1_000_000
        manifest = f"CITRUS_RELAY_V1 {generation} {commit} {hashlib.sha256(data).hexdigest()}\n".encode()
        signature = run("/usr/bin/openssl", "dgst", "-sha256", "-sign", args.key, input=manifest)
        seed = stage / "seed"
        seed.write_bytes(manifest + signature.hex().encode() + b"\n" + data)
        run("/usr/bin/perl", HERE / "managed-relay.pl", "--verify", seed, args.public_key)
        channel = args.output / "relay-update"
        channel.mkdir(mode=0o755, exist_ok=True)
        candidate = channel / ".candidate.pending"
        candidate.write_bytes(seed.read_bytes())
        candidate.replace(channel / "candidate")
        if args.channel_only:
            return

        write_plists(stage)
        shutil.copyfile(args.public_key, stage / "release.pem")
        shutil.copyfile(HERE / "managed-relay.pl", stage / "managed-relay.pl")
        archive = stage / "payload.tar"
        with tarfile.open(archive, "w", format=tarfile.USTAR_FORMAT) as tar:
            for name in ("seed", "release.pem", "managed-relay.pl", "relay.plist", "updater.plist"):
                tar.add(stage / name, arcname=name)
        payload = archive.read_bytes()
        installer = (HERE / "install.in").read_bytes()
        installer = installer.replace(b"PAYLOAD_LINE", str(installer.count(b"\n") + 1).encode())
        installer = installer.replace(b"PAYLOAD_HASH", hashlib.sha256(payload).hexdigest().encode())
        installer = installer.replace(b"RELAY_COMMIT", commit[:7].encode())
        installer += base64.encodebytes(payload)
        destination = args.output / "update-citrus-relay.sh"
        temp = destination.with_name(".update-citrus-relay.pending")
        temp.write_bytes(installer)
        run("/bin/bash", temp, "--verify")
        temp.replace(destination)
        print(f"{hashlib.sha256(installer).hexdigest()}  {destination.name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("commit")
    parser.add_argument("--key", required=True, type=Path)
    parser.add_argument("--public-key", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--generation", type=int)
    parser.add_argument("--channel-only", action="store_true")
    main(parser.parse_args())
