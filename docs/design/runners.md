# Design: the pool — every machine that runs `citrus agent`

Status: in progress. Issues #9 (runners), #7 (resource status), #10 (shared state).

## Why

`citrus run --remote` hands the planned checks to a consumer script
(`#![runner(cmd!(...))]`). In the first consumer that script is the last piece
of the old CI: about 4,500 lines (builder pool, leases, transport, snapshot
proof, adapter). It also splits machines into "local" and "remote", although a
check does not care where it runs.

Measured (run r-20261008-161750-c562, 11 checks): 8 minutes end to end, of
which the checks took 2.6 minutes. The other 5 minutes are the transport:
probes, lease, snapshot archive, image resolve, dependency setup, container
start.

## Model

- **A machine joins by running `citrus agent`.** It reports what it is (OS,
  architecture, CPUs, memory, Docker), how much it shares (`--share 6`) and
  its load. Stopping the agent leaves the pool. Nothing is registered by hand.
- **Agents pull work.** `citrus run` puts the checks in a shared queue; every
  agent takes what fits it. Laptops behind NAT work the same as servers: no
  inbound connections, no SSH into anyone's machine.
- **The coordinator is a Postgres database.** Queue, agents, run events: three
  tables. Claims use `FOR UPDATE SKIP LOCKED`; wake-ups use `LISTEN/NOTIFY`.
  There is no Citrus server process. The pool URL is per person, not per
  repository: `CITRUS_POOL` or `~/.config/citrus/pool`.
- **Snapshots travel through Git.** The requester records its working tree
  (uncommitted changes included, ignored files and `#![private(...)]` paths
  excluded) as a commit and pushes it to `refs/citrus/runs/<run>` of the
  repository's own remote. Agents fetch it into a cached mirror: Git sends only
  the difference. The ref is deleted when the run ends.
- **Checks are split across agents.** One queue row per check. An agent claims
  as many checks of a run as it has free slots and runs them with one
  `citrus run --local --jobs N`, so services and `#[limit]` still apply per
  machine. When it finishes, it claims more. A run of 11 checks on four
  machines takes about the time of its slowest check.
- **The configuration says what checks need, not where they run.**
  `#[meta(linux = true)]` and `#[meta(requires = ["web"])]` match agent labels; the same
  `requires` on a `service` applies to every check that `#[needs]` it (an agent without the
  label never takes them, e.g. a node whose disk must stay quiet).
  `#![image(dockerfile = "...", target = "...", context = "...")]` names the
  image the checks run in; an agent with Docker builds it (Docker's cache makes
  that cheap) and runs the executor inside, with the snapshot mounted at its
  own path and the machine's cache for the repository at `/citrus-cache`
  (`CITRUS_POOL_CACHE`), so the image can point Cargo, pnpm and others there. An agent without
  Docker runs natively and only takes checks that need nothing more.
- **What a snapshot leaves out, a machine brings.** `#![private(...)]` paths
  never travel. Each machine can keep its own copies (local test credentials)
  under `~/.config/citrus/files/<repository>/` (or `CITRUS_AGENT_FILES`); the
  agent copies them into every tree of that repository.
