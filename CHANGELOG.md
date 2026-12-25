# Changelog

## Unreleased

- Build: the `postgres` and `tokio-postgres-rustls` crates, and tokio with them, give way to a
  synchronous client on std and rustls (`src/pg.rs`): 142 packages in the lock file became 56.
- Build: `anyhow`, `tempfile`, `hex` and `toml` are gone. Citrus uses its own small modules
  on std (`src/error.rs`, `src/tempfile.rs`, `src/hex.rs`, `src/toml.rs`); messages, the
  digests of lock-file entries and temporary file permissions stay as they were.

- `citrus lane run --disk-free <GiB>` starts the command only with that much free
  space; until then it holds no lock and lets others pass. `--disk-stop <GiB>` stops
  it when less stays free for about 10 seconds: exit 137, outcome `disk`.
- `citrus lane`, `citrus device`, `citrus work`, `citrus works` and `citrus tasks`
  always run the installed build, also in a checkout that pins another one: lanes,
  devices and the board are shared. With `--unit` a work command keeps the pin.
  So does the board where the installed build cannot read the configuration.
- `citrus lane shadow` names one more known difference: `heavy` and `mac-sim`
  have no rule between them below the merge queue, the first to look goes.
- `citrus queue pause <reason>` holds the merge queue until `citrus queue resume`:
  `status`, `queue add` and `queue wait` start no processor then, and a running one
  leaves after its batch. A processor stopped by hand came back with the next `status`.
- A red target branch stops its PR queue instead of throwing PRs out. A check that is
  red on merged PRs runs on the target alone before the batch is halved. Red there
  too: the PRs wait unblamed, `~/.config/citrus/on-red-base` gets the checks and the
  commit once, and an entry added with `--solo` (the fix) is checked first.
- `citrus work defer` past today needs `--because` (apple, google, bank,
  platform-limit, owner-answer, client-answer, external): a task is put off only
  for a reason outside us. Our own queue or load is refused.
- A queue processor takes its lock before it compiles the configuration, so a
  second one leaves at once. Each waiter started one every 5 seconds until the
  first had compiled: 38 at once on a busy Mac.
- Above a 1-minute load of 60 a Mac starts no new command of the `heavy` lane and
  its pool agent takes no new check, also with cores idle; releases go on. The
  reason is shown: `load 85 > 60`. After 10 minutes of it the agent lets through
  one merge queue check at a time (no Xcode, simulator, Docker or `heavy` class)
  and runs `~/.config/citrus/on-overload` with the load and the three busiest
  processes on stdin, again every hour.
- `citrus device run` and `hold` wait while a release or a build in `mac-xcode` or
  `heavy` is on the machine, or its load is above 60, and say for what. Leased
  devices stay, and a release or a command that already holds a lane gets its
  device at once. A simulator or an emulator now counts as an Xcode build
  (5 GiB, was 3), and an emulator waits for free memory too.
- `citrus release list` no longer compiles the project's checks either. What these
  commands need of a configuration is kept once per its content for all
  worktrees, and written by whoever compiles it first, such as the merge queue.
  Each worktree read it again after every change.
- `citrus work …`, `citrus works --stuck` and `citrus tasks` no longer compile the
  project's checks: they read the board, Git and the database. A card took 4 s
  of CPU, and dozens of agents ask at once. Only `--unit` still loads them, to
  check the name. `citrus tasks` asks Git once for all branches, not twice per
  worktree.
- Over the cache limit the pool agent empties the slot claimed longest ago. It
  went by the time of the build directory, which a build deeper inside does not
  change, and could empty a slot minutes after its check. It now names each
  directory it empties, with its size and last use.
- Cleanup never deletes what `~/.config/citrus/protected-paths` lists (a path from
  the home directory per line, `*` for one name, `simulator <name>`): saved
  device states, AVDs and simulators, in `citrus device gc`, `citrus disk --trim`
  and `citrus device migrate`. Without a readable list the first two delete no
  state or simulator, and `migrate` stops.
- The pool agent removes Citrus builds of other versions that no run used for a
  week, except the last two and those open runs need. They piled up forever.
- A clean lease no longer wipes an emulator that has saved states but not the
  snapshot of its first clean boot: the wipe took the states too. Another
  emulator of the kind is leased, or the lease is refused with the reason.
- `citrus queue add --pr` no longer waits for another branch being queued: it
  has no local setup to serialize. `citrus queue add` waits for its quick checks
  at most 120 s (`CITRUS_QUEUE_GATE_SECONDS`); without a verdict the branch is
  queued and the queue checks it. A submitter once waited two hours for a lane.
- A branch keeps its place in the merge queue when a new commit replaces the
  waiting one, or fixes one that failed or conflicted: its place is that of its
  first attempt since it last landed, for a week. It went to the end each time.
  `--retry` of the same commit already kept it.
