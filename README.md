# Citrus

**One command for checks — for people and for AI coding agents.**

Citrus tells you which checks your change needs, skips the ones already proven
for these exact inputs, runs the rest in a process that survives a closed
terminal, and answers with the first error instead of a 2,000-line log.

```
$ citrus status
feature-x @ 3f2a91c · 4 changed files · plan complete
  ≡ api.unit                    proven: declared inputs unchanged (r-20261007-114218-0354)
  ○ web.unit                    needed: inputs changed since the last pass
running now:
  r-20261007-114837-191e running remote · other-worktree · agent-b · 2m · waiting for builder
resources (12s ago):
  builder-1 · busy · remote-test · agent-b · 2m
  builder-2 · free
next: citrus run

$ citrus run
✗ r-20261007-121149-2005 failed · 41s
  ≡ api.unit                    proven: declared inputs unchanged (r-20261007-114218-0354)
  ✗ web.unit                    38s
      AssertionError: expected 3 rows, got 2
        at tests/report.test.ts:88
next: citrus log r-20261007-121149-2005 · citrus why web.unit · citrus run
```

## Why

When several agents (and people) work on one repository, CI turns into a pile
of wrapper scripts, repeated runs and status questions. In the repository
where Citrus was born, with 5–10 coding agents working in parallel, one week
before Citrus looked like this:

- 147 new script and Make files — agents wrote a new wrapper for almost every check;
- 535 checks re-run on byte-identical sources;
- ~30% of all tool output agents read was CI logs (median failed log: 1,775 lines);
- 538 messages between agents, mostly “is the builder free?” and “did you check it?”.

Citrus removes the reasons for that work instead of adding another layer:
it reuses the existing commands (Make, npm, your remote runner), and makes
their results shared, reusable and short.

## What it does

