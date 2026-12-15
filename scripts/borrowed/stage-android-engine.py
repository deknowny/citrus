"""Mac Home submits a committed Garvis tree plus offline inputs and retrieves its Android library."""

import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time
import uuid


def git(repo, *args, **kwargs):
    return subprocess.check_output(['/usr/bin/git', '-C', repo, *args], **kwargs)


def pack(args, output):
    head = git(args.garvis, 'rev-parse', 'HEAD').decode().strip()
    if not re.fullmatch(r'[0-9a-f]{40}', head):
        raise ValueError('expected a Garvis commit in a SHA-1 repository')
    tracked = git(args.garvis, 'ls-tree', '-rz', '--name-only', head).decode().split('\0')
    secret = re.compile(r'(^|/)(\.env($|\.)|certs/domain/|\.codex/hooks\.json$|id_(rsa|ed25519)$)|\.(key|p8|p12|pfx)$')
    if any(secret.search(name) and name != 'certs/domain/.gitkeep' for name in tracked):
        raise ValueError('Garvis snapshot has a credential path')
    objects = git(args.garvis, 'rev-list', '--objects', '--no-object-names', head + '^{tree}')
    source = git(args.garvis, 'rev-parse', '--path-format=absolute', '--git-path', 'objects').decode().strip()
    wrapper = git(args.android, 'show', 'HEAD:telenok/build-mthell-mac.sh')
    rustc = subprocess.check_output([args.rust / 'bin/rustc', '-vV'])
    with tempfile.TemporaryDirectory() as objects_dir:
        env = dict(os.environ, GIT_OBJECT_DIRECTORY=objects_dir, GIT_ALTERNATE_OBJECT_DIRECTORIES=source)

        def put(data):
            return git(args.garvis, 'hash-object', '-w', '--stdin', input=data, env=env).decode().strip()

        def put_file(path):
            return git(args.garvis, 'hash-object', '-w', '--no-filters', path, env=env).decode().strip()

        with tempfile.TemporaryDirectory() as inputs_dir:
            std = Path(inputs_dir) / 'rust-std.tar.gz'
            subprocess.run(['/usr/bin/tar', '-czf', std, '-C', args.rust / 'lib/rustlib',
                            'aarch64-linux-android'], check=True, env=dict(os.environ, COPYFILE_DISABLE='1'))
            entries = {'vendor.tar.gz': put_file(args.vendor), 'rust-std.tar.gz': put_file(std),
                       'rustc-version': put(rustc), 'build-mthell-mac.sh': put(wrapper)}
        listing = ''.join(f'100644 blob {digest}\t{name}\n' for name, digest in sorted(entries.items()))
        tree = git(args.garvis, 'mktree', input=listing.encode(), env=env).decode().strip()
        tag = git(args.garvis, 'mktag', env=env, input=(f'object {tree}\ntype tree\ntag citrus-android-engine\n'
                  f'tagger Citrus Home <citrus@mac-home.local> 0 +0000\n\nandroid-engine {head}\n').encode()).strip()
        extra = git(args.garvis, 'rev-list', '--objects', '--no-object-names', tree, env=env)
        with output.open('xb') as stream:
            subprocess.run(['/usr/bin/git', '-C', args.garvis, 'pack-objects', '--stdout', '--threads=2'],
                           input=head.encode() + b'\n' + tag + b'\n' + objects + extra,
                           stdout=stream, check=True, env=env)
    if output.stat().st_size >= 1024**3:
        raise ValueError('Android engine pack exceeds the pool transfer limit')
    return head


