# Citrus

**Agentic chaos into a CI/CD harness.**

Citrus is a harness for AI coding agents that share machines. Think of it as an
operating system inside the operating system: agents are its processes, and
Citrus gives them what an OS gives programs, plus an understanding of what the
work actually is.

## The idea

### What happens without it

Citrus grew on a pool of two Macs where 5–10 agents build, test and release
the same products every day. Before the harness was mandatory, this is what
we saw:

- an agent finished and left its caches and worktrees behind, gigabytes each;
- another agent booted a simulator without asking anyone; in one day sessions
  created 11 named simulators (24 GiB) and kept 9 of them running, until the
  Mac hit the process limit (`fork failed`) and ran out of disk;
- CPU and RAM were overloaded, and the macOS swap made every build slower;
- the same iOS build ran five times in a row instead of once;
- a check build that takes minutes took 20–40 minutes, waiting behind others;
- the exclusive Xcode lane held simulators for hours;
- a heavy `rustc` ran outside the lanes, so the scheduler did not know it existed.

No agent did anything wrong on purpose. Each one acted sensibly for its own
task and could not see the rest of the machine. This is the human factor,
only in neural networks, and asking agents to be polite does not fix it.

### An operating system for agents

Agents on a shared machine are processes on an OS without a kernel. Citrus is
that kernel. It gives them:

- isolation: every agent gets its own worktree, its own device from the pool,
  its own lease on a lane;
- fair shares of what is scarce: CPU, RAM, disk, simulators and emulators,
  real devices, the Xcode lane;
- cleanup: when the task ends, what it held is stopped and removed.

### More than a scheduler

A plain OS, or a dumb harness, only divides resources. Citrus knows the
nature of the work: this is an iOS build, this is a check of a commit that
was already checked, this is a release. So it can do less work, not only
share it:

- the same sources join a run already in progress instead of starting a second
  one, and identical builds are being merged the same way (see below);
- a check already proven for the same inputs is reused, not re-run
  ([how reuse stays honest](#how-reuse-stays-honest));
- the cheap path is picked when it is enough: a check profile for a change,
  the full release build only for a release;
- Citrus itself is the layer that describes how to build and where: native
  builds on the pool's Macs, no Docker in between.

### Principles

- **Mandatory, not polite.** Heavy tools go through Citrus by themselves.
  `xcodebuild` and `simctl boot` are shims that take a lane; a call around the
  shim is refused by a hook and named in `citrus status`.
- **Every resource has an owner and a lifetime.** A cache, a simulator, a
  worktree, a process belongs to a task and is removed when the task is over.
  A lease lives while its holder sends a heartbeat; a vanished holder frees it
  in seconds, and its whole process group ends with it.
- **Visibility.** Who does what, how much it eats, what it waits for and why:
  `top` for agents.
- **Pool policies.** Machines have roles. A borrowed MacBook takes only the
  work admitted for it, and a failure there sends the job back home. Disk has
  a floor that builds may not cross: a local builder on a nearly full disk hands
  the build to another machine.

### A kernel you can prove

The scheduler's brain is sans-IO: a pure state machine that takes events and
returns decisions. A thin IO shell only carries the decisions out. This lets us
run thousands of scenarios in a deterministic simulation, with bad agents in
them: agents that leave caches behind, bypass lanes, hang with a lease, crash,
retry the same request in a loop, eat memory. Whatever they do, the invariants
must hold: nobody starves, free disk stays above the floor, what was abandoned
gets cleaned up, duplicates are merged, bypasses are stopped.

This matters because Citrus is the heart of all the work. If it stops,
everything stops. So the kernel is kept small and deterministic, and is
checked by simulation before it runs on real machines.

### Beyond one pool

Anyone who runs more than two or three agents on one machine hits the same
walls: shared simulators, a full disk, one build slowing down all the others.
Citrus is built for that case.

### Where it stands

Working today, every day on our pool:

- lanes with leases for the Mac (`mac-xcode`, `mac-sim`, `heavy`) and memory
  pressure admission; shims and a hook that refuse Xcode work outside a lane;
  builds outside Citrus (`cargo`, `gradle`, `swift`, `bazel`, `xcodebuild`) are
  shown in `citrus status`;
- `citrus lane book mac-sim heavy --at 07:05 --minutes 30 --label …` keeps lanes
  for one task: others wait, or do not start what would run into it; `--after`
  chains tasks, `lane shift` moves the rest of the plan, an unused booking lapses;
  `--disk-free 22 --disk-stop 15` holds for every command of the booking;
- a device pool: `citrus device run|hold` hands out a simulator or an emulator,
  erased or restored from a saved state, and shuts it down afterwards; a device,
  also one started by `citrus lane run mac-sim|android-emu`, waits for releases,
  Xcode builds, a load under 60 and memory; `citrus quiet <minutes> -- <command>`
  gives a measurement the whole machine;
- worktrees created through Citrus and removed after their branch has landed;
- `citrus pool hold 'userbot.%' --minutes 30 --reason "…" [--jobs 1]` keeps some
  checks back on purpose; it ends by itself, and `citrus pool` shows who holds
  them and names checks no machine can take;
- `citrus lane run mac-xcode --disk-free 22 --disk-stop 15 -- <command>`: the
  command starts with 22 GiB free, lets others pass while it waits, and is
  stopped under 15;
- disk floor and cache budgets (`citrus cache gc`, the hourly space reclaim);
- honest reuse of checks, a merge queue that checks branches in batches,
  releases with postcheck and rollback;
- the borrowed MacBook in the pool with its own admissions.

In progress (December 2026):

- the sans-IO kernel and its simulation with bad agents; today's decision
  functions are already tested on a virtual clock
  ([scheduling matrix](docs/design/scheduling-matrix.md));
- merging identical builds automatically;
- a fair queue for `mac-sim`;
- a check profile for iOS builds;
- making `cargo` and `gradle` as unavoidable as Xcode already is.

## Checks in one command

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

## The week before Citrus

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
| `citrus lane run <lane> -- <command>` / `lane status` | Run heavy work under a lease on a machine lane (`mac-xcode`, `mac-sim`, `heavy`); who holds, who waits and for how long. `--disk-free <GiB>` starts it only with that much free space, `--disk-stop <GiB>` stops it when less is left |
| `citrus device run\|hold --kind iphone\|android …` | A simulator or emulator from the pool for one command or several steps, erased or restored from a saved state, shut down afterwards |
| `citrus worktree new <task>` | A worktree owned by Citrus, removed once its branch has landed |
| `citrus pool status` | Machines, slots, memory and the longest wait of each class |
| `citrus` | What can be done here: Citrus commands plus the project's own `commands` |
| `citrus targets` | Declared checks and when they last passed |
| `citrus stats` | Runs, cache hits, time saved and time lost, how long branches wait to merge |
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

## Caches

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
The agent’s hourly Docker maintenance prunes dangling images older than 24
hours. On Docker Desktop it also runs `fstrim` to return unused VM blocks to
macOS.

On macOS, use `citrus cache ios-run -- citrus lane run mac-xcode -- <command>`
to run from a stable pool slot. Keep artifact installation and publishing
outside the slot, using the versioned handoff produced by the build. Acquiring
the slot before the Xcode lane avoids lock inversion with remote checks.

### Reusing an output directory or a pure check

Use [cache step](docs/artifact-cache.md) when a deterministic command can
declare its inputs. Checkout paths stay out of its key. A cached directory
is restored as independent APFS clones on the Mac. The same manifest and
SHA-256 blobs can travel between a trusted Actions run and the Mac.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
