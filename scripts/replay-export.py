#!/usr/bin/env python3
"""Record an episode of the pool for the kernel's replay tests (src/kernel/replay.rs).

    python3 -I scripts/replay-export.py '2026-12-18 08:00' '2026-12-18 20:00' > src/kernel/replay/name.tsv

Reads the lanes' journal (history.jsonl) and the pool's jobs. This repository is public, so
labels, paths, check names, commits and people never leave the machine: a row keeps only
when the command came, its lane, class, priority, how long it waited and ran, and its end.

Rows, tab separated, seconds from the start of the window:
    at  source(lane|pool)  lane  class  priority  wait  run  outcome  needs  machine  command  memory
`wait` and `machine` are what the old scheduler did; the replay only compares with them.
`command` is a number, the same for the runs of one command in this file; `memory` is the most
it held (MiB). Both are `-` where the journal does not know them.
"""
import datetime
import json
import os
import pathlib
import subprocess
import sys

STATE = pathlib.Path.home() / ".local/state/citrus/lanes/history.jsonl"
PSQL = os.environ.get("PSQL", "/opt/homebrew/opt/postgresql@17/bin/psql")
SOCKET = pathlib.Path.home() / ".local/share/citrus-pg/run"
LANES = {"mac-xcode": "swift", "mac-sim": "sim", "heavy": None}
CLASSES = {"tiny", "light", "cargo", "heavy", "swift", "sim", "docker"}


def journal():
    decoder = json.JSONDecoder()
    for line in STATE.read_text().splitlines():
        line = line.strip()
        while line:  # two writers sometimes shared a line
            try:
                row, end = decoder.raw_decode(line)
            except ValueError:
                break
            yield row
            line = line[end:].strip()


def heavy_class(label):
    """The class admission gives a `heavy` command, from its label; only the class is kept."""
    words = {word.rsplit("/", 1)[-1] for word in label.replace("'", " ").split()}
    if words & {"cargo", "rustc", "clippy", "OCI"}:
        return "cargo"
    if words & {"xcodebuild", "bazel"} or any(word.startswith("swift") for word in words):
        return "swift"
    return "heavy"


def lane_rows(start, end):
    commands = {}
    for row in journal():
        lane = row["lane"]
        at = row["ended"] - row["run"] - row["wait"]
        if lane not in LANES or not start <= at < end:
            continue
        kind = LANES[lane] or heavy_class(row["label"])
        key = row.get("resource_key")
        command = commands.setdefault(key, len(commands)) if key else "-"
        memory = row.get("memory_mib") or "-"
        yield (at - start, "lane", lane, kind, row["priority"], row["wait"], row["run"], row["outcome"], "-", "machome", command, memory)


def pool_rows(start, end):
    query = f"""select extract(epoch from r.created)-{start},
        coalesce(j.budget_class,j.resource_class,'heavy'), r.priority,
        extract(epoch from coalesce(j.claimed,j.finished)-r.created),
        coalesce(extract(epoch from j.finished-j.claimed),0), coalesce(j.result,'unfinished'),
        coalesce(nullif(array_to_string(array(select x from unnest(j.requires) x
            where x in ('web','macos','android') order by x),','),''),'-'),
        coalesce(j.agent,'-')
        from citrus.jobs j join citrus.runs r on r.id=j.run
        where r.created>=to_timestamp({start}) and r.created<to_timestamp({end}) and j.finished is not null
        order by 1"""
    out = subprocess.run([PSQL, "-h", str(SOCKET), "-p", "15433", "-U", "citrus", "-d", "citrus", "-XqAt", "-F", "\t", "-c", query],
                         capture_output=True, text=True, check=True, timeout=60).stdout
    for line in out.splitlines():
        at, kind, priority, wait, run, result, needs, agent = line.split("\t")
        kind = kind if kind in CLASSES else "heavy"
        agent = agent if agent in ("machome", "macbook") else "-"
        yield (float(at), "pool", "pool", kind, int(priority), float(wait), float(run), result, needs, agent, "-", "-")


def main():
    start, end = (datetime.datetime.fromisoformat(value).timestamp() for value in sys.argv[1:3])
    rows = sorted([*lane_rows(start, end), *pool_rows(start, end)], key=lambda row: tuple(map(str, row[1:])))
    rows.sort(key=lambda row: row[0])
    print("# at\tsource\tlane\tclass\tpriority\twait\trun\toutcome\tneeds\tmachine\tcommand\tmemory")
    for at, *rest, wait, run, outcome, needs, machine, command, memory in rows:
        print("\t".join(str(value) for value in (round(at), *rest, round(wait), round(run), outcome, needs, machine, command, memory)))


if __name__ == "__main__":
    main()