def submit(args, pack_file, head):
    sys.path.insert(0, str(args.home))
    from prepare import sql
    from stage_diagnostics_common import blob

    pin = args.pin.name
    if not re.fullmatch(r'[0-9a-f]{40}', pin):
        raise ValueError('expected a verified Citrus pin named by its 40-digit commit')
    if sql("select (exists(select from citrus.agents where name='macbook' and state='ready' "
           "and seen>now()-interval '60 seconds' and 'android'=any(labels)) and "
           "to_regprocedure('borrowed.take_slot(int,int,int,boolean,text,boolean,boolean,boolean)') "
           "is not null and to_regclass('borrowed.android_engines') is not null)::int") != b'1':
        raise ValueError('MacBook Android engine contract is unavailable')
    known = sql(f"select sha256 from citrus.binaries where commit_sha='{pin}' and platform='macos-aarch64'").decode()
    if not known:
        raise ValueError('the Citrus pin is not published for macos-aarch64')
    with args.pin.open('rb') as binary:
        if hashlib.file_digest(binary, 'sha256').hexdigest() != known:
            raise ValueError('the local Citrus pin does not match the published binary')
    archive, exe = blob(pack_file), blob(args.pin)
    run = time.strftime('r-%Y%m%d-%H%M%S-', time.gmtime()) + uuid.uuid4().hex[:8]
    sql(f"""begin;
        insert into borrowed.admissions values('local:garvis-android-engine','android-engine','android')
          on conflict do nothing;
        insert into citrus.runs(id,repo,commit_sha,ref_name,version,priority,requester)
           values('{run}','local:garvis-android-engine','{head}','android-engine','{pin}',40,'android-engine');
        insert into citrus.jobs(run,check_name,requires) values('{run}','android-engine','{{borrowed,android}}');
        insert into borrowed.offers(run,check_name,pack,exe) values('{run}','android-engine','{archive}','{exe}');
        commit;""")
    print(run, flush=True)
    fetch(sql, run, args.output, args.timeout)


def fetch(sql, run, output, timeout):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = sql(f"""select j.state||'|'||coalesce(j.result,'')||'|'||coalesce(a.sha256,'')||'|'||
                  (exists(select from borrowed.inputs i where i.run=j.run and i.check_name=j.check_name))::int
           from citrus.jobs j left join borrowed.android_engines a using (run,check_name)
           where j.run='{run}' and j.check_name='android-engine'""").decode()
        if result.startswith('done|passed|'):
            digest = result.split('|')[2]
            library = bytes.fromhex(sql(f"select encode(library,'hex') from borrowed.android_engines where run='{run}'").decode())
            if hashlib.sha256(library).hexdigest() != digest:
                raise ValueError('Android engine SHA-256 mismatch')
            with tempfile.NamedTemporaryFile(dir=output.parent) as temp:
                temp.write(library)
                temp.flush()
                os.link(temp.name, output)
            print(f'{digest}  {output}')
            return
        if result == 'queued|||1':
            raise ValueError(f'{run}: MacBook returned the lease; see Citrus run log')
        if not result or result.startswith('done|'):
            raise ValueError(f'{run}: {result or "missing from the pool"}')
        time.sleep(3)
    raise TimeoutError(f'{run}: no artifact yet; re-run with --fetch {run}')


def main():
    os.umask(0o077)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--garvis', type=lambda path: Path(path).resolve())
    parser.add_argument('--android', type=lambda path: Path(path).resolve())
    parser.add_argument('--rust', type=lambda path: Path(path).resolve())
    parser.add_argument('--vendor', type=lambda path: Path(path).resolve(),
                        help='reviewed offline tar.gz with .cargo/config.toml, cargo-offline-vendor and patched vendor sources')
    parser.add_argument('--pin', type=lambda path: Path(path).resolve())
    parser.add_argument('--home', type=lambda path: Path(path).resolve(),
                        default=Path.home() / 'garvis-owner/macbook-agent/home')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--pack-only', action='store_true')
    mode.add_argument('--fetch')
    parser.add_argument('--timeout', type=int, default=5400)
    parser.add_argument('output', type=lambda path: Path(path).resolve())
    args = parser.parse_args()
    if args.output.exists():
        parser.error('output already exists')
    if args.fetch:
        if not re.fullmatch(r'r-\d{8}-\d{6}-[a-f0-9]{8}', args.fetch):
            parser.error('invalid run ID')
        sys.path.insert(0, str(args.home))
        from prepare import sql
        fetch(sql, args.fetch, args.output, args.timeout)
        return
    if not all((args.garvis, args.android, args.rust, args.vendor, args.pack_only or args.pin)):
        parser.error('submission requires --garvis, --android, --rust, --vendor and --pin (or --pack-only)')
    with tempfile.TemporaryDirectory() as tmp:
        pack_file = Path(tmp) / 'engine.pack'
        head = pack(args, pack_file)
        if args.pack_only:
            import shutil
            with args.output.open('xb') as dest, pack_file.open('rb') as source:
                shutil.copyfileobj(source, dest)
            print(head)
        else:
            submit(args, pack_file, head)


if __name__ == '__main__':
    main()
