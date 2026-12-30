//! Citrus: one command surface for checks, for people and AI agents alike.
//!
//! `citrus status` says what the current changes need and what is already
//! proven; `citrus run` runs only what is not; `citrus log <run>` shows the
//! first error instead of the whole log. Runs execute in a detached worker,
//! so closing the terminal does not lose them.
#![allow(clippy::print_stdout, clippy::print_stderr)] // A CLI: stdout is the interface.

mod admission;
mod apply;
mod batch;
mod booking;
mod browser;
mod budget;
mod cas;
mod combine;
mod compile_cache;
mod config;
mod depinfo;
mod deploy;
mod devices;
mod disk;
mod dockerfile;
mod doctor;
mod evidence;
mod exec;
mod governor;
mod growth;
mod history_weight;
mod hygiene;
mod integrate;
mod ios_actions;
mod ios_cache;
mod kernel;
mod lanes;
mod lang;
mod lock;
mod manifest;
mod migrate;
mod model;
mod observe;
mod own_output;
mod pin;
mod plan;
mod pool;
mod ports;
mod postgres;
mod progress;
mod protected;
mod queue;
mod quiet;
mod release;
mod repo;
mod report;
mod resource_budget;
mod resources;
mod sched;
#[cfg(test)]
mod sched_matrix;
mod shadow;
mod slots;
mod state;
mod swiftbuild;
mod tasks;
mod tz;
mod versions;
mod work;
mod worktree_cache;
mod worktrees;

use std::io::IsTerminal;
use std::time::Duration;

use anyhow::{Context as _, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};

use exec::{Context, Mode, Request};
use manifest::now;
use report::age;
use state::{Run, RunTarget};

const SCHEMA: &str = "citrus/v1";
const AWAIT_STATE: &str = "await-state";

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum WaitKind {
    Run,
    Queue,
    QueueRelease,
    Release,
}

