"""Replay one staged android-apk in an isolated pool under the real broker."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import socket
import subprocess
import time


def sha256(path):
    with path.open('rb') as file:
        return hashlib.file_digest(file, 'sha256').hexdigest()


def run(*argv, **kwargs):
    return subprocess.run(argv, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kwargs).stdout


def stop(process):
    if process.poll() is None:
        process.terminate()
        process.wait(timeout=30)


def ticket_inputs(query, pack, pin):
    for path in (pack, pin):
        digest = sha256(path)
        with path.open('rb') as file:
            part = 0
            while data := file.read(1024 * 1024):
                query(f"insert into borrowed.packs values ('{digest}',{part},decode('{data.hex()}','hex'))")
                part += 1
        yield digest


def wait_for_apk(query, job, worker, stamp):
    deadline = time.monotonic() + 3600
    while time.monotonic() < deadline:
        if worker.poll() is not None:
            raise RuntimeError(f'Broker exited {worker.returncode}')
        stamp.touch()
        sha = query(f"""select sha256 from borrowed.artifacts
            where run='{job}' and sha256=encode(sha256(apk),'hex')""")
        if sha:
            return sha
        result = query(f"""select coalesce(result,'') from citrus.jobs where run='{job}'
            and state='done' union all select 'returned' from citrus.events
            where run='{job}' and line like '%returned android-apk to queue%' limit 1""")
        if result:
            raise RuntimeError(f'android-apk {result}')
        time.sleep(3)
    raise RuntimeError('android-apk did not pass within one hour')


def main(args):
    os.umask(0o077)
    if os.getuid() == 0:
        raise SystemExit('Run the replay under the non-admin service account')
    if os.stat('/dev/console').st_uid == os.getuid():
        raise SystemExit('The replay needs a service UID separate from the console user')
    if not re.fullmatch(r'[0-9a-f]{40}', args.snapshot) or not re.fullmatch(r'[0-9a-f]{40}', args.pin.name):
        raise SystemExit('Expected the staged commit and the pinned Citrus filename')
    if not re.fullmatch(r'r-\d{8}-\d{6}-[0-9a-f]+', args.run):
        raise SystemExit('Expected the actual Citrus run ID')
    if not (args.tools / 'android/ready').is_file():
        raise SystemExit('Expected the staged native tools with the Android toolchain installed')
    if (args.tools / 'android/VERSIONS').read_bytes() != args.versions.read_bytes():
        raise SystemExit('Replay Android tools do not match the installed MacBook versions')
    source = Path(__file__).resolve().parent
    replay = f"r-{time.strftime('%Y%m%d-%H%M%S', time.gmtime())}-{secrets.token_hex(4)}"
    work = args.output.resolve()
    work.mkdir(mode=0o700)
    root = work / 'root'
    data = work / 'data'
    db = work / 'pg'
    release = data / 'releases/1'
    stamp = root / 'session/registered'
    for directory in (root / 'control', stamp.parent, data / 'cache', release):
        directory.mkdir(parents=True, mode=0o700)
    (data / 'cache/.mounted').touch()
    for path, name in ((args.binary, 'citrus'), (args.probe, 'probe'), (source / 'native.sh', 'native.sh')):
        shutil.copy2(path, release / name)

    env = dict(PATH='/usr/bin:/bin:/usr/sbin:/sbin', HOME=str(data), CITRUS_NO_PIN='1',
               CITRUS_BORROWED_ROOT=str(root), CITRUS_BORROWED_RELEASE=str(release))
    stamp.touch()
    probe = subprocess.run([release / 'probe', '0'], cwd=data, env=env, capture_output=True, text=True)
    if probe.returncode:
        raise SystemExit(f'Home probe held the replay\n{probe.stderr.strip()}')

    run('/bin/cp', '-cR', args.tools, root / 'native')
    postgres = root / 'native/pg/bin'
    run(postgres / 'initdb', '-D', db, '-A', 'trust', '--no-sync', '--no-locale', '-E', 'UTF8', '-U', 'postgres')
    (db / 'pg_hba.conf').write_text('local all all trust\nhostssl all citrus_borrowed 127.0.0.1/32 scram-sha-256\n')
    cert = work / 'certificate.conf'
    cert.write_text('[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=ext\n'
                    '[dn]\nCN=localhost\n[ext]\nsubjectAltName=IP:127.0.0.1\n')
    run('/usr/bin/openssl', 'req', '-new', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
        '-config', cert, '-keyout', db / 'server.key', '-out', db / 'server.crt')
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        port = listener.getsockname()[1]

    def query(statement):
        return run(args.psql, '-XAtq', '-v', 'ON_ERROR_STOP=1', '-h', work, '-p', str(port),
                   '-U', 'postgres', '-d', 'postgres', input=statement.encode()).decode().strip()

    with (work / 'postgres.log').open('w') as log:
        server = subprocess.Popen([postgres / 'postgres', '-D', db, '-h', '127.0.0.1', '-p', str(port),
                                   '-k', work, '-F', '-c', 'ssl=on'], stdout=log, stderr=subprocess.STDOUT)
        try:
            for attempt in range(50):
                if (work / f'.s.PGSQL.{port}').exists():
                    break
                if server.poll() is not None or attempt == 49:
                    raise RuntimeError('Test Postgres did not start')
                time.sleep(0.1)
            schema = '\n'.join(line for line in args.schema.read_text().splitlines()
                               if not (line.startswith('CREATE TRIGGER ') and 'EXECUTE FUNCTION borrowed.' in line))
            query(schema)
            for name in ('pool.sql', 'trust.sql', 'native.sql', 'docker-slots.sql', 'android.sql', 'releases.sql'):
                query((source / name).read_text())
            password = secrets.token_hex(24)
            query(f"alter role citrus_borrowed password '{password}'")
            pack, pin = ticket_inputs(query, args.pack, args.pin)
            query(f"""insert into citrus.runs(id,repo,commit_sha,ref_name,version,profile)
                values('{replay}','local:telenok-android','{args.snapshot}','replay','{args.pin.name}','apk');
                insert into citrus.jobs(run,check_name,requires) values
                ('{replay}','android-apk','{{android,borrowed,mac}}');
                insert into borrowed.admissions values('local:telenok-android','android-apk','android');
                insert into borrowed.offers(run,check_name,pack,exe)
                values('{replay}','android-apk','{pack}','{pin}');""")
            env.update(CITRUS_POOL=f'postgresql://citrus_borrowed:{password}@127.0.0.1:{port}/postgres?sslmode=require',
                       CITRUS_POOL_CA=str(db / 'server.crt'))
            with (work / 'broker.log').open('w') as trace:
                stamp.touch()
                started = time.monotonic()
                worker = subprocess.Popen([release / 'citrus', 'pool', 'borrowed', '--share', '8', '--slots', '2'],
                                          env=env, cwd=data, stdout=trace, stderr=subprocess.STDOUT)
                try:
                    apk = wait_for_apk(query, replay, worker, stamp)
                except RuntimeError:
                    log_env = dict(os.environ, CITRUS_POOL=f'host={work} port={port} dbname=postgres user=postgres',
                                   CITRUS_NO_PIN='1')
                    subprocess.run([args.pin, 'log', replay, '--full', '--text'], env=log_env, cwd=args.android_repo,
                                   check=False)
                    raise
                finally:
                    stop(worker)
            evidence = dict(source_run=args.run, replay_run=replay, snapshot=args.snapshot,
                            apk_sha256=apk, broker_sha256=sha256(args.binary),
                            probe_sha256=sha256(args.probe), elapsed_seconds=round(time.monotonic() - started, 1))
            (work / 'passed.json').write_text(json.dumps(evidence) + '\n')
            print(json.dumps(evidence), flush=True)
        finally:
            stop(server)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ('run', 'snapshot'):
        parser.add_argument(f'--{option}', required=True)
    for option in ('pack', 'pin', 'binary', 'probe', 'tools', 'versions', 'schema', 'output', 'android-repo'):
        parser.add_argument(f'--{option}', type=lambda value: Path(value).resolve(), required=True)
    parser.add_argument('--psql', default=shutil.which('psql') or '/opt/homebrew/opt/libpq/bin/psql')
    main(parser.parse_args())