- After a heavy batch the merge queue turns to the light entries, as intended:
  a landed entry no longer differs from its base, so the batch before was taken
  for a light one and heavy batches followed each other. Its weight now comes
  from the checks of its run. `CITRUS_QUEUE_LIGHT_SECONDS` (180) is the bound.
- A command made of many short processes no longer looks idle at its lane's
  limit: the time of children that ended between two looks counts, and Linux
  tells it in hundredths, not whole seconds.
- The PR queue checks a PR merged with the base as it stands now, and lands it
  only while the base still stands there. It took `base.sha` of the pull
  request, which GitHub leaves at the base of the PR's last change: 63 of the
  last 69 PRs landed on another base than the checked one, and a conflict
  showed only after the whole check.
- The lanes' journal keeps what every command used: `memory_mib` (the most its
  processes held together), `cpu_seconds` and the key of the same command in the
  same repository. Until now only the resource budget, which is off, wrote it.
- `citrus stats` shows how long a branch waits to merge (`queue add` to the
  base: average, median, p90, worst), the share of cache hits among the checks
  that were needed, and the time lost: checks passed again on inputs already
  proven in the period, and checks finished in a cancelled or lost run that no
  later run reused.
- Looking at the lanes (`citrus lane status`, opening a window) no longer ends a
  quiet window: its state file was read as a lane's queue and set aside.
- A command of a quiet window no longer waits in its lane behind commands the
  window holds back: each waited for the other until the window ended.
- The scheduling kernel follows the two `heavy` rules below. It differs from the
  lanes in one: from 30 minutes of waiting its `heavy` agent check goes for the
  Mac lock before the agent checks of other lanes, never before an owner build;
  the lanes give the lock to the first that looks. This order exists only in the
  kernel and its shadow. `citrus lane shadow` counts such differences as
  `heavy-lock-wait`, those where no rule of the lanes decides as
  `first-to-poll`, and the rest as `unexplained`.
- An agent with `--idle-exit` stays while work it could do waits behind its
  memory, a lock or a measurement. It left, and the run waited for nobody.
- The quick place stays closed beside an exclusive Mac lane, like the slots.
- Beside a held Xcode lock the pool agent takes one more check when at least
  `--locked-min-idle-cpus` cores stood idle on average for ten seconds, not only
  by the load average; the next one a minute later at the earliest.
- The pool agent on a Mac has one place beside its slots for checks known to
  take seconds (30 s on average, never over two minutes in a month; no image,
  no Xcode). 23.12: checks of one second waited 3 minutes at the median and 35
  at p90 for a slot. They run up to four at once in a tree of their own.
  Memory pressure, a measurement window and a drain still hold them.
- A `merge-queue` command in `heavy` may run two hours, like a release (a cold
  Android bundle needs more than one). Other commands sweeping the lane keep
  that limit too: they ended any command, a release included, at minute 62.
- `heavy` has one more place for commands known to be short: at least three of
  the last ten runs with the same label passed and none took over a minute.
  Such a command waits for no build and no idle core, only for memory and disk.
  The place stays closed while a release runs or waits in a Mac lane and beside
  a `--perf` measurement; commands that need the Mac lock do not use it.
- `heavy` starts a command when more than two cores stood idle on average over
  the last 10-15 seconds, not only by the load average (23.12: load 40-59
  beside an Android build kept its second place empty, also with a fifth of the
  processor idle). Memory, swap and disk are checked as before.
- An old check in `heavy` takes turns with owner builds (23.12): from two hours
  of waiting, one such check starts for every two owner builds. It was half an
  hour, after which every old check went before every owner build.
- A command in `heavy` that waits only for the Mac lock (an Xcode or simulator
  command beside a running build) no longer holds back the commands behind it
  that do not need the lock. It keeps its place in line, and after 20 minutes
  one place of the lane stays free for it. 22.12: fourteen commands stood
  behind a `swift test` for over an hour with the lane empty.
- `citrus browser hold|release|status` (owner 20.12): Safari on the Mac as a
  shared resource. A lease waits in the `browser` lane (two at once, memory
  admission like a build), opens one window and closes it on release, at
  `--minutes`, on a signal or when the agent session that asked is gone; a
  holder killed outright is swept by the next call. Windows Citrus did not
  open are never touched; the new window is the one id that appeared, not
  Safari's front window. `browser/journal.jsonl` keeps who held which window,
  how long and why it ended. The kernel has the lane (capacity 2, 4 h).
- Work fits in RAM (owner 20.12): new lane commands and pool checks wait on a
  Mac with under 30% of memory free (was 25%) or, under 50% free, whose swap
  grows by 256 MiB or more in five minutes (the rate, not the size: macOS
  keeps old pages in swap long after memory is free and parks idle pages
  there with plenty free); the pool agent takes nothing there, so the
  other machine gets the work. A lane command also waits until free memory
  holds its class (`admission::CLASSES`, new `browser` class), so lanes run as
  many at once as RAM holds. The kernel has the same rule (`Event::Memory`).