#[derive(Parser, Debug)]
#[command(
    name = "citrus",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("CITRUS_COMMIT"), ")"),
    about = "Plan, run and explain checks; reuse results that are already proven."
)]
struct Cli {
    /// JSON output (default when stdout is not a terminal).
    #[arg(long, global = true)]
    json: bool,
    /// Text output even when stdout is not a terminal.
    #[arg(long, global = true, conflicts_with = "json")]
    text: bool,
    /// Plan checks using the named profile from citrus.hrs.
    #[arg(long, global = true)]
    profile: Option<String>,
    /// Without a command: what Citrus can do in this repository.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// What the current changes need, what is proven, what is running.
    Status {
        #[arg(long)]
        base: Option<String>,
    },
    /// The checks the current changes need, with reuse decisions.
    Plan {
        #[arg(long)]
        base: Option<String>,
        /// Plan exactly these changed paths (one per line; `-` for stdin)
        /// instead of the changes since the base.
        #[arg(long, value_name = "FILE")]
        paths_file: Option<String>,
    },
    /// Run the needed checks (or the named targets), reusing proven results.
    Run {
        targets: Vec<String>,
        #[arg(long)]
        base: Option<String>,
        /// Run on this machine.
        #[arg(long, conflicts_with = "remote")]
        local: bool,
        /// Run the planned set with the configured remote runner.
        #[arg(long)]
        remote: bool,
        /// Idempotency key: the same key returns the existing run.
        #[arg(long)]
        key: Option<String>,
        /// Return immediately; follow with `citrus wait <run>`.
        #[arg(long)]
        detach: bool,
        /// Run even if a proven result exists.
        #[arg(long)]
        force: bool,
        /// Checks run at once on this machine (default: CITRUS_JOBS, else half its CPUs).
        #[arg(long)]
        jobs: Option<usize>,
        /// Plan for exactly the changed paths in this file (one per line).
        #[arg(long)]
        paths_file: Option<std::path::PathBuf>,
        /// Place in the pool queue: owner-build, release, integrate or
        /// agent-check (default; CITRUS_RUN_PRIORITY overrides).
        #[arg(long)]
        priority: Option<String>,
    },
    /// Wait for a run (id, unique prefix or `last`) and print its result.
    Wait { run: String },
    #[command(name = AWAIT_STATE, hide = true)]
    AwaitState { kind: WaitKind, id: String },
    /// Current state of a run.
    Show { run: String },
    /// First error of a failed run; `--target` for one target, `--full` for everything.
    Log {
        run: String,
        #[arg(long)]
        target: Option<String>,
        #[arg(long)]
        full: bool,
    },
    /// Why a target is needed or why its last result cannot be reused.
    Why {
        target: String,
        #[arg(long)]
        base: Option<String>,
    },
    /// Stop a run and everything it started.
    Cancel { run: String },
    /// Merge the base branch, keep checks the incoming changes do not touch,
    /// run what is needed again, and optionally push.
    Integrate {
        /// Base to merge (default: plan.base, e.g. origin/main).
        #[arg(long)]
        base: Option<String>,
        /// Land the result through the merge queue (`citrus queue add --wait`).
        #[arg(long)]
        push: bool,
        /// Only merge and carry results; do not run checks.
        #[arg(long)]
        no_run: bool,
        /// With --push: release this unit after landing (`unit[:minor|major]`).
        #[arg(long = "release", value_name = "UNIT")]
        release: Vec<String>,
    },
    /// The merge queue: committed branches land on the base in checked batches.
    Queue {
        #[command(subcommand)]
        action: Option<QueueAction>,
    },
    /// Every worktree as a task: branch, unmerged commits, runs, notes.
    Tasks {
        /// Include idle and merged worktrees.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        base: Option<String>,
    },
    /// Say what this worktree's task is doing and what blocks it (shown in status and tasks).
    Task {
        /// What it is doing, in a line.
        #[arg(value_name = "TITLE")]
        title: Vec<String>,
        /// What it may change: products, files, systems.
        #[arg(long)]
        scope: Option<String>,
        /// The action it cannot take yet (with --needs).
        #[arg(long)]
        blocked: Option<String>,
        /// The decision or data that action needs, and from whom.
        #[arg(long)]
        needs: Option<String>,
        /// Where the proof lives: logs, runs, links.
        #[arg(long)]
        evidence: Option<String>,
        #[arg(long)]
        clear_blocker: bool,
        /// Forget the task's description.
        #[arg(long)]
        clear: bool,
    },
    /// Tracked work from an owner-hub card to a verified release: its step and
    /// whose turn it is (docs/tasks.md).
    Work {
        #[command(subcommand)]
        action: WorkAction,
    },
    /// Admission control under weekly usage limits: what is left of each
    /// pack, the forecast at its reset, and which approved work to start,
    /// resume or pause (docs/budget.md).
    Budget {
        #[command(subcommand)]
        action: Option<BudgetAction>,
        /// The configuration (default CITRUS_BUDGET, ~/.config/citrus/budget.json).
        #[arg(long, global = true)]
        config: Option<std::path::PathBuf>,
    },
    /// Tracked work as stored: step, whose turn, who holds it. Deferred and
    /// waiting work is left out (`--deferred`, `--waiting`, `--all`).
    Works {
        /// Closed, deferred and waiting ones too.
        #[arg(long)]
        all: bool,
        /// Only work put off on purpose (`citrus work defer`): why, until when.
        #[arg(long, conflicts_with_all = ["all", "stuck", "waiting"])]
        deferred: bool,
        /// Only work waiting for other tasks (`citrus work wait`): for which.
        #[arg(long, conflicts_with_all = ["all", "stuck"])]
        waiting: bool,
        /// Only those whose turn this is (owner, lead, lead2, agent, citrus).
        #[arg(long)]
        turn: Option<String>,
        /// Only work nobody moves (it is brought up to date first): a silent
        /// claim, a failed queue entry or release, merged and not released,
        /// released and not verified, no movement.
        #[arg(long)]
        stuck: bool,
        /// --stuck: exit 1 when something is stuck.
        #[arg(long, requires = "stuck")]
        exit_code: bool,
        /// --stuck: merged and not released this long.
        #[arg(long, default_value = "15m", value_name = "DURATION")]
        unreleased_after: String,
        /// --stuck: released and not verified this long.
        #[arg(long, default_value = "2h", value_name = "DURATION")]
        unverified_after: String,
        /// --stuck: open without an event, commit or run this long.
        #[arg(long, default_value = "24h", value_name = "DURATION")]
        idle_after: String,
    },
    /// Record a decision between tasks: who does what, when it is reopened.
    Agree {
        /// A short lowercase slug naming it.
        key: String,
        #[arg(long)]
        terms: String,
        /// What makes it open again.
        #[arg(long)]
        reopen: String,
        /// Where the decision was made.
        #[arg(long)]
        evidence: String,
        /// The revision read before changing it (0 for a new one).
        #[arg(long, default_value_t = 0)]
        revision: i64,
    },
    /// Release versions held by committed sources: reserve one, check or list them.
    Version {
        #[command(subcommand)]
        action: VersionAction,
    },
    /// Declared checks with their inputs and last result.
    Targets {
        /// Also the current input fingerprint of each check that may be reused.
        #[arg(long)]
        fingerprints: bool,
    },
    /// Artifacts and their input keys (at HEAD, or `--at` another revision).
    Artifacts {
        #[arg(long)]
        at: Option<String>,
        /// Build and publish this artifact for HEAD (reused when one was
        /// built from the same inputs) and print its reference.
        #[arg(long)]
        build: Option<String>,
    },
    /// What an environment runs versus what HEAD would run (read-only).
    Diff { environment: String },
    /// Make an environment run what HEAD builds (build by input key, roll by digest, verify).
    Apply {
        environment: String,
        /// Allow changing a protected environment.
        #[arg(long)]
        approve: bool,
        /// Apply only if the plan still has this hash (from citrus diff).
        #[arg(long)]
        plan: Option<String>,
        /// Apply even if checks are not proven for this commit (recorded).
        #[arg(long)]
        unchecked: bool,
        /// Ship this source although it is the main checkout, or does not contain
        /// what is released: say why (recorded).
        #[arg(long, value_name = "WHY", value_parser = clap::builder::NonEmptyStringValueParser::new(), conflicts_with = "prepare")]
        allow_source: Option<String>,
        #[arg(long)]
        detach: bool,
        /// Change nothing: prove the checks the shipped change needs and build
        /// every artifact for HEAD, so an apply or release of this commit only
        /// reuses them, rolls and verifies. One prepare at a time per machine.
        #[arg(long, conflicts_with_all = ["approve", "plan", "unchecked", "detach"])]
        prepare: bool,
    },
    /// Releases: declared units, running them with gates and recorded steps.
    Release {
        #[command(subcommand)]
        action: Option<ReleaseAction>,
    },
    /// Check the project configuration: syntax, names, fields, globs, portability.
    Check,
    /// Run the configuration's `#[test]` functions (plans of example changes).
    Test { filter: Option<String> },
    /// Lay out the configuration files: indentation by brackets, no trailing spaces.
    Fmt {
        /// Change nothing; exit 1 and name the files that need formatting.
        #[arg(long)]
        check: bool,
    },
    /// Compare what the compiler read (Cargo dep-info) with the inputs Citrus
    /// inferred for checks it understood as Cargo; run it after a build.
    Deps {
        /// Cargo's target directory (default: CARGO_TARGET_DIR, else target).
        #[arg(long)]
        target_dir: Option<std::path::PathBuf>,
    },
    /// Generate citrus.hrs beside the legacy configuration or compare both formats.
    Migrate {
        /// Check existing configurations without writing files.
        #[arg(long)]
        check: bool,
        /// File listing changed paths for the plan comparison.
        #[arg(long, requires = "check")]
        paths_file: Option<std::path::PathBuf>,
        /// JSON records of separately verified legacy and hrust body digests.
        #[arg(long, requires = "check")]
        body_evidence: Option<std::path::PathBuf>,
    },
    /// Run a task declared in the Citrus configuration (no name: list the tasks).
    Do { task: Option<String> },
    /// Check that this repository is set up so Citrus can be trusted.
    Doctor,
    /// Free disk space and the Cargo target of every worktree; clean build caches.
    Disk {
        /// Drop incremental data idle for hours and artifacts idle for days, in every worktree.
        #[arg(long)]
        trim: bool,
        /// Also remove the whole target of other worktrees idle for this many days.
        #[arg(long, value_name = "DAYS")]
        remove_idle: Option<u64>,
    },
    /// The proofs of passed checks: archive the old ones, put an archive back.
    Evidence {
        #[command(subcommand)]
        action: EvidenceAction,
    },
    /// How Citrus has been used: runs, reuse, time saved.
    Stats {
        #[arg(long, default_value_t = 7)]
        days: u64,
    },
    /// Join the pool: take checks from its queue until stopped
    /// (CITRUS_POOL or ~/.config/citrus/pool; docs/design/runners.md).
    Agent {
        /// CPUs this machine gives the pool (default: all but one).
        #[arg(long)]
        share: Option<usize>,
        /// Checks taken at once (default: a quarter of the share).
        #[arg(long)]
        slots: Option<usize>,
        /// Extra labels checks may require (`#[meta(requires = [...])]`).
        #[arg(long, value_delimiter = ',')]
        labels: Vec<String>,
        /// Name in the pool (default: the host name).
        #[arg(long)]
        name: Option<String>,
        /// Run checks of runs with an image natively (this machine has their tools).
        #[arg(long)]
        native: bool,
        /// Leave the pool after this many idle seconds.
        #[arg(long, value_name = "SECONDS")]
        idle_exit: Option<u64>,
        /// Pause new checks while another process holds this lock file
        /// (repeatable), e.g. a release build that owns the machine.
        #[arg(long, value_name = "FILE")]
        pause_while_locked: Vec<std::path::PathBuf>,
        /// After this many seconds in the pool, wait for the lock and run one batch.
        #[arg(long, default_value_t = 900, value_name = "SECONDS", value_parser = clap::value_parser!(u32))]
        lock_wait_seconds: u32,
        /// Skip check names (SQL LIKE patterns) while taking a turn with the build lock.
        #[arg(long, value_delimiter = ',', requires = "pause_while_locked")]
        lock_handoff_decline: Vec<String>,
        /// Minimum idle logical CPUs (CPU count minus 1-minute load) while locked (default: 4).
        #[arg(long, value_name = "CPUS", value_parser = clap::value_parser!(u32).range(2..), requires = "locked_min_free_gib")]
        locked_min_idle_cpus: Option<u32>,
        /// Allow one native check at nice +10 while locked if this much memory is available (GiB).
        #[arg(long, value_name = "GIB", value_parser = clap::value_parser!(u64).range(1..), requires = "pause_while_locked")]
        locked_min_free_gib: Option<u64>,
        /// Keep the share fixed instead of adapting to the machine's other load
        #[arg(long)]
        fixed: bool,
        /// The least CPUs the pool keeps when production needs the machine (default: a quarter of the share)
        #[arg(long, value_name = "CPUS")]
        min_cpus: Option<f64>,
        /// Share of the machine the pool and everything else may use together
        #[arg(long, value_name = "FRACTION", default_value_t = 0.8)]
        target_util: f64,
        /// Disk the slots' host Cargo target directories may use together (GiB)
        #[arg(long, value_name = "GIB", default_value_t = 200)]
        cache_gib: u64,
        /// Post-run budget for a repository's shared Docker Cargo targets (GiB)
        #[arg(long, value_name = "GIB", default_value_t = 12, value_parser = clap::value_parser!(u64).range(1..))]
        cargo_target_gib: u64,
        /// Host free space below which to evict idle legacy Docker Desktop Cargo volumes (GiB, 0 disables)
        #[arg(long, value_name = "GIB", default_value_t = 32)]
        cargo_target_min_free_gib: u64,
        /// Write bandwidth the pool's checks may use on the cache disk (MiB/s);
        /// the agent halves it while the disk syncs slowly. 0 = no limit
        #[arg(long, value_name = "MIB", default_value_t = 200.0)]
        io_mib: f64,
        /// Never take checks whose name matches this SQL `like` pattern (repeatable, or
        /// comma-separated): a machine whose disk must stay quiet
        #[arg(long, value_name = "PATTERN", value_delimiter = ',')]
        decline: Vec<String>,
    },
    /// The pool: its agents, their load, and the checks queued and running.
    Pool {
        #[command(subcommand)]
        action: Option<PoolAction>,
    },
    /// Simulators and emulators of the device pool, leased with their lane.
    Device {
        #[command(subcommand)]
        action: DeviceAction,
    },
    /// Safari on the Mac as a shared resource: a window per lease, at most three at once.
    Browser {
        #[command(subcommand)]
        action: BrowserAction,
    },
    /// Task worktrees: create one, list them, remove finished ones.
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
    /// Build batches: one expensive build (a simulator build, a device gate) for
    /// every branch that waits for one of the same kind (`ci::batch` in citrus.hrs).
    Batch {
        #[command(subcommand)]
        action: BatchAction,
    },
    /// Lanes: queues for a machine's scarce resources (Xcode on the Mac), by priority.
    Lane {
        #[command(subcommand)]
        action: LaneAction,
    },
    /// Keep this machine quiet for MINUTES: a measurement (calls, performance).
    ///
    /// The pool agent takes no checks and no lane starts a command; running work
    /// finishes first. Then COMMAND runs, or the window stays open for commands
    /// you start. It closes by itself at its time. Without MINUTES: what is open.
    Quiet {
        /// 1 to 60, counted from the moment the machine is quiet.
        minutes: Option<u64>,
        /// What the waiting commands see.
        #[arg(long)]
        label: Option<String>,
        /// Give up (exit 75) when running work does not finish in this many minutes.
        #[arg(long, default_value_t = quiet::DRAIN_MINUTES)]
        drain: u64,
        /// Close the open window now.
        #[arg(long, conflicts_with_all = ["minutes", "command"])]
        end: bool,
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Swift modules compiled with swiftc directly, cached by input hash (the iOS builder's first stage).
    Swift {
        #[command(subcommand)]
        action: SwiftAction,
    },
    /// Configured native compile actions for an iOS build.
    Ios {
        #[command(subcommand)]
        action: IosAction,
    },
    /// Run build commands with a leased host cache shared across worktrees.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// The Citrus build this repository runs (`#![pin(…)]`)
    #[command(name = "self")]
    Myself {
        #[command(subcommand)]
        action: SelfAction,
    },
    /// Moves a test stack's ports in FILE to a free block (for `#![prepare]`)
    Ports {
        file: std::path::PathBuf,
        /// Port variables: NAME gets block + its position; NAME+ is added when missing
        #[arg(required = true)]
        names: Vec<String>,
        /// A variable whose value mentions a port follows it: KEY=NAME
        #[arg(long = "url")]
        urls: Vec<String>,
    },
    /// Runs COMMAND beside a throwaway PostgreSQL: initdb in a temporary
    /// directory, a free port on 127.0.0.1, removed when COMMAND exits
    /// (COMMAND gets PGHOST, PGPORT, PGUSER, PGDATABASE, CITRUS_POSTGRES_URL)
    Postgres {
        /// Server major version (default: the newest installed)
        #[arg(long)]
        version: Option<u32>,
        /// The superuser COMMAND connects as
        #[arg(long, default_value = "postgres")]
        user: String,
        /// Databases to create; the first is PGDATABASE and the URL's
        #[arg(long = "database")]
        databases: Vec<String>,
        /// initdb locale (C sorts the same on macOS and Linux)
        #[arg(long, default_value = "C")]
        locale: String,
        /// A server setting: NAME=VALUE
        #[arg(long = "set")]
        settings: Vec<String>,
        #[arg(required = true, last = true)]
        command: Vec<String>,
    },
    #[command(hide = true)]
    Worker { run: String },
    /// Runs one check's steps (a JSON file) for a parallel worker.
    #[command(hide = true)]
    ExecSteps { file: std::path::PathBuf },
    #[command(hide = true)]
    ReleaseWorker { release: String },
    #[command(hide = true)]
    ApplyWorker { release: String },
    /// Runs one step of an apply (a roll beside the others).
    #[command(hide = true)]
    ApplyStep { release: String, step: String },
    #[command(hide = true)]
    RefreshResources,
}

#[derive(Subcommand, Debug)]
enum VersionAction {
    /// Hold the first free version at or after START for this commit and print it.
    Reserve {
        start: String,
        /// What it is for: the images or packages published under it.
        #[arg(long, required = true)]
        scope: Vec<String>,
    },
    /// Fail when VERSION belongs to another worktree or commit.
    Check {
        version: String,
        /// Only reservations for these names (default: what this commit holds).
        #[arg(long)]
        scope: Vec<String>,
    },
    /// Print the commit VERSION was reserved for.
    Source { version: String },
    /// Reserved versions, newest last.
    List {
        /// Only those reserved in the last N days.
        #[arg(long)]
        days: Option<f64>,
    },
}

#[derive(Subcommand, Debug)]
enum ReleaseAction {
    /// Release units and their last release (also `citrus release`).
    List,
    /// Release a unit from the current commit.
    Start {
        unit: String,
        /// Allow steps that change production.
        #[arg(long)]
        approve: bool,
        /// Release even if checks are not proven for this commit (recorded).
        #[arg(long)]
        unchecked: bool,
        /// Ship this source although it is the main checkout, or does not contain
        /// what is released: say why (recorded).
        #[arg(long, value_name = "WHY", value_parser = clap::builder::NonEmptyStringValueParser::new())]
        allow_source: Option<String>,
        #[arg(long)]
        detach: bool,
        /// Show the gates and exact commands without running anything.
        #[arg(long)]
        dry_run: bool,
        /// Release this version instead of reserving one (the unit's `version`
        /// step is skipped), e.g. for a project that names versions by hand.
        #[arg(long = "version", value_name = "VERSION")]
        version: Option<String>,
        /// What the reserved version raises: a fix (patch), a visible
        /// feature (minor) or a breaking change (major).
        #[arg(long, value_enum, default_value_t, conflicts_with = "version")]
        bump: release::Level,
    },
    /// Wait for a release (id, prefix or `last`) and print its result.
    Wait {
        release: String,
    },
    Show {
        release: String,
    },
    /// First error of the failed step; `--step` for one step, `--full` for everything.
    Log {
        release: String,
        #[arg(long)]
        step: Option<String>,
        #[arg(long)]
        full: bool,
    },
    /// Continue a failed or unknown release (an unknown step runs its recovery first).
    Resume {
        release: String,
        #[arg(long)]
        approve: bool,
    },
    /// Give up an unfinished release after checking the environment by hand.
    Abandon {
        release: String,
        #[arg(long)]
        reason: String,
    },
    /// Roll a unit back to the release before its last passed one.
    Rollback {
        unit: String,
        #[arg(long)]
        approve: bool,
    },
    /// Build and publish the images a release of HEAD would roll, by input key, and nothing else
    /// (the queue runs it beside a batch's checks; the release then reuses them).
    #[command(hide = true)]
    Prebuild {
        #[arg(required = true)]
        units: Vec<String>,
    },
    /// Past releases of a unit.
    History {
        unit: String,
        #[arg(long, default_value_t = 10)]
        limit: i64,
    },
}

#[derive(Subcommand, Debug)]
enum CacheAction {
    /// Reuse a deterministic check or a freshly generated directory by its complete inputs.
    Step(cas::Step),
    /// Usage and repeated cache namespaces on the local machine.
    Status,
    /// Build in a bounded, reusable macOS pool checkout.
    IosRun {
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(1..=2))]
        slots: u8,
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// Set cache paths for the given tool and run a command.
    Run {
        #[arg(value_enum)]
        kind: worktree_cache::Kind,
        /// File whose contents affect the cache key (repeat for multiple files).
        #[arg(long = "input")]
        inputs: Vec<std::path::PathBuf>,
        #[arg(long, default_value_t = 12)]
        limit_gib: u64,
        #[arg(last = true, required = true)]
        command: Vec<std::ffi::OsString>,
    },
    /// Share a clean tracked directory between Mac worktrees with APFS copy-on-write.
    Share { directory: std::path::PathBuf },
    /// Evict old entries until the cache fits the limit.
    Gc {
        #[arg(long, default_value_t = 12)]
        limit_gib: u64,
        /// On macOS, archive and retire idle orphaned iOS output bases under this free-space floor.
        #[arg(long, default_value_t = 0)]
        min_free_gib: u64,
    },
}

#[derive(Subcommand, Debug)]
enum SwiftAction {
    /// Build the modules of GRAPH (JSON: toolchain and modules) and their dependencies:
    /// an emit-module step and an objects step per module, each reused from the store
    /// when its inputs, flags and dependencies' interfaces are unchanged.
    Build {
        graph: std::path::PathBuf,
        /// Modules to build (name or label); every module of the graph when none.
        targets: Vec<String>,
        /// The directory the graph's paths are relative to.
        #[arg(long, default_value = ".")]
        root: std::path::PathBuf,
        /// Where each module's `module/` and `objects/` go.
        #[arg(long, default_value = "citrus-out/swift")]
        out: std::path::PathBuf,
        /// The store (default $CITRUS_SWIFT_CACHE or ~/.cache/citrus/swift).
        #[arg(long)]
        cache: Option<std::path::PathBuf>,
        /// Compiler processes at once (default: CPUs - 2).
        #[arg(long)]
        jobs: Option<usize>,
        /// Show what would be built or reused without compiling.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand, Debug)]
enum IosAction {
    /// Execute compiler actions in a staged execroot and cache their outputs.
    Compile {
        plan: std::path::PathBuf,
        #[arg(long)]
        root: std::path::PathBuf,
        #[arg(long)]
        cache: Option<std::path::PathBuf>,
        /// Size of an explicit artifact cache in GiB.
        #[arg(long, requires = "cache", value_parser = clap::value_parser!(u64).range(1..=1024))]
        cache_limit_gib: Option<u64>,
        #[arg(long)]
        jobs: Option<usize>,
    },
}

#[derive(clap::Args, Debug, Clone)]
struct DeviceLease {
    /// iphone, iphone-max, ipad, android, android-31/33/34/35 (`citrus device list`).
    #[arg(long, default_value = "iphone")]
    kind: String,
    /// Devices at once (calls between two devices): their ids in $CITRUS_DEVICE_IDS.
    #[arg(long, default_value_t = 1)]
    count: usize,
    /// Start from this saved state instead of an erased device.
    #[arg(long)]
    state: Option<String>,
    /// After a successful command (or `citrus device release` of a hold), save the device as this state.
    #[arg(long)]
    save_state: Option<String>,
    /// Neither erase nor restore: the device as the last lease left it.
    #[arg(long, conflicts_with = "state")]
    keep: bool,
    /// Lease in this lane instead of the kind's (mac-sim for simulators, android-emu for emulators).
    #[arg(long)]
    lane: Option<String>,
    /// release, merge-queue, owner-build, integrate or agent-check (the default).
    #[arg(long, default_value = "agent-check")]
    priority: String,
    /// What the lane queue shows.
    #[arg(long)]
    label: Option<String>,
}

#[derive(Subcommand, Debug)]
enum BrowserAction {
    /// Wait for the browser's lane, open one Safari window (or a tab of the
    /// signed-in Chrome) and hold it (run it in the background); prints
    /// `ready browser window <id>`; ends at --minutes, `citrus browser release`,
    /// or when the agent session is gone. A page that asks "leave?" (an unsaved
    /// form) stays open.
    Hold {
        /// safari, or chrome: the one signed in to Google and Yandex.
        #[arg(long, default_value = "safari")]
        app: String,
        /// Page to open (default about:blank).
        #[arg(long)]
        url: Option<String>,
        #[arg(long, default_value_t = browser::DEFAULT_MINUTES)]
        minutes: u64,
        /// What the lane queue and the journal show.
        #[arg(long)]
        label: Option<String>,
        /// release, merge-queue, owner-build, integrate or agent-check (the default).
        #[arg(long, default_value = "agent-check")]
        priority: String,
    },
    /// Close windows: the ones this session holds, the named ones, or --all.
    Release {
        windows: Vec<browser::Id>,
        #[arg(long)]
        all: bool,
        /// Close even with an unsaved form: what is typed there is lost.
        #[arg(long, conflicts_with = "all")]
        discard: bool,
    },
    /// Give this session's windows (or the named ones) N more minutes from now.
    Extend {
        windows: Vec<browser::Id>,
        #[arg(long, default_value_t = browser::DEFAULT_MINUTES)]
        minutes: u64,
    },
    /// Every open window and whose it is, their memory, leases and the journal.
    /// Closes what ended leases left behind; other windows are only shown.
    Status {
        /// Journal of the last N days.
        #[arg(long, default_value_t = 1.0)]
        days: f64,
    },
    /// The lane's command behind `hold`.
    #[command(hide = true)]
    Session {
        #[arg(long, default_value = "safari")]
        app: String,
        #[arg(long)]
        minutes: u64,
        #[arg(long)]
        owner: i64,
        #[arg(long)]
        url: String,
        #[arg(long)]
        label: String,
    },
}

fn browser_command(action: &BrowserAction, json: bool) -> Result<i32> {
    match action {
        BrowserAction::Hold {
            app,
            url,
            minutes,
            label,
            priority,
        } => browser::hold(
            browser::App::parse(app)?,
            label.as_deref(),
            *minutes,
            url.as_deref(),
            lanes::priority_value(priority)?,
        ),
        BrowserAction::Release {
            windows,
            all,
            discard,
        } => browser::release(windows, *all, *discard),
        BrowserAction::Extend { windows, minutes } => browser::extend(windows, *minutes),
        BrowserAction::Status { days } => {
            let status = browser::status(days * 86400.0);
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                let leases = status["leases"].as_array().cloned().unwrap_or_default();
                println!(
                    "browser · {} held, {} of them past their end · {} outside leases (more than {} is too many) · Safari {} MiB, Chrome {} MiB · {} headless · {} ended, {:.0} min held in total",
                    leases.len(),
                    status["kept"],
                    status["outside"],
                    browser::OUTSIDE_LIMIT,
                    status["memory"]["safari_mib"],
                    status["memory"]["chrome_mib"],
                    status["hidden"].as_array().map_or(0, Vec::len),
                    status["ended"],
                    status["held_seconds"].as_f64().unwrap_or(0.0) / 60.0
                );
                for lease in leases {
                    println!(
                        "  window {} · {} · owner {} · {:.0} min{}",
                        lease["window"],
                        lease["label"].as_str().unwrap_or(""),
                        lease["owner"],
                        (manifest::now() as f64 - lease["since"].as_f64().unwrap_or(0.0)) / 60.0,
                        lease["kept"]
                            .as_str()
                            .map(|why| format!(" · still open: {why}"))
                            .unwrap_or_default()
                    );
                }
                for app in ["safari", "chrome"] {
                    for open in status[app]["windows"].as_array().into_iter().flatten() {
                        if open["state"] != "leased" {
                            println!(
                                "  {app} {} · {} · {} {}",
                                open["id"],
                                open["place"].as_str().unwrap_or(""),
                                open["state"].as_str().unwrap_or(""),
                                open["label"].as_str().unwrap_or("")
                            );
                        }
                    }
                }
            }
            Ok(0)
        }
        BrowserAction::Session {
            app,
            minutes,
            owner,
            url,
            label,
        } => browser::session(browser::App::parse(app)?, *minutes, *owner, url, label),
    }
}

#[derive(Subcommand, Debug)]
enum DeviceAction {
    /// Lease devices, run the command with $CITRUS_DEVICE_UDID / $ANDROID_SERIAL, give them back.
    Run {
        #[command(flatten)]
        lease: DeviceLease,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Lease devices and keep them booted for several steps (run it in the background);
    /// prints `ready <kind> <device> <id>`; ends at --minutes or `citrus device release`.
    Hold {
        #[command(flatten)]
        lease: DeviceLease,
        #[arg(long, default_value_t = 15)]
        minutes: u64,
    },
    /// End holds of these pool devices (a hold with --save-state saves first).
    Release {
        #[arg(required = true)]
        devices: Vec<String>,
    },
    /// The pool, who holds what, saved states and devices outside the pool.
    List {
        /// Also measure each device's size (slower).
        #[arg(long)]
        sizes: bool,
    },
    /// Create the pool's missing devices (only KIND with --kind).
    Setup {
        #[arg(long)]
        kind: Option<String>,
    },
    /// Remove simulators and AVDs outside the pool (dry run without --apply).
    Migrate {
        #[arg(long)]
        apply: bool,
        /// Also shut down and remove booted ones.
        #[arg(long)]
        force: bool,
        /// Names to keep.
        #[arg(long)]
        keep: Vec<String>,
    },
    /// Shut down booted pool devices nobody leases; drop states over the cap (LRU),
    /// except those in ~/.config/citrus/protected-paths (no list: none are dropped).
    Gc,
    /// Exit 0 when ID (udid, serial, device name or `booted`) is leased now by this session (the xcrun shim asks).
    #[command(hide = true)]
    Leased { id: String },
}

#[derive(Subcommand, Debug)]
enum WorktreeAction {
    /// Create (or return) the worktree of TASK: <repo>-wt/<task> next to this repository.
    New {
        task: String,
        /// Branch name (default: claude-<task> in Claude Code, else codex-<task>).
        #[arg(long)]
        branch: Option<String>,
        /// Start point (default: origin's default branch).
        #[arg(long)]
        base: Option<String>,
        /// Sparse profile the project's .citrus/worktree-setup understands (garvis: minimal, rust, web, full).
        #[arg(long)]
        sparse: Option<String>,
    },
    /// Agent worktrees with their state: active, open, finished (gc removes) or unsaved.
    List {
        #[arg(long)]
        sizes: bool,
    },
    /// Remove finished worktrees (merged or PR closed, everything saved, idle 2 h).
    Gc {
        #[arg(long)]
        dry: bool,
    },
}

#[derive(Subcommand, Debug)]
enum BatchAction {
    /// Ask for KIND for this worktree's commit and wait: neighbours' branches are
    /// merged on the kind's base and built once; a red batch is split.
    Run {
        kind: String,
        /// Build this commit by itself (a release build): never merged with others.
        #[arg(long)]
        alone: bool,
        /// Queue and return; `citrus wait <request>` waits.
        #[arg(long)]
        detach: bool,
    },
    /// Wait for a request (the same as `citrus wait <request>`).
    Wait { request: String },
    /// Kinds declared here, what waits, what builds, recent results.
    Status,
    /// The builder a batch runs in its lane (internal).
    #[command(hide = true)]
    Exec {
        spool: std::path::PathBuf,
        repo: std::path::PathBuf,
        kind: String,
    },
}

#[derive(Subcommand, Debug)]
enum LaneAction {
    /// Wait for a place in LANE, run the command, free the place.
    /// One argument with spaces is a shell command line.
    Run {
        lane: String,
        /// release, merge-queue, owner-build, integrate or agent-check (the default).
        #[arg(long, default_value = "agent-check")]
        priority: String,
        /// What the queue shows for this command.
        #[arg(long)]
        label: Option<String>,
        /// No messages while waiting.
        #[arg(long)]
        quiet: bool,
        /// Keep this command on the current host even if a pool agent can run it.
        #[arg(long)]
        local: bool,
        /// A measurement (Mac lanes): while it runs the pool agent on this
        /// Mac starts no new checks, running ones finish; at most 30 min.
        /// Use it instead of `pool drain` / `pool resume` by hand.
        #[arg(long)]
        perf: bool,
        /// Hold the Mac lease and pause new pool checks until the command exits.
        #[arg(long, conflicts_with = "perf")]
        exclusive: bool,
        /// Start only with this many GiB free on the volumes of the working
        /// directory and home. Until then it waits and lets others pass.
        #[arg(long, value_name = "GIB", value_parser = clap::value_parser!(u64).range(1..=1_000_000))]
        disk_free: Option<u64>,
        /// Stop the running command (exit 137) once less than this many GiB
        /// stay free for about 10 seconds. At most --disk-free; alone it is
        /// the floor for the start too.
        #[arg(long, value_name = "GIB", value_parser = clap::value_parser!(u64).range(1..=1_000_000))]
        disk_stop: Option<u64>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Keep LANES for one task at a set time.
    ///
    /// Others wait while the booking is open, and do not start before it what
    /// usually runs longer than the time left; releases pass. The task's own
    /// commands run from --dir or with CITRUS_BOOKING=<id>. Unused for ten
    /// minutes, a booking lapses.
    Book {
        #[arg(required = true)]
        lanes: Vec<String>,
        /// HH:MM (the next one) or +MINUTES; now by default.
        #[arg(long)]
        at: Option<String>,
        /// Start when this booking is over, whenever that is.
        #[arg(long)]
        after: Option<String>,
        /// 1 to 120.
        #[arg(long)]
        minutes: u32,
        /// What the others see while they wait.
        #[arg(long)]
        label: String,
        /// The task's directory.
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// Its commands start only with this many GiB free (`lane run
        /// --disk-free`), unless they name their own limits.
        #[arg(long, value_name = "GIB", value_parser = clap::value_parser!(u64).range(1..=1_000_000))]
        disk_free: Option<u64>,
        /// Its commands stop under this many GiB free (`lane run --disk-stop`).
        #[arg(long, value_name = "GIB", value_parser = clap::value_parser!(u64).range(1..=1_000_000))]
        disk_stop: Option<u64>,
    },
    /// Move a booking and every later one by MINUTES (may be negative).
    Shift {
        id: String,
        #[arg(allow_negative_numbers = true)]
        minutes: i32,
    },
    /// End a booking: the task is done or will not come.
    Unbook { id: String },
    /// Who holds and waits for each lane, and wait/run times.
    Status {
        /// Times over the last N days.
        #[arg(long, default_value_t = 1.0)]
        days: f64,
    },
    /// Copy this build where the shims call it and write the xcodebuild,
    /// xcrun and citrus-lane shims into DIR (default ~/.local/bin).
    Install {
        #[arg(long)]
        bin: Option<std::path::PathBuf>,
    },
    /// Install agent-only tool shims and print the zsh activation file.
    InstallAgentShims,
    /// List heavy processes outside a Citrus lane on this machine.
    Outside,
    /// How the scheduling kernel's Mac turns (shadow mode) compare with the
    /// lanes' own over the last N hours.
    Shadow {
        #[arg(long, default_value_t = 24)]
        hours: u64,
    },
    /// What commands took of memory over the last N hours against what their
    /// class keeps for them and what their own history would.
    Weights {
        #[arg(long, default_value_t = 72)]
        hours: u64,
    },
    /// Who decides the turn between mac-sim and mac-xcode on this Mac: the
    /// scheduling kernel (`on`) or the lanes' own rule (`off`, the default).
    /// Without an argument: who does now.
    KernelTurn {
        #[arg(value_parser = ["on", "off"])]
        set: Option<String>,
    },
    /// Run the deterministic pool simulator with misbehaving agents: CASES
    /// random scenarios from SEED; prints metrics and any broken invariant.
    Simulate {
        #[arg(long, default_value_t = 1)]
        seed: u64,
        #[arg(long, default_value_t = 1)]
        cases: u64,
        #[arg(long, default_value_t = 6)]
        agents: usize,
    },
    /// Claude Code PreToolUse hook: refuse heavy Mac commands outside the lane.
    #[command(hide = true)]
    Hook,
}

#[derive(Subcommand, Debug)]
enum QueueAction {
    /// Queue a committed worktree or an open GitHub PR to land on its base.
    Add {
        /// PR number on the GitHub origin; land through GitHub's PR merge API. It
        /// moves `--task`, else the open tasks linked to the issues its body closes.
        /// Several (`--pr 12 14 15`) are queued together, all or none.
        #[arg(long, num_args = 1.., conflicts_with_all = ["base"])]
        pr: Vec<u64>,
        /// Release this unit after landing (`unit[:minor|major]`), repeatable.
        #[arg(long = "release", value_name = "UNIT")]
        release: Vec<String>,
        #[arg(long)]
        base: Option<String>,
        /// Wait until it lands or fails (`--wait-release`: and its releases end).
        #[arg(long)]
        wait: bool,
        #[arg(long)]
        wait_release: bool,
        /// Queue a failed, conflicting or cancelled commit again.
        #[arg(long)]
        retry: bool,
        /// Check this urgent entry alone in the next batch; let the active batch finish.
        #[arg(long)]
        solo: bool,
        /// The tracked work this lands (`citrus work new`): it follows the entry
        /// (and a later entry of this worktree).
        #[arg(long)]
        task: Option<String>,
    },
    /// What waits, what is checked, what landed (also `citrus queue`).
    List {
        /// Entries of the last week, not just the last day.
        #[arg(long)]
        all: bool,
    },
    /// Wait for an entry (default: this worktree's latest) to land or fail.
    Wait {
        entry: Option<String>,
        #[arg(long)]
        release: bool,
    },
    /// Take a waiting entry (default: this worktree's) out of the queue, or one that a
    /// stopped processor left checking.
    Cancel { entry: Option<String> },
    /// Start no more batches until `resume`, whoever asks; the running one ends.
    Pause {
        /// Why, for those who wait.
        #[arg(required = true)]
        reason: Vec<String>,
    },
    /// Let a paused queue go on.
    Resume,
    /// The queue processor (started by `queue add`).
    #[command(hide = true)]
    Work,
}

#[derive(Subcommand, Debug)]
enum EvidenceAction {
    /// Move old proofs of every repository to compressed files now (the agent does it daily
    /// where `~/.config/citrus/evidence-days` says so). The newest of each check stays.
    Archive {
        /// Keep this many days instead of the setting's.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3650))]
        days: Option<u64>,
    },
    /// Put an archive's proofs back; those already there stay as they are.
    Restore {
        file: std::path::PathBuf,
        /// The repository's schema in the state database (default: from the file's name).
        #[arg(long, value_name = "SCHEMA")]
        into: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum WorkAction {
    /// Track a task: what it is, its owner-hub card, whose turn it is.
    New {
        #[arg(value_name = "TITLE", required = true)]
        title: Vec<String>,
        /// Its id (`t-` is added); default `t-<utc>-<random>`.
        #[arg(long)]
        id: Option<String>,
        /// The owner-hub card it answers (`Q-123`).
        #[arg(long)]
        card: Option<String>,
        /// The GitHub issue it is tracked by (`owner/repo#12`).
        #[arg(long)]
        issue: Option<String>,
        /// owner, lead, lead2, agent or citrus.
        #[arg(long, default_value = "lead")]
        turn: String,
        /// A release unit the change must reach (repeatable).
        #[arg(long = "unit", value_name = "UNIT")]
        units: Vec<String>,
        /// The assignment in full.
        #[arg(long)]
        about: Option<String>,
        /// Approved for the budget queue (`citrus budget`).
        #[arg(long)]
        approve: bool,
        /// owner, prod, plan or later.
        #[arg(long)]
        priority: Option<String>,
        /// What kind of work: ios-build, server, text…
        #[arg(long)]
        kind: Option<String>,
        /// Its cost in percent of a pack (default: from history of its kind).
        #[arg(long)]
        estimate: Option<f64>,
    },
    /// Queue fields of a task: approval, priority, kind, cost, pack.
    Plan {
        task: String,
        #[arg(long, conflicts_with = "unapprove")]
        approve: bool,
        #[arg(long)]
        unapprove: bool,
        /// owner, prod, plan or later.
        #[arg(long)]
        priority: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        /// Percent of a pack, or `auto` (from history).
        #[arg(long)]
        estimate: Option<String>,
        /// The pack it must run on, or `any`.
        #[arg(long)]
        pack: Option<String>,
    },
    /// Take a task: the turn is the claimant's while it reports within the lease.
    Claim {
        task: String,
        /// Who takes it: lead, lead2 or an agent's name.
        #[arg(long = "as", value_name = "WHO")]
        who: String,
        /// Silence the claim survives (`2h`, `90m`).
        #[arg(long, default_value = "2h")]
        lease: String,
    },
    /// Say how it goes; the turn returns to the lead, except that lead2's
    /// work stays lead2's (`--turn` to another).
    Report {
        task: String,
        /// What was done, what is next.
        #[arg(required = true, value_name = "TEXT")]
        note: Vec<String>,
        /// The claimant's part is done: the claim is released.
        #[arg(long)]
        done: bool,
        /// owner, lead, lead2, agent or citrus (default: lead2 when it is
        /// lead2's, else lead).
        #[arg(long)]
        turn: Option<String>,
    },
    /// Link what the task is made of: branches, queue entries, releases, units.
    Link {
        task: String,
        #[arg(long)]
        branch: Vec<String>,
        /// A queue entry (`q-…`).
        #[arg(long)]
        queue: Vec<String>,
        /// A release (`rel-…`, a unique prefix).
        #[arg(long)]
        release: Vec<String>,
        /// A release unit the change must reach.
        #[arg(long = "unit", value_name = "UNIT")]
        units: Vec<String>,
        #[arg(long)]
        card: Option<String>,
        /// The GitHub issue it is tracked by (`owner/repo#12`).
        #[arg(long)]
        issue: Option<String>,
    },
    /// Record that the released result was checked (when no verify or
    /// postcheck step of its release proved it).
    Verify {
        task: String,
        /// What was checked and how.
        #[arg(required = true, value_name = "TEXT")]
        note: Vec<String>,
        /// Record it before the task is released.
        #[arg(long)]
        force: bool,
    },
    /// Close a task: nothing more happens to it.
    Close {
        task: String,
        /// Why, in a line.
        #[arg(value_name = "TEXT")]
        note: Vec<String>,
    },
    /// A task with its links and latest events.
    Show { task: String },
    /// Put a task off on purpose: it leaves the open work (`works`, the
    /// board's open list, the budget, `works --stuck`) until `undefer` or
    /// its `--until`. Past today only for a reason outside us (`--because`):
    /// our own queue or load is no reason; for another task use `work wait`.
    Defer {
        task: String,
        /// What outside us it waits for.
        #[arg(long, value_enum, value_name = "KIND")]
        because: Option<work::Because>,
        /// Why, in a line.
        #[arg(required = true, value_name = "REASON")]
        reason: Vec<String>,
        /// It comes back by itself then: a date (2027-01-15, UTC), a time
        /// (11:00 next, 2026-12-09T11:00; local, `Z` for UTC) or a duration
        /// from now (9h, 14d).
        #[arg(long, value_name = "DATE")]
        until: Option<String>,
    },
    /// Bring a deferred task back into the open work.
    Undefer { task: String },
    /// Hold a task until other tasks are merged or closed: it leaves the
    /// open work and comes back by itself, with «можно начинать» for whoever
    /// claimed it, else the lead.
    Wait {
        task: String,
        /// The tasks it waits for (comma-separated or repeated); added to
        /// those it waits for already.
        #[arg(
            long,
            value_delimiter = ',',
            required_unless_present = "clear",
            conflicts_with = "clear"
        )]
        after: Vec<String>,
        /// It waits for nothing any more.
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Subcommand, Debug)]
enum BudgetAction {
    /// Read the packs, record them, propose work to the lead (launchd, every 15 min).
    Tick {
        /// Record and send nothing: print what would be proposed.
        #[arg(long)]
        dry_run: bool,
        /// Pause and resume agents without asking (overrides the configuration).
        #[arg(long)]
        auto: bool,
    },
    /// Accept a proposal: the task becomes the turn of `--as` on its pack.
    Accept {
        id: String,
        /// lead or lead2.
        #[arg(long = "as", value_name = "WHO", default_value = "lead")]
        who: String,
    },
    /// Change a proposal's task (cost, pack, priority, kind) and accept it, or reject it.
    Edit {
        id: String,
        #[arg(long = "as", value_name = "WHO", default_value = "lead")]
        who: String,
        #[arg(long)]
        pack: Option<String>,
        #[arg(long)]
        estimate: Option<f64>,
        #[arg(long)]
        priority: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        /// Do not do it (the task stays quiet for `reject_quiet`).
        #[arg(long)]
        reject: bool,
        /// Why, in a line.
        #[arg(value_name = "TEXT")]
        note: Vec<String>,
    },
    /// Record an agent run: its start (task, pack, pid) or its end (cost).
    Record {
        /// An id the launcher picks for the run.
        run: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        pack: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        pid: Option<i64>,
        /// The run ended now.
        #[arg(long)]
        end: bool,
        /// The agent's `--output-format json` (or stream-json) result.
        #[arg(long)]
        result: Option<std::path::PathBuf>,
        #[arg(long)]
        exit: Option<i64>,
    },
}

#[derive(Subcommand, Debug)]
enum SelfAction {
    /// Pin this repository to a Citrus commit; every `citrus` here runs it
    Pin { commit: String },
    /// The pinned commit and this build
    Version,
}

#[derive(Subcommand, Debug)]
enum PoolAction {
    /// Agent resources and queue waits (same as citrus pool).
    Status,
    /// Prometheus textfile format for node_exporter.
    Metrics,
    /// Let an agent finish its checks and take no more (it stays connected).
    Drain {
        name: String,
        /// When it is expected back: `HH:MM` or `+MINUTES`. `citrus pool` shows it, with the
        /// delay once it is over; nothing opens by itself.
        #[arg(long)]
        until: Option<String>,
        /// What the others see.
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Let a drained agent take checks again (when it runs).
    Resume { name: String },
    /// Keep matching checks back for a while: agents take none of them, or
    /// --jobs at once. Checks of a release pass. It ends by itself; `citrus
    /// pool` shows it. A borrowed machine (the MacBook) goes on taking its own.
    Hold {
        /// SQL `like` patterns of check names: 'userbot.%' '%.clippy'.
        #[arg(required = true)]
        checks: Vec<String>,
        /// 1 to 480.
        #[arg(long)]
        minutes: u32,
        /// What the others see.
        #[arg(long)]
        reason: String,
        /// How many of them may run at once.
        #[arg(long, default_value_t = 0)]
        jobs: u32,
        /// Runs that pass the hold: `like` patterns of a run id or ref, repeatable.
        #[arg(long)]
        except: Vec<String>,
    },
    /// End a hold before its time.
    Unhold { id: String },
    /// Store a Citrus build for the commit it reports, so agents and
    /// launchers take it instead of compiling that version.
    Publish {
        file: std::path::PathBuf,
        /// `linux-x86_64`, `macos-aarch64`…; default: this machine's.
        #[arg(long)]
        platform: Option<String>,
    },
    /// The Citrus builds the pool holds, newest first.
    Binaries,
    /// Write the pool's build of a commit to a file (installers).
    Fetch {
        commit: String,
        to: std::path::PathBuf,
        /// `linux-x86_64`, `macos-aarch64`…; default: this machine's.
        #[arg(long)]
        platform: Option<String>,
    },
}

fn swift_command(action: &SwiftAction, json: bool) -> Result<i32> {
    match action {
        SwiftAction::Build {
            graph,
            targets,
            root,
            out,
            cache,
            jobs,
            dry_run,
        } => {
            // The graph builder invokes the compiler via an absolute path.
            if crate::admission::managed() && !*dry_run && !lanes::mac_held() {
                let mut command = vec![std::env::current_exe()?.to_string_lossy().into_owned()];
                command.extend(std::env::args().skip(1));
                return lanes::run(&lanes::Request {
                    lane: "heavy",
                    priority: 0,
                    label: Some("swift build"),
                    command: &command,
                    quiet: json,
                    perf: false,
                    exclusive: false,
                    device: false,
                    disk: Default::default(),
                });
            }
            let jobs = jobs.unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map(|n| n.get().saturating_sub(2).max(1))
                    .unwrap_or(1)
            });
            let report = swiftbuild::build(&swiftbuild::Options {
                graph: graph.clone(),
                root: root.clone(),
                targets: targets.clone(),
                out: out.clone(),
                cache: cache.clone().unwrap_or_else(swiftbuild::default_cache),
                jobs,
                dry_run: *dry_run,
            })?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "swift": report}))?
                );
            } else {
                println!(
                    "{} modules · {} steps reused · {} built · {} failed · {:.1}s",
                    report.modules, report.hits, report.built, report.failed, report.seconds
                );
                if let Some(error) = &report.error {
                    println!("{error}");
                }
            }
            Ok(if report.error.is_some() { 1 } else { 0 })
        }
    }
}

