"""Transfer one explicit public Citrus CAS export. Never upload the host store."""
import argparse
import base64
import hashlib
import io
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import uuid
import zipfile

REPO = "deknowny/citrus"
API = f"repos/{REPO}"
MAX_BYTES = 32 << 20
MAX_RECEIPT_BYTES = 4096
RECEIPT_SCOPE = "citrus/public-cas-macos/v1"
MAC_PRINCIPAL = "citrus-machome"
RECEIPT_TTL = 24 * 60 * 60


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


def manifest(directory):
    path, = (directory / "results").iterdir()
    require(re.fullmatch(r"[a-f0-9]{64}", path.name), "invalid result key")
    require(path.is_file() and not path.is_symlink() and not path.parent.is_symlink(),
            "expected regular CAS manifest")
    return path


def receipt_claim(directory, producer, commit, run, issued):
    path = manifest(directory)
    return dict(scope=RECEIPT_SCOPE, producer=producer, commit=commit, run=run,
                result="PASS", issued=issued, key=path.name,
                manifest_sha256=hashlib.sha256(path.read_bytes()).hexdigest())


def write_receipt(path, directory, producer, commit, run):
    require(re.fullmatch(r"[a-f0-9]{40}", commit), "invalid source commit")
    with path.open("x", encoding="utf-8") as file:
        json.dump(receipt_claim(directory, producer, commit, run, int(time.time())),
                  file, sort_keys=True)


def verify_claim(path, directory, producer, commit, run=None):
    require(path.stat().st_size <= MAX_RECEIPT_BYTES, "oversize receipt")
    claim = json.loads(path.read_bytes())
    require(isinstance(claim, dict), "invalid receipt")
    issued = claim.get("issued")
    now = int(time.time())
    require(type(issued) is int and now - RECEIPT_TTL <= issued <= now, "stale or future receipt")
    if run is None:
        run = claim.get("run")
        require(isinstance(run, str) and re.fullmatch(r"[a-f0-9]{32}", run), "invalid Mac run ID")
    require(claim == receipt_claim(directory, producer, commit, run, issued),
            "receipt does not match the requested producer, commit, run or manifest")
    return claim


def verify_mac(path, signature, directory, commit, public_key):
    require(re.fullmatch(r"ssh-ed25519 [A-Za-z0-9+/]+={0,2}", public_key),
            "expected a pinned Mac Ed25519 public key")
    require(path.stat().st_size <= MAX_RECEIPT_BYTES
            and signature.stat().st_size <= MAX_RECEIPT_BYTES, "oversize Mac signature or receipt")
    with tempfile.TemporaryDirectory() as temp:
        signers = Path(temp) / "allowed_signers"
        signers.write_text(f'{MAC_PRINCIPAL} namespaces="{RECEIPT_SCOPE}" {public_key}\n')
        subprocess.run(["ssh-keygen", "-Y", "verify", "-f", signers,
                        "-I", MAC_PRINCIPAL, "-n", RECEIPT_SCOPE, "-s", signature],
                       input=path.read_bytes(), stdout=subprocess.DEVNULL, check=True, timeout=15)
    return verify_claim(path, directory, MAC_PRINCIPAL, commit)


def emit_verified(pin):
    print(f"Verified CAS receipt from {pin['producer']} run {pin['run']}, "
          f"commit {pin['commit']}, manifest {pin['manifest_sha256']}", file=sys.stderr)
    print(pin["manifest_sha256"])


def unpack(data, digest, dest, mac_receipt=False, emit=True):
    require(len(data) <= MAX_BYTES and hashlib.sha256(data).hexdigest() == digest,
            "wrong archive digest or size")
    dest.mkdir(parents=True, exist_ok=False)
    with zipfile.ZipFile(io.BytesIO(data)) as archive:
        require(sum(i.file_size for i in archive.infolist()) <= MAX_BYTES, "oversize result")
        for item in archive.infolist():
            if item.is_dir():
                continue
            receipt = mac_receipt and item.filename in ("receipt.json", "receipt.json.sig")
            require(receipt or re.fullmatch(r"(blobs|results)/[a-f0-9]{64}", item.filename),
                    "bad CAS path")
            require(not receipt or item.file_size <= MAX_RECEIPT_BYTES, "oversize Mac receipt")
            target = dest / item.filename
            target.parent.mkdir(exist_ok=True)
            with target.open("xb") as out:
                out.write(archive.read(item))
    if emit:
        print(hashlib.sha256(manifest(dest).read_bytes()).hexdigest())


def artifact_zip(artifacts, name):
    artifact, = [a for a in artifacts if a["name"] == name and not a["expired"]]
    require(artifact["size_in_bytes"] <= MAX_BYTES, "oversize artifact")
    data = gh("api", f"{API}/actions/artifacts/{artifact['id']}/zip")
    digest = artifact["digest"].removeprefix("sha256:")
    require(len(data) <= MAX_BYTES and hashlib.sha256(data).hexdigest() == digest,
            "wrong artifact digest or size")
    return data, digest