- Scheduling kernel (`src/kernel`, docs/design/kernel.md): the pool's
  scheduling as one sans-IO state machine (events in, decisions out, no clock
  or IO), with owned resources that end with their owner, and a deterministic
  simulator with misbehaving agents (litter, lane bypass, hangs, crashes,
  submit loops, duplicate builds, memory hogs) checked against the invariants
  in thousands of random scenarios. `citrus lane simulate` runs it; shadow mode
  logs whom the kernel would give each Mac turn (`citrus lane shadow`) without
  changing who runs. Merge queue in the kernel: a precheck before an entry
  joins a batch, work a release waits for inherits its priority and runs
  alone, and a failed batch drops the named culprit (or halves) instead of
  failing everyone.
- `citrus batch run <kind> [--alone] [--detach]`, `citrus batch status`: one
  expensive build for every branch that waits for one of the same kind
  (`ci::batch("{\"name\":…,\"command\":[…]}")` in citrus.hrs; lane, window,
  base, max). Waiting requests of a kind are claimed when its lane is free for
  them, merged on the base in the kind's kept tree and built once; every
  requester gets the result and `$CITRUS_BATCH_OUT`. A branch that does not
  merge builds alone; a red batch splits in halves down to the breaking
  branch. The same tree joins a running build or reuses a passing one.
  `citrus wait b-…` waits for a request; `citrus pool` lists batches. The
  decision is the pure `combine::rule::decide` (moves to the kernel). 18.12:
  four simulator builds of one product ran one after another for 20–40 min each.

- `citrus device run|hold|release|list|setup|migrate|gc`: a pool of iOS
  simulators (lane `mac-sim`) and Android AVDs (lane `android-emu`). A lease
  erases the device or restores a named state (`--state`, saved by
  `--save-state`), boots it, hands `CITRUS_DEVICE_UDID`/`ANDROID_SERIAL` to the
  command and shuts the device down after. At most 2 booted simulators and 2
  emulators; states capped at 12 GiB, oldest first (`~/.config/citrus/devices.json`).
  The hook and the xcrun shim refuse `simctl create|clone|boot|erase|delete`,
  `avdmanager` and `emulator -avd` outside the pool. 17.12: sessions made 11+
  named simulators (24 GiB) and booted 9 at once, which ran the Mac out of
  processes and disk. `citrus disk --trim` also collects devices.

- `citrus worktree new|list|gc`: a task worktree (sparse by the repository's
  `.citrus/worktree-sparse`, set up by `.citrus/worktree-setup`), recorded and
  removed by `gc` once its branch is merged or its task closed.

- `citrus postgres [--version N] [--user U] [--database D] [--set K=V] -- COMMAND`:
  COMMAND beside a throwaway PostgreSQL of this machine (initdb in a temporary
  directory, durability off, a free port on 127.0.0.1, locale `C`). COMMAND
  gets `PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE`, `CITRUS_POSTGRES_URL` and the
  server's `bin` first on `PATH`; the server stops and its directory goes when
  COMMAND exits, a killed run's directory is swept by the next. Replaces a
  Postgres container per check (starts in ~1.5 s instead of 5–15 s) and works
  without Docker. Binaries: `CITRUS_POSTGRES_BIN`, Homebrew `postgresql@N`,
  Debian `/usr/lib/postgresql/N`, PGDG, then PATH. Not as root.

- Work: `work report` without `--turn` leaves lead2's work with lead2 (a
  note hands nothing on); any other turn returns to the lead as before.
  09.12: 43 of lead2's tasks bounced to the lead in a week on lead2's own
  progress notes, showed in the lead's hourly round and fell out of lead2's
  nudges. `--turn` still sets any turn.