fn lane_pool_check(command: &[String], json: bool) -> Result<Option<i32>> {
    let Some(tool) = pool::native_check_tool(command) else {
        return Ok(None);
    };
    if [
        "CITRUS_LANE",
        "CITRUS_POOL_RUN",
        "CITRUS_LOCAL_CHECK",
        "CITRUS_RELEASE_ID",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
        || std::env::var("CITRUS_RUN_PRIORITY").is_ok_and(|value| value != "0")
    {
        return Ok(None);
    }
    let Ok(mut context) = Context::open(None) else {
        return Ok(None);
    };
    if !context.uses_pool() || std::env::current_dir()? != context.repo.root {
        return Ok(None);
    }
    let check = std::env::var("CITRUS_CHECK").ok();
    let mut matching = context.manifest.targets.values().filter(|target| {
        check.as_ref().is_none_or(|name| name == &target.name)
            && target.outputs.is_empty()
            && matches!(target.steps.as_slice(), [step]
                if matches!(&step.work, model::Work::Process { argv, portable: true, .. } if argv == command))
    });
    let Some(target) = matching.next().filter(|_| matching.next().is_none()) else {
        return Ok(None);
    };
    let services = context
        .project
        .as_ref()
        .map_or(&[][..], |p| p.services.as_slice());
    let mut needs = pool::requirements(target, services);
    if needs
        .iter()
        .any(|label| matches!(label.as_str(), "docker" | "macos" | "xcode"))
    {
        return Ok(None);
    }
    needs.push(tool.to_owned());
    if !pool::has_free_native_slot(&needs) {
        return Ok(None);
    }
    let run = context.start(&Request {
        targets: vec![target.name.clone()],
        base: None,
        mode: Mode::Pool,
        key: None,
        force: true,
        jobs: 1,
        priority: None,
        paths: None,
    })?;
    eprintln!("citrus: {} submitted to the pool", run.id);
    await_state(&context, WaitKind::Run, &run.id, json).map(Some)
}

fn device_run_request(
    lease: &DeviceLease,
    command: Vec<String>,
    minutes: u64,
) -> Result<devices::RunRequest> {
    Ok(devices::RunRequest {
        kind: lease.kind.clone(),
        count: lease.count,
        state: lease.state.clone(),
        save_state: lease.save_state.clone(),
        keep: lease.keep,
        lane: lease.lane.clone(),
        priority: lanes::priority_value(&lease.priority)?,
        label: lease.label.clone(),
        command,
        minutes,
    })
}

fn device_command(action: &DeviceAction, json: bool) -> Result<i32> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    match action {
        DeviceAction::Run { lease, command } => {
            devices::run(&device_run_request(lease, command.clone(), 0)?, &raw)
        }
        DeviceAction::Hold { lease, minutes } => devices::run(
            &device_run_request(lease, Vec::new(), (*minutes).max(1))?,
            &raw,
        ),
        DeviceAction::Release { devices: names } => devices::release(names),
        DeviceAction::List { sizes } => {
            let inventory = devices::inventory(*sizes);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "devices": inventory}))?
                );
            } else {
                devices::print_inventory(&inventory);
            }
            Ok(0)
        }
        DeviceAction::Setup { kind } => devices::setup(kind.as_deref()),
        DeviceAction::Migrate { apply, force, keep } => devices::migrate(*apply, *force, keep),
        DeviceAction::Gc => {
            let freed = devices::gc(false);
            println!("freed {:.1} GiB", freed as f64 / (1u64 << 30) as f64);
            Ok(0)
        }
        DeviceAction::Leased { id } => Ok(if devices::leased(id) { 0 } else { 1 }),
    }
}

fn worktree_command(action: &WorktreeAction, json: bool) -> Result<i32> {
    match action {
        WorktreeAction::New {
            task,
            branch,
            base,
            sparse,
        } => {
            let root = std::env::current_dir()?;
            let top = std::process::Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
                .output()?;
            if !top.status.success() {
                anyhow::bail!("not in a git repository");
            }
            let common = std::path::PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
            let repo_root = common
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or(root);
            let branch = branch.clone().unwrap_or_else(|| {
                if std::env::var_os("CLAUDECODE").is_some() {
                    format!("claude-{task}")
                } else {
                    format!("codex-{task}")
                }
            });
            let made = worktrees::create(
                &repo_root,
                task,
                &branch,
                base.as_deref(),
                sparse.as_deref(),
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "path": made.path, "branch": made.branch, "reused": made.reused})
                    )?
                );
            } else {
                println!(
                    "{} {} ({})",
                    if made.reused { "reuse" } else { "created" },
                    made.path.display(),
                    made.branch
                );
            }
            Ok(0)
        }
        WorktreeAction::List { sizes } => {
            let entries = worktrees::list(*sizes)?;
            if json {
                let rows: Vec<serde_json::Value> = entries
                    .iter()
                    .map(|entry| json!({"path": entry.path, "repo": entry.repo, "branch": entry.branch, "task": entry.task, "created": entry.created, "bytes": entry.size_bytes, "state": entry.state}))
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "worktrees": rows}))?
                );
            } else {
                for entry in &entries {
                    println!(
                        "{:<9} {:>9}  {}  ({})",
                        entry.state,
                        entry
                            .size_bytes
                            .map(|bytes| format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64))
                            .unwrap_or_default(),
                        entry.path.display(),
                        entry.branch
                    );
                }
            }
            Ok(0)
        }
        WorktreeAction::Gc { dry } => {
            let report = worktrees::gc(*dry)?;
            for (path, branch, why, mb) in &report.removed {
                println!(
                    "{} {} ({branch}, {why}, {mb} MB)",
                    if *dry { "would remove" } else { "removed" },
                    path.display()
                );
            }
            println!(
                "{} removed, {} finished but holding unsaved work; free {:.1} GiB",
                report.removed.len(),
                report.held.len(),
                report.free_gib
            );
            Ok(0)
        }
    }
}

fn lane_command(action: &LaneAction, json: bool) -> Result<i32> {
    match action {
        LaneAction::Run {
            lane,
            priority,
            label,
            quiet,
            local,
            perf,
            exclusive,
            disk_free,
            disk_stop,
            command,
        } => {
            let priority = lanes::priority_value(priority)?;
            let disk =
                sched::DiskLimits::new(*disk_free, *disk_stop).map_err(anyhow::Error::msg)?;
            if lane == "heavy"
                && priority == 0
                && !local
                && !perf
                && !exclusive
                // The limits are about this machine's disk.
                && !disk.any()
                && booking::disk_limits(
                    lane,
                    &std::env::current_dir().unwrap_or_default().to_string_lossy(),
                )
                .is_none()
                && let Some(code) = lane_pool_check(command, json)?
            {
                return Ok(code);
            }
            lanes::run(&lanes::Request {
                lane,
                priority,
                label: label.as_deref(),
                command,
                quiet: *quiet,
                perf: *perf,
                exclusive: *exclusive,
                device: false,
                disk,
            })
        }
        LaneAction::Book {
            lanes: names,
            at,
            after,
            minutes,
            label,
            dir,
            disk_free,
            disk_stop,
        } => {
            let known = lanes::lanes();
            if let Some(name) = names.iter().find(|name| !known.contains(name)) {
                anyhow::bail!("no lane `{name}`; one of {}", known.join(", "));
            }
            let shown = booking::add(&booking::New {
                lanes: names,
                at: at.as_deref(),
                after: after.as_deref(),
                minutes: *minutes,
                label,
                dir: dir.as_deref(),
                disk_free: *disk_free,
                disk_stop: *disk_stop,
            })?;
            println!("{}", booking::describe(&shown, lanes::now()));
            println!(
                "run its commands with {}={}{}",
                booking::ID_ENV,
                shown.booking.id,
                if shown.booking.dir.is_empty() {
                    String::new()
                } else {
                    format!(" or from {}", shown.booking.dir)
                }
            );
            Ok(0)
        }
        LaneAction::Shift { id, minutes } => {
            println!("moved {} by {minutes} min", booking::shift(id, *minutes)?);
            Ok(0)
        }
        LaneAction::Unbook { id } => {
            booking::cancel(id)?;
            println!("booking {id} ended");
            Ok(0)
        }
        LaneAction::Status { days } => {
            let mut states = lanes::states();
            lanes::explain(&mut states);
            let bookings = booking::open()?;
            let times = lanes::times(manifest::now() as f64 - days * 86400.0);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "lanes": states, "times": times, "bookings": bookings})
                    )?
                );
                return Ok(0);
            }
            print_lanes(&states);
            for shown in &bookings {
                println!("  {}", booking::describe(shown, lanes::now()));
            }
            print_lane_times(&times);
            Ok(0)
        }
        LaneAction::Install { bin } => {
            let bin = bin.clone().unwrap_or_else(|| {
                std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
                    .join(".local/bin")
            });
            for path in lanes::install(&bin)? {
                println!("{path}");
            }
            Ok(0)
        }
        LaneAction::InstallAgentShims => {
            println!("{}", lanes::install_agent_shims()?.display());
            Ok(0)
        }
        LaneAction::Weights { hours } => {
            let summary = history_weight::summary(*hours as f64 * 3600.0);
            println!(
                "{}",
                if json {
                    summary.to_string()
                } else {
                    serde_json::to_string_pretty(&summary)?
                }
            );
            Ok(0)
        }
        LaneAction::Shadow { hours } => {
            let summary = lanes::shadow_summary(*hours as f64 * 3600.0);
            println!(
                "{}",
                if json {
                    summary.to_string()
                } else {
                    serde_json::to_string_pretty(&summary)?
                }
            );
            Ok(0)
        }
        LaneAction::KernelTurn { set } => {
            if let Some(set) = set {
                lanes::set_kernel_turn(set == "on")?;
            }
            let by = if lanes::kernel_turn() {
                "kernel"
            } else {
                "lanes"
            };
            if json {
                println!("{}", serde_json::json!({ "mac_turn": by }));
            } else {
                println!("mac-sim and mac-xcode take turns by the {by}' rule");
            }
            Ok(0)
        }
        LaneAction::Simulate {
            seed,
            cases,
            agents,
        } => {
            let mut failed = 0;
            let mut rows = Vec::new();
            for seed in *seed..seed + cases.max(&1) {
                let mut scenario = kernel::sim::Scenario::new(seed);
                scenario.agents = *agents;
                let report = kernel::sim::run(&scenario);
                if !report.violations.is_empty() {
                    failed += 1;
                }
                rows.push(json!({
                    "seed": report.seed,
                    "submitted": report.submitted,
                    "outcomes": report.outcomes,
                    "max_wait_min": report.max_wait,
                    "fairness": report.fairness,
                    "idle_while_waiting": report.idle_while_waiting,
                    "reclaimed": report.reclaimed,
                    "bypass_killed": report.bypass_killed,
                    "joined": report.joined,
                    "batch_splits": report.batch_splits,
                    "prechecked_out": report.prechecked_out,
                    "classes": report.classes.iter().map(|(class, s)| (class.clone(), json!({
                        "count": s.count, "passed": s.passed,
                        "mean_turnaround_min": s.mean_turnaround, "max_turnaround_min": s.max_turnaround,
                        "mean_wait_min": s.mean_wait, "max_wait_min": s.max_wait,
                    }))).collect::<serde_json::Map<_, _>>(),
                    "violations": report.violations,
                }));
            }
            let out = if *cases == 1 {
                rows.pop().unwrap_or_default()
            } else {
                json!({"cases": cases, "failed": failed, "failures": rows.into_iter().filter(|r| r["violations"].as_array().is_some_and(|v| !v.is_empty())).take(10).collect::<Vec<_>>()})
            };
            println!(
                "{}",
                if json {
                    out.to_string()
                } else {
                    serde_json::to_string_pretty(&out)?
                }
            );
            Ok(if failed > 0 { 1 } else { 0 })
        }
        LaneAction::Outside => {
            let outside = lanes::outside_heavy();
            if json {
                let pairs: Vec<_> = outside
                    .iter()
                    .map(|process| (process.pid, process.tool))
                    .collect();
                println!("{}", json!({"outside": pairs, "details": outside}));
            } else {
                for process in outside {
                    print!("{} {}", process.pid, process.tool);
                    if let Some(cwd) = process.cwd {
                        print!(" · {cwd}");
                        if let Some(pid) = process.cwd_pid.filter(|pid| *pid != process.pid) {
                            print!(" (ancestor PID {pid})");
                        }
                    }
                    if let Some(workspace) = process.workspace {
                        print!(" · Bazel workspace {workspace}");
                    }
                    println!();
                }
            }
            Ok(0)
        }
        LaneAction::Hook => {
            let input = std::io::read_to_string(std::io::stdin()).unwrap_or_default();
            let (code, output) = lanes::hook(&input);
            if !output.is_empty() {
                println!("{output}");
            }
            Ok(code)
        }
    }
}

fn print_lanes(states: &[lanes::LaneState]) {
    for state in states {
        let short = state
            .running
            .iter()
            .filter(|entry| entry.short_place)
            .count();
        println!(
            "lane {} · {}/{} running{} · {} waiting{}",
            state.lane,
            state.running.len() - short,
            state.capacity,
            if short > 0 {
                format!(" + {short} short")
            } else {
                String::new()
            },
            state.waiting.len(),
            if state.about.is_empty() {
                String::new()
            } else {
                format!(" · {}", state.about)
            }
        );
        for entry in state.running.iter().chain(&state.waiting) {
            println!("  {}", lanes::describe_entry(entry));
        }
    }
}

fn print_lane_times(times: &[lanes::Times]) {
    if times.is_empty() {
        return;
    }
    println!("lane times (wait avg/max · run avg/max):");
    for row in times {
        println!(
            "  {:<12} {:<12} {:>3}× · wait {}/{} · run {}/{}{}",
            row.lane,
            row.priority,
            row.count,
            age(row.wait_avg as i64),
            age(row.wait_max as i64),
            age(row.run_avg as i64),
            age(row.run_max as i64),
            if row.lost > 0 {
                format!(" · {} lost", row.lost)
            } else {
                String::new()
            }
        );
    }
}

fn report_waits(waits: &admission::Waits, agent: &str, metrics: bool) {
    for (class, _) in admission::CLASSES {
        let empty = admission::Wait::default();
        let wait = waits.get(*class).unwrap_or(&empty);
        if metrics {
            let labels = format!("agent=\"{agent}\",class=\"{class}\"");
            println!("citrus_waiting{{{labels}}} {}", wait.count);
            println!(
                "citrus_oldest_wait_seconds{{{labels}}} {:.1}",
                wait.oldest_seconds
            );
        } else if wait.count > 0 {
            println!(
                "    {class} · {} waiting · oldest {:.0}s",
                wait.count, wait.oldest_seconds
            );
        }
    }
}

fn metrics(pool: &pool::Overview) {
    report_waits(&pool.waits, "", true);
    for agent in pool.agents.iter().filter(|a| a.seen_seconds < 60.0) {
        let Some(resources) = &agent.resources else {
            continue;
        };
        let name = agent
            .name
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        report_waits(&resources.lanes, &name, true);
        if let Some(m) = &resources.memory {
            if let Some(cpu) = m.cpu_busy_fraction {
                println!("citrus_host_cpu_busy_fraction{{agent=\"{name}\"}} {cpu}");
            }
            for (key, value) in [
                ("pageouts_per_second", m.pageouts_per_second),
                ("swapins_per_second", m.swapins_per_second),
                ("swapouts_per_second", m.swapouts_per_second),
                ("swap_used_bytes", m.swap_used_mib * 1048576.),
                ("swap_total_bytes", m.swap_total_mib * 1048576.),
                (
                    "memory_available_bytes",
                    m.available_gib as f64 * 1073741824.,
                ),
                ("pressure_free_percent", f64::from(m.pressure_free_percent)),
                ("memory_sample_timestamp_seconds", m.at),
            ] {
                println!("citrus_{key}{{agent=\"{name}\"}} {value}");
            }
        }
    }
}

fn pool_command(action: Option<&PoolAction>, json: bool) -> Result<i32> {
    match action {
        Some(PoolAction::Drain {
            name,
            until,
            reason,
        }) => {
            let until = match until {
                Some(until) => Some(booking::moment(until, lanes::now())?),
                None => None,
            };
            pool::set_agent_state(name, "draining", until, reason)?;
            println!("agent {name} drains: it finishes its checks and takes no more");
            let (running, waiting) = pool::left_by(name)?;
            if !running.is_empty() {
                println!("it still runs: {}", running.join(", "));
            }
            if pool::closed().is_some() {
                println!(
                    "no agent takes checks now: {waiting} wait, and the merge queue starts no batch until `citrus pool resume {name}`"
                );
            }
            return Ok(0);
        }
        Some(PoolAction::Resume { name }) => {
            pool::set_agent_state(name, "ready", None, "")?;
            println!("agent {name} takes checks again");
            return Ok(0);
        }
        Some(PoolAction::Hold {
            checks,
            minutes,
            reason,
            jobs,
            except,
        }) => {
            let id = pool::hold(checks, except, *jobs, *minutes, reason)?;
            println!(
                "hold {id}: {} for {minutes} min, {jobs} at once; `citrus pool unhold {id}` ends it",
                checks.join(" ")
            );
            return Ok(0);
        }
        Some(PoolAction::Unhold { id }) => {
            pool::unhold(id)?;
            println!("hold {id} ended");
            return Ok(0);
        }
        Some(PoolAction::Publish { file, platform }) => {
            let (commit, platform, sha) = pool::publish_binary(file, platform.as_deref())?;
            println!(
                "published Citrus {} for {platform} · sha256 {}",
                &commit[..12],
                &sha[..12]
            );
            return Ok(0);
        }
        Some(PoolAction::Fetch {
            commit,
            to,
            platform,
        }) => {
            let platform = platform
                .clone()
                .unwrap_or_else(|| format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH));
            if !pool::fetch_published(commit, &platform, to)? {
                anyhow::bail!("the pool holds no Citrus {commit} for {platform}");
            }
            println!(
                "fetched Citrus {} for {platform} to {}",
                &commit[..12.min(commit.len())],
                to.display()
            );
            return Ok(0);
        }
        Some(PoolAction::Binaries) => {
            let rows = pool::binaries()?;
            if json {
                let rows: Vec<_> = rows
                    .iter()
                    .map(|(commit, platform, sha, bytes)| {
                        json!({"commit": commit, "platform": platform, "sha256": sha, "bytes": bytes})
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "binaries": rows}))?
                );
            } else {
                for (commit, platform, sha, bytes) in rows {
                    println!(
                        "{}  {platform:<16} sha256 {} · {} KiB",
                        &commit[..12],
                        &sha[..12],
                        bytes / 1024
                    );
                }
            }
            return Ok(0);
        }
        None | Some(PoolAction::Status | PoolAction::Metrics) => {}
    }
    let overview = pool::overview()?;
    if matches!(action, Some(PoolAction::Metrics)) {
        metrics(&overview);
        return Ok(0);
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"schema": SCHEMA, "pool": overview, "batches": combine::status_value()})
            )?
        );
        return Ok(0);
    }
    println!("pool {}", overview.pool);
    report_waits(&overview.waits, "", false);
    for agent in &overview.agents {
        let state = if agent.seen_seconds > 60.0 {
            "gone".to_owned()
        } else if agent.running > 0 {
            format!("running {}", agent.running)
        } else {
            agent.state.clone()
        };
        println!(
            "  {:<20} {:<12} {:>2}/{:<2} CPUs · {} at once · load {:.1}{} · {}",
            agent.name,
            state,
            agent.share,
            agent.cpus,
            agent.slots,
            agent.load,
            if agent.budget > 0.0 && agent.budget + 0.05 < agent.share as f32 {
                format!(
                    " · limited to {:.1} CPUs{}",
                    agent.budget,
                    if agent.throttle.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", agent.throttle)
                    }
                )
            } else {
                String::new()
            },
            agent.labels.join(",")
        );
        if let Some(note) = agent
            .drain
            .as_ref()
            .and_then(|drain| drain.note(&agent.name, lanes::now()))
        {
            println!("    {note}");
        }
        if agent.seen_seconds < 60.0
            && let Some(resources) = &agent.resources
        {
            if let Some(m) = &resources.memory {
                println!(
                    "    RAM {} GiB available · pressure {}% free · swap {:.1}/{:.1} MiB · {}",
                    m.available_gib,
                    m.pressure_free_percent,
                    m.swap_used_mib,
                    m.swap_total_mib,
                    m.blocked().unwrap_or("base memory OK")
                );
            } else {
                println!("    memory sample unavailable");
            }
            report_waits(&resources.lanes, &agent.name, false);
        }
        if agent.seen_seconds < 60.0 && !agent.lock_status.is_empty() {
            println!("    {}", agent.lock_status);
        }
    }
    if overview.agents.is_empty() {
        println!("  no agents: `citrus agent` on a machine joins it");
    }
    println!(
        "queued {} · running {}",
        overview.queued,
        overview.running.len()
    );
    for (run, check, agent) in &overview.running {
        println!("  {run} {check} on {agent}");
    }
    for hold in &overview.holds {
        println!(
            "held on purpose: {} · {} waiting, {} at once · {} · {:.0} min left · {} ({})",
            hold.checks.join(" "),
            hold.waiting,
            hold.jobs,
            hold.reason,
            hold.minutes_left.ceil(),
            hold.id,
            hold.owner
        );
    }
    for check in &overview.no_agent {
        println!(
            "no machine can take {} {}: requires {} · waiting {:.0} min",
            check.run,
            check.check,
            check.requires.join(","),
            check.waited_seconds / 60.0
        );
    }
    for line in combine::status_lines() {
        println!("{line}");
    }
    Ok(0)
}

fn batch_command(context: Option<&Context>, action: &BatchAction, json: bool) -> Result<i32> {
    match action {
        BatchAction::Run {
            kind,
            alone,
            detach,
        } => {
            let context = context.context("citrus batch run needs a repository")?;
            let kinds = context
                .project
                .as_ref()
                .map(|project| project.batches.clone())
                .unwrap_or_default();
            let Some(kind) = kinds.iter().find(|k| &k.name == kind) else {
                anyhow::bail!(
                    "no batch `{kind}` here; declared: {}",
                    if kinds.is_empty() {
                        "none (ci::batch in citrus.hrs)".to_owned()
                    } else {
                        kinds
                            .iter()
                            .map(|k| k.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    }
                );
            };
            combine::run(
                &combine::Ask {
                    kind,
                    worktree: &context.repo.root,
                    common: &context.repo.common,
                    alone: *alone,
                    detach: *detach,
                },
                json,
            )
        }
        BatchAction::Wait { request } => {
            let (spool, found) = combine::find(request)
                .with_context(|| format!("no batch request {request} on this machine"))?;
            let kind = combine::kind_of(&spool, &found)?;
            combine::wait(&spool, &kind, request, json)
        }
        BatchAction::Status => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "batches": combine::status_value()})
                    )?
                );
            } else {
                let lines = combine::status_lines();
                if lines.is_empty() {
                    println!("no batches waiting, building or finished in the last day");
                }
                for line in lines {
                    println!("{line}");
                }
            }
            Ok(0)
        }
        BatchAction::Exec { spool, repo, kind } => {
            let kind: combine::Kind = serde_json::from_str(kind)?;
            combine::exec(spool, repo, &kind)
        }
    }
}

fn main() {
    // A continuation must use the same binary and leave the child's pin environment intact.
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(AWAIT_STATE))
        && let Err(error) = refuse_source().and_then(|()| pin::handover())
    {
        if json_wanted() {
            println!(
                "{}",
                json!({"schema": SCHEMA, "error": format!("{error:#}")})
            );
        } else {
            eprintln!("citrus: {error:#}");
        }
        std::process::exit(2);
    }
    let cli = Cli::parse();
    let json = cli.json || (!cli.text && !std::io::stdout().is_terminal());
    match execute(cli.command, json, cli.profile) {
        Ok(code) => std::process::exit(code),
        Err(error) => {
            if json {
                println!(
                    "{}",
                    json!({"schema": SCHEMA, "error": format!("{error:#}")})
                );
            } else {
                eprintln!("citrus: {error:#}");
            }
            std::process::exit(2);
        }
    }
}

/// The output asked for, before the arguments are parsed.
fn json_wanted() -> bool {
    let given = |flag: &str| std::env::args_os().any(|arg| arg == flag);
    given("--json") || (!given("--text") && !std::io::stdout().is_terminal())
}

/// A checkout left at an old commit pins an old Citrus too, one that does not look at
/// what it ships: the build that was called looks before it hands the command over.
fn refuse_source() -> Result<()> {
    if !std::env::args_os().any(|arg| arg == "release" || arg == "apply") {
        return Ok(());
    }
    // Arguments only the pinned build knows are for it to read.
    let Ok(cli) = Cli::try_parse() else {
        return Ok(());
    };
    let (unit, environment) = match dashed(cli.command) {
        Some(Command::Release {
            action:
                Some(ReleaseAction::Start {
                    unit,
                    allow_source: None,
                    dry_run: false,
                    ..
                }),
        }) => (unit, None),
        Some(Command::Apply {
            environment,
            allow_source: None,
            prepare: false,
            ..
        }) => (environment.clone(), Some(environment)),
        _ => return Ok(()),
    };
    let context = Context::open_waiter(None)?;
    match release::source_refusal(&context.repo, &context.store, &unit, environment.as_deref())? {
        Some(refusal) => bail!("{refusal}"),
        None => Ok(()),
    }
}