- **`#![prepare(cmd!("…"))]` runs in the tree before the checks**, inside
  the image, with `CITRUS_POOL_RUN` set to the run id so per-run resources
  (Compose projects, ports) do not collide on a shared machine. A command
  that starts with `citrus` runs the run's own executor; `citrus ports FILE
  NAME… [--url KEY=NAME]…` moves the ports named in an env file to a free
  block picked from the run id (`NAME` gets block + its position, `NAME+` is
  added when missing, and `--url` follows the port inside another value).
- **Checks run in slot trees.** The agent checks out each batch at a stable
  path and cleans files left by the preceding run. Native checks keep the
  slot's Cargo target directory and source modification times. Docker checks
  use `citrus-cargo-registry`, `citrus-cargo-git` and `citrus-build-target`.
  The target volume has one set of target directories per repository, shared
  by its slots. A repository lease covers the container and target cleanup.
  The agent refreshes workspace source modification times before handing the
  shared target to a batch so Cargo rebuilds workspace artifacts that may
  reference another slot's absolute path. Dependency artifacts can be reused.
  Other Docker check caches live in per-repository directories in `citrus-cache`.
  Slots idle for two weeks are deleted.
- **A slot is the batch's until its last check ends.** The claim is a `flock`
  on `<cache>/slots/<repo>/<index>.lock`, held from the checkout until the
  batch's executor (and its containers) are gone — waiting for a lane or for
  the pool included; a cancelled, stopped or failed batch lets go of it. The
  slot's `holder` file names the agent and the run meanwhile. A batch that
  finds every slot held for 30 minutes goes back to the queue.
- **Work by hand in a slot's tree takes the slot's lock** for the whole job:
  `/usr/bin/lockf -k <cache>/slots/<repo>/<index>.lock <command>` on macOS,
  `flock <…>.lock <command>` on Linux (both `flock`, the lock the agent takes).
  A batch then does not get that slot. `citrus lane run` in a slot's tree
  outside a pool batch refuses to start without that lock, and names the run
  that holds it. A native batch also checks its tree itself: before and after
  every step of its checks, and in `citrus lane run` once the lane is held,
  HEAD must be the run's commit (`CITRUS_SLOT_COMMIT`), and after a lane wait
  no tracked file may differ from it that the batch's own steps did not
  change. Otherwise the step fails with "the slot's tree was swapped" instead
  of checking someone else's sources (a check that waited 1.7 h for the Xcode
  lane passed on a tree a build by hand had checked out, 2026-12-01).
- **The executor is the requester's Citrus version.** Agents keep a cache of
  Citrus binaries by commit (built or downloaded as `bin/citrus` does) and run
  the job with the matching one; for a container, the Linux build of it.

## Each machine keeps its own rules

`citrus agent --share 6 --labels ryzen --only-on-power --idle` — a laptop gives
at most 6 CPUs, only on mains, and stops taking work while its owner is
active. A production host can join with `--share 4 --quiet-hours 01-07` or not
at all: heavy builds next to production workloads have hurt before.

### Sharing a machine while a lock is held

`--pause-while-locked FILE` pauses new checks while another process holds a
`flock` on any listed file. The option is repeatable. To allow one native
check at a time while a lock is held, set `--locked-min-free-gib GIB`. The
agent subtracts the one-minute load average
from the number of logical CPUs (equivalently, it limits normalized load to
`1 - CPUS / logical_cpus`). `--locked-min-idle-cpus CPUS` defaults to 4
and accepts values of at least 2. Size it for the typical check. For example,
6 on an 11-CPU host admits work at a load average of 5 or less.

The memory threshold must be positive. The agent uses `MemAvailable` on
Linux and estimates available memory on macOS by summing the free, inactive,
speculative and purgeable pages reported by `vm_stat`. If either measurement is
unavailable, the agent waits. The agent also waits for any existing batch to
finish. The admitted executor, its prepare command and its children run at
`nice -n 10` with their usual tool parallelism. CPU scheduling favors
higher-priority processes when they compete. Image-backed checks are eligible
only when the agent can execute them natively (for example with `--native`
and matching host labels). Load and memory are sampled at admission.

When an eligible check has been queued for 15 minutes and disk space permits,
an idle agent waits in a blocking `flock` on the held file. It holds the lock
for one batch from the highest-priority eligible run, then releases it and gives builds
another turn before requesting
another handoff. The batch can use the normal executor, including Docker. Runs that declare a lane using
one of the agent's locks wait for a normal slot so their checks can take that
lock themselves. Use `--lock-handoff-decline` with check name patterns for
older requesters or commands that take locks outside a declared lane.
Set `--lock-wait-seconds SECONDS` to change the queue age threshold. After
handing the lock back, the agent can queue again once a build holds it. The agent log,
`citrus pool` and `citrus status` show when the agent is paused, has joined the
lock queue, or holds the lock for a batch. Draining lets the current batch
finish and discards any pending handoff. A sleeping flock waiter releases
the file as soon as the kernel grants it.

### Keeping the disk small

An agent trims its own caches once an hour (no timer or script on the machine):
incremental sessions idle for six hours and dependency artifacts unused for three
days go; a target directory above a third of `--cache-gib` (default 200) loses its
incremental data; above the total, the least recently used slots' build directories
are emptied; Docker's build cache is kept to 30 GB and images unused for three days
are dropped. Only caches: a check that needs one rebuilds it.

Docker check targets have a separate post-run budget, `--cargo-target-gib`
(12 GiB per repository by default, divided among its target directories).
Over budget, the agent drops
incremental caches first, then whole Cargo profiles in order of last use
(the latest access or write to a file in the profile). Cargo rebuilds evicted
profiles on demand. This is measured in allocated blocks, and files outside
Cargo profiles are left alone.

On macOS, if the filesystem containing the agent user's home directory has less
than `--cargo-target-min-free-gib` free (32 GiB by default, 0 to disable), each
minute the agent tries to remove one legacy Cargo target volume from an idle slot,
oldest slot first. The slot stays locked during the operation. Docker Desktop
may take time to reclaim those blocks on the host.

### Sharing a machine with production

On Linux an agent adapts by itself (`--fixed` turns it off). Every two seconds
its governor measures what everything *except* the pool is using, and the
kernel's pressure counters (PSI) for CPU, disk and memory:

- the pool may use `target × cores − foreign load` CPUs, never more than
  `--share` and never less than `--min-cpus` (defaults: target 0.8, floor a quarter of the share);
- CPU or disk pressure, or low free memory, cuts the budget to 60 % of what the
  pool really uses, per tick, until the machine recovers — but only when the pool
  uses at least a CPU: pressure production makes by itself is not blamed on an idle
  pool, which then just stops growing; with room the budget grows by half a CPU a tick;
- the budget sets how many checks run at once (a slot is `share / slots` CPUs)
  and is written to the pool's cgroup (`cpu.max` of `CITRUS_AGENT_CGROUP_PARENT`),
  so checks already running slow down too, and the agent restores the full
  share when it stops;
- the disk is watched by what production feels: every tick the agent times an
  8 KiB `fdatasync` on the cache disk (the shape of a write-ahead log's sync;
  the worst of the last three counts). Above 60 ms (probed every quarter second) it cuts the budget like any
  pressure (`disk latency`) and halves the pool cgroup's write bandwidth
  (`io.max wbps` of the cache disk, from `--io-mib`, default 200 MiB/s, never
  below a tenth of it). After such a stall the budget and the cap are held for a minute, and for twice as long with every stall that follows soon after (up to ten minutes); only then they grow back, the cap by a tenth per calm tick. A build's
  dirty pages are what stalls a database's sync, so the cap acts at the source;
- `citrus pool` shows `limited to N CPUs (reason)` while an agent holds back.

A production node can therefore offer a generous `--share` and still get out of
the way when the node's own workloads need the CPUs.

## Commands

```
citrus agent [--share N] [--labels a,b] [--name NAME]   # join the pool
             [--min-cpus N] [--target-util F] [--fixed]  # adapt to the machine's own load
             [--io-mib N]                                # write bandwidth cap, halved while syncs are slow
