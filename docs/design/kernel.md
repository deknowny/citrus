# Scheduling kernel (sans-IO)

`src/kernel` is the pool's scheduler as one state machine without IO: no
network, disk, processes or clock. The shell (lanes, pool agent, queue,
device pool) feeds it events with their time and carries out its decisions.
The same kernel runs in the deterministic simulator and, in shadow mode, beside
the lanes. Owner decision 18.12 (OD in garvis `docs/owner-decisions.md`).

## Interface

`Kernel::step(at, Event) -> Vec<Decision>`.

Events: `Submit`, `Finished`, `Failed` (a batch failed; the run names the
culprits, if it can), `Cancel`, `Block`/`Unblock` (held back outside
the kernel, e.g. the merge queue's backlog), `Priority`, `MachineUp`/`Down`,
`Battery`, `Disk`, `Beat`, `Usage`, `AgentUp`/`AgentGone`, `Resource`/
`ResourceGone`, `Tick`.

Decisions: `Start` (machine, device, merge-queue batch), `Join` (identical
work rides with a running one), `Finish` (a rider ends with its leader),
`Stop` (time limit, no heartbeat, memory, machine gone), `Requeue` (pool work
whose machine went), `Refuse` (expired, dependency failed), `Trim`, `Reclaim`.

## Rules (`rules.rs`)

| Rule | Value | Was |
|---|---|---|
| Priorities | release 50, merge-queue 40, owner-build 30, integrate 10, agent-check 0 | `lanes::PRIORITIES` |
| Aging, pool work | +10 per 30 min, cap 39 | `sched::effective_priority` |
| Aging, heavy agent checks | from 2 h one starts for every two owner builds of the lane | `lanes::order_after` |
| Heavy agent checks and the Mac lock | from 30 min before other lanes' agent checks, never before an owner build | new (replay of 17.12) |
| One Mac lock per machine | mac-xcode, mac-sim; heavy for swift/sim or `--exclusive` | `mac.admission` flock |
| Fair Mac turn | the other lane's head goes first when this lane had the last turn and it waited 15 min, or it is older and waited 20 min | `yields_mac_lease`, PR #150 |
| Cores | pool work starts only within a machine's cores, lane commands counted; a lane command on its own host does not wait for reserved cores (the lanes look at the measured load) | pool profiles, `heavy_headroom` |
| Lane order | nobody starts behind a waiting head of a pinned lane; behind one that waits only for the Mac lock, those that do not need the lock do, and from 20 min it keeps one place of a lane with several | `Queue::may_start`, `may_start_without_lock` |
| Reservation | a blocked head at merge-queue or above, or one waiting 20 min for the lock or the machine (not for a place in its full lane), keeps the Mac lock from lower work | lease turn, `release_reserved` |
| Borrowed battery | the charge sets it, adapter or not: ≥50 % full budget; below, one command at a time and no heavy work; <30 % light work only | owner hub 23309, claude-macbook-battery-levels |
| Disk | floor 10 GiB, heavy 16 GiB, norm 70 GiB: under it caches go LRU | `disk_floor_gib`, `HEAVY_DISK_GIB` |
| Identical work | one run per `combine` key or per (agent, lane, label) | new (opus-citrus-batch) |
| After | a release starts only after its check passed; refused if it failed | release gate |
| Limits | mac-sim agent checks 15 min; heavy 1 h; waiters below owner-build leave after 4 h; no heartbeat for 2 min stops | `SIM_AGENT_TTL`, `LANE_WAIT_LIMIT_SECONDS`, `STALE` |
| Owned resources | a lease goes with its owner, a worktree 30 min after it, a heavy process outside a running lane command at once, anything past its lifetime | new (owner 18.12) |
| Merge queue | an entry with `precheck` gets a cheap check (build and clippy of the crates it touches) on any pool machine first and joins a batch only after it passed; work a release waits for inherits the release's priority and runs alone; a failed batch drops the culprits the run names and reruns the rest at once as one batch, or halves until the culprit is alone, so a good branch never fails for another | lead 18.12: one clippy error held six branches 2 h 50 min |
| Memory | a machine over its RAM stops the command furthest over its reservation | new |

## Simulator (`sim.rs`)

Virtual time and a seeded generator (no dependency). Two Macs (Mac Home, the
borrowed MacBook with battery), devices, disk, and agents. Bad agents, mixed at
random: litter caches and worktrees, start processes outside the lanes, hang
holding a lease, crash mid-run, repeat submits in a loop, flood identical
builds, eat memory. Faults: the MacBook leaves and returns, the battery
drains, a cache fills the disk.

After every step: `Kernel::check` (one Mac lock holder, lane capacity, cores,
devices, nothing before its dependency, riders have a live leader), no start
against the battery or disk policy, nothing reclaimable left unreclaimed, one
run per identical work. A waiter that could run sees at most eight later
commands of its kind start first, a disk under the floor keeps no unused cache,
and a worktree with unsaved work is never deleted. At the end: every command ended, no resource of an
ended owner left, disk at or above the norm.

`citrus lane simulate --cases N` runs N scenarios and prints metrics (time to
result and wait per class, idle machines while work waited, fairness) and any
broken invariant; `cargo test kernel::` runs 300 (CITRUS_FUZZ_CASES for more).

## Memory by history

A class weight is one number for a two-second lint and a build of an hour.
`history_weight` weighs a command by the journal: the most of its last 20 runs
and a quarter over it, from two runs on and never under 1.5 GiB. A new command
keeps its class weight, or what 95 of 100 commands of its lane take when that is
more. `citrus lane weights --hours N` holds both rules against what the commands
took. Nothing starts or stops by it yet: the lanes and the kernel reserve by class.

## Migration

1. Shadow (now): when a Mac-lane waiter takes the Mac lock, `lanes` asks
   `kernel::shadow::mac_turn` whom the kernel would give it and appends both to
   `~/.citrus/lanes/kernel-shadow.jsonl`; `citrus lane shadow` sums up. Nothing
   changes who runs. A start from the place for short commands (`short-place`)
   is counted under `known`: the kernel is asked for the lane's order only.
2. When a day passes without `unexplained` in `mac_turn` of `citrus lane shadow`,
   `citrus lane kernel-turn on` gives the turn between mac-sim and mac-xcode to
   the kernel; `citrus lane kernel-turn off` takes it back at once. After a
   week the lanes' own rule goes. Then, one at a time: pool claims, disk and
   battery gates, device leases, resource reclaim, merge-queue batches.
3. Each step keeps the shadow for the next rule. The later rules are asked one
   at a time (`kernel::asks`) beside the decision they would replace, and both
   answers go to `kernel-shadow-rules.jsonl`; `citrus lane shadow` counts them
   under `rules`:

   | Rule | Asked when | Compared |
   |---|---|---|
   | `claim` | the pool agent claimed checks | the run they came from |
   | `disk` | a `heavy` command starts or waits for space | start or wait |
   | `device` | a device is leased | which one |
   | `cleanup` | `citrus worktree gc` | the worktrees removed |
   | `batch` | the merge queue picks a batch | its entries |

   A rule nobody asked in a day has zero decisions: that is no clean day.
   `known` names a rule the kernel does not have yet (an entry checked alone,
   the turn of light entries). The battery of the borrowed MacBook is decided
   by its own agent and is not compared.