/// Checks run at once on this machine when nothing says otherwise: half its
/// CPUs (resource classes still bound heavy ones).
fn default_jobs() -> usize {
    std::thread::available_parallelism().map_or(1, |cpus| (cpus.get() / 2).max(1))
}

/// Names on the command line may be written as in the language (`test_db`)
/// or as Citrus shows them (`test-db`).
fn dashed(command: Option<Command>) -> Option<Command> {
    let dash = |name: &mut String| *name = lang::compile::dash(name);
    let mut command = command?;
    match &mut command {
        Command::Run { targets, .. } => targets.iter_mut().for_each(dash),
        Command::Why { target, .. } => dash(target),
        Command::Log {
            target: Some(target),
            ..
        } => dash(target),
        Command::Do { task: Some(task) } => dash(task),
        Command::Diff { environment } | Command::Apply { environment, .. } => dash(environment),
        Command::Release {
            action:
                Some(
                    ReleaseAction::Start { unit, .. }
                    | ReleaseAction::Rollback { unit, .. }
                    | ReleaseAction::History { unit, .. },
                ),
        } => dash(unit),
        Command::Release {
            action: Some(ReleaseAction::Prebuild { units }),
        } => units.iter_mut().for_each(dash),
        _ => {}
    }
    Some(command)
}

fn execute(command: Option<Command>, json: bool, profile: Option<String>) -> Result<i32> {
    if let Some(Command::AwaitState { kind, id }) = command {
        let context = Context::open_waiter(profile)?;
        return match kind {
            WaitKind::Run => follow(&context, &id, json),
            WaitKind::Queue | WaitKind::QueueRelease => {
                let entry = queue::wait(&context, &id, matches!(kind, WaitKind::QueueRelease))?;
                emit_queue(&entry, Vec::new(), json)?;
                Ok(queue_exit_code(&entry))
            }
            WaitKind::Release => {
                let finished = wait_release(&context, &id, json)?;
                emit_release(&context, &finished, json)
            }
        };
    }
    // A parallel worker's child needs no configuration: its steps are given.
    if let Some(Command::ExecSteps { file }) = &command {
        return exec::exec_steps(file);
    }
    if let Some(Command::Ports { file, names, urls }) = &command {
        return ports::run(&ports::Request { file, names, urls });
    }
    if let Some(Command::Postgres {
        version,
        user,
        databases,
        locale,
        settings,
        command,
    }) = &command
    {
        return postgres::run(&postgres::Request {
            version: *version,
            user,
            databases,
            locale,
            settings,
            command,
        });
    }
    if matches!(
        command,
        Some(Command::Release { .. } | Command::ReleaseWorker { .. })
    ) && let Some(path) = release::docker_config()
    {
        // SAFETY: this is the CLI entry point, before any worker threads start.
        unsafe { std::env::set_var("DOCKER_CONFIG", path) };
    }
    // The pool serves any repository: no configuration is read.
    match &command {
        Some(Command::Agent {
            share,
            slots,
            labels,
            name,
            native,
            idle_exit,
            pause_while_locked,
            lock_wait_seconds,
            lock_handoff_decline,
            locked_min_idle_cpus,
            locked_min_free_gib,
            fixed,
            min_cpus,
            target_util,
            cache_gib,
            cargo_target_gib,
            cargo_target_min_free_gib,
            io_mib,
            decline,
        }) => {
            return pool::agent(&pool::AgentOptions {
                name: name.clone(),
                share: *share,
                slots: *slots,
                labels: labels.clone(),
                native: *native,
                idle_exit: *idle_exit,
                pause_while_locked: pause_while_locked.clone(),
                lock_wait_seconds: *lock_wait_seconds,
                lock_handoff_decline: lock_handoff_decline.clone(),
                locked_headroom: locked_min_free_gib.map(|free_gib| pool::LockedHeadroom {
                    idle_cpus: locked_min_idle_cpus.unwrap_or(4),
                    free_gib,
                }),
                fixed: *fixed,
                min_cpus: *min_cpus,
                target_util: Some(*target_util),
                cache_gib: Some(*cache_gib),
                cargo_target_gib: *cargo_target_gib,
                cargo_target_min_free_gib: *cargo_target_min_free_gib,
                io_mib: Some(*io_mib),
                decline: decline.clone(),
            });
        }
        Some(Command::Migrate {
            check,
            paths_file,
            body_evidence,
        }) => {
            return migrate::run(
                *check,
                paths_file.as_deref(),
                body_evidence.as_deref(),
                json,
            );
        }
        Some(Command::Evidence { action }) => return evidence_command(action, json),
        Some(Command::Pool { action }) => return pool_command(action.as_ref(), json),
        Some(Command::Lane { action }) => return lane_command(action, json),
        Some(Command::Quiet {
            minutes,
            label,
            drain,
            end,
            command,
        }) => {
            return match minutes {
                _ if *end => quiet::end().map(|()| 0),
                Some(minutes) => quiet::open(&quiet::Options {
                    minutes: *minutes,
                    label: label.as_deref(),
                    drain_minutes: *drain,
                    command,
                }),
                None if command.is_empty() => quiet::status(json).map(|()| 0),
                None => anyhow::bail!("say for how long: citrus quiet <minutes> -- <command>"),
            };
        }
        Some(Command::Batch {
            action:
                action @ (BatchAction::Wait { .. } | BatchAction::Status | BatchAction::Exec { .. }),
        }) => return batch_command(None, action, json),
        Some(Command::Wait { run }) if run.starts_with("b-") => {
            return batch_command(
                None,
                &BatchAction::Wait {
                    request: run.clone(),
                },
                json,
            );
        }
        Some(Command::Device { action }) => return device_command(action, json),
        Some(Command::Browser { action }) => return browser_command(action, json),
        Some(Command::Worktree { action }) => return worktree_command(action, json),
        Some(Command::Swift { action }) => return swift_command(action, json),
        Some(Command::Ios {
            action:
                IosAction::Compile {
                    plan,
                    root,
                    cache,
                    cache_limit_gib,
                    jobs,
                },
        }) => {
            if resource_budget::enabled()
                && std::env::var_os("CITRUS_XCODE_LOCK_HELD").is_none_or(|value| value.is_empty())
            {
                let mut command = vec![std::env::current_exe()?.to_string_lossy().into_owned()];
                command.extend(std::env::args().skip(1));
                return lanes::run(&lanes::Request {
                    lane: "mac-xcode",
                    priority: 0,
                    label: Some("ios compile"),
                    command: &command,
                    quiet: json,
                    perf: false,
                    exclusive: false,
                    device: false,
                    disk: Default::default(),
                });
            }
            let jobs = jobs
                .unwrap_or_else(ios_actions::default_jobs)
                .min(resource_budget::inherited_ios_jobs().unwrap_or(usize::MAX));
            let cache_limit =
                cache_limit_gib.map_or(swiftbuild::CACHE_LIMIT_BYTES, |gib| gib << 30);
            let compile = |cache: &std::path::Path| {
                ios_actions::compile(plan, root, cache, jobs, cache_limit)
            };
            let cache = cache.clone().or_else(|| {
                std::env::var_os("CITRUS_IOS_ARTIFACT_CACHE").map(std::path::PathBuf::from)
            });
            let report = if let Some(cache) = cache {
                compile(&cache)?
            } else {
                worktree_cache::with_data(worktree_cache::Kind::IosArtifacts, &[], 12, compile)?
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "ios": report}))?
                );
            } else {
                println!(
                    "{} actions built · {} reused · {:.1}s",
                    report.built, report.reused, report.seconds
                );
            }
            return Ok(0);
        }
        Some(Command::Cache { action }) => {
            return match action {
                CacheAction::Step(step) => step.run(),
                CacheAction::Run {
                    kind,
                    inputs,
                    limit_gib,
                    command,
                } => worktree_cache::run(*kind, inputs, *limit_gib, command),
                CacheAction::Status => worktree_cache::status(json),
                CacheAction::IosRun { slots, command } => pool::local_ios((*slots).into(), command),
                CacheAction::Gc {
                    limit_gib,
                    min_free_gib,
                } => worktree_cache::gc(*limit_gib, *min_free_gib),
                CacheAction::Share { directory } => worktree_cache::share(directory),
            };
        }
        Some(Command::Myself { action }) => {
            match action {
                SelfAction::Pin { commit } => println!("{}", pin::pin(commit)?),
                SelfAction::Version => println!("citrus {}", pool::VERSION),
            }
            return Ok(0);
        }
        _ => {}
    }
    let command = dashed(command);
    // Serialize memory-heavy submission setup across worktrees. A submitter
    // releases this lock while its detached preflight waits for resources.
    // A PR has no such setup: it only asks GitHub, and must not wait for others.
    let submission = if matches!(
        &command,
        Some(Command::Queue {
            action: Some(QueueAction::Add { pr, .. })
        }) if pr.is_empty()
    ) {
        Some(queue::lock_submission(
            &repo::Repo::discover()?.state_dir(),
        )?)
    } else {
        None
    };
    if matches!(
        command,
        Some(Command::Queue {
            action: Some(QueueAction::Work)
        })
    ) && !queue::claim(&repo::Repo::discover()?)?
    {
        return Ok(0);
    }
    let state_read = matches!(
        command,
        Some(Command::Release {
            action: Some(ReleaseAction::History { .. }),
        }) | Some(Command::Queue {
            action: Some(QueueAction::Pause { .. } | QueueAction::Resume),
        })
    ) || json
        && matches!(
            command,
            Some(Command::Queue {
                action: None | Some(QueueAction::List { .. }),
            })
        );
    let explicit_profile =
        profile.is_some() || std::env::var("CITRUS_PROFILE").is_ok_and(|value| !value.is_empty());
    let mut context = if state_read && !explicit_profile {
        // These views use only the repository's persisted queue and release state.
        Context::open_waiter(None)?
    } else if command.as_ref().is_some_and(board_only) {
        Context::open_board(profile)?
    } else {
        Context::open(profile)?
    };
    let Some(command) = command else {
        return overview(&mut context, json);
    };
    match command {
        Command::Status { base } => status(&mut context, base.as_deref(), json),
        Command::Plan { base, paths_file } => {
            plan_command(&mut context, base.as_deref(), paths_file.as_deref(), json)
        }
        Command::Run {
            targets,
            base,
            local,
            remote,
            key,
            detach,
            force,
            jobs,
            paths_file,
            priority,
        } => {
            if let Some(priority) = &priority
                && std::env::var_os("CITRUS_RUN_PRIORITY").is_none()
            {
                let value = lanes::priority_value(priority)?;
                // SAFETY: set before any thread of this command starts.
                unsafe { std::env::set_var("CITRUS_RUN_PRIORITY", value.to_string()) };
            }
            if let Some(warning) = disk::low_space_warning(&context.repo.root) {
                eprintln!("! {warning}");
            }
            let paths = match &paths_file {
                Some(file) => {
                    let text = std::fs::read_to_string(file)
                        .with_context(|| format!("read {}", file.display()))?;
                    let mut paths: Vec<String> = text
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                        .map(str::to_owned)
                        .collect();
                    paths.sort();
                    paths.dedup();
                    Some(paths)
                }
                None => None,
            };
            let jobs = jobs
                .or_else(|| {
                    std::env::var("CITRUS_JOBS")
                        .ok()
                        .and_then(|value| value.parse().ok())
                })
                .unwrap_or_else(default_jobs)
                .max(1);
            let mode = if local {
                Mode::Local
            } else if remote {
                Mode::Remote
            } else if std::env::var("CITRUS_PREFER_POOL").as_deref() == Ok("1") {
                Mode::PreferPool
            } else {
                Mode::Auto
            };
            let run = context.start_with_batch_hint(&Request {
                targets,
                base,
                mode,
                key,
                force,
                jobs,
                priority: None,
                paths,
            })?;
            if detach || run.finished() {
                return emit_run(&context, &run, json);
            }
            eprintln!(
                "citrus: {} {} — Ctrl-C leaves it running; `citrus wait {}` to follow",
                run.id, run.mode, run.id
            );
            await_state(&context, WaitKind::Run, &run.id, json)
        }
        Command::Batch { action } => batch_command(Some(&context), &action, json),
        Command::Wait { run } => {
            let run = context.store.resolve(&run, &context.worktree())?;
            await_state(&context, WaitKind::Run, &run.id, json)
        }
        Command::Show { run } => {
            let run = context.reconcile(context.store.resolve(&run, &context.worktree())?)?;
            emit_run(&context, &run, json)
        }
        Command::Log { run, target, full } => log(&context, &run, target.as_deref(), full),
        Command::Why { target, base } => why(&mut context, &target, base.as_deref(), json),
        Command::Cancel { run } => {
            let run = context.reconcile(context.store.resolve(&run, &context.worktree())?)?;
            if run.finished() {
                // Its pool run may still be open: an interrupted cancel, a lost worker.
                context.close_pool_run(&run)?;
            } else {
                context.cancel(&run)?;
            }
            let run = context.store.run(&run.id)?.context("run disappeared")?;
            emit_run(&context, &run, json)
        }
        Command::Stats { days } => stats(&context, days, json),
        Command::Check => check_command(&context, json),
        Command::Test { filter } => test_command(&context, filter.as_deref(), json),
        Command::Fmt { check } => fmt_command(&context, check, json),
        Command::Deps { target_dir } => deps_command(&context, target_dir, json),
        Command::Do { task } => do_command(&context, task, json),
        Command::Integrate {
            base,
            push,
            no_run,
            release,
        } => integrate_command(&mut context, base, push, !no_run, &release, json),
        Command::Queue { action } => queue_command(&mut context, action, submission, json),
        Command::Tasks { all, base } => tasks_command(&context, all, base, json),
        Command::Task {
            title,
            scope,
            blocked,
            needs,
            evidence,
            clear_blocker,
            clear,
        } => {
            let change = state::TaskChange {
                title: (!title.is_empty()).then(|| title.join(" ")),
                scope,
                blocked,
                needs,
                evidence,
                clear_blocker,
                clear,
            };
            let info = context
                .store
                .update_task(&context.worktree(), &change, &exec::agent())?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "task": info}))?
                );
            } else if clear {
                println!("task description cleared");
            } else {
                println!("{}", describe_task(&info));
            }
            Ok(0)
        }
        Command::Work { action } => work_action(&mut context, action, json),
        Command::Budget { action, config } => {
            budget_command(&context, action, config.as_deref(), json)
        }
        Command::Works {
            all,
            deferred,
            waiting,
            turn,
            stuck,
            exit_code,
            unreleased_after,
            unverified_after,
            idle_after,
        } => {
            if let Some(turn) = &turn {
                work::check_turn(turn)?;
            }
            if stuck {
                let limits = work::Limits {
                    unreleased: work::parse_duration(&unreleased_after)?,
                    unverified: work::parse_duration(&unverified_after)?,
                    idle: work::parse_duration(&idle_after)?,
                };
                wake_held(&context, None, false);
                return stuck_command(&context, limits, turn.as_deref(), exit_code, json);
            }
            wake_held(&context, None, false);
            let only = if deferred {
                Some(work::Hold::Deferred)
            } else if waiting {
                Some(work::Hold::Waiting)
            } else {
                None
            };
            works_command(&context, all, only, turn.as_deref(), json)
        }
        Command::Agree {
            key,
            terms,
            reopen,
            evidence,
            revision,
        } => {
            let agreement = context.store.agree(
                &key,
                [&terms, &reopen, &evidence],
                revision,
                &exec::agent(),
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "agreement": agreement})
                    )?
                );
            } else {
                println!(
                    "agreement {} · revision {}",
                    agreement.key, agreement.revision
                );
            }
            Ok(0)
        }
        Command::Version { action } => version_command(&context, action, json),
        Command::Targets { fingerprints } => targets_command(&context, fingerprints, json),
        Command::Artifacts {
            build: Some(name), ..
        } => {
            let name = name.replace('_', "-");
            let reference = apply::build_one(&context, &name)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "artifact": name, "reference": reference})
                    )?
                );
            } else {
                println!("{name} {reference}");
            }
            Ok(0)
        }
        Command::Artifacts { at, build: None } => {
            let revision = context
                .repo
                .git(&["rev-parse", at.as_deref().unwrap_or("HEAD")])?;
            let mut rows = Vec::new();
            for (name, artifact) in deploy::artifacts(&context)? {
                let paths = deploy::command_paths(&context, &artifact)?;
                let (key, files) =
                    deploy::key_at(&context, &name, &artifact, &revision, paths.as_deref())?;
                rows.push(json!({"artifact": name, "key": key, "files": files.len(), "description": artifact.description}));
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "revision": revision, "artifacts": rows})
                    )?
                );
            } else {
                println!("artifacts at {}", &revision[..12]);
                for row in rows {
                    println!(
                        "  {:<28} {} · {} input files",
                        row["artifact"].as_str().unwrap_or_default(),
                        &row["key"].as_str().unwrap_or_default()[..12],
                        row["files"]
                    );
                }
            }
            Ok(0)
        }
        Command::Diff { environment } => {
            let diff = deploy::diff(&context, &environment)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "diff": diff}))?
                );
                return Ok(0);
            }
            println!(
                "{} · running {} ({}) · HEAD {}",
                diff.environment,
                diff.running_release.as_deref().unwrap_or("?"),
                diff.running_commit
                    .as_deref()
                    .map(|commit| &commit[..commit.len().min(12)])
                    .unwrap_or("commit unknown"),
                &diff.head[..12]
            );
            println!("  running commit found by: {}", diff.found_by);
            for item in &diff.workloads {
                let mark = match item.change.as_str() {
                    "unchanged" => "≡",
                    "changed" => "○",
                    _ => "?",
                };
                println!(
                    "  {mark} {:<24} {} · {} · {}",
                    item.workload,
                    item.artifact,
                    item.detail,
                    item.running_digest
                        .as_deref()
                        .map(|digest| &digest[..digest.len().min(19)])
                        .unwrap_or("no digest")
                );
                if !item.changed_inputs.is_empty() {
                    println!(
                        "      {} inputs changed: {}",
                        item.changed_inputs.len(),
                        preview(&item.changed_inputs)
                    );
                }
            }
            if diff.actions.is_empty() {
                println!("nothing to apply: the environment runs what HEAD would build");
            } else {
                println!("apply would:");
                for action in &diff.actions {
                    println!("  · {action}");
                }
            }
            println!("plan {}", &diff.plan_hash[..12]);
            Ok(0)
        }
        Command::Release { action } => {
            release_command(&mut context, action.unwrap_or(ReleaseAction::List), json)
        }
        Command::Apply {
            environment,
            prepare: true,
            ..
        } => {
            if let Err(error) = batch::prepare_hint(&context, &environment) {
                eprintln!("citrus: batch hint unavailable: {error:#}");
            }
            let Some(prepared) = apply::prepare(&mut context, &environment, true)? else {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({"schema": SCHEMA, "environment": environment, "state": "unchanged"})
                        )?
                    );
                } else {
                    println!("{environment} already runs what HEAD builds; nothing to prepare");
                }
                return Ok(0);
            };
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "schema": SCHEMA,
                        "state": "prepared",
                        "prepared": prepared,
                        "next": [format!("citrus apply {environment} --approve")],
                    }))?
                );
            } else {
                let short = &prepared.commit[..12.min(prepared.commit.len())];
                println!(
                    "{environment} · {short} prepared in {}s: {} checks proven, {} of {} artifacts built",
                    prepared.seconds,
                    prepared.checks.len(),
                    prepared.built.len(),
                    prepared.artifacts.len()
                );
                for (name, reference) in &prepared.artifacts {
                    println!("  {name}  {reference}");
                }
                println!("an apply or release of {short} now reuses them: migrate, roll, verify");
            }
            Ok(0)
        }
        Command::Apply {
            environment,
            approve,
            plan,
            unchecked,
            allow_source,
            detach,
            prepare: false,
        } => {
            let started = apply::start(
                &mut context,
                &apply::Request {
                    environment: environment.clone(),
                    approve,
                    unchecked,
                    plan,
                    allow_source,
                },
            )?;
            let Some(started) = started else {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({"schema": SCHEMA, "environment": environment, "state": "unchanged"})
                        )?
                    );
                } else {
                    println!("{environment} already runs what HEAD builds; nothing to apply");
                }
                return Ok(0);
            };
            if detach {
                return emit_release(&context, &started, json);
            }
            eprintln!(
                "citrus: {} — Ctrl-C leaves it running; `citrus release wait {}` to follow",
                started.id, started.id
            );
            await_state(&context, WaitKind::Release, &started.id, json)
        }
        Command::ApplyWorker { release } => {
            apply::work(&context, &release)?;
            Ok(0)
        }
        Command::ApplyStep { release, step } => {
            apply::one_step(&context, &release, &step)?;
            Ok(0)
        }
        Command::ReleaseWorker { release } => {
            release::work(&context, &release)?;
            Ok(0)
        }
        Command::Disk { trim, remove_idle } => disk::run(&context.repo, trim, remove_idle),
        Command::Doctor => {
            let findings = doctor::diagnose(&mut context);
            let failed = findings.iter().any(|finding| finding.status == "fail");
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "ok": !failed, "findings": findings})
                    )?
                );
            } else {
                for finding in &findings {
                    let mark = match finding.status {
                        "ok" => "✓",
                        "warn" => "!",
                        _ => "✗",
                    };
                    println!("{mark} {:<12} {}", finding.check, finding.detail);
                }
            }
            Ok(if failed { 1 } else { 0 })
        }
        Command::Migrate { .. } => unreachable!("handled before state opens"),
        Command::ExecSteps { .. } => unreachable!("handled before the configuration loads"),
        Command::Agent { .. }
        | Command::Evidence { .. }
        | Command::Pool { .. }
        | Command::Lane { .. }
        | Command::Quiet { .. }
        | Command::Device { .. }
        | Command::Browser { .. }
        | Command::Worktree { .. }
        | Command::Swift { .. }
        | Command::Ios { .. }
        | Command::Cache { .. }
        | Command::Myself { .. } => {
            unreachable!("handled before the configuration")
        }
        Command::AwaitState { .. } | Command::Ports { .. } | Command::Postgres { .. } => {
            unreachable!("handled before the configuration is read")
        }
        Command::Worker { run } => {
            context.work(&run)?;
            Ok(0)
        }
        Command::RefreshResources => {
            resources::refresh(&context)?;
            Ok(0)
        }
    }
}

/// Replace the planning process so the wait does not retain the configuration compiler's heap.
fn await_state(context: &Context, kind: WaitKind, id: &str, json: bool) -> Result<i32> {
    use clap::ValueEnum as _;
    use std::os::unix::process::CommandExt as _;

    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.args([
        AWAIT_STATE,
        kind.to_possible_value().unwrap().get_name(),
        id,
        if json { "--json" } else { "--text" },
    ]);
    if let Some(profile) = &context.repo.config.plan.profile {
        command.args(["--profile", profile]);
    }
    Err(command.exec()).context("start the Citrus waiter")
}

