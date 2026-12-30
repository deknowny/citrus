# Configuration

Citrus loads `citrus.hrs` at the repository root. Its Hrust `main`
registers checks, tasks, services, profiles, artifacts and release steps.
Citrus validates declarations with `citrus check` and runs registered check
commands during execution. Move legacy `.ci` configuration with
`citrus migrate`. The conversion command reports declarations that need a
manual port.

```rust
fn main() -> Result<(), String> {
    ci::project_string("main", "origin/main")?;
    let api = ci::group("api")?;
    ci::paths(api, vec!["crates/api/**".to_string(), "migrations/**".to_string()])?;
    let unit = ci::check("unit")?;
    ci::in_group(unit, api)?;
    ci::command(unit, "cargo test --locked -p api")?;
    let docs = ci::check("docs")?;
    ci::paths(docs, vec!["docs/**".to_string()])?;
    ci::command(docs, "make lint-docs")?;
    Ok(())
}
```

- `ci::profile(name)` declares a profile. The first declared profile is the
  default. Use `ci::in_profile(check_or_group, profile)` to assign a check or
  group. A check with explicit profiles overrides its group's profiles.
  `ci::env(handle, key, value)` sets environment for a profile, group or check.
- `ci::reads(check_or_group, globs)` adds fingerprint inputs without selecting
  checks. `ci::default_cache(enabled)` sets the project default.
  `ci::cache(check_or_group, enabled)` overrides it. A check inherits its
  group's setting when it omits its own. Input caching requires known inputs.
- `ci::service(name)` declares a service. Attach it with
  `ci::needs(check_or_group, service)`. Register static command strings with
  `ci::start(service, command)`, `ci::ready(service, command)` and
  `ci::stop(service, command)`. Commands within a phase run in registration
  order. `ci::limit(service, count)` limits concurrent checks using the
  service on a local runner, and `ci::requires(service, labels)` declares
  pool agent labels.
- `ci::private(globs)` excludes matching paths from pool snapshots.
- `ci::lane(policy_json)` declares a resource lane. The JSON object takes
  `name`, `capacity`, and optional `ttl` (seconds), `about`, `legacy_lock`,
  and `legacy_priority`.

See the [Make example](../examples/make/citrus.hrs) for `run!` and the
[profile and service example](../examples/profiled/citrus.hrs) for profiles and lifecycle commands.

## Values Citrus fills in

`{before}` in `ci::after_merge` (the commit before a merge), and in
artifacts and environments `{{release}}`, `{{artifact}}`, `{{key}}`,
`{{tag}}`, `{{short}}`, `{{commit}}`: values Citrus knows only while running,
substituted when Citrus runs the command. Hrust release bodies read arguments such as
`ci::arg("version")`.

The runner gets `CITRUS_CHECKS`, the path of a JSON file with the declared
checks (docs/manifest.md), so it never parses the configuration.

## Choosing local or remote

`citrus run` without flags runs locally when it was given check names, when
there is no runner, or when every check still needed passed within a minute
in its last five passes here. A check that never passed is assumed heavy and
goes to the runner. `--local` and `--remote` override this.

A machine whose own pool agent is drained (`citrus pool drain`) is closed on
purpose, and a check started there would undo that. So on that machine every
`citrus run` waits for the pool, also with check names, and prints the term and
the reason of the drain; `--local` still runs here. A check no agent can take
would wait for nothing, so the command refuses it. Work a lane, an agent or a
release already started is not held.

## Agents

The agent of a run is taken from `CODEX_THREAD_ID`, `CLAUDECODE` or
`CITRUS_AGENT`, and shown in `status` and `stats`.

## Integration

`citrus integrate` merges `main` (fetching it first when it names a remote
branch). A check that passed on the sources before the merge stays proven
when the incoming paths do not select it. When any incoming path is claimed
by no group or check, nothing is carried over. `--push` lands the result
through the merge queue (below) and waits for it.

