"""Transfer one explicit public Citrus CAS export. Never upload the host store."""
import argparse
import base64
import hashlib
import io
import json
from pathlib import Path
import re
import subprocess
import zipfile

REPO = "deknowny/citrus"
API = f"repos/{REPO}"
MAX_BYTES = 32 << 20


def gh(*args, payload=None):
    return subprocess.run(["gh", *args], input=payload, stdout=subprocess.PIPE,
                          timeout=120, check=True).stdout


def api(path):
    return json.loads(gh("api", f"{API}/{path}"))


def require(ok, message):
    if not ok:
        raise ValueError(message)


def trusted(run):
    return (run["event"] == "push" and run["head_branch"] == "main"
            and run["path"] == ".github/workflows/ci.yml"
            and run["head_repository"]["full_name"] == REPO
            and run["repository"]["full_name"] == REPO and run["conclusion"] == "success")


def unpack(data, digest, dest):
    require(len(data) <= MAX_BYTES and hashlib.sha256(data).hexdigest() == digest,
            "wrong archive digest or size")
    dest.mkdir(parents=True, exist_ok=False)
    with zipfile.ZipFile(io.BytesIO(data)) as archive:
        require(sum(i.file_size for i in archive.infolist()) <= MAX_BYTES, "oversize result")
        for item in archive.infolist():
            if item.is_dir():
                continue
            require(re.fullmatch(r"(blobs|results)/[a-f0-9]{64}", item.filename), "bad CAS path")
            target = dest / item.filename
            target.parent.mkdir(exist_ok=True)
            with target.open("xb") as out:
                out.write(archive.read(item))
    manifest, = (dest / "results").iterdir()
    print(hashlib.sha256(manifest.read_bytes()).hexdigest())


def download(run_id, dest):
    run = api(f"actions/runs/{run_id}")
    require(trusted(run), "require successful CI push from the main repository and branch")
    artifact, = [a for a in api(f"actions/runs/{run_id}/artifacts")["artifacts"]
                 if a["name"] == "citrus-cas-macos" and not a["expired"]]
    require(artifact["size_in_bytes"] <= MAX_BYTES, "oversize artifact")
    data = gh("api", f"{API}/actions/artifacts/{artifact['id']}/zip")
    unpack(data, artifact["digest"].removeprefix("sha256:"), dest)


def dispatch(directory):
    # The caller explicitly authorizes publication of this export to the public
    # repository. Dispatch pins the archive independently of its storage address.
    manifest, = (directory / "results").iterdir()
    require(re.fullmatch("[a-f0-9]{64}", manifest.name), "invalid result")
    files = {manifest}
    for entry in json.loads(manifest.read_bytes())["entries"]:
        node = entry["node"]
        if isinstance(node, dict) and "File" in node:
            require(re.fullmatch("[a-f0-9]{64}", node["File"]), "invalid blob")
            files.add(directory / "blobs" / node["File"])
    require(sum(f.stat().st_size for f in files) <= MAX_BYTES, "oversize result")
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        for path in sorted(files):
            require(path.is_file() and not path.is_symlink() and not path.parent.is_symlink(),
                    "expected regular CAS file")
            archive.write(path, path.relative_to(directory))
    data = buf.getvalue()
    require(len(data) <= MAX_BYTES, "oversize archive")
    payload = json.dumps(dict(encoding="base64", content=base64.b64encode(data).decode())).encode()
    blob = json.loads(gh("api", f"{API}/git/blobs", "--input", "-", payload=payload))["sha"]
    print(gh("workflow", "run", "ci.yml", "--repo", REPO, "--ref", "main",
             "-f", f"mac_blob={blob}", "-f", f"mac_digest={hashlib.sha256(data).hexdigest()}").decode())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    fetch = sub.add_parser("download")
    fetch.add_argument("run", type=int)
    fetch.add_argument("directory", type=Path)
    send = sub.add_parser("dispatch-public")
    send.add_argument("directory", type=Path)
    receive = sub.add_parser("receive")
    receive.add_argument("blob")
    receive.add_argument("digest")
    receive.add_argument("directory", type=Path)
    args = parser.parse_args()
    if args.action == "download":
        download(args.run, args.directory)
    elif args.action == "dispatch-public":
        dispatch(args.directory)
    else:
        require(re.fullmatch("[0-9a-f]{40}", args.blob), "invalid Git blob")
        blob = api(f"git/blobs/{args.blob}")
        unpack(base64.b64decode(blob["content"]), args.digest, args.directory)


if __name__ == "__main__":
    main()