/// Wait for the worker, reporting target results on stderr as they land.
fn wait_for(context: &Context, id: &str, json: bool) -> Result<Run> {
    let mut seen: Vec<(String, String)> = Vec::new();
    let mut shown_note = String::new();
    // CITRUS_PROTOCOL=1: the run log on stdout as it grows, so a Citrus that
    // runs this one as its runner sees CITRUS_TARGET lines and output live.
    let protocol = std::env::var("CITRUS_PROTOCOL").is_ok_and(|value| value == "1");
    let mut offset: u64 = 0;
    let mut stream = |run: &Run, finished: bool| {
        use std::io::{Read, Seek, SeekFrom, Write};
        let Ok(mut file) = std::fs::File::open(&run.log) else {
            return;
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return;
        }
        let mut bytes = Vec::new();
        if file.read_to_end(&mut bytes).is_err() {
            return;
        }
        // Whole lines only, unless the run is over.
        let end = if finished {
            bytes.len()
        } else {
            bytes
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |index| index + 1)
        };
        let mut out = std::io::stdout().lock();
        let _ = out.write_all(&bytes[..end]);
        let _ = out.flush();
        offset += end as u64;
    };
    loop {
        let run = context.reconcile(context.store.run(id)?.context("unknown run")?)?;
        if protocol {
            stream(&run, run.finished());
        }
        for target in context.store.targets(id)? {
            let key = (target.target.clone(), target.result.clone());
            if !seen.contains(&key) && target.result != "pending" {
                if !json && std::io::stderr().is_terminal() || target.result != "running" {
                    eprintln!(
                        "  {} {}{}",
                        symbol(&target.result),
                        target.target,
                        seconds(&target)
                    );
                }
                seen.push(key);
            }
        }
        if !run.note.is_empty() && run.note != shown_note {
            eprintln!("  … {}", run.note);
            shown_note = run.note.clone();
        }
        if run.finished() {
            return Ok(run);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn follow(context: &Context, id: &str, json: bool) -> Result<i32> {
    let run = wait_for(context, id, json)?;
    emit_run(context, &run, json)
}

fn exit_code(run: &Run) -> i32 {
    match run.state.as_str() {
        "passed" => 0,
        "failed" => 1,
        "queued" | "waiting" | "running" => 0,
        _ => 3,
    }
}

fn next_steps(run: &Run, targets: &[RunTarget]) -> Vec<String> {
    match run.state.as_str() {
        "failed" => {
            let mut next = vec![format!("citrus log {}", run.id)];
            if let Some(target) = targets
                .iter()
                .find(|target| target.result == "failed" && target.reason != "suite_error")
            {
                next.push(format!("citrus why {}", target.target));
            }
            next.push("citrus run".into());
            next
        }
        "unknown" => vec![
            format!("citrus log {} --full", run.id),
            "citrus status".into(),
        ],
        "cancelled" => vec!["citrus run".into()],
        "passed" => Vec::new(),
        _ => vec![
            format!("citrus wait {}", run.id),
            format!("citrus cancel {}", run.id),
        ],
    }
}

fn emit_run(context: &Context, run: &Run, json: bool) -> Result<i32> {
    let targets = context.store.targets(&run.id)?;
    let next = next_steps(run, &targets);
    let elapsed = run.ended.unwrap_or(now() as i64) - run.started;
    if json {
        let value = json!({
            "schema": SCHEMA,
            "run": {
                "id": run.id, "state": run.state, "mode": run.mode, "note": run.note,
                "agent": run.agent, "worktree": run.worktree, "branch": run.branch,
                "snapshot": run.snapshot, "seconds": elapsed, "exit": run.exit, "pid": run.pid, "log": run.log, "linked_log": run.linked_log,
            },
            "targets": targets,
            "next": next,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!(
            "{} {} {} · {}",
            symbol(&run.state),
            run.id,
            run.state,
            age(elapsed)
        );
        if !run.note.is_empty() {
            println!("  {}", run.note);
        }
        for target in &targets {
            println!(
                "  {} {:<40} {}{}",
                symbol(&target.result),
                target.target,
                describe(target),
                seconds(target)
            );
            if let Some(error) = &target.first_error {
                for line in error.lines().take(12) {
                    println!("      {line}");
                }
            }
        }
        print_next(&next);
    }
    Ok(exit_code(run))
}

fn status(context: &mut Context, base: Option<&str>, json: bool) -> Result<i32> {
    let plan = plan::compute(&context.repo, &context.manifest, base)?;
    let files = context.repo.files()?;
    let sparse = context.repo.sparse()?;
    let snapshot = context.repo.snapshot()?;
    let decisions = plan
        .targets
        .iter()
        .map(|name| context.decide(&files, &sparse, &snapshot, name, false))
        .collect::<Result<Vec<_>>>()?;
    let active = context
        .store
        .active()?
        .into_iter()
        .map(|run| context.reconcile(run))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|run| !run.finished())
        .collect::<Vec<_>>();
    let last = context
        .store
        .recent(&context.worktree(), 1)?
        .into_iter()
        .next();
    let needed = decisions
        .iter()
        .filter(|decision| decision.result != "reused")
        .count();
    let shared = resources::observe(context)?;
    // What other tasks said in the last day: their work and blockers.
    let others: Vec<state::TaskInfo> = context
        .store
        .task_infos()?
        .into_iter()
        .filter(|info| info.worktree != context.worktree() && now() as i64 - info.updated < 86400)
        .take(5)
        .collect();
    // The merge queue: what waits or is checked, and this worktree's latest entry.
    let queued: Vec<state::QueueEntry> =
        context
            .store
            .queue_in(&["queued", "checking", "releasing"])?;
    let own_entry = context.store.queue_of(&context.worktree())?;
    let oldest = queue::oldest(&queued, now() as i64);
    if queued.iter().any(|entry| entry.state != "merged") && !queue::processing(context) {
        // A processor that stopped is replaced by whoever looks.
        queue::ensure_processor(context)?;
    }
    let mut warnings = Vec::new();
    let mut next = Vec::new();
    let pool_locks = pool::lock_status();
    // Lanes are this machine's, shown where the project declares them.
    let declares_lanes = context
        .project
        .as_ref()
        .is_some_and(|project| !project.lanes.is_empty());
    let lane_states: Vec<lanes::LaneState> = if declares_lanes {
        lanes::states()
            .into_iter()
            .filter(|state| !state.running.is_empty() || !state.waiting.is_empty())
            .collect()
    } else {
        Vec::new()
    };
    if declares_lanes {
        let refused = lanes::violations(manifest::now() as f64 - 3600.0).len();
        if refused > 0 {
            warnings.push(format!(
                "{refused} heavy Mac commands were refused outside the lane in the last hour: run them as `citrus-lane mac-xcode -- '<command>'`"
            ));
        }
        let strays = lanes::strays();
        for process in strays.iter().take(5) {
            let place = process
                .workspace
                .as_deref()
                .or(process.cwd.as_deref())
                .unwrap_or("unknown directory");
            let lane = if matches!(process.tool, "xcodebuild" | "bazel") {
                "mac-xcode"
            } else {
                "heavy"
            };
            warnings.push(format!(
                "{} outside the lanes (pid {}, {place}): run it as `citrus lane run {lane} -- <command>`",
                process.tool, process.pid
            ));
        }
        if strays.len() > 5 {
            warnings.push(format!(
                "{} more heavy processes outside the lanes: `citrus lane outside`",
                strays.len() - 5
            ));
        }
    }
    let mine = active.iter().find(|run| run.worktree == context.worktree());
    if let Some(run) = mine.filter(|run| run.snapshot != snapshot) {
        warnings.push(format!(
            "sources changed after {} started: its result covers the earlier snapshot, and a remote runner may reject the edit — wait for it before editing, or cancel and rerun",
            run.id
        ));
    }
    if let Some(run) = mine {
        next.push(format!("citrus wait {}", run.id));
    } else if needed > 0 {
        next.push("citrus run".to_owned());
    }
    if let Some(run) = last.as_ref().filter(|run| run.state == "failed") {
        next.push(format!("citrus log {}", run.id));
    }
    if json {
        let value = json!({
            "schema": SCHEMA,
            "worktree": context.worktree(), "branch": context.repo.branch(), "head": context.repo.head(),
            "snapshot": snapshot,
            "plan": {"status": plan.status, "files": plan.files, "notes": plan.notes, "unmapped": plan.unmapped},
            "targets": decisions,
            "active_runs": active.iter().map(run_brief).collect::<Vec<_>>(),
            "last_run": last.as_ref().map(run_brief),
            "resources": shared,
            "tasks": others,
            "lanes": lane_states,
            "pool_locks": pool_locks,
            "queue": {
                "entries": queued, "mine": own_entry, "processing": queue::processing(context),
                "paused": queue::paused(context),
                "oldest_wait_seconds": oldest.map(|(_, seconds)| seconds),
                "oldest_entry_id": oldest.map(|(entry, _)| &entry.id),
            },
            "warnings": warnings,
            "next": next,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(0);
    }
    for warning in &warnings {
        println!("! {warning}");
    }
    println!(
        "{} @ {} · {} changed files · plan {}",
        context.repo.branch(),
        context.repo.head(),
        plan.files,
        plan.status
    );
    if decisions.is_empty() {
        println!(
            "  nothing to check{}",
            if plan.notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", plan.notes.join(", "))
            }
        );
    }
    for decision in &decisions {
        println!(
            "  {} {:<40} {}",
            symbol(&decision.result),
            decision.target,
            describe(decision)
        );
    }
    if !plan.unmapped.is_empty() {
        println!(
            "  ? {} paths no check claims: {}",
            plan.unmapped.len(),
            preview(&plan.unmapped)
        );
    }
    if let Some(run) = &last {
        let when = match run.ended {
            Some(ended) => format!("{} ago", age(now() as i64 - ended)),
            None => format!("running for {}", age(now() as i64 - run.started)),
        };
        println!("last run: {} {} · {when}", run.id, run.state);
    }
    if !active.is_empty() {
        println!("running now:");
        for run in &active {
            let worktree = run.worktree.rsplit('/').next().unwrap_or(&run.worktree);
            let note = if run.note.is_empty() {
                String::new()
            } else {
                format!(" · {}", run.note)
            };
            println!(
                "  {} {} {} · {} · {} · {}{}",
                run.id,
                run.state,
                run.mode,
                worktree,
                run.agent,
                age(now() as i64 - run.started),
                note
            );
        }
    }
    if !others.is_empty() {
        println!("other tasks:");
        for info in &others {
            let name = std::path::Path::new(&info.worktree)
                .file_name()
                .map_or(info.worktree.clone(), |name| {
                    name.to_string_lossy().into_owned()
                });
            println!(
                "  {name}: {} ({} ago)",
                describe_task(info),
                age(now() as i64 - info.updated)
            );
        }
    }
    print_lanes(&lane_states);
    for (agent, status) in &pool_locks {
        println!("pool agent {agent}: {status}");
    }
    if !queued.is_empty() || own_entry.is_some() {
        println!(
            "merge queue ({} waiting or checked, processor {}):",
            queued.len(),
            processor_text(context)
        );
        if let Some((entry, seconds)) = oldest {
            println!(
                "  oldest: {} · {} waiting ({})",
                entry.branch,
                report::age(seconds),
                entry.id
            );
        }
        for entry in &queued {
            println!("  {}", queue::describe(entry));
        }
        if let Some(entry) = own_entry
            .as_ref()
            .filter(|entry| !queued.iter().any(|item| item.id == entry.id))
            .filter(|entry| now() as i64 - entry.updated < 86400)
        {
            println!("  ▸ yours: {}", queue::describe(entry));
        }
    }
    if let Some(shared) = &shared {
        let when = match shared.age {
            Some(age) if shared.refreshing => format!("{} ago, refreshing", report::age(age)),
            Some(age) => format!("{} ago", report::age(age)),
            None => "first snapshot is being taken".into(),
        };
        println!("resources ({when}):");
        for item in &shared.items {
            println!("  {}", resources::describe(item));
        }
    }
    print_next(&next);
    Ok(0)
}

fn stats(context: &Context, days: u64, json: bool) -> Result<i32> {
    let since = now() as i64 - (days * 86400) as i64;
    let stats = context.store.stats(since)?;
    let lane_times = lanes::times(since as f64);
    let pool_times = pool::queue_times(days).unwrap_or_default();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"schema": SCHEMA, "days": days, "stats": stats, "lanes": lane_times, "pool": pool_times})
            )?
        );
        return Ok(0);
    }
    let total: i64 = stats.runs_by_state.iter().map(|(_, count)| count).sum();
    let join = |items: &[(String, i64)]| {
        items
            .iter()
            .map(|(key, count)| format!("{key} {count}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!(
        "last {days} days: {total} runs ({})",
        join(&stats.runs_by_state)
    );
    println!("  by agent: {}", join(&stats.runs_by_agent));
    println!("  by mode: {}", join(&stats.runs_by_mode));
    let targets: i64 = stats.outcomes.iter().map(|(_, count, _)| count).sum();
    let reused = stats
        .outcomes
        .iter()
        .find(|(result, _, _)| result == "reused")
        .map_or(0, |(_, count, _)| *count);
    println!(
        "  targets: {targets}, reused {reused} ({}%)",
        if targets > 0 {
            reused * 100 / targets
        } else {
            0
        }
    );
    for (result, count, seconds) in &stats.outcomes {
        println!(
            "    {} {result}: {count}{}",
            symbol(result),
            if *seconds > 0 {
                format!(" · {}", age(*seconds))
            } else {
                String::new()
            }
        );
    }
    println!(
        "  time not spent thanks to reuse: {}",
        age(stats.saved_seconds)
    );
    println!(
        "  duplicate runs avoided (joined a running one): {}",
        stats.joined_runs
    );
    let ran: i64 = stats
        .outcomes
        .iter()
        .filter(|(result, _, _)| result == "passed" || result == "failed")
        .map(|(_, count, _)| count)
        .sum();
    if reused + ran > 0 {
        println!(
            "  cache hits: {}% ({reused} reused, {ran} ran)",
            reused * 100 / (reused + ran)
        );
    }
    let losses = &stats.losses;
    println!(
        "  time lost: {} · passed again on the same inputs {}× {} · finished in a dropped run and never reused {}× {}",
        age(losses.repeated_seconds + losses.discarded_seconds),
        losses.repeated,
        age(losses.repeated_seconds),
        losses.discarded,
        age(losses.discarded_seconds)
    );
    let merge = &stats.merge_wait;
    if merge.landed == 0 {
        println!("merge wait: nothing landed");
    } else {
        println!(
            "merge wait (queue add to the base): {} landed · avg {} · median {} · p90 {} · worst {}",
            merge.landed,
            age(merge.average),
            age(merge.median),
            age(merge.p90),
            age(merge.worst)
        );
    }
    print_lane_times(&lane_times);
    if !pool_times.is_empty() {
        println!("pool queue (wait for an agent avg/max · run avg/max):");
        for row in &pool_times {
            println!(
                "  {:<12} {:>5}× · wait {}/{} · run {}/{}",
                row.priority,
                row.count,
                age(row.wait_avg as i64),
                age(row.wait_max as i64),
                age(row.run_avg as i64),
                age(row.run_max as i64)
            );
        }
    }
    Ok(0)
}

fn plan_command(
    context: &mut Context,
    base: Option<&str>,
    paths_file: Option<&str>,
    json: bool,
) -> Result<i32> {
    let plan = match paths_file {
        None => plan::compute(&context.repo, &context.manifest, base)?,
        Some(file) => {
            let text = if file == "-" {
                std::io::read_to_string(std::io::stdin())?
            } else {
                std::fs::read_to_string(file).with_context(|| format!("read {file}"))?
            };
            let mut paths: Vec<String> = text
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect();
            paths.sort();
            paths.dedup();
            let base = base.unwrap_or(&context.repo.config.plan.base).to_owned();
            let before = context
                .repo
                .git(&["merge-base", &base, "HEAD"])
                .unwrap_or_default();
            plan::for_paths(&context.repo, &context.manifest, &paths, &before)?
        }
    };
    let files = context.repo.files()?;
    let sparse = context.repo.sparse()?;
    let snapshot = context.repo.snapshot()?;
    let decisions = plan
        .targets
        .iter()
        .map(|name| context.decide(&files, &sparse, &snapshot, name, false))
        .collect::<Result<Vec<_>>>()?;
    if json {
        // What each planned check runs.
        let runs: serde_json::Map<String, serde_json::Value> = plan
            .targets
            .iter()
            .filter_map(|name| {
                let target = context.manifest.targets.get(name)?;
                Some((name.clone(), target.declaration()["run"].clone()))
            })
            .collect();
        let value = json!({"schema": SCHEMA, "plan": plan, "targets": decisions, "run": runs});
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(0);
    }
    println!("plan {} · {} changed files", plan.status, plan.files);
    for (path, surfaces) in plan.mapped.iter().take(20) {
        println!("  {path} → {surfaces}");
    }
    if plan.mapped.len() > 20 {
        println!("  … {} more paths", plan.mapped.len() - 20);
    }
    for decision in &decisions {
        println!(
            "  {} {:<40} {}",
            symbol(&decision.result),
            decision.target,
            describe(decision)
        );
    }
    for note in &plan.notes {
        println!("  · {note}");
    }
    Ok(0)
}

fn log(context: &Context, reference: &str, target: Option<&str>, full: bool) -> Result<i32> {
    let run = context.reconcile(context.store.resolve(reference, &context.worktree())?)?;
    let mut lines = exec::read_log(&run.log);
    if let Some(linked) = &run.linked_log {
        lines.push(format!("── linked log: {linked}"));
        lines.extend(exec::read_log(linked));
    }
    if full {
        for line in &lines {
            println!("{line}");
        }
        return Ok(exit_code(&run));
    }
    let prefixes = &context.repo.config.run.progress_prefixes;
    if let Some(target) = target {
        let part = exec::segment(&lines, target, prefixes);
        if part.is_empty() {
            println!(
                "no output recorded for {target} in {} (log: {})",
                run.id, run.log
            );
        }
        for line in part {
            println!("{line}");
        }
        return Ok(exit_code(&run));
    }
    let targets = context.store.targets(&run.id)?;
    let failed: Vec<&RunTarget> = targets
        .iter()
        .filter(|target| target.result == "failed")
        .collect();
    if failed.is_empty() {
        println!("{} {}: no failed targets", run.id, run.state);
        if run.state != "passed" {
            println!("{}", report::first_error(&lines).unwrap_or_default());
        }
    }
    for target in failed {
        println!(
            "── {} (exit {})",
            target.target,
            target.exit.map_or("?".into(), |code| code.to_string())
        );
        let excerpt = target.first_error.clone().or_else(|| {
            report::first_error(&exec::failure_segment(&lines, &target.target, prefixes))
        });
        println!(
            "{}",
            excerpt.unwrap_or_else(|| "(no output captured)".into())
        );
    }
    match &run.linked_log {
        Some(linked) => println!(
            "── full log: {} and {linked} ({} lines)",
            run.log,
            lines.len()
        ),
        None => println!("── full log: {} ({} lines)", run.log, lines.len()),
    }
    Ok(exit_code(&run))
}

fn why(context: &mut Context, target: &str, base: Option<&str>, json: bool) -> Result<i32> {
    let plan = plan::compute(&context.repo, &context.manifest, base)?;
    let files = context.repo.files()?;
    let snapshot = context.repo.snapshot()?;
    let sparse = context.repo.sparse()?;
    let decision = context.decide(&files, &sparse, &snapshot, target, false)?;
    let declared = context.manifest.targets.get(target);
    let mut changed: Vec<String> = Vec::new();
    if decision.reason == "input_changed" {
        if let Some(entry) = declared.filter(|entry| entry.cache) {
            if let Some((_, detail)) = context.store.latest_evidence(target, "inputs")? {
                let before: Vec<(String, String)> =
                    serde_json::from_str(&detail).unwrap_or_default();
                let now = manifest::fingerprint(
                    &context.repo.root,
                    &files,
                    &sparse,
                    entry,
                    &context.repo.config.toolchain_files,
                )?
                .files;
                changed = now
                    .iter()
                    .filter(|item| !before.contains(item))
                    .map(|(path, _)| path.clone())
                    .collect();
                changed.extend(
                    before
                        .iter()
                        .filter(|(path, _)| !now.iter().any(|(other, _)| other == path))
                        .map(|(path, _)| format!("{path} (removed)")),
                );
            }
        } else if let Some((key, _)) = context.store.latest_evidence(target, "snapshot")? {
            changed = context.repo.changed_between(&key, &snapshot);
        }
    }
    let selected = plan.targets.iter().any(|name| name == target);
    let owned: Vec<&String> = plan
        .mapped
        .iter()
        .filter(|(_, surfaces)| surfaces.contains(&format!("target:{target}")))
        .map(|(path, _)| path)
        .collect();
    if json {
        let value = json!({
            "schema": SCHEMA, "target": target, "selected": selected, "declared": declared.is_some(),
            "cache": declared.is_some_and(|entry| entry.cache),
            "resources": declared.map(|entry| entry.resources.clone()).unwrap_or_default(), "owned_changed_paths": owned,
            "decision": decision, "changed_since_last_pass": changed,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(0);
    }
    println!(
        "{target}: {}",
        if selected {
            "needed by the current changes"
        } else {
            "not selected by the plan"
        }
    );
    if let Some(description) = declared.and_then(|entry| entry.description.as_deref()) {
        println!("  {description}");
    }
    if let Some(entry) = declared.filter(|entry| !entry.resources.is_empty()) {
        println!("  resources: {}", entry.resources.join(", "));
    }
    for (key, value) in declared
        .map(|entry| &entry.extensions)
        .into_iter()
        .flatten()
    {
        println!("  {key}: {value}");
    }
    if !owned.is_empty() {
        println!(
            "  owns changed paths: {}",
            preview(&owned.iter().map(|path| (*path).clone()).collect::<Vec<_>>())
        );
    }
    match declared {
        Some(entry) if entry.cache => println!(
            "  declared with cache: reused while its {} input globs are unchanged",
            entry.inputs.len() + entry.extra_inputs.len()
        ),
        Some(_) => {
            println!("  declared without cache: reused only for the identical source snapshot")
        }
        None => {
            println!("  not declared in citrus.ci: reused only for the identical source snapshot")
        }
    }
    println!("  {} {}", symbol(&decision.result), describe(&decision));
    if !changed.is_empty() {
        println!(
            "  changed since the last PASS ({}): {}",
            changed.len(),
            preview(&changed)
        );
    }
    Ok(0)
}

fn run_brief(run: &Run) -> Value {
    json!({
        "id": run.id, "state": run.state, "mode": run.mode, "note": run.note, "agent": run.agent,
        "worktree": run.worktree, "seconds": run.ended.unwrap_or(now() as i64) - run.started,
    })
}

fn symbol(result: &str) -> &'static str {
    match result {
        "passed" | "recovered" => "✓",
        "reused" => "≡",
        "failed" => "✗",
        "running" | "queued" | "waiting" | "joined" => "…",
        "pending" => "○",
        "cancelled" | "not_run" => "–",
        _ => "?",
    }
}

fn describe(target: &RunTarget) -> String {
    let reason = match target.reason.as_str() {
        "inputs_unchanged" => "proven: declared inputs unchanged",
        "same_snapshot" => "proven: identical sources passed",
        "carried_over" => "proven: passed before integration, incoming changes do not touch it",
        "no_evidence" => "needed: never passed",
        "input_changed" => "needed: inputs changed since the last pass",
        "evidence_expired" => "needed: last pass is too old",
        "forced" => "needed: --force",
        "ran" => "",
        "suite_passed" => "passed with the suite",
        "suite_failed" => "not run: the suite stopped earlier",
        "suite_error" => "the suite failed outside its targets",
        "planned_by_suite" => "",
        "process_lost" => "unknown: worker disappeared",
        "cancelled" => "cancelled",
        other => other,
    };
    match &target.evidence_run {
        Some(run) if target.result == "reused" => format!("{reason} ({run})"),
        _ if target.result == "running" => "running".into(),
        _ => reason.to_owned(),
    }
}

fn seconds(target: &RunTarget) -> String {
    target
        .seconds
        .map(|seconds| format!(" {}", age(seconds)))
        .unwrap_or_default()
}

fn preview(items: &[String]) -> String {
    let shown: Vec<&str> = items.iter().take(5).map(String::as_str).collect();
    if items.len() > 5 {
        format!("{} … +{}", shown.join(", "), items.len() - 5)
    } else {
        shown.join(", ")
    }
}

fn print_next(next: &[String]) {
    if !next.is_empty() {
        println!("next: {}", next.join(" · "));
    }
}

/// `citrus` alone: where things stand and what can be done here.
fn overview(context: &mut Context, json: bool) -> Result<i32> {
    let plan = plan::compute(&context.repo, &context.manifest, None).ok();
    let (mut needed, mut proven) = (0, 0);
    if let Some(plan) = &plan {
        let files = context.repo.files()?;
        let sparse = context.repo.sparse()?;
        let snapshot = context.repo.snapshot()?;
        for name in &plan.targets {
            match context
                .decide(&files, &sparse, &snapshot, name, false)?
                .result
                .as_str()
            {
                "reused" => proven += 1,
                _ => needed += 1,
            }
        }
    }
    let running = context.store.active()?.len();
    let catalog = &context.repo.config.catalog;
    let commands = [
        (
            "citrus status",
            "what the current changes need, what is proven, who runs what",
        ),
        (
            "citrus run",
            "run what is not proven yet (citrus wait last after a lost session)",
        ),
        ("citrus log last", "first error of the last failed run"),
        ("citrus why <check>", "why a check is needed or not reused"),
        (
            "citrus integrate [--push]",
            "merge the base, keep what is still proven, recheck the rest",
        ),
        (
            "citrus queue add [--release <unit>]",
            "land the committed branch through the merge queue, then release",
        ),
        (
            "citrus tasks",
            "every worktree: branch, unmerged commits, runs, what it does; agreements",
        ),
        (
            "citrus task <title> [--blocked … --needs …]",
            "say what this worktree does and what blocks it",
        ),
        (
            "citrus agree <key> --terms … --reopen … --evidence …",
            "record who does what between tasks",
        ),
        (
            "citrus version reserve <start> --scope …",
            "hold a release version for this commit",
        ),
        ("citrus targets", "declared checks and their last result"),
        ("citrus doctor", "is this repository set up correctly"),
        (
            "citrus disk [--trim] [--remove-idle DAYS]",
            "free space and the target of every worktree; clean idle build caches",
        ),
    ];
    if json {
        let value = json!({
            "schema": SCHEMA,
            "branch": context.repo.branch(), "head": context.repo.head(),
            "needed": needed, "proven": proven, "running": running,
            "declared_checks": context.manifest.targets.keys().collect::<Vec<_>>(),
            "commands": commands.iter().map(|(command, purpose)| json!({"command": command, "purpose": purpose})).collect::<Vec<_>>(),
            "catalog": catalog,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(0);
    }
    println!(
        "{} @ {} · {needed} checks needed, {proven} proven · {running} runs in progress",
        context.repo.branch(),
        context.repo.head()
    );
    println!("\nchecks:");
    for (command, purpose) in commands {
        println!("  {command:<32} {purpose}");
    }
    if !catalog.is_empty() {
        let mut groups: Vec<&str> = catalog.iter().map(|entry| entry.group.as_str()).collect();
        groups.dedup();
        let mut seen = Vec::new();
        for group in groups {
            if seen.contains(&group) {
                continue;
            }
            seen.push(group);
            println!(
                "\n{}:",
                if group.is_empty() {
                    "this repository"
                } else {
                    group
                }
            );
            for entry in catalog.iter().filter(|entry| entry.group == group) {
                println!("  {:<32} {}", entry.command, entry.description);
            }
        }
    }
    println!(
        "\nnext: {}",
        if needed > 0 {
            "citrus run"
        } else {
            "citrus status"
        }
    );
    Ok(0)
}

/// `git push HEAD:<branch>` without force; remote failures are retried after
/// 2, 4, 8 and 16 seconds.
fn push_with_retries(
    context: &Context,
    remote: &str,
    branch: &str,
) -> Result<std::process::Output> {
    let mut delay = 2;
    loop {
        let output = crate::repo::git()
            .arg("-C")
            .arg(&context.repo.root)
            .args([
                "push",
                "--quiet",
                "--no-force",
                "--no-follow-tags",
                "--recurse-submodules=no",
                remote,
                &format!("HEAD:{branch}"),
            ])
            .output()?;
        let error = String::from_utf8_lossy(&output.stderr);
        if output.status.success() || !integrate::transient_push_error(&error) || delay > 16 {
            return Ok(output);
        }
        eprintln!(
            "citrus: the remote failed ({}); retrying the push in {delay}s",
            error
                .lines()
                .find(|line| line.contains("remote"))
                .unwrap_or("error")
                .trim()
        );
        std::thread::sleep(std::time::Duration::from_secs(delay));
        delay *= 2;
    }
}

fn integrate_command(
    context: &mut Context,
    base: Option<String>,
    push: bool,
    run_checks: bool,
    releases: &[String],
    json: bool,
) -> Result<i32> {
    let base = base.unwrap_or_else(|| context.repo.config.plan.base.clone());
    if push {
        return integrate_through_queue(context, &base, releases, json);
    }
    for attempt in 1..=3 {
        let result = integrate::integrate(context, &base)?;
        if !json {
            match result.outcome.as_str() {
                "up_to_date" => println!("{base}: nothing new to merge"),
                "conflict" => {
                    println!(
                        "✗ merging {base} conflicts in {} files:",
                        result.conflicts.len()
                    );
                    for path in &result.conflicts {
                        println!("    {path}");
                    }
                    print_next(&[
                        "resolve the files, git add, git commit".into(),
                        "citrus integrate".into(),
                    ]);
                }
                _ => {
                    println!(
                        "merged {base}: {} commits, {} changed paths",
                        result.incoming_commits,
                        result.incoming_paths.len()
                    );
                    if !result.carried.is_empty() {
                        println!(
                            "  ≡ still proven (incoming changes do not touch them): {}",
                            preview(&result.carried)
                        );
                    }
                    if !result.reselected.is_empty() {
                        println!(
                            "  ○ selected again by incoming changes: {}",
                            preview(&result.reselected)
                        );
                    }
                    if !result.carry_note.is_empty() {
                        println!("  ! {}", result.carry_note);
                    }
                }
            }
        }
        if result.outcome == "conflict" {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "integration": result, "next": ["resolve the files, git add, git commit", "citrus integrate"]})
                    )?
                );
            }
            return Ok(1);
        }
        // The merge may have moved the pin: the checks run with that Citrus.
        if result.outcome != "up_to_date" {
            pin::follow()?;
        }
        let mut run_value = Value::Null;
        if run_checks {
            // An integration's checks go before agents' checks in the pool.
            if std::env::var_os("CITRUS_RUN_PRIORITY").is_none() {
                // SAFETY: set before any thread of this command starts.
                unsafe { std::env::set_var("CITRUS_RUN_PRIORITY", "10") };
            }
            let run = context.start(&Request {
                targets: Vec::new(),
                base: None,
                mode: Mode::Auto,
                key: None,
                force: false,
                jobs: std::env::var("CITRUS_JOBS")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_else(default_jobs)
                    .max(1),
                priority: None,
                paths: None,
            })?;
            let run = if run.finished() {
                run
            } else {
                wait_for(context, &run.id, json)?
            };
            if json {
                run_value = json!({"id": run.id, "state": run.state, "targets": context.store.targets(&run.id)?});
            } else {
                emit_run(context, &run, false)?;
            }
            if run.state != "passed" {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &json!({"schema": SCHEMA, "integration": result, "run": run_value, "pushed": false})
                        )?
                    );
                }
                return Ok(exit_code(&run).max(1));
            }
        }
        if !push {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "integration": result, "run": run_value, "pushed": false})
                    )?
                );
            } else if result.outcome != "up_to_date" || run_checks {
                print_next(&["citrus integrate --push".into()]);
            }
            return Ok(0);
        }
        let (remote, branch) = integrate::split_base(context, &base);
        let Some(remote) = remote else {
            anyhow::bail!("--push needs a remote base such as origin/main, not {base}");
        };
        let pushed = push_with_retries(context, &remote, &branch)?;
        if pushed.status.success() {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "integration": result, "run": run_value, "pushed": true})
                    )?
                );
            } else {
                println!("✓ pushed {} to {base}", context.repo.head());
            }
            return Ok(0);
        }
        let error = String::from_utf8_lossy(&pushed.stderr);
        if !integrate::base_moved(&error) {
            anyhow::bail!("git push failed: {}", error.trim());
        }
        if !json {
            println!("{base} moved while checking (attempt {attempt}); integrating again");
        }
    }
    anyhow::bail!("{base} kept moving; run citrus integrate --push again")
}