## Merge queue

`citrus queue add [--release <unit>[:minor|major]]` queues the committed
`HEAD` of a worktree for the base and returns: the owner does not wait. One
processor per clone (started by `queue add`, gone when the queue is empty)
merges the waiting branches together onto the tip of the base in its own
checkout (`<checkout>.citrus-queue/queue`, or `CITRUS_QUEUE_DIR`), runs the
checks that batch needs once (`citrus run --base <tip>`, in the pool when
one serves; proven checks are reused) and fast-forwards the base. A red batch
is halved until the branch that breaks it is found; the others land. A branch
that conflicts with the base is set aside as `conflict`.

The processor calls GitHub through `gh`: from `CITRUS_GH`, `PATH`, or where installers
put it (`/opt/homebrew/bin`, `/usr/local/bin`). Without one it leaves with an error in
`queue.log`, and the PRs stay queued for the next processor.

When a check of merged PRs is red, it first runs on the target branch alone. Red
there too, the target itself is broken: the PRs wait again unblamed, no batch
starts on it, and `~/.config/citrus/on-red-base` gets the checks and the commit on
stdin, once. Queue the fix with `--solo`: it is checked at once, and when it lands
the queue goes on. A target that moved, or that passes when checked again every 15
minutes, also lets it go on.

A pool agent also watches the machine's sccache server. When a client has waited
for it for over a minute, and in four looks in a row (20 seconds apart) the server
ran none, the agent ends it: compiles it had accepted go on without the cache (one
it had not yet looked at fails instead of waiting forever), and
`~/.config/citrus/on-stuck-cache` gets one line on stdin. With several servers of one
user it does nothing: it cannot tell whose the waiting clients are.

`citrus queue pause <reason>` starts no more batches in this clone until
`citrus queue resume`, whoever looks or adds. A running processor ends its batch,
follows the releases of what it merged and leaves. If it is stopped before that,
those releases wait for `resume` too. A batch it was checking stays `checking` until
`resume` goes on with it. Before that `citrus queue cancel <entry>`, in the clone whose
queue it is, takes one entry out and stops the run of its batch.
`citrus queue` and `citrus status` show the reason. An older Citrus does not know the
pause.

Entries whose checks all usually pass within three minutes form batches of
their own and take turns with the heavy ones; the merge checks are the same.

`citrus queue add --pr 12 14 15` queues several PRs at once: none of them when one
is closed or a draft. An idle queue starts when all of them wait; a working one may
take some of them first. Its JSON has `entries`.

`citrus queue add --solo` reserves the next batch for an urgent entry alone.
It lets the active batch finish and runs the same merge checks. Multiple
solo entries run in submission order, ahead of regular batches. To change
an existing waiting entry, cancel it and submit it with `--retry --solo`.

Each entry is one row in the state and moves only through Citrus:
`queued → checking → merged → releasing → released`, or `failed`,
`conflict`, `cancelled`, `release_failed`. Asking again with the same commit
returns the same entry (`--retry` queues a failed one again); a newer commit
of the worktree replaces the one still waiting. `citrus status`,
`citrus tasks` and `citrus queue` show the queue; `citrus queue wait` waits
for this worktree's entry, `--release` also for its releases.

