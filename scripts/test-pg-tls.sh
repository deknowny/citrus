#!/bin/bash
# Citrus' own PostgreSQL client against a server that wants SCRAM-SHA-256 over TLS: the state
# tests use one that trusts everybody. Needs PostgreSQL's programs, openssl and a built test.
set -euo pipefail
# Without a locale the server on macOS starts a thread and refuses to run.
export LC_ALL=C
bin=${CITRUS_POSTGRES_BIN:-}
for dir in "$bin" /usr/lib/postgresql/*/bin /opt/homebrew/opt/postgresql@17/bin; do
  [[ -n "$dir" && -x "$dir/initdb" ]] && bin=$dir
done
[[ -x "$bin/initdb" ]] || { echo "no initdb: set CITRUS_POSTGRES_BIN" >&2; exit 2; }
work=$(mktemp -d /tmp/citrus-pg-tls.XXXXXX)
trap '"$bin/pg_ctl" -D "$work/data" -m immediate -s stop || true; rm -rf "$work"' EXIT
printf 'p/ss' > "$work/password"
"$bin/initdb" -D "$work/data" -U probe --auth=scram-sha-256 --pwfile="$work/password" -E UTF8 >/dev/null
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=localhost \
  -addext subjectAltName=DNS:localhost -addext basicConstraints=critical,CA:FALSE \
  -keyout "$work/data/server.key" -out "$work/data/server.crt" 2>/dev/null
chmod 600 "$work/data/server.key"
openssl x509 -in "$work/data/server.crt" -outform DER -out "$work/server.der"
port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
"$bin/pg_ctl" -D "$work/data" -l "$work/log" -w -s \
  -o "-c ssl=on -c listen_addresses=localhost -p $port -k $work" start || { cat "$work/log" >&2; exit 1; }
export CITRUS_TEST_PG_TLS="postgres://probe:p%2Fss@localhost:$port/postgres?sslmode=require"
export CITRUS_TEST_PG_CERT="$work/server.der"
cargo test --locked --bin citrus a_password_over_tls_on_a_server -- --nocapture | tee "$work/out"
grep -q '1 passed' "$work/out"