/// `integrate --push`: merge the base here (conflicts are resolved where the
/// work is, and proven checks are carried), then land through the queue.
fn integrate_through_queue(
    context: &mut Context,
    base: &str,
    releases: &[String],
    json: bool,
) -> Result<i32> {
    let releases = queue::parse_releases(context, releases)?;
    let result = integrate::integrate(context, base)?;
    if result.outcome == "conflict" {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &json!({"schema": SCHEMA, "integration": result, "pushed": false, "next": ["resolve the files, git add, git commit", "citrus integrate --push"]})
                )?
            );
        } else {
            println!(
                "✗ merging {base} conflicts in {} files:",
                result.conflicts.len()
            );
            for path in &result.conflicts {
                println!("    {path}");
            }
            print_next(&[
                "resolve the files, git add, git commit".into(),
                "citrus integrate --push".into(),
            ]);
        }
        return Ok(1);
    }
    if result.outcome != "up_to_date" {
        // The merge may have moved the pin: the queue is driven by that Citrus.
        pin::follow()?;
        if !json {
            println!(
                "merged {base}: {} commits; carried: {}",
                result.incoming_commits,
                preview(&result.carried)
            );
        }
    }
    let mut submission = Some(queue::lock_submission(&context.repo.state_dir())?);
    let source = queue::prepare_add(context, base, &mut submission)?;
    let (entry, _) = queue::add(context, source, &releases, false, false)?;
    drop(submission);
    if !json {
        println!("queued {}", queue::describe(&entry));
    }
    let entry = queue::wait(context, &entry.id, false)?;
    let landed = entry.landed();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": SCHEMA, "integration": result, "queue": entry, "pushed": landed,
                "next": if landed { Vec::<String>::new() } else { vec![format!("citrus log {}", entry.run), "citrus queue add --retry".into()] },
            }))?
        );
    } else if landed {
        println!(
            "✓ {} landed on {base} as {} ({}){}",
            entry.id,
            &entry.merged[..12.min(entry.merged.len())],
            report::compact_utc(entry.ended.unwrap_or(now() as i64) as u64),
            if entry.releases.is_empty() {
                String::new()
            } else {
                format!(
                    "; releasing {} (citrus queue wait --release)",
                    entry.releases
                )
            }
        );
    } else {
        println!("✗ {}", queue::describe(&entry));
    }
    Ok(if landed { 0 } else { 1 })
}

fn emit_queue(entry: &state::QueueEntry, next: Vec<String>, json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"schema": SCHEMA, "queue": entry, "next": next}))?
        );
    } else {
        println!("{}", queue::describe(entry));
        print_next(&next);
    }
    Ok(())
}

fn queue_exit_code(entry: &state::QueueEntry) -> i32 {
    match entry.state.as_str() {
        "failed" | "conflict" | "release_failed" => 1,
        "cancelled" => 3,
        _ => 0,
    }
}

/// The processor in a word; paused, also why.
fn processor_text(context: &Context) -> String {
    let working = if queue::processing(context) {
        "working"
    } else {
        "idle"
    };
    match queue::paused(context) {
        Some(reason) => format!("{working}, paused: {reason}"),
        None => working.to_owned(),
    }
}

fn print_queue_state(context: &Context, json: bool) -> Result<i32> {
    if json {
        let value = json!({
            "schema": SCHEMA, "processing": queue::processing(context),
            "paused": queue::paused(context),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("queue · processor {}", processor_text(context));
    }
    Ok(0)
}

fn queue_command(
    context: &mut Context,
    action: Option<QueueAction>,
    mut submission: Option<std::fs::File>,
    json: bool,
) -> Result<i32> {
    let base = context.repo.config.plan.base.clone();
    let here = context.worktree();
    let entry_of = |context: &Context, reference: Option<String>| -> Result<state::QueueEntry> {
        match reference {
            Some(id) => context
                .store
                .queue_entry(&id)?
                .with_context(|| format!("no queue entry {id}")),
            None => context
                .store
                .queue_of(&here)?
                .context("this worktree queued nothing yet: citrus queue add"),
        }
    };
    match action.unwrap_or(QueueAction::List { all: false }) {
        QueueAction::Add {
            pr,
            release,
            base: given,
            wait,
            wait_release,
            retry,
            solo,
            task,
        } => {
            if !pr.is_empty() {
                let mut seen = std::collections::BTreeSet::new();
                let pr: Vec<u64> = pr
                    .into_iter()
                    .filter(|number| seen.insert(*number))
                    .collect();
                ensure!(
                    pr.len() == 1 || task.is_none(),
                    "--task goes with one PR: each of several moves the tasks of the issues it closes"
                );
                let releases = queue::parse_releases(context, &release)?;
                let tracked = task
                    .map(|task| context.board()?.work_resolve(&task))
                    .transpose()?;
                if let Some(tracked) = &tracked {
                    ensure_open(tracked)?;
                }
                let added = queue::add_prs(context, &pr, &releases, retry, solo)?;
                let mut entries = Vec::new();
                for (entry, closes) in added {
                    // The task named, else the open tasks of the issues the PR closes.
                    let mut linked = Vec::new();
                    match &tracked {
                        Some(tracked) => linked.push(tracked.clone()),
                        None => {
                            for issue in &closes {
                                linked.extend(context.board()?.work_linked("issue", issue)?);
                            }
                        }
                    }
                    for tracked in &linked {
                        link_queue_entry(context, &tracked.id, &entry)?;
                    }
                    if !json && !linked.is_empty() {
                        let ids: Vec<&str> = linked.iter().map(|task| task.id.as_str()).collect();
                        println!("tasks: {}", ids.join(", "));
                    }
                    entries.push(entry);
                }
                if entries.len() > 1 {
                    if wait || wait_release {
                        for entry in &mut entries {
                            *entry = queue::wait(context, &entry.id, wait_release)?;
                        }
                    }
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(
                                &json!({"schema": SCHEMA, "entries": entries, "next": ["citrus queue"]})
                            )?
                        );
                    } else {
                        for entry in &entries {
                            println!("{}", queue::describe(entry));
                        }
                        print_next(&["citrus queue".to_owned()]);
                    }
                    let codes: Vec<i32> = entries.iter().map(queue_exit_code).collect();
                    return Ok(if codes.contains(&1) {
                        1
                    } else {
                        codes.into_iter().max().unwrap_or(0)
                    });
                }
                let entry = entries.remove(0);
                if wait || wait_release {
                    let kind = if wait_release {
                        WaitKind::QueueRelease
                    } else {
                        WaitKind::Queue
                    };
                    return await_state(context, kind, &entry.id, json);
                }
                emit_queue(
                    &entry,
                    vec![format!("citrus queue wait {}", entry.id)],
                    json,
                )?;
                return Ok(queue_exit_code(&entry));
            }
            let releases = queue::parse_releases(context, &release)?;
            let base = given.unwrap_or(base);
            // The task first: a closed or unknown one queues nothing.
            let tracked = task
                .map(|task| context.board()?.work_resolve(&task))
                .transpose()?;
            if let Some(tracked) = &tracked {
                ensure_open(tracked)?;
            }
            let source = queue::prepare_add(context, &base, &mut submission)?;
            if let Some(tracked) = &tracked {
                ensure_open(&context.board()?.work_resolve(&tracked.id)?)?;
            }
            let previous = context.store.queue_of(&here)?;
            let (entry, inserted) = queue::add(context, source, &releases, retry, solo)?;
            match tracked {
                Some(tracked) => link_queue_entry(context, &tracked.id, &entry)?,
                // A new entry carries on for the task of this worktree's
                // previous entry only when it is the same branch trying again:
                // that entry did not land and the task is not past the queue.
                // A reused worktree's other branch is not that task's.
                None => {
                    if let Some(previous) = previous.filter(|previous| previous.id != entry.id) {
                        let retry = previous.branch == entry.branch
                            && matches!(
                                previous.state.as_str(),
                                "queued" | "cancelled" | "failed" | "conflict"
                            );
                        for tracked in context
                            .board()?
                            .work_linked("queue", &context.work_value(&previous.id)?)?
                        {
                            if retry
                                && work::step_rank(&tracked.step) <= work::step_rank("in-queue")
                            {
                                link_queue_entry(context, &tracked.id, &entry)?;
                            } else {
                                eprintln!(
                                    "citrus: {} follows {} ({}), not this entry; if it is that task's: citrus queue add --task {}",
                                    tracked.id, previous.id, previous.branch, tracked.id
                                );
                            }
                        }
                    }
                }
            }
            if !inserted && !json {
                println!("already queued (the same commit):");
            }
            if !entry.solo
                && !entry.settled()
                && let Err(error) = batch::queue_hint(context, &entry)
            {
                eprintln!("citrus: batch hint unavailable: {error:#}");
            }
            if wait || wait_release {
                let kind = if wait_release {
                    WaitKind::QueueRelease
                } else {
                    WaitKind::Queue
                };
                return await_state(context, kind, &entry.id, json);
            }
            emit_queue(
                &entry,
                vec![
                    format!("citrus queue wait {}", entry.id),
                    "citrus status".into(),
                ],
                json,
            )?;
            Ok(queue_exit_code(&entry))
        }
        QueueAction::List { all } => {
            let since = now() as i64 - if all { 7 * 86400 } else { 86400 };
            let entries = context.store.queue_recent(since)?;
            let oldest = queue::oldest(&entries, now() as i64);
            let processing = queue::processing(context);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "schema": SCHEMA, "processing": processing, "paused": queue::paused(context),
                        "queue": entries,
                        "oldest_wait_seconds": oldest.map(|(_, seconds)| seconds),
                        "oldest_entry_id": oldest.map(|(entry, _)| &entry.id),
                    }))?
                );
                return Ok(0);
            }
            println!("queue · {} · processor {}", base, processor_text(context));
            for entry in &entries {
                println!(
                    "  {}{}",
                    if entry.worktree == here { "▸ " } else { "" },
                    queue::describe(entry)
                );
            }
            if entries.is_empty() {
                println!(
                    "  nothing queued in the last {}",
                    if all { "week" } else { "day" }
                );
            }
            Ok(0)
        }
        QueueAction::Wait { entry, release } => {
            let entry = entry_of(context, entry)?;
            let kind = if release {
                WaitKind::QueueRelease
            } else {
                WaitKind::Queue
            };
            await_state(context, kind, &entry.id, json)
        }
        QueueAction::Cancel { entry } => {
            let entry = entry_of(context, entry)?;
            if !queue::cancel(context, &entry.id)? {
                let entry = entry_of(context, Some(entry.id))?;
                anyhow::bail!(
                    "{} is {}: only a waiting entry leaves the queue, or one whose processor stopped",
                    entry.id,
                    entry.state
                );
            }
            let entry = entry_of(context, Some(entry.id))?;
            queue::publish_pr_status(context, &entry);
            emit_queue(&entry, Vec::new(), json)?;
            Ok(0)
        }
        QueueAction::Pause { reason } => {
            queue::pause::set(&context.repo.state_dir(), &reason.join(" "))?;
            print_queue_state(context, json)
        }
        QueueAction::Resume => {
            queue::pause::clear(&context.repo.state_dir())?;
            if !context.store.queue_in(queue::READY_STATES)?.is_empty() {
                queue::ensure_processor(context)?;
            }
            print_queue_state(context, json)
        }
        QueueAction::Work => {
            queue::work(context)?;
            Ok(0)
        }
    }
}

fn evidence_command(action: &EvidenceAction, json: bool) -> Result<i32> {
    match action {
        EvidenceAction::Archive { days } => {
            let keep = match (evidence::Keep::load()?, days) {
                (Some(keep), days) => evidence::Keep {
                    days: days.unwrap_or(keep.days),
                    ..keep
                },
                (None, Some(days)) => evidence::Keep {
                    days: *days,
                    dir: evidence::Keep::default_dir(&evidence::home()?),
                },
                (None, None) => anyhow::bail!(
                    "~/.config/citrus/evidence-days does not say how many days to keep: pass --days"
                ),
            };
            let evidence::Pass { done, failed } = evidence::archive_all(&keep, &|| false)?;
            if json {
                let files: Vec<Value> = done
                    .iter()
                    .map(|one| json!({"schema": one.schema, "file": one.file, "rows": one.rows}))
                    .collect();
                println!(
                    "{}",
                    json!({"schema": SCHEMA, "archived": files, "failed": failed})
                );
            } else if done.is_empty() && failed.is_empty() {
                println!("nothing is older than {} days", keep.days);
            }
            if !json {
                for one in &done {
                    println!(
                        "{} rows of {} in {}",
                        one.rows,
                        one.schema,
                        one.file.display()
                    );
                }
                for line in &failed {
                    eprintln!("citrus: {line}");
                }
            }
            if !failed.is_empty() {
                return Ok(1);
            }
        }
        EvidenceAction::Restore { file, into } => {
            let (restored, rows) = evidence::restore(file, into.as_deref())?;
            if json {
                println!(
                    "{}",
                    json!({"schema": SCHEMA, "restored": restored, "rows": rows})
                );
            } else {
                println!("{restored} of {rows} rows put back; the others were there");
            }
        }
    }
    Ok(0)
}

fn tasks_command(context: &Context, all: bool, base: Option<String>, json: bool) -> Result<i32> {
    let base = base.unwrap_or_else(|| context.repo.config.plan.base.clone());
    let tasks = tasks::list(context, &base)?;
    let shown: Vec<&tasks::Task> = tasks
        .iter()
        .filter(|task| all || tasks::active(task))
        .collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"schema": SCHEMA, "base": base, "total": tasks.len(), "tasks": shown, "agreements": context.store.agreements()?})
            )?
        );
        return Ok(0);
    }
    println!(
        "{} of {} worktrees{} · base {base}",
        shown.len(),
        tasks.len(),
        if all {
            ""
        } else {
            " with activity (--all for every one)"
        }
    );
    for task in shown {
        let ahead = match (task.ahead, task.behind) {
            (Some(ahead), Some(behind)) => format!("+{ahead}/-{behind}"),
            _ => "?".into(),
        };
        let idle = task.idle.map(age).unwrap_or_default();
        let run = match (&task.last_run_state, task.running) {
            (_, true) => " · running".to_owned(),
            (Some(state), _) => format!(" · last run {state}"),
            _ => String::new(),
        };
        let marker = if task.current {
            "▸"
        } else if task.missing {
            "✗"
        } else {
            " "
        };
        println!(
            "{marker} {:<36} {:<34} {ahead:>9} · {idle}{run}",
            task.name, task.branch
        );
        if let Some(info) = &task.info {
            println!("      {} — {}", describe_task(info), info.agent);
        }
        if let Some(entry) = &task.queue {
            println!("      queue: {entry}");
        }
    }
    let agreements = context.store.agreements()?;
    if !agreements.is_empty() {
        println!("agreements:");
        for agreement in &agreements {
            println!(
                "  {} (revision {}, {}): {}",
                agreement.key, agreement.revision, agreement.owner, agreement.terms
            );
            println!("      reopen: {}", agreement.reopen);
        }
    }
    Ok(0)
}

/// `citrus works`: tracked work as stored (nothing is brought up to date);
/// held work (deferred, waiting) only with `--all` or as `only` asks.
fn works_command(
    context: &Context,
    all: bool,
    only: Option<work::Hold>,
    turn: Option<&str>,
    json: bool,
) -> Result<i32> {
    let tasks = context.board()?.work_tasks(all)?;
    let open = work::open_map(&tasks);
    let at = now() as i64;
    let works: Vec<(&state::WorkTask, Option<work::Hold>)> = tasks
        .iter()
        .map(|task| (task, work::hold(task, &open, at)))
        .filter(|(_, hold)| match &only {
            Some(only) => hold.as_ref() == Some(only),
            None => all || hold.is_none(),
        })
        .filter(|(task, _)| turn.is_none_or(|turn| task.turn == turn && task.closed.is_none()))
        .collect();
    if json {
        let mut issues: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for (task, issue) in context.board()?.work_link_values("issue")? {
            issues.insert(task, issue);
        }
        let works: Vec<Value> = works
            .iter()
            .map(|(task, hold)| {
                let mut value = held_json(task, hold.as_ref(), &open)?;
                value["issue"] = json!(issues.get(&task.id));
                Ok(value)
            })
            .collect::<Result<_>>()?;
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"schema": SCHEMA, "works": works}))?
        );
    } else if works.is_empty() {
        println!(
            "no tracked work{}",
            match only {
                Some(work::Hold::Deferred) => " deferred",
                Some(work::Hold::Waiting) => " waiting",
                None if all => "",
                None => " open",
            }
        );
    } else {
        for (task, hold) in &works {
            let mut line = work::describe(task);
            match hold {
                Some(work::Hold::Deferred) => line.push_str(&format!(
                    " · deferred {}: {}",
                    task.deferred_until.map_or_else(
                        || "with no date".to_owned(),
                        |until| format!("until {}", work::date(until))
                    ),
                    task.deferred_reason
                )),
                Some(work::Hold::Waiting) => line.push_str(&format!(
                    " · waits for {}",
                    work::waiting_on(task, &open).join(", ")
                )),
                None => {}
            }
            println!("{line}");
        }
    }
    Ok(0)
}

/// A task as `works --json` gives it: as stored, with `hold` (deferred,
/// waiting or null), `waiting_for` (the tasks it still waits for) and
/// `issue` (its newest linked GitHub issue or null).
fn held_json(
    task: &state::WorkTask,
    hold: Option<&work::Hold>,
    open: &std::collections::HashMap<String, &state::WorkTask>,
) -> Result<Value> {
    let mut value = serde_json::to_value(task)?;
    value["hold"] = serde_json::to_value(hold)?;
    value["waiting_for"] = json!(work::waiting_on(task, open));
    Ok(value)
}

/// Held work whose time came is open again (`work::wake`) and, on the tick
/// (`always`), finished work closes (`work::sweep`); the lines go to
/// the budget's `notify` command, the lead's alerts. Only where that
/// command is configured unless `always`: a machine that cannot tell the
/// lead leaves the waking to one that can (held work whose time came counts
/// as open everywhere meanwhile). Failures are warnings: reading work must
/// not fail on them.
fn wake_held(context: &Context, config: Option<&std::path::Path>, always: bool) {
    let notify = budget::Config::load(config)
        .map(|(config, _)| config.notify)
        .unwrap_or_default();
    if notify.is_empty() && !always {
        return;
    }
    // The tick first closes what its facts finished, so work waiting for it
    // wakes on this same pass.
    let mut closed = Vec::new();
    if always {
        match work::sweep(context) {
            Ok(lines) => closed = lines,
            Err(error) => eprintln!("citrus: finished work not closed: {error:#}"),
        }
    }
    let lines = match context.board().and_then(work::wake) {
        Ok(lines) => closed.into_iter().chain(lines).collect::<Vec<_>>(),
        Err(error) => {
            eprintln!("citrus: held work not woken: {error:#}");
            return;
        }
    };
    if lines.is_empty() || notify.is_empty() {
        return;
    }
    let text = format!("{}\n", lines.join("\n"));
    if let Err(error) = budget::tell(&notify, &text, std::time::Duration::from_secs(60)) {
        eprintln!(
            "citrus: the lead was not told ({}): {error:#}",
            lines.join("; ")
        );
    }
}

/// `citrus works --stuck`: open work brought up to date, and what of it
/// nobody moves; a task that cannot be read is named and skipped.
fn stuck_command(
    context: &Context,
    limits: work::Limits,
    turn: Option<&str>,
    exit_code: bool,
    json: bool,
) -> Result<i32> {
    let mut found = Vec::new();
    let mut errors = Vec::new();
    let ancestry = work::Ancestry::default();
    let tasks = context.board()?.work_tasks(false)?;
    let open = work::open_map(&tasks);
    let at = now() as i64;
    for task in tasks
        .iter()
        .filter(|task| work::hold(task, &open, at).is_none())
    {
        let task = task.clone();
        let id = task.id.clone();
        let result = work::refresh(context, task, &ancestry)
            .and_then(|(task, progress)| work::stuck(context, &task, &progress, limits));
        match result {
            Ok(stuck) => found.extend(
                stuck
                    .into_iter()
                    .filter(|stuck| turn.is_none_or(|turn| stuck.to == turn)),
            ),
            Err(error) => errors.push(format!("{id}: {error:#}")),
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"schema": SCHEMA, "stuck": found, "errors": errors})
            )?
        );
    } else {
        for error in &errors {
            println!("! {error}");
        }
        if found.is_empty() {
            println!("nothing stuck");
        }
        for stuck in &found {
            println!(
                "{} {}{} → {}: {}",
                stuck.task,
                stuck.kind,
                if stuck.card.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", stuck.card)
                },
                stuck.to,
                stuck.text
            );
        }
    }
    Ok(if exit_code && !found.is_empty() { 1 } else { 0 })
}

/// Follow `entry` from task `id`: the entry, its branch and worktree, its
/// units; the turn is Citrus's while the entry waits.
fn link_queue_entry(context: &Context, id: &str, entry: &state::QueueEntry) -> Result<()> {
    let store = context.board()?;
    // The link first (asking again changes nothing), then the step: an
    // interrupted call leaves the entry linked, and the next read moves it.
    // An entry of another repository than the board's names its schema, and
    // where its merges are on this machine.
    let value = context.work_value(&entry.id)?;
    if value != entry.id {
        store.work_link(
            id,
            "repo",
            &work::repo_link(&context.store.schema, &context.repo.common),
        )?;
    }
    store.work_link(id, "queue", &value)?;
    store.work_modify(id, &exec::agent(), |task| {
        anyhow::ensure!(task.closed.is_none(), "{} is closed", task.id);
        work::add_units(
            task,
            entry.release_units().into_iter().map(|(unit, _)| unit),
        );
        if work::step_rank(&task.step) <= work::step_rank("in-queue") {
            task.step = "in-queue".into();
            task.turn = "citrus".into();
        }
        Ok(format!("queued {} ({})", entry.id, entry.branch))
    })?;
    store.work_link(id, "worktree", &entry.worktree)?;
    if !entry.branch.is_empty() && entry.branch != "(detached)" {
        store.work_link(id, "branch", &entry.branch)?;
    }
    Ok(())
}