def download(run_id, dest, signed=False):
    run = api(f"actions/runs/{run_id}")
    require(trusted(run), "require successful CI push from the main repository and branch")
    artifacts = api(f"actions/runs/{run_id}/artifacts")["artifacts"]
    data, digest = artifact_zip(artifacts, "citrus-cas-macos")
    if not signed:
        unpack(data, digest, dest)
        return
    receipt_zip, _ = artifact_zip(artifacts, "citrus-cas-macos-receipt")
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        cache = root / "cache"
        unpack(data, digest, cache, emit=False)
        path = root / "receipt.json"
        with zipfile.ZipFile(io.BytesIO(receipt_zip)) as archive:
            item, = archive.infolist()
            require(item.filename == path.name and item.file_size <= MAX_RECEIPT_BYTES,
                    "unexpected receipt artifact")
            path.write_bytes(archive.read(item))
        commit = run["head_sha"]
        gh("attestation", "verify", str(path), "--repo", REPO,
           "--cert-identity", f"https://github.com/{REPO}/.github/workflows/ci.yml@refs/heads/main",
           "--source-ref", "refs/heads/main", "--source-digest", commit, "--deny-self-hosted-runners")
        claim = verify_claim(path, cache, "github-actions", commit, f"{run_id}/{run['run_attempt']}")
        unpack(data, digest, dest, emit=False)
        emit_verified(claim)


def dispatch(directory, sign_key=None, commit=None):
    # The caller explicitly authorizes publication of this export to the public
    # repository. Dispatch pins the archive independently of its storage address.
    result = manifest(directory)
    files = {result}
    for entry in json.loads(result.read_bytes())["entries"]:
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
        if sign_key is not None:
            with tempfile.TemporaryDirectory() as temp:
                path = Path(temp) / "receipt.json"
                write_receipt(path, directory, MAC_PRINCIPAL, commit, uuid.uuid4().hex)
                subprocess.run(["ssh-keygen", "-Y", "sign", "-f", sign_key,
                                "-n", RECEIPT_SCOPE, path], check=True, timeout=60)
                archive.write(path, path.name)
                signature = path.with_suffix(".json.sig")
                archive.write(signature, signature.name)
    data = buf.getvalue()
    require(len(data) <= MAX_BYTES, "oversize archive")
    payload = json.dumps(dict(encoding="base64", content=base64.b64encode(data).decode())).encode()
    blob = json.loads(gh("api", f"{API}/git/blobs", "--input", "-", payload=payload))["sha"]
    extra = ["-f", "mac_signed=true"] if sign_key is not None else []
    print(gh("workflow", "run", "ci.yml", "--repo", REPO, "--ref", "main",
             "-f", f"mac_blob={blob}", "-f", f"mac_digest={hashlib.sha256(data).hexdigest()}",
             *extra).decode())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    fetch = sub.add_parser("download")
    fetch.add_argument("run", type=int)
    fetch.add_argument("directory", type=Path)
    fetch.add_argument("--signed", action="store_true")
    send = sub.add_parser("dispatch-public")
    send.add_argument("directory", type=Path)
    send.add_argument("--sign-key", type=Path)
    send.add_argument("--commit")
    receive = sub.add_parser("receive")
    receive.add_argument("blob")
    receive.add_argument("digest")
    receive.add_argument("directory", type=Path)
    receive.add_argument("--signed-commit")
    attest = sub.add_parser("actions-receipt")
    attest.add_argument("directory", type=Path)
    attest.add_argument("receipt", type=Path)
    args = parser.parse_args()
    if args.action == "download":
        download(args.run, args.directory, args.signed)
    elif args.action == "dispatch-public":
        require(bool(args.sign_key) == bool(args.commit), "supply both --sign-key and --commit")
        dispatch(args.directory, args.sign_key, args.commit)
    elif args.action == "actions-receipt":
        require(os.environ["GITHUB_EVENT_NAME"] == "push"
                and os.environ["GITHUB_REF"] == "refs/heads/main"
                and os.environ["GITHUB_REPOSITORY"] == REPO, "require main push")
        run = f"{os.environ['GITHUB_RUN_ID']}/{os.environ['GITHUB_RUN_ATTEMPT']}"
        write_receipt(args.receipt, args.directory, "github-actions", os.environ["GITHUB_SHA"], run)
    else:
        require(re.fullmatch("[0-9a-f]{40}", args.blob), "invalid Git blob")
        blob = api(f"git/blobs/{args.blob}")
        data = base64.b64decode(blob["content"])
        if args.signed_commit:
            with tempfile.TemporaryDirectory() as temp:
                cache = Path(temp) / "cache"
                unpack(data, args.digest, cache, mac_receipt=True, emit=False)
                claim = verify_mac(cache / "receipt.json", cache / "receipt.json.sig", cache,
                                   args.signed_commit, os.environ.get("CITRUS_MAC_RECEIPT_KEY", ""))
                unpack(data, args.digest, args.directory, mac_receipt=True, emit=False)
                emit_verified(claim)
        else:
            unpack(data, args.digest, args.directory)


if __name__ == "__main__":
    main()