- Work: `work defer --until` takes a time of day (`11:00`, the next one in
  this machine's zone: `TZ`, else /etc/localtime), a date and time
  (`2026-12-09T11:00` local, `…Z` UTC) besides a date and a duration
  (`9h`, `14d`).

- Budget: a stopped agent holds no slot. Machine limits and pack use already
  counted running agents only; now begun work no longer holds back more
  urgent new work either: proposals go by priority, begun work (claimed or
  paused) first within its priority, and only new work of a begun task's
  priority or lower waits for it (01.12: two agents paused for 6.5 h kept an
  owner task from starting). A stopped agent's task is still not proposed
  again. `ps` state `t` (Linux, traced) counts as stopped too.

- Check bodies in hrust: `std::hrust::run(script, budget) -> Result<()>`
  runs a `.hrs` program (a Rust subset, deknowny/hrust, embedded as a git
  dependency) in hrust's sandboxed VM as the check's logic. Citrus is its
  host and gives it the module `ci`: `ci::run(argv, timeout_s)` and
  `ci::exec` (programs in the checkout with the check's env, a per-call
  timeout, captured output), `ci::read(path)` and `ci::files(glob)` (the
  checkout only), `ci::var(name)` (the check's variables) and
  `ci::status(level, message)` (`fail` fails the check). `std::fs` is
  granted inside the checkout only; no network, processes or environment
  otherwise; the budget is wall time. The program fails the check by a
  non-zero exit or a `fail` status; its output is the check's log.
  `examples/hrust` holds two such checks (Markdown links, skill front
  matter).

- Held work: `citrus work defer <task> <reason> [--until <date|duration>]`
  puts a task off on purpose (`undefer` brings it back), `citrus work wait
  <task> --after <task>[,<task>…]` holds it until each named task is merged
  or closed (`--clear` drops the wait; a missing task, the task itself or a
  cycle is refused). Held work is left out of `works` (and `--turn`), the
  budget's candidates, `works --stuck` and `work show`'s stuck lines;
  `works --deferred`, `works --waiting` and `works --all` show it, and
  `works --json` gives each task `hold` and `waiting_for`. A deferral whose
  `--until` passed, and a wait whose tasks are done, count as open at once;
  `budget tick` (and `works`/`work show` where the budget's `notify` is
  configured) writes them back with an event, makes the turn the
  claimant's (else the lead's) and sends «пора вернуться: …» / «можно
  начинать: …» lines to `notify`.

- `citrus swift build GRAPH [MODULE…]`: the first stage of an iOS builder
  beside Bazel. It reads a module graph (JSON: toolchain, modules with their
  sources, dependencies and flags) and compiles the closure of the requested
  modules with `swiftc` directly, in two steps per module: `-emit-module`
  (what dependents import; they wait only for it, so a chain of large modules
  is pipelined) and the objects (`-c`, per file or `-wmo`). Each step is
  keyed by the SHA-256 of the toolchain, flags, sources and the hash of every
  dependency's `.swiftmodule`, so a change that keeps a module's interface
  rebuilds that module only; results live in a store shared by every
  checkout (`--cache`, default `~/.cache/citrus/swift`) and are copied (APFS
  clones) into `--out`. `--dry-run` shows what would be built or reused.

- `citrus budget` proposes only work it may start: not a task its claimant
  reported done (`work report --done`), not one with an agent of its own
  stopped by hand (only an agent the budget paused is proposed for resume),
  and not one merged or released meanwhile (the queue is brought up to what
  its links prove first). A tick withdraws open proposals that no longer
  hold (task closed, done, out of the queue or with its agent) and `budget`
  hides them; `budget edit --reject` succeeds on a withdrawn or expired
  proposal and on one whose task is closed instead of failing with "is
  closed".

- A pool batch's slot tree is guarded until its last check ends. Before and
  after every step of a native batch's checks, and in `citrus lane run` once
  the lane is held, the tree's HEAD must be the run's commit and, after a lane
  wait, no tracked file may differ from it beyond what the batch's own steps
  changed; otherwise the step fails with "the slot's tree was swapped" (exit
  86). A check that waited 1.7 h for the Xcode lane passed on a tree a build
  by hand had checked out meanwhile. `citrus lane run` in a slot's tree
  outside a pool batch refuses to start unless the caller holds the slot's
  lock (`/usr/bin/lockf -k <slot>.lock …`, `flock` on Linux), and names the run
  that holds it (`<slot>/holder`). A batch that finds no free slot for 30
  minutes goes back to the queue instead of failing; a claim refreshes the
  lock file's time, which the disk-short trim reads as the slot's last use.

- Pool agents watch for hung checks themselves, and only running time counts:
  a check's clock starts when its commands do (`CITRUS_BEGIN`, after the
  checkout's turn) and stops while it waits for a lane (`citrus lane run`
  records the check it serves, `CITRUS_CHECK`). Waiting behind a cold build in
  the Mac's Xcode lane stopped four runs as hung. The limit also counts the
  longest pass of the last 30 days (`citrus.durations.longest`), a 30-minute
  floor and the time limit of a lane the check holds. A hung batch goes back
  to the queue once per run (`citrus.jobs.hung`); the second hung fails it.
  Killing a native executor cancels the local run it started: its worker (in
  a session of its own) kept a stopped run's build, and the lane it held,
  going.

- `#![work_board(origin = "…")]`: a repository whose tracked work lives on
  another one's board (a fork beside its monorepo). Its `work` commands and
  `works` use the board; its queue entries and releases are linked there with
  their schema and Git directory (`q-…@citrus_…`), and reading the task follows
  them in that schema, so a fork's merges and releases move the monorepo's
  task (docs/tasks.md).
- Pool agents: the executor's environment (the pool's database URL with its
  password among it) reaches `docker run` through `--env-file` — a 0600 file
  in the agent's `tmp/`, removed once the container exists (`--cidfile`) and
  on every error — instead of `-e KEY=VALUE`, which showed it to everyone in
  `ps` and /proc. A slot stays locked for as long as anything uses it: the
  hourly cache trim leaves the targets of claimed slots alone (it dropped the
  incremental data of a running build), an executor still running when the
  agent gives up on its batch is stopped (with its container and test stacks)
  before the slot is free, the Docker client of a containerized executor holds
  the slot's lock too (a container outliving a killed agent keeps its slot),
  and a claim on a lock file `remove_idle` already unlinked does not count.