/// Units named on the command line, checked against the declared release units.
fn release_units(context: &mut Context, units: &[String]) -> Result<Vec<String>> {
    Ok(queue::parse_releases(context, units)?
        .split(',')
        .filter(|item| !item.is_empty())
        .map(|item| item.split(':').next().unwrap_or(item).to_owned())
        .collect())
}

fn ensure_open(task: &state::WorkTask) -> Result<()> {
    anyhow::ensure!(
        task.closed.is_none(),
        "{} is closed: nothing more happens to it",
        task.id
    );
    Ok(())
}

/// Commands that read tracked work, releases, Git and the database, never the project's
/// checks: compiling the whole configuration cost each call seconds of CPU, and
/// agents make dozens at once. Naming a release unit does need it.
fn board_only(command: &Command) -> bool {
    match command {
        Command::Works { .. }
        | Command::Tasks { .. }
        | Command::Release {
            action: None | Some(ReleaseAction::List),
        } => true,
        Command::Work { action } => match action {
            WorkAction::New { units, .. } | WorkAction::Link { units, .. } => units.is_empty(),
            _ => true,
        },
        _ => false,
    }
}

fn work_action(context: &mut Context, action: WorkAction, json: bool) -> Result<i32> {
    let agent = exec::agent();
    let store_task = match action {
        WorkAction::New {
            title,
            id,
            card,
            issue,
            turn,
            units,
            about,
            approve,
            priority,
            kind,
            estimate,
        } => {
            let title = title.join(" ");
            if let Some(priority) = &priority {
                budget::check_priority(priority)?;
            }
            if let Some(kind) = &kind {
                work::check_name("a kind", kind)?;
            }
            if let Some(estimate) = estimate {
                anyhow::ensure!(
                    (0.0..=100.0).contains(&estimate),
                    "an estimate is a percent"
                );
            }
            work::check_title(&title)?;
            work::check_turn(&turn)?;
            if let Some(card) = &card {
                work::check_name("a card", card)?;
            }
            if let Some(issue) = &issue {
                work::check_issue(issue)?;
            }
            if let Some(about) = &about {
                work::check_text(about)?;
            }
            let units = release_units(context, &units)?;
            let at = now() as i64;
            let task = state::WorkTask {
                id: work::new_id(id.as_deref())?,
                title: title.trim().to_owned(),
                card: card.unwrap_or_default(),
                step: "open".into(),
                turn,
                claimed_by: String::new(),
                lease: work::DEFAULT_LEASE,
                units: units.join(","),
                agent: agent.clone(),
                created: at,
                updated: at,
                closed: None,
                approved: approve.then_some(at),
                priority: priority.unwrap_or_default(),
                kind: kind.unwrap_or_default(),
                estimate,
                pack: String::new(),
                paused: None,
                deferred: None,
                deferred_reason: String::new(),
                deferred_until: None,
                after: String::new(),
            };
            let event = about.unwrap_or_else(|| format!("opened: {}", task.title));
            if !context.board()?.work_insert(&task, &event)? {
                let existing = context
                    .board()?
                    .work_task(&task.id)?
                    .context("the task disappeared")?;
                anyhow::ensure!(
                    existing.title == task.title,
                    "task {} exists with another title: {}",
                    task.id,
                    existing.title
                );
                if let Some(issue) = &issue {
                    context.board()?.work_link(&existing.id, "issue", issue)?;
                }
                // Asking again (a lost terminal) returns the same task.
                return show_work(context, existing, json);
            }
            if let Some(issue) = &issue {
                context.board()?.work_link(&task.id, "issue", issue)?;
            }
            task
        }
        WorkAction::Claim { task, who, lease } => {
            work::check_name("a claimant", &who)?;
            let lease = work::parse_duration(&lease)?;
            let id = context.board()?.work_resolve(&task)?.id;
            let claimed = context.board()?.work_modify(&id, &agent, |task| {
                ensure_open(task)?;
                if !task.claimed_by.is_empty() && task.claimed_by != who {
                    eprintln!(
                        "citrus: {} was claimed by {}; now {who}",
                        task.id, task.claimed_by
                    );
                }
                task.claimed_by = who.clone();
                task.lease = lease;
                task.turn = work::turn_of(&who).to_owned();
                if task.step == "open" {
                    task.step = "claimed".into();
                }
                Ok(format!("claimed by {who} (lease {})", report::age(lease)))
            })?;
            // The worktree and branch it is claimed from are where its work shows.
            let branch = context.repo.branch();
            let base_branch = context
                .repo
                .config
                .plan
                .base
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_owned();
            if !matches!(branch.as_str(), "" | "(detached)" | "HEAD") && branch != base_branch {
                context.board()?.work_link(&id, "branch", &branch)?;
                context
                    .board()?
                    .work_link(&id, "worktree", &context.worktree())?;
            }
            claimed
        }
        WorkAction::Report {
            task,
            note,
            done,
            turn,
        } => {
            let text = note.join(" ");
            work::check_text(&text)?;
            if let Some(turn) = &turn {
                work::check_turn(turn)?;
            }
            let id = context.board()?.work_resolve(&task)?.id;
            context.board()?.work_modify(&id, &agent, |task| {
                ensure_open(task)?;
                task.turn = turn.unwrap_or_else(|| work::report_turn(&task.turn).to_owned());
                if done {
                    task.claimed_by.clear();
                    return Ok(format!("{}{text}", work::DONE));
                }
                Ok(text)
            })?
        }
        WorkAction::Link {
            task,
            branch,
            queue,
            release,
            units,
            card,
            issue,
        } => {
            let found = context.board()?.work_resolve(&task)?;
            ensure_open(&found)?;
            let id = found.id;
            let units = release_units(context, &units)?;
            for name in &branch {
                work::check_name("a branch", name)?;
            }
            if let Some(card) = &card {
                work::check_name("a card", card)?;
            }
            if let Some(issue) = &issue {
                work::check_issue(issue)?;
            }
            let entries = queue
                .iter()
                .map(|entry| {
                    context
                        .store
                        .queue_entry(entry)?
                        .with_context(|| format!("no queue entry {entry}"))
                })
                .collect::<Result<Vec<_>>>()?;
            let worktree = context.worktree();
            let releases = release
                .iter()
                .map(|reference| context.store.resolve_release(reference, &worktree))
                .collect::<Result<Vec<_>>>()?;
            anyhow::ensure!(
                !(branch.is_empty()
                    && entries.is_empty()
                    && releases.is_empty()
                    && units.is_empty()
                    && card.is_none()
                    && issue.is_none()),
                "link what: --branch, --queue, --release, --unit, --card or --issue"
            );
            for entry in &entries {
                link_queue_entry(context, &id, entry)?;
            }
            for name in &branch {
                context.board()?.work_link(&id, "branch", name)?;
            }
            if let Some(issue) = &issue {
                context.board()?.work_link(&id, "issue", issue)?;
            }
            for found in &releases {
                context
                    .board()?
                    .work_link(&id, "release", &context.work_value(&found.id)?)?;
            }
            let mut linked: Vec<String> =
                branch.iter().map(|name| format!("branch {name}")).collect();
            linked.extend(issue.iter().map(|issue| format!("issue {issue}")));
            linked.extend(entries.iter().map(|entry| format!("queue {}", entry.id)));
            linked.extend(releases.iter().map(|found| format!("release {}", found.id)));
            context.board()?.work_modify(&id, &agent, |task| {
                ensure_open(task)?;
                if !units.is_empty() {
                    work::add_units(task, units.iter().cloned());
                    linked.push(format!("units {}", units.join(",")));
                }
                if let Some(card) = card {
                    linked.push(format!("card {card}"));
                    task.card = card;
                }
                Ok(format!("linked {}", linked.join(", ")))
            })?
        }
        WorkAction::Verify { task, note, force } => {
            let text = note.join(" ");
            work::check_text(&text)?;
            anyhow::ensure!(!text.trim().is_empty(), "say what was checked");
            // What the links prove first: a release that just passed counts.
            let found = context.board()?.work_resolve(&task)?;
            let (found, _) = work::refresh(context, found, &work::Ancestry::default())?;
            let id = found.id;
            let verified = context.board()?.work_modify(&id, &agent, |task| {
                ensure_open(task)?;
                anyhow::ensure!(
                    force || task.step == "released",
                    "{} is {}: verify a released task (--force to record it anyway)",
                    task.id,
                    task.step
                );
                task.step = "verified".into();
                task.turn = "lead".into();
                Ok(format!(
                    "verified by {agent}{}: {text}",
                    if force { " (forced)" } else { "" }
                ))
            })?;
            context.board()?.work_link(&id, "verified", &agent)?;
            verified
        }
        WorkAction::Close { task, note } => {
            let text = (!note.is_empty()).then(|| note.join(" "));
            if let Some(text) = &text {
                work::check_text(text)?;
            }
            let id = context.board()?.work_resolve(&task)?.id;
            context.board()?.work_modify(&id, &agent, |task| {
                ensure_open(task)?;
                task.step = "closed".into();
                task.claimed_by.clear();
                task.closed = Some(now() as i64);
                Ok(text.map_or_else(|| "closed".to_owned(), |text| format!("closed: {text}")))
            })?
        }
        WorkAction::Plan {
            task,
            approve,
            unapprove,
            priority,
            kind,
            estimate,
            pack,
        } => {
            if let Some(priority) = &priority {
                budget::check_priority(priority)?;
            }
            if let Some(kind) = &kind {
                work::check_name("a kind", kind)?;
            }
            let estimate = match estimate.as_deref() {
                None => None,
                Some("auto") => Some(None),
                Some(text) => {
                    let value: f64 = text
                        .parse()
                        .with_context(|| format!("an estimate is a percent or auto: {text}"))?;
                    anyhow::ensure!((0.0..=100.0).contains(&value), "an estimate is a percent");
                    Some(Some(value))
                }
            };
            if let Some(pack) = &pack
                && pack != "any"
            {
                work::check_name("a pack", pack)?;
            }
            anyhow::ensure!(
                approve
                    || unapprove
                    || priority.is_some()
                    || kind.is_some()
                    || estimate.is_some()
                    || pack.is_some(),
                "plan what: --approve, --unapprove, --priority, --kind, --estimate or --pack"
            );
            let id = context.board()?.work_resolve(&task)?.id;
            context.board()?.work_modify(&id, &agent, |task| {
                ensure_open(task)?;
                let mut changed = Vec::new();
                if approve {
                    task.approved = Some(now() as i64);
                    changed.push("approved".to_owned());
                }
                if unapprove {
                    task.approved = None;
                    changed.push("not approved".to_owned());
                }
                if let Some(priority) = priority {
                    changed.push(format!("priority {priority}"));
                    task.priority = priority;
                }
                if let Some(kind) = kind {
                    changed.push(format!("kind {kind}"));
                    task.kind = kind;
                }
                if let Some(estimate) = estimate {
                    changed.push(match estimate {
                        Some(value) => format!("estimate {value}%"),
                        None => "estimate from history".to_owned(),
                    });
                    task.estimate = estimate;
                }
                if let Some(pack) = pack {
                    task.pack = if pack == "any" { String::new() } else { pack };
                    changed.push(format!(
                        "pack {}",
                        if task.pack.is_empty() {
                            "any"
                        } else {
                            &task.pack
                        }
                    ));
                }
                Ok(format!("plan: {}", changed.join(", ")))
            })?
        }
        WorkAction::Show { task } => {
            wake_held(context, None, false);
            context.board()?.work_resolve(&task)?
        }
        WorkAction::Defer {
            task,
            because,
            reason,
            until,
        } => {
            let reason = reason.join(" ");
            work::check_text(&reason)?;
            anyhow::ensure!(!reason.trim().is_empty(), "say why it is put off");
            let at = now() as i64;
            let until = until
                .map(|until| work::parse_until(&until, at))
                .transpose()?;
            let reason = work::put_off(because, &reason, until, at, &tz::Zone::here())?;
            let id = context.board()?.work_resolve(&task)?.id;
            context.board()?.work_modify(&id, &agent, |task| {
                ensure_open(task)?;
                task.deferred = Some(at);
                task.deferred_reason.clone_from(&reason);
                task.deferred_until = until;
                Ok(match until {
                    Some(until) => format!(
                        "deferred until {}: {}",
                        work::date(until),
                        task.deferred_reason
                    ),
                    None => format!("deferred: {}", task.deferred_reason),
                })
            })?
        }
        WorkAction::Undefer { task } => {
            let id = context.board()?.work_resolve(&task)?.id;
            context.board()?.work_modify(&id, &agent, |task| {
                ensure_open(task)?;
                anyhow::ensure!(task.deferred.is_some(), "{} is not deferred", task.id);
                task.deferred = None;
                task.deferred_until = None;
                task.deferred_reason.clear();
                task.turn = work::turn_of(&work::back_to(task)).to_owned();
                Ok("undeferred".into())
            })?
        }
        WorkAction::Wait { task, after, clear } => {
            let board = context.board()?;
            let id = board.work_resolve(&task)?.id;
            if clear {
                board.work_modify(&id, &agent, |task| {
                    ensure_open(task)?;
                    anyhow::ensure!(!task.after.is_empty(), "{} waits for nothing", task.id);
                    let was = std::mem::take(&mut task.after);
                    Ok(format!("waits no more for {was}"))
                })?
            } else {
                let mut wanted = Vec::new();
                for reference in after
                    .iter()
                    .map(|item| item.trim())
                    .filter(|item| !item.is_empty())
                {
                    let other = board.work_resolve(reference)?;
                    anyhow::ensure!(other.id != id, "{id} cannot wait for itself");
                    anyhow::ensure!(
                        other.closed.is_none()
                            && work::step_rank(&other.step) < work::step_rank("merged"),
                        "{} is {} already: nothing to wait for",
                        other.id,
                        other.step
                    );
                    if !wanted.contains(&other.id) {
                        wanted.push(other.id);
                    }
                }
                anyhow::ensure!(
                    !wanted.is_empty(),
                    "wait for what: --after <task>[,<task>…]"
                );
                let tasks = board.work_tasks(false)?;
                let open = work::open_map(&tasks);
                if let Some(chain) = work::cycle(&id, &wanted, &open) {
                    anyhow::bail!(
                        "{id} cannot wait for {}: that closes a cycle {}",
                        wanted.join(", "),
                        chain.join(" → ")
                    );
                }
                board.work_modify(&id, &agent, |task| {
                    ensure_open(task)?;
                    let mut all = work::after_of(task);
                    for other in &wanted {
                        if !all.contains(other) {
                            all.push(other.clone());
                        }
                    }
                    task.after = all.join(",");
                    Ok(format!("waits for {}", task.after))
                })?
            }
        }
    };
    show_work(context, store_task, json)
}

/// `citrus budget`: show, tick, accept, edit, record.
fn budget_command(
    context: &Context,
    action: Option<BudgetAction>,
    config: Option<&std::path::Path>,
    json: bool,
) -> Result<i32> {
    let store = &context.store;
    let agent = exec::agent();
    let check_who = |who: &str| -> Result<()> {
        anyhow::ensure!(
            matches!(who, "lead" | "lead2"),
            "--as lead or lead2, not {who}"
        );
        Ok(())
    };
    let open_proposal = |id: &str| -> Result<state::BudgetProposal> {
        let proposal = store
            .budget_proposal(id)?
            .with_context(|| format!("no proposal {id}"))?;
        anyhow::ensure!(
            proposal.state == "proposed",
            "{id} is {} already (by {})",
            proposal.state,
            proposal.decided_by
        );
        Ok(proposal)
    };
    match action {
        Some(BudgetAction::Record {
            run,
            task,
            pack,
            kind,
            pid,
            end,
            result,
            exit,
        }) => {
            work::check_name("a run", &run)?;
            let task = match task {
                Some(task) => Some(store.work_resolve(&task)?),
                None => None,
            };
            let (usd, tokens) = match &result {
                Some(path) => {
                    let text = std::fs::read_to_string(path)
                        .with_context(|| format!("read {}", path.display()))?;
                    budget::result_usage(&text)?
                }
                None => (None, None),
            };
            let at = now() as i64;
            let record = state::BudgetRun {
                id: run.clone(),
                task: task
                    .as_ref()
                    .map(|task| task.id.clone())
                    .unwrap_or_default(),
                pack: pack.unwrap_or_default(),
                kind: kind
                    .or_else(|| task.as_ref().map(|task| task.kind.clone()))
                    .unwrap_or_default(),
                pid,
                started: at,
                ended: (end || result.is_some()).then_some(at),
                usd,
                tokens,
                exit,
            };
            store.budget_run_upsert(&record)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "run": record}))?
                );
            } else {
                println!(
                    "run {run} recorded{}",
                    usd.map(|usd| format!(": ${usd:.2}")).unwrap_or_default()
                );
            }
            return Ok(0);
        }
        Some(BudgetAction::Accept { id, who }) => {
            check_who(&who)?;
            let proposal = open_proposal(&id)?;
            let task = budget::apply(
                store,
                &proposal,
                &who,
                &agent,
                &format!("accepted by {who}"),
            )?;
            store.budget_decide(&id, "accepted", &who, "")?;
            println!("{id} accepted: {}", work::describe(&task));
            return Ok(0);
        }
        Some(BudgetAction::Edit {
            id,
            who,
            pack,
            estimate,
            priority,
            kind,
            reject,
            note,
        }) => {
            check_who(&who)?;
            let note = note.join(" ");
            work::check_text(&note)?;
            if reject {
                // Declining is never refused: a proposal the budget withdrew
                // or let expire meanwhile, or whose task is closed, is
                // declined as it stands, the closed task left as it is.
                let proposal = store
                    .budget_proposal(&id)?
                    .with_context(|| format!("no proposal {id}"))?;
                if matches!(
                    proposal.state.as_str(),
                    "withdrawn" | "expired" | "rejected"
                ) {
                    println!("{id} is {} already", proposal.state);
                    return Ok(0);
                }
                let task = store.work_task(&proposal.task)?;
                if proposal.state == "proposed" && task.is_none_or(|task| task.closed.is_some()) {
                    store.budget_decide(&id, "rejected", &who, &note)?;
                    println!(
                        "{id} rejected ({} is closed: its plan is left as it is)",
                        proposal.task
                    );
                    return Ok(0);
                }
            }
            let mut proposal = open_proposal(&id)?;
            if let Some(priority) = &priority {
                budget::check_priority(priority)?;
            }
            if let Some(kind) = &kind {
                work::check_name("a kind", kind)?;
            }
            if let Some(pack) = &pack {
                work::check_name("a pack", pack)?;
            }
            // The answer stays on the task: the next tick estimates with it.
            store.work_modify(&proposal.task, &agent, |task| {
                ensure_open(task)?;
                let mut changed = Vec::new();
                if let Some(estimate) = estimate {
                    task.estimate = Some(estimate);
                    changed.push(format!("estimate {estimate}%"));
                }
                if let Some(priority) = priority {
                    changed.push(format!("priority {priority}"));
                    task.priority = priority;
                }
                if let Some(kind) = kind {
                    changed.push(format!("kind {kind}"));
                    task.kind = kind;
                }
                if let Some(pack) = &pack {
                    task.pack = pack.clone();
                    changed.push(format!("pack {pack}"));
                }
                Ok(format!(
                    "budget {id} {} by {who}{}{}",
                    if reject { "rejected" } else { "edited" },
                    if changed.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", changed.join(", "))
                    },
                    if note.is_empty() {
                        String::new()
                    } else {
                        format!(" — {note}")
                    }
                ))
            })?;
            if reject {
                store.budget_decide(&id, "rejected", &who, &note)?;
                println!("{id} rejected");
                return Ok(0);
            }
            if let Some(pack) = pack {
                proposal.pack = pack;
            }
            if let Some(estimate) = estimate {
                proposal.estimate = estimate;
            }
            let task = budget::apply(store, &proposal, &who, &agent, &format!("edited by {who}"))?;
            store.budget_decide(&id, "accepted", &who, &note)?;
            println!("{id} accepted with changes: {}", work::describe(&task));
            return Ok(0);
        }
        _ => {}
    }
    let config_path = config;
    let (mut config, _) = budget::Config::load(config)?;
    // The queue as its links prove it: a task merged or released meanwhile
    // has left it (as `works --stuck`, a task that cannot be read is skipped
    // here and named there).
    let ancestry = work::Ancestry::default();
    for task in store.work_tasks(false)? {
        if task.approved.is_some() && matches!(task.step.as_str(), "open" | "claimed") {
            drop(work::refresh(context, task, &ancestry));
        }
    }
    let (evaluation, fresh, text) = match action {
        Some(BudgetAction::Tick { dry_run, auto }) => {
            config.auto |= auto;
            if !dry_run {
                wake_held(context, config_path, true);
            }
            let (evaluation, fresh, text) = budget::tick(store, &config, dry_run)?;
            (evaluation, Some(fresh), text)
        }
        _ => {
            let (evaluation, _) = budget::evaluate(store, &config, now() as i64)?;
            (evaluation, None, None)
        }
    };
    let open: Vec<state::BudgetProposal> = store
        .budget_proposals(now() as i64 - 86400)?
        .into_iter()
        .filter(|proposal| {
            proposal.state == "proposed" && budget::stale(proposal, &evaluation).is_none()
        })
        .collect();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": SCHEMA, "budget": evaluation, "sent": fresh, "message": text, "open": open,
            }))?
        );
        return Ok(if evaluation.errors.is_empty() { 0 } else { 1 });
    }
    for pack in &evaluation.packs {
        println!("{}", budget::pack_line(pack));
    }
    for error in &evaluation.errors {
        println!("! {error}");
    }
    if !evaluation.limits.is_empty() {
        let limits: Vec<String> = evaluation
            .limits
            .iter()
            .map(|(name, used, max)| format!("{name} {used}/{max}"))
            .collect();
        println!("machine: {}", limits.join(", "));
    }
    for run in &evaluation.running {
        println!(
            "  running pid {} on {}{}: {} ago, ~{:.1}% left{}",
            run.pid,
            run.pack,
            if run.task.is_empty() {
                String::new()
            } else {
                format!(" {}", run.task)
            },
            report::age(run.elapsed),
            run.remaining,
            if run.stopped { " (paused)" } else { "" }
        );
    }
    if evaluation.candidates.is_empty() {
        println!("queue: no approved work (citrus work plan <task> --approve)");
    }
    for candidate in &evaluation.candidates {
        println!(
            "  queue {} {}{} ~{:.1}% ({}) {:.1}h{}{} · “{}”",
            candidate.task,
            budget::PRIORITIES[candidate.priority.min(3)],
            if candidate.kind.is_empty() {
                String::new()
            } else {
                format!(" {}", candidate.kind)
            },
            candidate.estimate,
            candidate.source,
            candidate.hours,
            if candidate.paused {
                " paused"
            } else if candidate.started {
                " started"
            } else {
                ""
            },
            if candidate.pack.is_empty() {
                String::new()
            } else {
                format!(" pack {}", candidate.pack)
            },
            candidate.title
        );
    }
    match &fresh {
        Some(fresh) => match &text {
            Some(text) => print!(
                "{}{text}",
                if config.notify.is_empty() {
                    ""
                } else {
                    "sent:\n"
                }
            ),
            None if fresh.is_empty() => println!("nothing new to propose"),
            None => {}
        },
        None => {
            if evaluation.proposals.is_empty() {
                println!("nothing to propose");
            }
            for proposal in &evaluation.proposals {
                println!(
                    "would {} {} on {}: {}",
                    proposal.action, proposal.task, proposal.pack, proposal.why
                );
            }
        }
    }
    for proposal in &open {
        println!(
            "open {}: {} {} on {} ({} ago) — {}",
            proposal.id,
            proposal.action,
            proposal.task,
            proposal.pack,
            report::age(now() as i64 - proposal.at),
            proposal.text
        );
    }
    Ok(if evaluation.errors.is_empty() { 0 } else { 1 })
}

/// A task with its links, latest events and what is stuck; an open one is
/// brought up to date first.
fn show_work(context: &Context, task: state::WorkTask, json: bool) -> Result<i32> {
    let (task, progress) = work::refresh(context, task, &work::Ancestry::default())?;
    let links = &progress.links;
    let events = context.board()?.work_events(&task.id, 10)?;
    let tasks = context.board()?.work_tasks(false)?;
    let open = work::open_map(&tasks);
    let hold = work::hold(&task, &open, now() as i64);
    // Held work is not stuck: nobody is meant to move it.
    let stuck = if hold.is_none() {
        work::stuck(context, &task, &progress, work::Limits::default())?
    } else {
        Vec::new()
    };
    let waiting_for = work::waiting_on(&task, &open);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": SCHEMA, "task": task, "links": links, "progress": progress,
                "events": events, "stuck": stuck, "hold": hold, "waiting_for": waiting_for,
            }))?
        );
        return Ok(0);
    }
    println!("{}", work::describe(&task));
    match hold {
        Some(work::Hold::Deferred) => println!(
            "  deferred {}: {}",
            task.deferred_until.map_or_else(
                || "with no date".to_owned(),
                |until| format!("until {}", work::date(until))
            ),
            task.deferred_reason
        ),
        Some(work::Hold::Waiting) => println!("  waits for {}", waiting_for.join(", ")),
        None => {}
    }
    if !task.units.is_empty() {
        println!("  units: {}", task.units);
    }
    for link in links {
        println!("  {}: {}", link.kind, link.value);
    }
    for event in &events {
        println!(
            "  {} {} [{} · {}] {}",
            report::compact_utc(event.at as u64),
            event.agent,
            event.step,
            event.turn,
            event.text
        );
    }
    for stuck in &stuck {
        println!("! {}: {}", stuck.kind, stuck.text);
    }
    Ok(0)
}