An entry marked `--release <unit>` starts `citrus release start <unit>
--approve` once merged, from the queue's checkout of that unit at the merged
commit (prepared by the project's `setup-worktree` task, when it has one).
One release per unit at a time: the next waits for the running one, and the
newest merged commit carries the ones before it. Gates, steps and verify are
the release's own.

A run whose check is already being checked by an earlier unfinished run with
the same fingerprint waits for that result (`joined`) instead of checking it
again. The agent stops a pool check as hung once it has run four times its
usual duration, twenty minutes past it and half again its longest pass of the
last 30 days (a cold cache), and never before 30 minutes; a check holding a
lane with a time limit is left to the lane until five minutes past it. Its
clock runs only while its own commands run: waiting for the checkout's turn
or for a lane (`citrus lane run`) does not count. A hung batch goes back to
the queue once per run; a second hung check fails. A stopped batch's local run
is cancelled with it, so its commands and the lanes they hold end too.

While a release builds in the heavy lane of a Mac, that Mac starts nothing heavy
beside it: its pool agent takes release checks only, and new commands in the
`heavy` and `mac-xcode` lanes wait unless they belong to a release or to the
owner's build. Running work finishes, and other machines take the queue. One
build step holds the Mac this way for at most an hour. A release command may
run two hours in the heavy lane even when the lane's own limit is shorter.

A lane's `ttl` frees it from a command that hangs. At the limit Citrus looks at
the CPU time the command used over the last ten minutes, with its children and
the Bazel server it talks to. Below five percent of one core the command is
stopped with exit code 124. A command that still works goes on, up to three
times the limit, and the lane shows `past its limit, still working`. An
agent's `mac-sim` session is cut at 15 minutes only while more urgent work waits
for the Mac.

Once a cheap check of a pool run has failed (its passes take up to two minutes),
the run drops its heavier checks whose result the fix would void: queued ones do
not start, a running one is stopped, and they end as `not_run`. A result is void
when the check is not cached, or when it reads a changed file the failure names
(with no file named, when it reads every changed file the failed check reads).
The others run on: their pass is reused after the fix. An agent of an older
build finishes a check it already runs.

A command in `heavy` that waits only for the Mac lock (Xcode, the simulator)
does not hold back those behind it that do not need the lock. It keeps its
place in line. After 20 minutes one place of the lane stays free for it, unless
the lane has only one.


Use `ci::task(name)` to declare a task for `citrus do`. Checks and tasks can
mix `ci::command(handle, text)` and `ci::body(handle, path, seconds)` calls.
A body is a standalone hrust program. Services accept `start_body`,
`ready_body`, and `stop_body`. For a command inside a body whose inputs Citrus
can infer, declare it with `ci::inputs_command(handle, text)`. Use
`ci::paths_from(handle, adapter, selector)` for Cargo, Next.js, and package
closures. For plan tests, register `ci::plan_test(name, path)` and use
`ci::plan_of(paths)` and `ci::selects(plan, name)` in the test program.
For long-running programs use `ci::run_logged(argv, seconds)` to stream both
output streams to the check log. `ci::run_priority()` returns the priority Citrus
gave the run, or `"0"` when it is unset.
A body can opt into native hrust subprocesses with a leading
`// citrus-allow-run: program,other-program` declaration. These subprocesses
start in the checkout with the check's environment and PATH. The declaration
applies to the body and its modules, and does not apply to the project plan.
Use `ci::env_file(handle, path)` to load a checkout-relative environment file,
`ci::meta(handle, json)` for metadata, and `ci::covers(handle, names)` for checks
covered by this check. Use `ci::work_board("origin", origin)` to share a work
board, `ci::guide_command(section, command, description)` to list a command in
the guide, and `ci::label(name, condition_json)` to report matching plan labels.
A plan test can use `ci::plan_change(paths, profile, env)` to specify a profile
and a list of `KEY=value` overrides. Use `ci::owners(plan, path)` and
`ci::groups_of(plan, path)` for path assignments and `ci::plan_entries(plan,
field)` for checks, groups, labels, unclaimed paths or artifacts.
See [the hrust configuration design](design/hrust-config.md) for deployment
declarations and command output.

### Migrating a legacy configuration

Run `citrus migrate` to generate `citrus.hrs` alongside the existing
configuration. It exits with status 1 when it reports unsupported constructs,
with a file, line, and column for each. The generated configuration reports
an error until you complete those edits. Existing `citrus.hrs` files are
preserved.

Run `citrus migrate --check` to compare declarations, effective input
globs, cache eligibility, static argv, deployment settings and step order.
It also compares the plans for every legacy profile. By default the sample
contains the repository's files other than the legacy configuration and the
root `citrus.hrs`. Pass `--paths-file FILE` for a specific change set, one
path per line. The comparison reads both formats directly. It compares
signal command declarations without invoking them. Manually rewritten
dynamic bodies need behavioral tests. Configuration filenames and source
locations do not participate in the comparison.

For dynamic bodies, JSON output lists unmatched pairs in `unverified_bodies`.
After verifying equivalent behavior separately, put the verified pairs in a
JSON array and pass it with `migrate --check --body-evidence FILE`. Each entry
is tied to both implementation digests and the hrust time budget. Comparison
still checks the step's position, environment and arguments. Any unused entry
fails the comparison. The evidence file has no effect on ordinary plans,
execution or receipt reuse.

## Old evidence

Every passed check leaves a proof with the list of its inputs in the state database, and
nothing removes them unless a machine is told to: `~/.config/citrus/evidence-days` with the
days to keep (`14`) and, after a space, the directory of the archives (default
`~/.local/share/citrus/evidence`). `off`, or no file, keeps everything.

Once a day the machine's pool agent takes the older proofs of every `citrus_…` schema in its state
database, writes them to `<schema>-<UTC>.copy.gz`, reads the file back, and removes them only
when the row count and the SHA-256 match (`.copy.sha`: checksum of the text, rows, cutoff,
schema). It waits while the disk has no room for the whole table, and a failed pass is
repeated a day later.
They go 500 rows at a time, so the queue goes on. The newest proof of each check and kind
stays whatever its age: a check whose inputs do not change has no other. Without a proof a
check only runs again.

`citrus evidence archive [--days N]` does it now. `citrus evidence restore <file>` puts an
archive back and leaves the rows that are there; for a file with another name pass
`--into <schema>` (`.copy.xz` is read too). It refuses a schema other than the one in
`.copy.sha`; when the repository's origin has changed, drop that word from the file. Do it with the queue empty and the setting off:
the next pass archives those rows again. The files are only on the machine that made them;
machines sharing a state database share the shortest of their settings.

New proofs take the freed pages, the table's file hardly shrinks. To return a backlog to
the disk run `vacuum full <schema>.evidence` once, with the queue empty: it locks the table.

## Memory ceiling of a lane command

Admission looks at memory only when a command starts. On 21.12 a `heavy` command admitted for
3 GiB grew to 48 GiB in 18 processes on an 18 GiB Mac, and the Mac panicked. On macOS a lane
command is therefore measured every 2 seconds with every process it started (physical footprint,
so swapped and GPU memory counts), and two looks in a row over the ceiling stop it with exit
137 and outcome `memory` in `history.jsonl`:

- over 60% of the Mac's memory, at any priority;
- below release priority, over twice its class reservation while less than 10% of memory is free.

`CITRUS_LANE_MEMORY_MIB` sets a lower ceiling for one command; it cannot raise it. A compiler
started by the `sccache` server is no child of the command, so its memory is not counted.

`src/kernel/replay.rs` replays that hour and four other recorded episodes through the kernel;
`scripts/replay-export.py` records a new one without labels, names or paths.

## Disk limits of a lane command

`heavy` starts nothing on a Mac with less than 16 GiB free. A command that needs more says so:

```
citrus lane run mac-xcode --disk-free 22 --disk-stop 15 -- <command>
```

- `--disk-free <GiB>`: it does not start while the volume of its working directory or of home
  has less. `citrus lane status` shows `waiting for disk: 18.3 GiB free, needs 22 GiB …`. While
  it waits it holds no lock and no place: those behind it go past, and it is back in its place
  when the space is.
- `--disk-stop <GiB>`: five looks in a row with less, 2 seconds apart, stop the running command
  with its process group: exit 137 and outcome `disk` in `history.jsonl`. A shorter dip stops
  nothing. Over `--disk-free` it is a usage error; alone it is the floor for the start too.

The floor of `heavy` stays, so the larger of the two decides. The limits are about this
machine: such a command is not handed to the pool. Inside a lane already held or a pool job
they are refused, because the wait would hold it; give them to the outer `citrus lane run`.
`citrus lane book … --disk-free 22 --disk-stop 15` gives them to every command of the booking
that names none itself, `citrus device run` too, but to no release. A booking whose first
command still waits for disk after 10 minutes lapses like an unused one. A command that got
its limits this way keeps them when the booking ends, waiting or running.
After a mistake in the numbers, stop a waiting command and start it again:
`citrus lane unbook` does not take them off it.
While a command of a Mac lane waits this way, the pool agent there trims its idle caches, as
it does under 20 GiB. If that is not enough, somebody has to free the space.

## Mac resource admission

After the iOS 1.2 submission, switch the Mac pool agents and interactive
lane binaries to this version, let earlier batches and lane holders finish,
then create `budget.enabled` in the shared lanes directory
(`~/.local/state/citrus/lanes` or `CITRUS_LANES_DIR`). Each Mac has its own
budget. Removing the marker restores the lane admission rules for new work.
Wait for active work to finish before changing modes.

The pool and interactive commands reserve peak CPU and RSS together under a
host lock. A busy task keeps its CPU reservation through idle phases. The
budget leaves 2 GiB for the host, accounts for memory that current tasks can
still grow into, and respects the existing paging and disk gates. Cargo
receives its reserved concurrency via `CARGO_BUILD_JOBS`. Explicit worker
counts on commands such as `cargo -jN`, Bazel `--jobs=N` and Gradle
`--max-workers=N` are included at admission.

Lightweight checks can use available capacity alongside a build. Cold
defaults include 512 MiB/1 core for formatting and docs and 1.5 GiB/2 cores
for light lint, Python tests, Cargo checks and typechecks. Unknown workloads
reserve all cores until a successful sample provides a profile. Heavy work
keeps one shared turn and the Xcode/simulator lock still protects the shared
runtime. Explicit `--exclusive` and `--perf` still pause new pool checks.
Mac Home gives an eligible, ready `macbook` agent up to 20 seconds to claim
native docs, lint, Python, pnpm and Cargo work. The preferred agent must
advertise the required labels and have a free slot.

A direct `citrus ios compile` reserves 1 GiB plus 2 GiB per worker, with the
worker count chosen from the available memory and CPU. An explicit
`--jobs 2` reserves two cores for that compile. A compile inside a larger
command uses the parent reservation. Put the compile directly in its lane
when its worker count describes the entire command.

`history.jsonl` records queue wait, duration and the maximum sampled process
tree RSS and CPU cores for completed runs. The scheduler uses peaks from
successful runs in the last 30 days and adds 25% to observed RSS. Short-lived
processes between samples may be missed. Docker Desktop containers retain
the conservative VM profile. `citrus pool metrics` exports
`citrus_host_cpu_busy_fraction`, `citrus_waiting` and
`citrus_oldest_wait_seconds`. Check logs include `CITRUS_RESOURCE` lines.

For the comparison, run the same mixed set of checks during a fixed-size iOS
compile before and after the switch. Compare the host CPU busy fraction over
the compile window and median and 95th-percentile queue wait by workload.
Keep both the cache state and the compile worker count comparable.

A queued release reserves the Mac lease only while its pool has a ready,
compatible agent. A drain or an expired heartbeat leaves that release waiting
outside the lease. `citrus lane status` shows the reason. A local interactive
release or a job the pool has already claimed can still finish.

After five minutes, an `owner-build` waiter can pass an unstarted queue
release in the same lane or another Mac lane. It still needs the actual Mac
lease and, for Xcode or simulator work, the shared runtime lock.