- `citrus budget` (docs/budget.md): admission control for agent work under
  weekly usage limits. Every tick (`budget tick`) reads each pack's left
  percent, forecasts it at the pack's reset (running tasks' remaining cost,
  background by hour of day from history, reserve), decides take/hold/stop
  with a 30-minute hysteresis and proposes approved work: started work first,
  then by priority; small tasks to the pack resetting first, large ones to the
  other, none that does not fit before the reset or a machine limit. The lead
  answers with `budget accept|edit <id>`; the answer stays on the task.
  `budget record` keeps agent runs and their cost (`claude -p --output-format
  json`) as history for estimates. Pauses stop an agent (SIGSTOP), never kill
  it; carried out without asking only with `auto`.
- `citrus work new|plan`: `--approve`, `--priority owner|prod|plan|later`,
  `--kind`, `--estimate`, `--pack` — a task's place in the budget queue.
- A run for the pool (`--remote`, and the queue's and release gates' runs) whose
  pending check no live agent can take, natively or in the run's image, runs on
  this machine and says which check made it stay: a repository with Mac-only
  checks beside a Linux-only pool no longer waits for an agent that is not there.
- `citrus pool publish` reads the commit from the build's own `--version`,
  never from a Citrus it hands over to (a pool executor's CITRUS_BIN, a pin);
  Citrus's own `build` check refuses a build that does not report the tree's
  commit. `citrus deps` reads Cargo 1.100's build-dir layout
  (`build/<package>/<hash>/out/*.d`, `…/run/stdout`). Citrus's own checks on
  an agent use the slot's target directory and never the executor's build.
- Tracked work (docs/tasks.md): `citrus work new|claim|report|link|verify|close|show`
  follow one piece of work from its card to a verified release, with a step
  (open → claimed → in-queue → merged → released → verified → closed) and
  whose turn it is. `queue add --task` links the entry (a retry of the same
  branch that did not land follows); Citrus moves the step on the queue and its releases,
  never over a change made meanwhile. `citrus works --stuck [--exit-code]`
  names silent claims, failed queue entries and releases, merged-not-released,
  released-not-verified and idle work. `citrus task`/`tasks` are unchanged.
- `citrus queue`: a merge queue. `queue add` queues the committed branch and
  returns; one processor lands waiting branches in batches on the tip of the
  base, halves a red batch to leave out the branch that breaks it, and starts
  `--release <unit>` releases after the merge, one per unit at a time.
  `integrate --push` merges the base here and lands through the queue.
- A run waits for an earlier run checking a target with the same fingerprint
  instead of checking it twice; a cached target's PASS is reused wherever the
  shared state recorded it, not only where its receipt is.
- A pool check running far past its usual duration is stopped as hung.

Breaking: a new configuration language (docs/design/language.md). Every
`.ci` file starts with `#![citrus(2)]`; the old language is gone.

- Rust-like items: `check`, `group`, `task`, `profile`, `service`,
  `artifact`, `environment`, `release`, `const`, `fn`, `struct`, configured
  by attributes (`#[paths(…)]`, `#[needs(…)]`, `#[when(…)]`, …) and project
  attributes (`#![main(…)]`, `#![signals(cmd!(…))]`, …).
- Bodies are typed code checked before anything runs: `Option`, `Result`
  with one error type, lists, structs, `match`, `?`, `assert`. A failure is
  reported with its place in the file. Conditions are values (`Cond`) and
  can live in constants and `const fn`.
- `run!("…")` and `cmd!("…")` take command lines as in a terminal, without
  a shell. Citrus understands Cargo commands: a check's inputs are the
  packages it builds, and a misspelled subcommand or package is an error.
- Outside the language names use `-` for `_` (`test_db` → `test-db`),
  like Cargo crate names; the command line takes either.
- `citrus run --paths-file FILE` plans for exactly those changed paths (a
  release's diff); the runner gets them as `CITRUS_PATHS`.
- A service's `stop { … }` runs when the run is over, whatever its result.
- `CITRUS_GIT_DIR`: Citrus reads a snapshot's repository kept outside the
  tree (a builder's copy), while the checks' programs see no Git checkout.
- `CITRUS_PROTOCOL=1 citrus run` streams the run log (CITRUS_TARGET lines and
  output) to stdout as it grows: a Citrus on a builder can be another
  Citrus's runner.
- `citrus run --jobs N` (or `CITRUS_JOBS`) runs up to N checks at once, each
  in its own process; services start once, `#[limit(n)]` caps the checks
  using a service, and each check's output reaches the log whole.
- A failed check's first error starts with what its tools reported: failed
  Rust tests and where they panicked, rustc/clippy errors with their place,
  failed unittest/pytest/node tests.
- A cached check run locally is watched: what its Python and Node programs
  read outside its inputs keeps the pass from being reused, and is named.
- A change to a file a check's Make recipe certainly reads (its Makefiles,
  the files the recipe names) selects the check too, next to the path's
  owners.
- Commands in a target's recipe that Citrus understands (Cargo, declared
  wrappers) add what they read; `citrus deps` checks those targets too. Only
  paths and `#[reads]` let a pass be reused: inputs inferred from a recipe
  alone do not.
- `run!("make target")` is understood: the target's Makefiles, the
  variables and the files its recipes name join the check's fingerprint,
  and a misspelled target is an error when the file loads.
- `citrus fmt [--check]` is back for the new language: indentation by
  brackets, words, strings and comments untouched.
- `#![tool("wrapper", cmd!("cargo test"))]`: a wrapper script is understood
  like the command line it stands for.
- `citrus deps` compares the files the compiler read (dep-info, build
  scripts' `rerun-if-changed`) with the inputs inferred for Cargo checks.
- `#[test] fn` states what a change would run (`std::plan::of`,
  `std::plan::change(…).profile(…).env(…).plan()`); `citrus test` runs them
  in one process. A failed `==`/`!=` assertion shows both sides.
- `match changed` is replaced by checks with exclusive `#[when]`;
  `citrus fmt` is removed until the language has a formatter.

- A release continues from the version its environment runs when Citrus can
  read it (the record annotation), not only from releases Citrus made: units
  released by other means no longer restart at `initial`.

- `citrus version reserve <start> --scope a,b` holds a release version for
  the committed source and prints it; `check`, `source` and `list` read
  them. The project's `free_version = run(...)` hook skips versions
  published elsewhere. Breaking: a release's `version` is now `version {
  initial = "…" scope = [...] }` and reserves through Citrus; the command
  form and `prefix` are gone.
- Several processes opening a new state database at once no longer fail
  with a disk I/O error.
- The overview no longer suggests the removed `citrus add`.
- Reading a `.citrus/` configuration at a commit no longer prints git's
  `path 'citrus.ci' does not exist`.
- A check whose program cannot start fails with `cannot run <program>` in
  its first error instead of ending the run as `unknown`.

Breaking: the configuration language is reshaped (docs/design/language.md).
Every element does something, names are bare, data is quoted:

- Declarations are `kind name [= value] [{ fields }]`: `check unit =
  cargo.test("api") { paths = [...] }`, `task seed = [...]`,
  `runner builders = make("remote-check")`, `service database =
  compose.up("db") { ready = ... }`, `profile e2e`, `release api { step
  build = ... }`, `environment prod = kubernetes(...) { deploy api = api }`,
  `commands release { "make verify" = "..." }`.
- A comment directly above a declaration is its description; `about`,
  `command` and `pool` are gone.
- Bare names refer to declarations (`profile = e2e`, `needs = [database]`,
  `covers = [bot]`); an unknown one is an error with the closest name.
- `group name { paths, env { }, check … }`: checks inside are `group.name`
  and protect the group's paths unless they narrow them. Groups are declared
  once; `note`, `claims` and `exclusive` are gone (write `!glob`).
- `match changed { only(g) => …, without(g) => …, _ => … }`: the plan picks
  the arm the check runs, and its fingerprint follows it.
- A path a check names in its own `paths` is that check's alone: groups
  elsewhere do not see it; shared inputs go to `reads`. `paths` may name a
  group: its paths select the check and stay shared.
- Conditions take a group, a check or a list of globs (`touched(main)` with
  `let main = ["**", "!clyer/**"]`); `paths - other` excludes `other`.
- `replaces = [parts]`: one check instead of several parts when the change
  goes beyond one of them.
- A group's `needs`, `cache` and `env { }` reach every check in it;
  `project { cache = false }` makes reuse opt-in. A check with no known
  inputs (only `when`) is never reused, and a group it names in `paths` is
  part of its inputs.
- Profiles are declarations with their own `env { }`; `profiles` and
  `check_env` are gone.
- Services: started once before the first local check that needs them, or
  a resource the runner provides with a `limit`.
- Paths say what they are: `crate("pkg")` (was `rust`/`cargo.closure`),
  `next("@scope/app")` for a Next.js app and `package("@scope/lib")` for any
  pnpm workspace package.
- `citrus check` warns about inputs of reused checks that match no file;
  paths of a group may name removed or future files.
- `dir/**` also matches `dir` itself (a gitlink or a removed directory).
- `.citrus/*.ci`: one file per product, `.citrus/project.ci` shared.
- A check is always called by its name in the configuration, also when it
  runs a Make target.
- Citrus is the only planner: `planner`, `CITRUS_PLANNER` and the `TARGET`
  protocol are gone, and so are undeclared checks run as `make <name>` and
  `citrus add`.
- The signal command can print `OWN <path> <check>`: that path is the
  check's alone for this plan. The checks export lists `match` arms.
- Runners speak a fixed protocol (`CITRUS_TARGET`, `CITRUS_WAIT`,
  `CITRUS_RUNNING`, `CITRUS_STAGE`, `CITRUS_LOG`, `CITRUS_RESOURCE`) and get
  `CITRUS_BASE`; their prefix settings are gone (docs/protocol.md).
- Run logs live in `.git/citrus/logs`, not the work tree.
- `citrus note` is `citrus task <title> [--scope] [--blocked … --needs …]
  [--evidence]`: what a worktree does and what blocks it. `citrus agree`
  records agreements between tasks with revisions; `citrus tasks` lists both.
- The release placeholder `next` is `version` in the version command.

Breaking: `citrus.ci` is the only configuration. Citrus no longer reads
`citrus.toml`, `ci/targets.toml`, `ci/releases.toml`, `ci/artifacts.toml` or
`ci/environments.toml`; `doctor` warns when a `citrus.toml` is left over.

- The `.ci` language (docs/design/language.md): `citrus 1`, `let`, functions,
  `for`/`if`, comprehensions, string interpolation, durations, `use`.
- Blocks: `project`, `check`, `task`, `release` (with `step` blocks),
  `artifact`, `environment` (with `deploy` blocks), `planner`, `pool`,
  `command` (docs/configuration.md). Values Citrus fills in while running —
  `before`, `version`, `next`, `previous`, `artifact`, `key`, … — are names,
  written `{version}` inside strings.
- Steps `run`, `make`, `sh` (flagged non-portable), `cargo.*`, `compose.*`,
  and built-in `wait.tcp|http|file` and `copy` that need no shell.
- `citrus check` validates `citrus.ci` before anything runs; errors show the
  file, line, an excerpt with a caret and a "did you mean" hint.
- `citrus do [task]` runs a task's steps with their source lines.
- Checks take `meta = { … }`: data for the project's own tools.
- The planner and the pool get `CITRUS_CHECKS`, a JSON file with the
  declared checks; `citrus targets --json` prints the same (docs/manifest.md).
- The input fingerprint hashes a check's `declaration` (globs, steps,
  environment) as documented JSON, so other tools can compute it; receipts
  of earlier versions no longer match.
- Editing a check in `citrus.ci` selects it on the next plan — also when a
  project planner makes the plan; other edits of `citrus.ci` map to `config`.
- `citrus run` refuses a plan its planner reports as `incomplete` with
  unclaimed paths, before anything runs, and names the paths.
- Artifacts take `dockerfile = { file:, target: }`: a shared multi-stage
  Dockerfile counts in the key only with the stages the target is built from
  (`FROM <stage>`, `COPY --from=`, `--mount=…,from=`), so another product's
  stage no longer asks for a rebuild.
- `cargo.closure("package")`: the files a Cargo package is built from
  (path-dependency closure, included files, manifests and workspace
  settings), so Rust checks can be cached without listing crates by hand.
- A declared cached check that a pool reported passing now counts locally
  too (evidence and receipt by inputs), so a remote PASS is reused after
  unrelated edits — before, only local passes were, and most runs are remote.
- `cargo.run(args…)`; `citrus check` warns when `run("cargo", "fmt"|"test"|
  "build"|"clippy"|"run", …)` is written by hand and names the built-in.
- Plan-time choice: `group` blocks (named path sets, optional `note`),
  `when` on checks with `touched`, `selected`, `signal`, `and/or/not`, a
  project `signals` command (`SIGNAL x`, `CLAIM <path> <group>`);
  `CITRUS_PLANNER=builtin` for comparing planners; `claims = false` and
  repeated declarations for groups; `label` blocks; plans list touched
  groups and signals, keep
  declaration order, and `citrus plan --paths-file` plans an explicit list.
- Profiles: `project { profiles = [...] }`, `check { profiles = [...] }`,
  `--profile` (also `CITRUS_PROFILE`), passed to the planner (`profile_var`)
  and the pool. `covered_by` drops a check whose covering check is planned.
- `!glob` in `owns`/`reads` excludes paths; the last matching glob decides
  (docs/design/planner.md).
- Submodule paths (gitlinks) are valid globs for `owns`/`reads` in `check`,
  `doctor` and `add`.
- `citrus fmt [--check]`: the canonical `.ci` layout — one indent level per
  line however many brackets it opens, two-space nesting,
  one space around `=` and after `,`/`:`, no aligned columns; comments,
  line breaks and strings stay as written.
- A pool gets `CITRUS_TARGETS` (the checks to run). When it reports checks
  one by one, a planned check it is silent about is `not_run` and the run
  fails — before, it was "passed with the suite" (found in Garvis: the
  suite planned on its own and skipped three checks).
- `citrus run` picks local or pool by history: local only when every needed
  check passed within a minute recently (declared caching no longer implies
  "light").
- Release steps run built-in actions too (`wait.http`, `copy`,
  `links.check`, …), not only commands; `release start --version X` releases
  a version given by hand (no `version` step).
- `links.check(glob)`: relative links in Markdown point at existing files.
- `integrate --push` retries a push the remote failed (GitHub 5xx) and no
  longer reports it as a moved base.
- Citrus releases itself through `release "github"` in its own `citrus.ci`;
  its Makefile and scripts are gone.
- `citrus add` appends a `check` block to `citrus.ci` (and creates the file).
- `apply` records a release on a workload that already runs the built image
  without touching its pod template, so nothing restarts for an identical build.
- Merge queue: light entries (every check their change needs usually passes within three minutes)
  no longer wait for the builds of heavy ones. Light and heavy batches alternate, so neither
  starves; `--solo` and Citrus's own fixes still go first. An entry with a release, without a
  plan or with a check that never passed counts as heavy. What a batch checks is unchanged.
- While the PR queue checks a heavy batch, waiting light PRs are checked and
  landed beside it from a second checkout, before the checks it still waits with
  (priority 45). The heavy batch is then checked again on the moved base, so
  this happens only when what it repeats takes at most 60 s in total: the checks
  both need and its checks without `ci::cache` (the median of their last passes;
  an unknown time keeps the PR waiting). Light PRs land beside its first two
  rounds only, never two merges at once, and none starts once it is landing.
  `CITRUS_QUEUE_SIDE=0` in the processor's environment turns this off;
  `CITRUS_QUEUE_REPEAT_SECONDS` is the bound.
- A PR queue processor that replaces a stopped one follows the check it left for
  the same PRs on the same base, and cancels it when either changed. Such a run
  went on beside the one that replaced it.
- The merge queue reports branches that land one by one to the command the clone
  names, `git config citrus.notify '["program", "argument"]'`, and to nobody
  without it. It took a relay it found on the machine, so any repository, the
  tests' temporary ones included, alerted the real lead.

## 0.3.0 — 2026-10-07

- `citrus apply <env> --approve [--plan HASH]`: builds artifacts whose input
  key was never built (build providers `docker`, `command`; key → image cache),
  suspends quiesced CronJobs, runs the migration Job, rolls workloads by digest
  with `citrus.dev/commit` / `citrus.dev/key` records, waits for a Lease
  takeover (`fence`), resumes CronJobs, verifies images, readiness, HTTP and
  commands. Steps are recorded like releases (`release show/log/resume/abandon`);
  a failure never leaves CronJobs suspended.
- A worker that exits without a result no longer leaves `wait` hanging (its
  zombie process is reaped before the liveness check).

- Declarative releases, read side: `ci/artifacts.toml` (inputs as globs or an
  `inputs_command`; keys from Git objects at any commit), `ci/environments.toml`
  (provider `kubernetes`, workloads, release record by annotation / tag / resolve
  hook), `citrus artifacts [--at REV]` and `citrus diff <env>` — what runs versus
  what HEAD would build, per workload, with the inputs that changed.

- Log, state and receipt directories are created owner-only (0700); a group-readable state dir broke a consumer's builder pool in fresh worktrees.
- `run` refuses a "nothing to check" from an external planner that saw no changed files while HEAD has commits the base lacks (it compared against another base) instead of passing.

- `citrus --version` and `citrus doctor` show the commit the binary was built from (`CITRUS_BUILD_COMMIT`, or Git at build time; `-dirty` for local changes).

- `[integrate] after_merge` hook (`{before}`); `--push` never forces, follows tags or recurses into submodules.

- Releases (`ci/releases.toml`, `citrus release …`): ordered steps with a
  version reservation, gates (committed source, proven checks, `--approve` for
  production), one release per environment, `unknown` after an interrupted
  step with `recover` on resume, rollback, history, `--dry-run`.

- `citrus integrate [--push]`: merge the base, carry passes of checks the
  incoming changes do not select (`plan.paths_arg` for external planners),
  re-check the rest, fast-forward the base when green.
- `citrus tasks` and `citrus note`: every worktree with branch, unmerged
  commits, last run and its owner's note; notes appear in `status`.
- `citrus` without arguments: overview and the project's `[[catalog]]`.
- `citrus targets`: declared checks with their last pass.
- Progress notes are not repeated while a run waits.

## 0.2.1 — 2026-10-07

- Failure excerpts: a suite's failure is explained by the innermost failed
  target inside it, and by what the failing command printed just before Make
  reported it — not by "error:" lines in the expected output of passing tests.

## 0.2.0 — 2026-10-07

First public release.

- `status`, `plan`, `run` (`--local`, `--remote`, `--detach`, `--key`, `--force`),
  `wait`, `show`, `log`, `why`, `cancel`, `add`, `stats`, `doctor`.
- Reuse of declared checks by input fingerprint and of any check by identical
  source snapshot; receipts in a documented format.
- Detached runs that survive the terminal; a new `run` on the same sources
  joins the one in progress; vanished workers become `unknown`.
- Runner protocol with configurable progress markers and linked logs;
  background snapshot of shared builders in `status`.
- `citrus.toml` for every project-specific choice; SQLite state shared by the
  worktrees of a clone.