citrus pool                     # agents, their load, queued and running checks
citrus pool drain NAME          # finish current checks, take no more
                                # the last one drained also holds the merge queue until
                                # `resume NAME`; waiting checks do not expire meanwhile
             [--until 09:00] [--reason TEXT]  # shown to the others, with the delay once it
                                # is over; nothing opens by itself
citrus lane run LANE --perf -- CMD  # a measurement: the agent on this Mac starts no
                                # new checks while CMD runs (at most 30 min); no
                                # drain/resume by hand
citrus quiet 20 -- CMD          # a quiet machine for 20 minutes: no new checks and no
                                # new commands in any lane, releases included; waits for
                                # running work first (--drain 30), exits 75 if it does not
                                # end; without CMD the window stays open for its time
citrus quiet                    # the open window; `citrus quiet --end` closes it
citrus run --remote             # through the pool when one is configured
                                # (CITRUS_REMOTE=runner: the declared runner script)
```

`citrus status` shows pool state; no consumer status script is needed (#7).

## Security

- The pool is for a team that trusts each other's code: an agent runs the
  checks of whoever submits them, inside the image when there is one.
- Postgres with TLS and a role that can only use the `citrus` schema.
- Snapshots go only to the repository's own remote, which every agent must be
  able to read anyway.

## Migration in the first consumer

1. Pool, agent, client, image execution in Citrus; tests with a Postgres in CI.
2. A small Postgres for the pool; agents on the two builders and the Mac.
3. Shadow: `citrus run --remote --pool` beside the current runner on real
   changes; compare times and results.
4. Make the pool the default; delete the builder pool, coordinator, transport,
   snapshot proof, bundle and adapter.
5. Release builds (`citrus apply`) take the same agents.

### Release and merge-queue priority on the Mac

Put the absolute checkout paths of the repositories served by the Mac in
`~/.local/state/citrus/lanes/priority-queues`, one per line. The file is read
from `CITRUS_LANES_DIR` when set. While any listed queue has entries awaiting
checks, merge, or release, ordinary `mac-xcode` commands wait and the pool
defers ordinary checks requiring `macos`. The lane status reports the
queue holding admission. Queue and release commands inherit their priority
from the requester through the pool worker. Install the agent shims on the Mac
so native pool checks use the host lane dispatcher alongside pinned executors.

The shared Mac lease gives ready release commands priority after they enter a
local lane. A release already running is protected by its lease. A queue entry
still going through checks does not reserve the `heavy` lane.

An ordinary `citrus lane run heavy` can hand a Cargo test or Clippy check,
Node test, or pnpm check to a free native pool slot. The command must match
one portable check declared in the checkout root and have no declared output
files. The pool runs the declared check against the checkout snapshot. Use
`citrus lane run heavy --local` when the command needs the current machine or
shell environment. An existing `citrus run --local` stays local.

For a clean checkout at a commit already in its merge queue, `citrus lane run
mac-xcode` prints the matching `citrus queue wait <id>` command. The queue
checks the branch in its merged context.

The processor checks up to three branches at a time
(`CITRUS_QUEUE_BATCH_SIZE`). If a combined check exceeds 30 minutes it cancels
that run and checks both halves in order. The processor samples the run
every two seconds and pauses this budget while the run reports `waiting`.
The pool reports waiting again between assignments if queued checks remain
and no worker has a claim. A claimed check still consumes time during setup
and any internal lock waits. Set `CITRUS_QUEUE_SPLIT_SECONDS` on
the processor to use a different limit. A value of zero disables splitting
on time. Projects with checks requiring `macos` default to zero because cold
Xcode builds can exceed the limit. Single-branch checks keep their own timeouts.

In `citrus status --json`, `queue.oldest_wait_seconds` measures time since
submission of the oldest queued, checking, or releasing entry.
`queue.oldest_entry_id` identifies that entry. Both fields are null when
the queue is clear. `citrus queue list --json` exposes the same fields at
the top level for monitors.

On a headless Mac, releases and their prebuilds can use a separate Docker
CLI directory via `CITRUS_RELEASE_DOCKER_CONFIG`. Citrus also recognizes
`~/.config/citrus/release-docker/config.json` when `DOCKER_CONFIG` is unset.
Keep the directory private (0700) and its config file at 0600. A file-backed
setup has no `credsStore` or `credHelpers` and starts with an `auths` entry for
the registry. Docker login and all subsequent release steps share the
directory. Docker Desktop context and Buildx files can be shared separately.

### One-off agent commands on the Mac

Run ad hoc builds, benchmarks and end-to-end tests with
`citrus lane run heavy -- <command> [args...]`. It works outside a Citrus
project and shares one priority queue across worktrees. After 30 minutes,
agent checks and integrations join owner builds in arrival order within
`heavy`. Releases and merge batches stay ahead. The original priority still
applies across lanes when acquiring the iOS lock. On macOS it holds the
iOS build lock and needs 16 GiB free on the working and home volumes.
Checks also need two idle CPUs by one-minute load. A release skips the CPU
test and defers new checks in the pool and other Mac lanes. Running commands
finish normally.

On shared Macs, mac-xcode, mac-sim, Xcode work in heavy, and pool Docker
builds share an exclusive host lease. Other heavy commands use up to two
lane slots, subject to resource admission. An explicit `--exclusive` request
still takes the host lease. Before admission, Citrus samples vm_stat,
memory_pressure -Q and vm.swapusage. Ordinary work waits below 20% free,
while pageouts or swapouts increase, or until a valid sample is available.
Samples span 2–30 seconds. Swap occupancy and swapins are telemetry only.
Releases bypass memory admission and still respect exclusive leases.
Pool concurrency estimates use 6 GiB for Docker, 5 for Swift/Bazel/Xcode,
4 for Cargo and 3 for simulator and other heavy work. Healthy pressure
allows the first job even when the estimate exceeds available memory.

Use `citrus pool status` for current memory and oldest waits by class.
`citrus pool metrics` exports Prometheus gauges. An empty agent label
denotes queued pool checks. Named agents report local lane waiters.
`citrus lane status` shows the reason for a wait.

On GitHub-hosted Actions VMs, the same lane keeps its lock and priority
ordering. It allows the job to use the VM's CPU and RAM and requires
8 GiB of available disk. This applies when Actions reports
`RUNNER_ENVIRONMENT=github-hosted`.

Run `citrus lane install-agent-shims` to install PATH shims. Source the
printed zsh file at the end of both `~/.zshenv` and `~/.zprofile`. It
prepends the shims in Codex and Claude Code shells. The shims forward
light commands and commands already admitted by a lane directly to
the underlying tool. Use the wrapper explicitly for custom runners
and invocations by absolute path. `citrus lane outside --json` reports
heavy processes found outside live leases for the local build watchdog.

The agent shims also cover Swift compiler drivers, `xcrun` Swift and Xcode
commands, and `rustup run … cargo` or `rustc`. Lookups such as
`xcrun --find swiftc` still return the tool's actual path. Wrap scripts that
execute absolute paths (for example `/usr/bin/swift` or a Cargo executable
under `~/.rustup/toolchains`) in a lane or call the tool by name through
PATH. The `details` array in `citrus lane outside --json` includes the
working directory and its source PID. When the detected process exits during
the scan, Citrus tries its surviving ancestors.

Agent Bazel commands that can start a server, including `info` and `query`,
enter a lane. The outside-process scan associates detached Bazel servers
and their workers with the active client connected to that output base.
The client must be in a Citrus lane or descend from the holder of the
legacy iOS build lock. For an uncovered worker the report includes its
Bazel workspace as well as its execroot cwd. Keep `startup --max_idle_secs` short in
`~/.bazelrc`, or shut the server down once its build is complete.