/// A task's description in a line: what it does, what blocks it.
fn version_command(context: &Context, action: VersionAction, json: bool) -> Result<i32> {
    let committed = || -> Result<(String, String)> {
        let repo = &context.repo;
        anyhow::ensure!(
            repo.git(&["status", "--porcelain", "--untracked-files=normal"])?
                .is_empty(),
            "commit the source first: a version belongs to a committed source"
        );
        Ok((
            repo.root.display().to_string(),
            repo.git(&["rev-parse", "HEAD"])?,
        ))
    };
    match action {
        VersionAction::Reserve { start, scope } => {
            let scope = versions::scope(&scope)?;
            let (owner, source) = committed()?;
            let free_version = context
                .project
                .as_ref()
                .map(|project| project.free_version.clone())
                .unwrap_or_default();
            let agent = exec::agent();
            let version = versions::reserve(
                &context.store,
                &context.repo.root,
                &free_version,
                &start,
                &scope,
                &versions::Holder {
                    owner: &owner,
                    source: &source,
                    agent: &agent,
                },
                &|_| None,
            )?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "version": version, "scope": scope, "source": source})
                    )?
                );
            } else {
                println!("{version}");
            }
        }
        VersionAction::Check { version, scope } => {
            let scope = if scope.is_empty() {
                None
            } else {
                Some(versions::scope(&scope)?)
            };
            let (owner, source) = committed()?;
            versions::check(&context.store, &version, scope.as_deref(), &owner, &source)?;
        }
        VersionAction::Source { version } => {
            println!("{}", versions::source(&context.store, &version)?);
        }
        VersionAction::List { days } => {
            let since = days.map_or(0, |days| now() as i64 - (days * 86400.0) as i64);
            let rows: Vec<_> = context
                .store
                .reservations(None)?
                .into_iter()
                .filter(|r| r.created >= since)
                .collect();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "reservations": rows}))?
                );
            } else {
                for r in rows {
                    println!(
                        "{:<22} {} · {} · {} · {} ago",
                        r.version,
                        r.scope.join(","),
                        &r.source[..r.source.len().min(8)],
                        std::path::Path::new(&r.owner)
                            .file_name()
                            .map_or(r.owner.clone(), |name| name.to_string_lossy().into_owned()),
                        age(now() as i64 - r.created),
                    );
                }
            }
        }
    }
    Ok(0)
}

fn describe_task(info: &state::TaskInfo) -> String {
    let mut parts = Vec::new();
    if !info.title.is_empty() {
        parts.push(format!("“{}”", info.title));
    }
    if !info.scope.is_empty() {
        parts.push(format!("scope: {}", info.scope));
    }
    if !info.blocked.is_empty() {
        parts.push(format!("blocked: {} — needs: {}", info.blocked, info.needs));
    }
    if !info.evidence.is_empty() {
        parts.push(format!("evidence: {}", info.evidence));
    }
    if parts.is_empty() {
        "(no description)".to_owned()
    } else {
        parts.join(" · ")
    }
}

fn targets_command(context: &Context, fingerprints: bool, json: bool) -> Result<i32> {
    let files = if fingerprints {
        Some(context.repo.files()?)
    } else {
        None
    };
    let sparse = if fingerprints {
        context.repo.sparse()?
    } else {
        repo::Sparse::default()
    };
    let passes = context.store.last_passes()?;
    let mut rows = Vec::new();
    for target in context.manifest.targets.values() {
        rows.push((target, passes.get(&target.name)));
    }
    if json {
        let export = context
            .manifest
            .export(&context.repo.config.toolchain_files);
        let value: Vec<Value> = export["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .zip(&rows)
            .map(|(check, (_, last))| {
                let mut check = check.clone();
                check["last_pass"] = json!(last.map(
                    |(run, created)| json!({"run": run, "seconds_ago": now() as i64 - created})
                ));
                if let (Some(files), Some(target)) = (
                    &files,
                    check["target"]
                        .as_str()
                        .and_then(|name| context.manifest.targets.get(name)),
                ) && target.cache
                    && let Ok(found) = manifest::fingerprint(
                        &context.repo.root,
                        files,
                        &sparse,
                        target,
                        &context.repo.config.toolchain_files,
                    )
                {
                    check["fingerprint"] = json!(found.value);
                }
                check
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": SCHEMA, "files": export["files"], "toolchain": export["toolchain"], "targets": value
            }))?
        );
        return Ok(0);
    }
    println!("{} declared checks", rows.len());
    for (target, last) in rows {
        let when = last
            .map(|(_, created)| format!("passed {} ago", age(now() as i64 - created)))
            .unwrap_or_else(|| "never passed here".into());
        println!(
            "  {:<36} {}{} · {when}",
            target.name,
            if target.cache { "cache · " } else { "" },
            target.description.as_deref().unwrap_or("")
        );
    }
    Ok(0)
}

fn release_command(context: &mut Context, action: ReleaseAction, json: bool) -> Result<i32> {
    let here = context.worktree();
    match action {
        ReleaseAction::List => {
            let units = exec::release_views(&context.repo)?;
            let mut rows = Vec::new();
            for (name, unit) in &units {
                let last = context.store.releases_of(name, 1)?.into_iter().next();
                let last = last
                    .map(|item| release::reconcile(context, item))
                    .transpose()?;
                let holder = context.store.environment_holder(&unit.environment)?;
                rows.push((name, unit, last, holder));
            }
            if json {
                let value: Vec<Value> = rows
                    .iter()
                    .map(|(name, unit, last, holder)| {
                        json!({
                            "unit": name, "description": unit.description, "environment": unit.environment,
                            "steps": unit.steps.iter().map(|(name, production)| json!({"name": name, "production": production})).collect::<Vec<_>>(),
                            "last": last, "environment_holder": holder,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({"schema": SCHEMA, "releases": value}))?
                );
                return Ok(0);
            }
            if rows.is_empty() {
                println!("no releases declared in citrus.hrs");
            }
            for (name, unit, last, holder) in rows {
                let steps: Vec<String> = unit
                    .steps
                    .iter()
                    .map(|(name, production)| {
                        format!("{name}{}", if *production { "*" } else { "" })
                    })
                    .collect();
                println!("{name:<16} {}", unit.description);
                println!("  steps: {}   (* changes production)", steps.join(" → "));
                match last {
                    Some(last) => println!(
                        "  last: {} {} {} · {} ago{}",
                        last.id,
                        last.version,
                        last.state,
                        age(now() as i64 - last.ended.unwrap_or(last.started)),
                        holder
                            .map(|holder| format!(" · {} held by {holder}", unit.environment))
                            .unwrap_or_default()
                    ),
                    None => println!("  no releases recorded yet"),
                }
            }
            print_next(&["citrus release start <unit> --approve".into()]);
            Ok(0)
        }
        ReleaseAction::Start {
            unit,
            approve,
            unchecked,
            allow_source,
            detach,
            dry_run,
            version,
            bump,
        } => {
            if dry_run {
                let plan = release::dry_run(&mut *context, &unit, version.as_deref(), bump)?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&json!({"schema": SCHEMA, "dry_run": plan}))?
                    );
                    return Ok(0);
                }
                println!(
                    "release {unit} → {} (dry run, nothing runs)",
                    plan["environment"].as_str().unwrap_or_default()
                );
                println!(
                    "  source: {}",
                    if plan["clean"] == true {
                        "committed"
                    } else {
                        "has uncommitted changes — commit first"
                    }
                );
                if let Some(refusal) = plan["source_refused"].as_str() {
                    println!("  refused: {refusal}");
                }
                if let Some(holder) = plan["environment_holder"].as_str() {
                    println!("  environment held by {holder}");
                }
                let needed = plan["checks_needed"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if plan["checks_gate"] == "proven" && !needed.is_empty() {
                    println!(
                        "  checks not proven yet: {}",
                        needed
                            .iter()
                            .filter_map(|item| item.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                let reserved = plan["steps"]
                    .as_array()
                    .is_some_and(|steps| steps.iter().any(|step| step["step"] == "version"));
                println!(
                    "  previous: {} · next: {}{}",
                    plan["previous"]
                        .as_str()
                        .filter(|value| !value.is_empty())
                        .unwrap_or("none recorded"),
                    plan["next_version"].as_str().unwrap_or_default(),
                    if reserved {
                        " (the reservation may pick a later free version)"
                    } else {
                        ""
                    }
                );
                for step in plan["steps"].as_array().cloned().unwrap_or_default() {
                    let mark = if step["production"] == true { "*" } else { " " };
                    println!(
                        "  {mark} {:<12} {}",
                        step["step"].as_str().unwrap_or_default(),
                        step["run"].as_str().unwrap_or_default()
                    );
                    if let Some(recover) = step["recover"].as_str() {
                        println!("    {:<12} recover: {recover}", "");
                    }
                }
                return Ok(0);
            }
            let started = release::start(
                context,
                &release::Start {
                    unit,
                    approve,
                    unchecked,
                    rollback: false,
                    version,
                    bump,
                    allow_source,
                },
            )?;
            if detach {
                return emit_release(context, &started, json);
            }
            eprintln!(
                "citrus: {} — Ctrl-C leaves it running; `citrus release wait {}` to follow",
                started.id, started.id
            );
            let finished = wait_release(context, &started.id, json)?;
            emit_release(context, &finished, json)
        }
        ReleaseAction::Prebuild { units } => {
            if !queue::prebuild_enabled() {
                println!(
                    "prebuild is off (CITRUS_QUEUE_PREBUILD=1 turns it on): the release builds {}",
                    units.join(", ")
                );
                return Ok(0);
            }
            let mut rows = Vec::new();
            for unit in &units {
                let prepared = release::prebuild(context, unit)?;
                if !json {
                    match &prepared {
                        Some(prepared) => println!(
                            "{unit} · {} prebuilt in {}s: {} of {} artifacts built",
                            prepared.environment,
                            prepared.seconds,
                            prepared.built.len(),
                            prepared.artifacts.len()
                        ),
                        None => println!("{unit}: nothing to build"),
                    }
                }
                rows.push(json!({"unit": unit, "prepared": prepared}));
            }
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "state": "prebuilt", "units": rows})
                    )?
                );
            }
            Ok(0)
        }
        ReleaseAction::Rollback { unit, approve } => {
            let started = release::start(
                context,
                &release::Start {
                    unit,
                    approve,
                    unchecked: true,
                    rollback: true,
                    version: None,
                    bump: release::Level::Patch,
                    allow_source: None,
                },
            )?;
            let finished = wait_release(context, &started.id, json)?;
            emit_release(context, &finished, json)
        }
        ReleaseAction::Wait { release } => {
            let found = context.store.resolve_release(&release, &here)?;
            await_state(context, WaitKind::Release, &found.id, json)
        }
        ReleaseAction::Show { release } => {
            let found =
                release::reconcile(context, context.store.resolve_release(&release, &here)?)?;
            emit_release(context, &found, json)
        }
        ReleaseAction::Resume { release, approve } => {
            let found = context.store.resolve_release(&release, &here)?;
            let resumed = release::resume(context, &found, approve)?;
            let finished = wait_release(context, &resumed.id, json)?;
            emit_release(context, &finished, json)
        }
        ReleaseAction::Abandon { release, reason } => {
            let found =
                release::reconcile(context, context.store.resolve_release(&release, &here)?)?;
            release::abandon(context, &found, &reason)?;
            let found = context
                .store
                .release(&found.id)?
                .context("release disappeared")?;
            emit_release(context, &found, json)
        }
        ReleaseAction::Log {
            release,
            step,
            full,
        } => {
            let found = context.store.resolve_release(&release, &here)?;
            let lines = exec::read_log(&found.log);
            if full {
                for line in &lines {
                    println!("{line}");
                }
                return Ok(0);
            }
            let prefixes = vec!["CITRUS_STEP".to_owned()];
            if let Some(step) = step {
                for line in exec::segment(&lines, &step, &prefixes) {
                    println!("{line}");
                }
                return Ok(0);
            }
            let steps = release::steps_of(context, &found.id)?;
            let failed: Vec<_> = steps
                .iter()
                .filter(|step| matches!(step.state.as_str(), "failed" | "unknown"))
                .collect();
            if failed.is_empty() {
                println!("{} {}: no failed steps", found.id, found.state);
            }
            for step in failed {
                println!("── {} ({})", step.name, step.state);
                let excerpt = step
                    .first_error
                    .clone()
                    .or_else(|| report::first_error(&exec::segment(&lines, &step.name, &prefixes)));
                println!(
                    "{}",
                    excerpt.unwrap_or_else(|| "(no output captured)".into())
                );
            }
            println!("── full log: {} ({} lines)", found.log, lines.len());
            Ok(0)
        }
        ReleaseAction::History { unit, limit } => {
            let history = context.store.releases_of(&unit, limit)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"schema": SCHEMA, "unit": unit, "releases": history})
                    )?
                );
                return Ok(0);
            }
            for item in history {
                println!(
                    "{} {:<10} {:<9} {:<18} {} · {} · {} ago{}",
                    symbol(match item.state.as_str() {
                        "abandoned" => "cancelled",
                        other => other,
                    }),
                    item.kind,
                    item.state,
                    item.version,
                    &item.commit[..item.commit.len().min(10)],
                    item.agent,
                    age(now() as i64 - item.started),
                    if item.note.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", item.note)
                    }
                );
            }
            Ok(0)
        }
    }
}

fn wait_release(context: &Context, id: &str, json: bool) -> Result<crate::state::Release> {
    let mut seen: Vec<(String, String)> = Vec::new();
    loop {
        let current = release::reconcile(
            context,
            context.store.release(id)?.context("unknown release")?,
        )?;
        for step in context.store.release_steps(id)? {
            let key = (step.name.clone(), step.state.clone());
            if step.state != "pending" && !seen.contains(&key) {
                if !json || step.state != "running" {
                    let extra = if step.name == "version" && !current.version.is_empty() {
                        format!(" {}", current.version)
                    } else {
                        String::new()
                    };
                    eprintln!(
                        "  {} {}{}{}",
                        symbol(&step.state),
                        step.name,
                        extra,
                        step.seconds
                            .map(|seconds| format!(" {}", age(seconds)))
                            .unwrap_or_default()
                    );
                }
                seen.push(key);
            }
        }
        if current.finished() {
            return Ok(current);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn emit_release(context: &Context, item: &crate::state::Release, json: bool) -> Result<i32> {
    let steps = context.store.release_steps(&item.id)?;
    let next: Vec<String> = match item.state.as_str() {
        "failed" => vec![
            format!("citrus release log {}", item.id),
            format!("citrus release resume {} --approve", item.id),
        ],
        "unknown" => vec![
            format!("citrus release resume {} --approve", item.id),
            format!("citrus release abandon {} --reason \"…\"", item.id),
        ],
        "passed" => vec![format!("citrus release history {}", item.unit)],
        "queued" | "running" => vec![format!("citrus release wait {}", item.id)],
        _ => Vec::new(),
    };
    let code = match item.state.as_str() {
        "passed" | "queued" | "running" => 0,
        "failed" => 1,
        _ => 3,
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"schema": SCHEMA, "release": item, "steps": steps, "next": next})
            )?
        );
        return Ok(code);
    }
    let elapsed = item.ended.unwrap_or(now() as i64) - item.started;
    println!(
        "{} {} {} {} {} · {} · commit {}",
        symbol(&item.state),
        item.kind,
        item.unit,
        if item.version.is_empty() {
            "(no version yet)"
        } else {
            &item.version
        },
        item.state,
        age(elapsed),
        &item.commit[..item.commit.len().min(10)]
    );
    if !item.note.is_empty() {
        println!("  {}", item.note);
    }
    for step in &steps {
        println!(
            "  {} {:<14} {}{}",
            symbol(&step.state),
            step.name,
            step.state,
            step.seconds
                .map(|seconds| format!(" · {}", age(seconds)))
                .unwrap_or_default()
        );
        if let Some(error) = &step.first_error {
            for line in error.lines().take(12) {
                println!("      {line}");
            }
        }
    }
    print_next(&next);
    Ok(code)
}

fn test_command(context: &Context, filter: Option<&str>, json: bool) -> Result<i32> {
    let started = std::time::Instant::now();
    let outcomes = if context.project.is_some() {
        lang::hrust_config::run_tests(&context.repo.root, filter).map_err(anyhow::Error::msg)?
    } else {
        Vec::new()
    };
    let failed = outcomes
        .iter()
        .filter(|outcome| outcome.failure.is_some())
        .count();
    if json {
        let tests: Vec<Value> = outcomes
            .iter()
            .map(|outcome| json!({"name": outcome.name, "ok": outcome.failure.is_none(), "error": outcome.failure}))
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"schema": SCHEMA, "tests": tests, "passed": outcomes.len() - failed, "failed": failed})
            )?
        );
    } else {
        for outcome in &outcomes {
            match &outcome.failure {
                None => println!("test {} ... ok", outcome.name),
                Some(failure) => {
                    println!("test {} ... FAILED", outcome.name);
                    print!("{failure}");
                }
            }
        }
        println!(
            "{} passed, {failed} failed in {:.1}s",
            outcomes.len() - failed,
            started.elapsed().as_secs_f64()
        );
    }
    if outcomes.is_empty() {
        if !json {
            eprintln!(
                "no #[test] functions{}",
                filter
                    .map(|f| format!(" matching `{f}`"))
                    .unwrap_or_default()
            );
        }
        return Ok(2);
    }
    Ok(i32::from(failed > 0))
}

fn fmt_command(context: &Context, check: bool, json: bool) -> Result<i32> {
    let root = &context.repo.root;
    let mut changed = Vec::new();
    let mut files = Vec::new();
    if let Some(project) = &context.project {
        files.extend(project.files.iter().cloned());
        files.sort();
        files.dedup();
    }
    let mut edits = Vec::new();
    for file in files {
        let path = root.join(&file);
        let text = std::fs::read_to_string(&path).with_context(|| format!("read {file}"))?;
        let formatted = lang::layout::format_hrust(&text)
            .map_err(|error| anyhow::anyhow!("{file}: {error}"))?;
        if formatted != text {
            edits.push((path, formatted));
            changed.push(file);
        }
    }
    if !check {
        for (path, formatted) in edits {
            std::fs::write(&path, formatted)
                .with_context(|| format!("write {}", path.display()))?;
        }
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(
                &json!({"schema": SCHEMA, "check": check, "files": changed})
            )?
        );
    } else if changed.is_empty() {
        println!("✓ formatted");
    } else {
        for file in &changed {
            println!(
                "{} {file}",
                if check {
                    "✗ needs formatting:"
                } else {
                    "formatted"
                }
            );
        }
        if check {
            println!("next: citrus fmt");
        }
    }
    Ok(i32::from(check && !changed.is_empty()))
}

fn deps_command(
    context: &Context,
    target_dir: Option<std::path::PathBuf>,
    json: bool,
) -> Result<i32> {
    let root = &context.repo.root;
    let target = target_dir
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(Into::into))
        .map(|dir| {
            if dir.is_absolute() {
                dir
            } else {
                root.join(dir)
            }
        })
        .unwrap_or_else(|| root.join("target"));
    if !target.is_dir() {
        anyhow::bail!(
            "no Cargo target directory at {}: build first, or pass --target-dir",
            target.display()
        );
    }
    let report = depinfo::verify(root, &target, &context.manifest)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"schema": SCHEMA, "deps": report}))?
        );
    } else {
        for missing in &report.missing {
            println!(
                "✗ {} reads {} (crate {}), not among its inputs",
                missing.check, missing.file, missing.crate_root
            );
        }
        println!(
            "{} checks understood as Cargo, {} compiled crates, {} files outside their inputs",
            report.checks.len(),
            report.crates,
            report.missing.len()
        );
        if !report.missing.is_empty() {
            println!(
                "next: add them with #[reads(…)], or keep the check from reuse with #[cache(false)]"
            );
        }
    }
    Ok(i32::from(!report.missing.is_empty()))
}

fn check_command(context: &Context, json: bool) -> Result<i32> {
    let Some(project) = &context.project else {
        if json {
            println!("{}", json!({"schema": SCHEMA, "ok": true, "file": null}));
        } else {
            println!("no citrus.hrs here; nothing to check");
        }
        return Ok(0);
    };
    // Context::open already failed on errors; here only warnings remain.
    let (_, sources) = model::load(&context.repo.root)
        .map_err(|rendered| anyhow::anyhow!("{rendered}"))?
        .context("the configuration disappeared")?;
    let mut project = project.clone();
    let dead = model::dead_globs(&project, &context.repo.root);
    project.warnings.extend(dead);
    let project = &project;
    if json {
        let warnings: Vec<Value> = project
            .warnings
            .iter()
            .map(|warning| {
                let (file, line, column) = sources.locate(warning.span);
                json!({"message": warning.message, "help": warning.help, "file": file, "line": line, "column": column})
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "schema": SCHEMA, "ok": true, "checks": project.checks.len(), "tasks": project.tasks.len(),
                "not_executed_yet": project.pending.iter().map(|(kind, name, _)| format!("{kind} {name}")).collect::<Vec<_>>(),
                "warnings": warnings,
            }))?
        );
        return Ok(0);
    }
    for warning in &project.warnings {
        print!(
            "{}",
            sources.render(warning).replacen("error:", "warning:", 1)
        );
    }
    println!(
        "✓ configuration: {} checks, {} tasks{}",
        project.checks.len(),
        project.tasks.len(),
        if project.warnings.is_empty() {
            String::new()
        } else {
            format!(", {} warnings", project.warnings.len())
        }
    );
    if !project.pending.is_empty() {
        let names: Vec<String> = project
            .pending
            .iter()
            .map(|(kind, name, _)| format!("{kind} {name}"))
            .collect();
        println!(
            "  declared, not executed from .ci yet: {}",
            names.join(", ")
        );
    }
    Ok(0)
}

fn do_command(context: &Context, task: Option<String>, json: bool) -> Result<i32> {
    let project = context
        .project
        .as_ref()
        .context("this repository has no Citrus configuration")?;
    let Some(name) = task else {
        if json {
            let tasks: Vec<Value> = project.tasks.iter().map(|task| json!({"task": task.name, "about": task.about, "steps": task.steps.iter().map(|step| &step.label).collect::<Vec<_>>()})).collect();
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"schema": SCHEMA, "tasks": tasks}))?
            );
        } else if project.tasks.is_empty() {
            println!("no tasks in the Citrus configuration");
        } else {
            for task in &project.tasks {
                println!("  {:<24} {}", task.name, task.about);
            }
            print_next(&["citrus do <task>".into()]);
        }
        return Ok(0);
    };
    let task = project
        .tasks
        .iter()
        .find(|task| task.name == name)
        .with_context(|| {
            let known: Vec<&str> = project
                .tasks
                .iter()
                .map(|task| task.name.as_str())
                .collect();
            match lang::suggest(&name, known.iter().copied()) {
                Some(close) => format!("no task {name}; did you mean {close}?"),
                None => format!("no task {name}; tasks: {}", known.join(", ")),
            }
        })?;
    if resource_budget::local() {
        let mut command = vec![std::env::current_exe()?.to_string_lossy().into_owned()];
        command.extend(std::env::args().skip(1));
        let workload: Vec<_> = task.steps.iter().map(|step| step.work.label()).collect();
        return lanes::run_local(
            &lanes::Request {
                lane: "local",
                priority: 0,
                label: Some(&name),
                command: &command,
                quiet: json,
                perf: false,
                exclusive: false,
                device: false,
                disk: Default::default(),
            },
            &workload,
        );
    }
    let (_, sources) = model::load(&context.repo.root)
        .map_err(|rendered| anyhow::anyhow!("{rendered}"))?
        .context("Citrus configuration disappeared")?;
    let started = std::time::Instant::now();
    for (index, step) in task.steps.iter().enumerate() {
        let (file, line, _) = sources.locate(step.span);
        eprintln!(
            "[{}/{}] {}  ({file}:{line})",
            index + 1,
            task.steps.len(),
            step.label
        );
        let code = model::execute(step, &context.repo.root, json)?;
        if code != 0 {
            if json {
                println!(
                    "{}",
                    json!({"schema": SCHEMA, "task": name, "state": "failed", "step": step.label, "source": format!("{file}:{line}"), "exit": code})
                );
            } else {
                println!(
                    "✗ {name} failed at step {} ({file}:{line}), exit {code}",
                    index + 1
                );
            }
            return Ok(1);
        }
    }
    if json {
        println!(
            "{}",
            json!({"schema": SCHEMA, "task": name, "state": "passed", "seconds": started.elapsed().as_secs()})
        );
    } else {
        println!("✓ {name} · {}", age(started.elapsed().as_secs() as i64));
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_admission_requires_a_lock_and_a_memory_threshold() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["citrus", "agent"].into_iter().chain(args.iter().copied()))
        };
        assert!(parse(&["--pause-while-locked", "build.lock"]).is_ok());
        assert!(parse(&["--locked-min-free-gib", "3"]).is_err());
        assert!(
            parse(&[
                "--pause-while-locked",
                "build.lock",
                "--locked-min-idle-cpus",
                "6"
            ])
            .is_err()
        );
        let args = [
            "--pause-while-locked",
            "build.lock",
            "--locked-min-free-gib",
            "3",
        ];
        assert!(parse(&args).is_ok());
        assert!(parse(&[args.as_slice(), &["--locked-min-idle-cpus", "1"]].concat()).is_err());
    }

    #[test]
    fn a_server_error_is_not_a_moved_base() {
        let server = "remote: Internal Server Error\n ! [remote rejected]   HEAD -> main (Internal Server Error)";
        assert!(!integrate::base_moved(server));
        assert!(integrate::transient_push_error(server));
        let raced = " ! [rejected]        HEAD -> main (fetch first)";
        assert!(integrate::base_moved(raced));
        assert!(!integrate::transient_push_error(raced));
    }
}
