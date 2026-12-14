# Scheduling: case matrix

The Mac runs the pool agent, the Mac lanes (`heavy`, `mac-xcode`, `mac-sim`) and the merge queue
side by side. This page lists the cases of task organisation on one Mac and the criterion each
one must meet. Every case is a test in `src/sched_matrix/tests.rs`. The test runs the case on a
virtual clock with the production decision functions of `src/sched.rs` (`agent_turn`,
`lane_gate`, `effective_priority`, `pick_batch`) and, for comparison, with a replica of the code
before them.

Run: `cargo test --bin citrus sched -- --nocapture --test-threads 1` (one `MATRIX` line per case:
before, now, whether each met the criterion, and the seconds the agent was idle with work and said
nothing).

## Model

- **Mac.** 11 CPUs, 18 GiB, memory used outside Citrus (`base_used`), load outside Citrus. Check
  classes weigh as in `admission::CLASSES` (docker 6 GiB, swift 5, cargo 4, sim and heavy 3).
  Memory under 3 GiB free is paging; under 2 GiB, admission blocks.
- **Xcode lock** (`/tmp/telenok-xc-build.lock`): held by a `mac-xcode` or `mac-sim` holder, by a
  `heavy` holder of class swift/sim (`lanes::xcode_lock_class`), by the agent's own handoff turn
  and by processes outside Citrus. Two Xcode users at once fail a case.
- **Mac lease** (`mac.admission`): one lane holder, or the pool's Docker batch.
- **Pool agent** `machome`: 3 slots, handoff on the Xcode lock after `--lock-wait-seconds` (900),
  a Mac-lease turn for Docker work after `sched::TURN_WAIT_SECONDS` (300).
- **Not modelled.** The borrowed MacBook (its Docker offers are the branch
  `claude-borrowed-docker-desktop`). The governor's CPU budget, which is off on macOS.

## Criteria

1. The pool never stands while it can run. A check that fits a free slot, the memory and the
   disk is claimed within a minute. When the agent takes less than it could, `lock_status` says why.
2. Only work that uses Xcode waits for the Xcode lock. A Docker check waits for the Mac lease no
   longer than the current lane holder runs.
3. Order: release > merge-queue > owner-build > integrate > agent-check. Waiting pool work gains one
   level every 30 minutes, up to just below the merge queue. Nothing waits behind a stream of
   higher priorities for more than an hour.
4. A dead or orphaned waiter or holder never keeps a place. An agent-check lane waiter leaves after
   4 h. A heavy command ends at 1 h.
5. Lack of disk or memory is a signal and a cleanup, never silence.
6. Ready branches of the merge queue land in batches of up to 8, grouped by product (OD-360).

The case table with before/now numbers is in the task report; the tests are the reference.