| Command | |
|---|---|
| `citrus status` | What the current changes need, what is already proven, what runs right now (all worktrees), shared builders |
| `citrus run [targets…]` | Run only what is not proven; `--jobs N` runs N checks at once (each check's output stays whole in the log, a service's `#[limit]` caps its checks); `--remote` uses your runner; `--detach` returns at once; the same sources join a run already in progress |
| `citrus wait <run>` / `show` | Follow a run after a lost terminal or a new agent session; a vanished process becomes `unknown`, not “running forever” |
| `citrus log <run>` | First error of each failed target; `--target`, `--full` when needed |
| `citrus why <target>` | Why it is needed, and which inputs changed since its last pass |
| `citrus integrate [--push]` | Merge the base branch, keep checks the incoming changes do not touch, re-check the rest, and land through the merge queue with `--push` |
| `citrus queue add [--release <unit>]` | Queue the committed branch: it lands on the base in a checked batch, then releases the unit |
| `citrus tasks` / `citrus task <title>` / `citrus agree <key>` | Every worktree as a task — branch, unmerged commits, runs, what it does and what blocks it — and the agreements between tasks |
| `citrus work new/claim/report/verify/close` / `citrus works --stuck` | Tracked work: one piece of work from its card through the queue to a verified release, whose turn it is, and what nobody moves ([docs/tasks.md](docs/tasks.md)) |
| `citrus budget` / `budget tick` / `budget accept\|edit <id>` | Admission control under weekly usage limits: forecast each pack at its reset and propose approved work that fits, started work first, by priority, within machine limits ([docs/budget.md](docs/budget.md)) |
| `citrus version reserve <start> --scope …` / `check` / `source` / `list` | Release versions held by one committed source; a retry gets the same one, another source the next free one ([docs/releases.md](docs/releases.md#versions)) |
| `citrus diff <env>` / `citrus apply <env> --approve` | What an environment runs versus what HEAD builds; build what is missing by input key and roll it out by digest ([docs/design/declarative.md](docs/design/declarative.md)) |
| `citrus release start <unit> --approve` | Release a unit from HEAD: version → build → deploy → postcheck with gates, an environment lock, recovery of interrupted steps and rollback ([docs/releases.md](docs/releases.md)) |
| `citrus` | What can be done here: Citrus commands plus the project's own `commands` |
| `citrus targets` | Declared checks and when they last passed |
| `citrus stats` | Runs, reuse rate, time not spent thanks to reuse |
| `citrus doctor` | Is this repository set up so the answers can be trusted |
| `citrus cancel <run>` | Stop a run and everything it started |

Output is short text in a terminal and JSON (`citrus/v1`) otherwise, so agents
get structured results with a `next` list of valid follow-up commands.

## How reuse stays honest

- A check is reused while every file it owns or reads, what it runs and the
  toolchain files are unchanged (7 days). A PASS is recorded only if the
  inputs did not change while the check ran.
- A check with `cache = false` (it depends on the outside world) is reused
  only for the byte-identical source tree (Git tree of all non-ignored
  files), for 24 hours.
- `--force` re-runs anyway.

See [docs/manifest.md](docs/manifest.md) for the exact format.

## Quickstart

```sh
cargo install --git https://github.com/deknowny/citrus --locked   # or a release binary
cd your-repo
cat > citrus.hrs <<'HRS'
fn main() -> Result<(), String> {
    let tests = ci::check("test")?;
    ci::command(tests, "cargo test --locked")?;
    let database = ci::task("dev-db")?;
    ci::command(database, "docker compose up -d db")?;
    Ok(())
}
HRS
citrus check     # validates the configuration, points at the line if something is wrong
citrus status
citrus run
citrus do dev-db
```

Projects can declare checks, groups, tasks, services, and releases in
[`citrus.hrs`](citrus.hrs), as Citrus itself does. Citrus recognizes Cargo, Make,
and workspace commands and can infer their inputs. See
[the configuration guide](docs/configuration.md) and [the examples](examples/).
Projects with a legacy `.ci` file can translate it with `citrus migrate`.

## Pinning Citrus in a repository

Pin an exact commit and build it once per machine — no release needed:

```sh
cargo install --git https://github.com/deknowny/citrus --rev <full-commit-sha> --locked --root .git/citrus/bin
```

or download a release binary and check it against the release's `SHA256SUMS`.
A small launcher script in your repository can do either and cache the result.

## For AI agents

Give your agents [skills/citrus/SKILL.md](skills/citrus/SKILL.md) (Claude Code,
Codex and similar) or the short [AGENTS.md snippet](skills/AGENTS-snippet.md).
The rules they need are five lines: read `status` before checking, `run` instead
of custom scripts, `log` instead of raw logs, `wait` instead of re-running to
learn a status, a declared check instead of a new wrapper.

## State

State in Postgres (one schema per repository: this machine's `~/.config/citrus/state`, else the pool's database); receipts and run logs in the Git common directory
(`.git/citrus/`), shared by every worktree of a clone; nothing in the work
tree, nothing to host. Runs execute in their own session (`setsid`), so they
outlive the terminal or agent that started them. A shared server backend for
several machines and people is planned.

## Where it is going

Releases are moving from ordered steps to desired state: artifacts keyed by
their inputs, environments with providers, `citrus diff` and `citrus apply`
that observe what runs and reconcile it — see
[docs/design/declarative.md](docs/design/declarative.md).

## Status

Early, used daily in a multi-agent monorepo. The CLI contract (`citrus/v1`)
and the receipt format are kept stable; see [CHANGELOG.md](CHANGELOG.md).

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

### Host build caches

Run `citrus cache status` for category totals, managed bytes, limits, and extra
legacy per-slot Docker volumes. The volume duplicate count groups by repository
and target. It does not imply identical bytes on disk; host block counts also
include APFS shared extents.

`citrus cache gc --limit-gib 24 --min-free-gib 35` applies a shared budget to the
host and managed Docker stores. Override per-kind budgets with
`CITRUS_CACHE_DEPS_GIB`, `CITRUS_CACHE_CARGO_GIB`, `CITRUS_CACHE_NEXT_GIB`,
`CITRUS_CACHE_BAZEL_GIB`, or `CITRUS_CACHE_DOCKER_GIB`. The free-space floor
also lets the Mac agent archive and retire idle orphaned iOS output bases.
Mounted volumes and held slot caches stay available until their owners finish.

Pool checks and lane commands set `CARGO_INCREMENTAL=0`. Agents target a
12 GiB total budget for `citrus-build-target` by default
(`citrus agent --cargo-target-gib`). They trim idle incremental sessions and
then the oldest Cargo artifact groups. If the volume is in use, the next idle
maintenance pass can reclaim it. The hourly pass, disk-pressure cleanup and
`citrus disk --trim` prune dangling Docker images created over 30 minutes ago
and unused build cache idle over an hour. On Docker Desktop, cleanup runs
`fstrim` in the VM so macOS can reclaim the blocks.

On macOS, use `citrus cache ios-run -- citrus lane run mac-xcode -- <command>`
to run from a stable pool slot. Keep artifact installation and publishing
outside the slot, using the versioned handoff produced by the build. Acquiring
the slot before the Xcode lane avoids lock inversion with remote checks.

### Reusing an output directory or a pure check

Use [cache step](docs/artifact-cache.md) when a deterministic command can
declare its inputs. Checkout paths stay out of its key. A cached directory
is restored as independent APFS clones on the Mac. The same manifest and
SHA-256 blobs can travel between a trusted Actions run and the Mac.
