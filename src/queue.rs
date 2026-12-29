//! `citrus queue`: one queue lands every branch on the base.
//!
//! An owner queues a committed branch (`citrus queue add`) and is done: the
//! queue merges the waiting branches together onto the tip of the base in its
//! own checkout, checks the batch once (proven checks are reused as anywhere)
//! and fast-forwards the base. A red batch is halved until the branch that
//! breaks it is found; the others land. A branch marked for release
//! (`--release <unit>`) starts that unit's release from the merged commit,
//! one release per unit at a time, with the release's own gates and verify.
//!
//! The state lives in the store, one row per branch commit, and moves only
//! through `Store::queue_move`: asking again after a lost terminal returns the
//! same row. The next batch can check in a second checkout against the
//! current candidate. A replacement processor follows the saved checks.

use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::exec::Context;
use crate::manifest::now;
use crate::state::{QueueEntry, RunTarget};

mod github;
pub mod pause;
mod red;
mod side;

/// Branches merged into one batch at most.
const BATCH: usize = crate::sched::BATCH_CAP;
const SPLIT_SECONDS: u64 = 30 * 60;
pub const READY_STATES: &[&str] = &["queued", "checking", "releasing"];

/// Sample the worker's resource state on the existing wait loop. A wait
/// pauses the budget instead of resetting it on each new pool assignment.
#[derive(Default)]
struct BatchClock {
    active: Duration,
    waiting: bool,
}

impl BatchClock {
    fn expired(&mut self, elapsed: Duration, state: &str, limit: Duration) -> bool {
        let waiting = state == "waiting";
        // At a transition the exact acquisition time is unknown. Give that
        // poll interval to the waiter, including a long sleep of the host.
        if !self.waiting && !waiting {
            self.active += elapsed;
        }
        self.waiting = waiting;
        !waiting && self.active >= limit
    }
}

#[test]
fn harness_batch_budget_survives_resource_waits() {
    let mut clock = BatchClock::default();
    let mut expired = |seconds, state| {
        clock.expired(
            Duration::from_secs(seconds),
            state,
            Duration::from_secs(1800),
        )
    };
    assert!(!expired(3600, "waiting"));
    assert!(!expired(2, "running"));
    assert!(!expired(1200, "running"));
    assert!(!expired(2, "waiting"));
    assert!(!expired(3600, "waiting"));
    assert!(!expired(2, "running"));
    assert!(!expired(599, "running"));
    assert!(expired(1, "running"));
}

/// The end-to-end age of the oldest entry still awaiting a merge or release.
pub fn oldest(entries: &[QueueEntry], at: i64) -> Option<(&QueueEntry, i64)> {
    entries
        .iter()
        .filter(|entry| READY_STATES.contains(&entry.state.as_str()))
        .min_by_key(|entry| entry.added)
        .map(|entry| (entry, at.saturating_sub(entry.added).max(0)))
}

/// The checkouts whose delivery queues share this host with ad hoc builds.
pub fn priority_backlog(include_releases: bool) -> Result<Option<String>> {
    let path = crate::lanes::root().join("priority-queues");
    let list = match fs::read_to_string(&path) {
        Ok(list) => list,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    for checkout in list
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
    {
        let repo = crate::repo::Repo::discover_at(Path::new(checkout))
            .with_context(|| format!("delivery queue {checkout}"))?;
        let store = crate::state::Store::open(&repo.state_dir())?;
        let states = if include_releases {
            READY_STATES
        } else {
            &["queued", "checking"]
        };
        if let Some(entry) = store.queue_in(states)?.first() {
            return Ok(Some(format!(
                "{} queue ({} {})",
                repo.root.display(),
                entry.id,
                entry.state
            )));
        }
    }
    Ok(None)
}

/// A clean checkout of a queued commit can follow the merge queue's build.
pub fn matching_lane_entry(repo: &crate::repo::Repo) -> Result<Option<QueueEntry>> {
    let commit = repo.git(&["rev-parse", "HEAD"])?;
    if !repo
        .git(&["status", "--porcelain", "--untracked-files=no"])?
        .is_empty()
    {
        return Ok(None);
    }
    let store = crate::state::Store::open(&repo.state_dir())?;
    Ok(store
        .queue_in(&["queued", "checking"])?
        .into_iter()
        .find(|entry| entry.commit == commit))
}

fn batch_size() -> usize {
    std::env::var("CITRUS_QUEUE_BATCH_SIZE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|size| *size > 0)
        .unwrap_or(BATCH)
}

fn split_after(context: &Context) -> Option<Duration> {
    // A cold Xcode build can take hours even on a healthy runner.
    let xcode = context.manifest.targets.values().any(|target| {
        crate::pool::requirements(target, &[])
            .iter()
            .any(|label| label == "macos")
    });
    let seconds = std::env::var("CITRUS_QUEUE_SPLIT_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(if xcode { 0 } else { SPLIT_SECONDS });
    (seconds > 0).then(|| Duration::from_secs(seconds))
}
/// A base that keeps moving under a green batch: integrate this often, then fail it.
const PUSH_ATTEMPTS: usize = 6;
/// The first rounds of a PR batch that light PRs may land beside (`side`).
const SIDE_ROUNDS: usize = 2;
/// Release levels, lowest first.
const BUMPS: [&str; 3] = ["patch", "minor", "major"];
/// Pool priority of a batch's checks (`citrus integrate`'s): a prebuild waits while any wait.
const INTEGRATE_PRIORITY: i32 = 10;
/// Seconds a prebuild waits for its batch's run to show up before it starts anyway.
const PREBUILD_PATIENCE: i64 = 120;
/// A prebuild running longer than this is stopped: a release no longer waits for it.
const PREBUILD_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Where the queue keeps its checkouts: CITRUS_QUEUE_DIR, else beside the
/// main checkout (`<checkout>.citrus-queue`).
pub fn dir(context: &Context) -> PathBuf {
    if let Some(dir) = std::env::var_os("CITRUS_QUEUE_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    let common = &context.repo.common;
    let main = if common.file_name().is_some_and(|name| name == ".git") {
        common.parent().unwrap_or(common).to_path_buf()
    } else {
        common.clone()
    };
    let name = main
        .file_name()
        .map_or("repo".into(), |name| name.to_string_lossy().into_owned());
    main.with_file_name(format!("{name}.citrus-queue"))
}

pub fn lock_submission(dir: &Path) -> Result<fs::File> {
    crate::repo::private_dir(dir)?;
    let path = dir.join("queue-add.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    file.lock()
        .with_context(|| format!("lock {}", path.display()))?;
    Ok(file)
}

fn lock_path(context: &Context) -> PathBuf {
    context.repo.state_dir().join("queue.lock")
}

/// The lock [`claim`] took for [`work`] of this process.
static CLAIMED: std::sync::Mutex<Option<fs::File>> = std::sync::Mutex::new(None);

/// Take the processor's lock before the configuration is compiled; false: a
/// processor runs. Compiling takes a busy Mac up to a minute, and every waiter
/// that saw no lock meanwhile started one more (23.12: 38 at once).
pub fn claim(repo: &crate::repo::Repo) -> Result<bool> {
    if let Some(reason) = pause::reason(&repo.state_dir()) {
        log(&format!("the queue is paused: {reason}"));
        return Ok(false);
    }
    let lock = try_lock(&repo.state_dir().join("queue.lock"))?;
    let claimed = lock.is_some();
    *CLAIMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = lock;
    Ok(claimed)
}

/// The processor's lock, if no other process holds it.
fn try_lock(path: &Path) -> Result<Option<fs::File>> {
    use std::os::fd::AsRawFd;
    if let Some(parent) = path.parent() {
        crate::repo::private_dir(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Ok(None);
    }
    Ok(Some(file))
}

/// Whether a processor works the queue now.
pub fn processing(context: &Context) -> bool {
    matches!(try_lock(&lock_path(context)), Ok(None))
}

/// Why the queue starts no batch: paused by hand (`citrus queue pause`), or no agent of
/// the pool takes checks (`citrus pool drain`). The second ends with the drain itself,
/// so `pool resume` never lifts a pause somebody set.
pub fn paused(context: &Context) -> Option<String> {
    pause::reason(&context.repo.state_dir()).or_else(|| pool_closed(context))
}

fn pool_closed(context: &Context) -> Option<String> {
    if context.uses_pool() {
        crate::pool::closed()
    } else {
        None
    }
}

/// Take an entry out of the queue. A processor lands what it checks, so an entry being
/// checked leaves only when none runs: one stopped in a paused queue leaves its batch
/// `checking`, and until `resume` nobody puts it back (24.12). False: it does not leave.
pub fn cancel(context: &Context, id: &str) -> Result<bool> {
    if cancel_waiting(context, id)? {
        return Ok(true);
    }
    // Held until the entry is out: a processor that starts now would land it.
    let Some(lock) = try_lock(&lock_path(context))? else {
        // One that has just started put it back.
        return cancel_waiting(context, id);
    };
    let cancelled = cancel_left(context, id);
    drop(lock);
    // One that found the lock taken has left.
    if !context.store.queue_in(READY_STATES)?.is_empty() {
        ensure_processor(context)?;
    }
    cancelled
}

const CANCELLED: &str = "cancelled by its owner";

fn cancel_waiting(context: &Context, id: &str) -> Result<bool> {
    context
        .store
        .queue_move(id, &["queued"], "cancelled", CANCELLED)
}

/// Cancel an entry that a stopped processor left; the caller holds the queue's lock.
fn cancel_left(context: &Context, id: &str) -> Result<bool> {
    let store = &context.store;
    let Some(entry) = store
        .queue_entry(id)?
        .filter(|entry| entry.state == "checking")
    else {
        return cancel_waiting(context, id);
    };
    // Other clones of this origin share the state and have locks of their own.
    let Some(batch) = left_batch(context, &entry)? else {
        bail!(
            "{id} is checking, and no batch of this clone has it: cancel it where its queue runs; if that is here, `citrus queue resume` puts it back"
        );
    };
    if landed_unrecorded(context, &entry)? {
        bail!("{id} has already landed: `citrus queue resume` records it");
    }
    let cancelled = store.queue_move(id, &["checking"], "cancelled", CANCELLED)?;
    if cancelled {
        // Only the run started for the batch: a check may have joined somebody's own run.
        // Without this entry the batch is another one, so nobody reads the verdict.
        if let Err(error) = stop_batch_run(context, &batch) {
            eprintln!("citrus: {id} left the queue, its run goes on: {error:#}");
        }
        if entry.base.starts_with(github::BASE_PREFIX)
            && let Err(error) = github::check_stopped(context, &entry)
        {
            eprintln!("citrus: {id} GitHub status: {error:#}");
        }
    }
    Ok(cancelled)
}

/// The batch with `entry` that a processor of this clone was checking.
fn left_batch(context: &Context, entry: &QueueEntry) -> Result<Option<SavedBatch>> {
    let mut found = None;
    for tree in QUEUE_SLOTS.into_iter().chain([github::TREE, side::TREE]) {
        if let Some(batch) = read_batch(context, &dir(context).join(tree))?
            && batch.entries.contains(&entry.id)
        {
            if entry.batch == batch.id {
                return Ok(Some(batch));
            }
            // Stopped before the entry was told its new batch.
            found = Some(batch);
        }
    }
    Ok(found)
}

fn stop_batch_run(context: &Context, batch: &SavedBatch) -> Result<()> {
    if let Some(run) = context.store.run_by_key(&batch.run_key())? {
        let run = context.reconcile(run)?;
        if !run.finished() {
            context.cancel(&run)?;
        }
    }
    Ok(())
}

/// Whether the processor was stopped after it landed `entry` and before it said so.
fn landed_unrecorded(context: &Context, entry: &QueueEntry) -> Result<bool> {
    if entry.base.starts_with(github::BASE_PREFIX) {
        return github::merged(context, entry);
    }
    let root = &context.repo.root;
    let (remote, branch) = crate::integrate::split_base(context, &entry.base);
    if let Some(remote) = remote {
        git_in(root, &["fetch", "--quiet", &remote, &branch])?;
    }
    let inside = crate::repo::git()
        .arg("-C")
        .arg(root)
        .args(["merge-base", "--is-ancestor", &entry.commit, &entry.base])
        .status()?;
    match inside.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => bail!("cannot tell whether {} is in {}", entry.commit, entry.base),
    }
}

/// Start a processor unless one runs or the queue is paused by hand; it leaves when nothing
/// is left to do. While the pool is closed it waits, so the queue goes on by itself.
pub fn ensure_processor(context: &Context) -> Result<()> {
    if pause::reason(&context.repo.state_dir()).is_some() || processing(context) {
        return Ok(());
    }
    let log = dir(context).join("queue.log");
    fs::create_dir_all(dir(context))?;
    let output = OpenOptions::new().create(true).append(true).open(&log)?;
    context
        .spawn_detached(&["queue", "work"], output)
        .context("start the queue processor")?;
    Ok(())
}

/// `unit[:bump]` items, checked against the declared release units.
pub fn parse_releases(context: &mut Context, items: &[String]) -> Result<String> {
    if items.is_empty() {
        return Ok(String::new());
    }
    let units = crate::release::Releases::load(context)?;
    let mut parsed = Vec::new();
    for item in items.iter().flat_map(|item| item.split(',')) {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (unit, bump) = item.split_once(':').unwrap_or((item, "patch"));
        let unit = crate::lang::compile::dash(unit);
        if !units.releases.contains_key(&unit) {
            bail!(
                "no release unit {unit}; units: {}",
                units
                    .releases
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if !BUMPS.contains(&bump) {
            bail!("a release raises patch, minor or major, not {bump}");
        }
        parsed.push(format!("{unit}:{bump}"));
    }
    Ok(parsed.join(","))
}

/// How long `queue add` waits for its quick checks. 14.12: a submitter waited
/// two hours for a lane, its agent with it.
const GATE_SECONDS: u64 = 120;

fn run_priority() -> i32 {
    crate::lanes::inherited_priority().max(crate::lanes::MERGE_QUEUE)
}

/// The quick checks this commit needs and has not proven, run here before it
/// is queued: a check that took at most `QUICK_SECONDS` in its recent passes
/// (formatting, documentation lint, budgets) fails in seconds here instead of
/// minutes later in a batch that then has to be split. Slower checks stay the
/// batch's. `CITRUS_QUEUE_GATE=0` skips it. No verdict within
/// `CITRUS_QUEUE_GATE_SECONDS` (120): the branch is queued without one, and the
/// batch checks it as it checks everything.
fn gate(context: &mut Context, base: &str, submission: &mut Option<fs::File>) -> Result<()> {
    if std::env::var("CITRUS_QUEUE_GATE").is_ok_and(|value| value == "0") {
        return Ok(());
    }
    let plan = crate::plan::compute(&context.repo, &context.manifest, Some(base))?;
    let files = context.repo.files()?;
    let sparse = context.repo.sparse()?;
    let snapshot = context.repo.snapshot()?;
    let mut quick = Vec::new();
    for name in &plan.targets {
        let decision = context.decide(&files, &sparse, &snapshot, name, false)?;
        if decision.result != "pending" {
            continue;
        }
        if matches!(context.store.typical_seconds(name)?, Some(seconds) if seconds <= crate::exec::QUICK_SECONDS)
        {
            quick.push(name.clone());
        }
    }
    if quick.is_empty() {
        return Ok(());
    }
    eprintln!("citrus: quick checks before queueing: {}", quick.join(", "));
    let run = context.start(&crate::exec::Request {
        targets: quick,
        base: Some(base.to_owned()),
        mode: crate::exec::Mode::Local,
        key: None,
        force: false,
        jobs: 1,
        priority: Some(run_priority()),
        paths: None,
    })?;
    // The worker is detached. Queueing another branch must not depend on
    // when this worker gets a lane or a result from another run.
    drop(submission.take());
    let limit = std::env::var("CITRUS_QUEUE_GATE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(GATE_SECONDS);
    let deadline = std::time::Instant::now() + Duration::from_secs(limit);
    let run = loop {
        let run = context.reconcile(context.store.run(&run.id)?.context("unknown run")?)?;
        if run.finished() {
            break run;
        }
        if std::time::Instant::now() >= deadline {
            // The run goes on: the batch joins its checks.
            eprintln!(
                "citrus: no verdict from the quick checks in {limit} s ({}); queued without it, the queue checks the branch",
                run.id
            );
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    if run.state == "passed" {
        return Ok(());
    }
    let failed: Vec<String> = context
        .store
        .targets(&run.id)?
        .into_iter()
        .filter(|target| target.result != "passed" && target.result != "reused")
        .map(
            |target| match target.first_error.filter(|error| !error.is_empty()) {
                Some(error) => format!(
                    "{} {}: {}",
                    target.target,
                    target.result,
                    error.lines().next().unwrap_or("")
                ),
                None => format!("{} {}", target.target, target.result),
            },
        )
        .collect();
    bail!(
        "not queued: quick checks {} in {} ({}); fix, commit and queue again (citrus log {})",
        run.state,
        run.id,
        failed.join("; "),
        run.id
    )
}

pub struct SubmissionSource {
    branch: String,
    commit: String,
    base: String,
}

fn clean_submission_tree(repo: &crate::repo::Repo) -> Result<()> {
    if !repo
        .git(&["status", "--porcelain", "--untracked-files=no"])?
        .is_empty()
    {
        bail!("commit the changes first: the queue lands commits");
    }
    Ok(())
}

/// Check the exact source that the caller will record under the submission lock.
pub fn prepare_add(
    context: &mut Context,
    base: &str,
    submission: &mut Option<fs::File>,
) -> Result<SubmissionSource> {
    let repo = &context.repo;
    clean_submission_tree(repo)?;
    // A local base name lands on that branch of origin.
    let base = match crate::integrate::split_base(context, base) {
        (Some(_), _) => base.to_owned(),
        (None, branch) if repo.git(&["remote"])?.lines().any(|name| name == "origin") => {
            format!("origin/{branch}")
        }
        _ => bail!("the queue lands on a remote base such as origin/main, not {base}"),
    };
    let branch = repo.branch();
    let commit = repo.git(&["rev-parse", "HEAD"])?;
    gate(context, &base, submission)?;
    let repo = &context.repo;
    if submission.is_none() {
        *submission = Some(lock_submission(&repo.state_dir())?);
        clean_submission_tree(repo)?;
        if repo.git(&["rev-parse", "HEAD"])? != commit || repo.branch() != branch {
            bail!("worktree changed during queue preflight; run citrus queue add again");
        }
    }
    Ok(SubmissionSource {
        branch,
        commit,
        base,
    })
}

pub fn add(
    context: &mut Context,
    source: SubmissionSource,
    releases: &str,
    retry: bool,
    solo: bool,
) -> Result<(QueueEntry, bool)> {
    let SubmissionSource {
        branch,
        commit,
        base,
    } = source;
    let worktree = context.worktree();
    let (stored, inserted) = place(
        context, worktree, branch, commit, base, releases, retry, solo,
    )?;
    start(context, &[&stored])?;
    Ok((stored, inserted))
}

/// Queue open PRs of the GitHub origin: each entry and the issues its body
/// closes (`owner/repo#N`). One that is not open queues none of them. The
/// processor is started when all of them wait; one that already works may take
/// some of them first.
pub fn add_prs(
    context: &Context,
    numbers: &[u64],
    releases: &str,
    retry: bool,
    solo: bool,
) -> Result<Vec<(QueueEntry, Vec<String>)>> {
    let admitted = numbers
        .iter()
        .map(|number| {
            github::admission(context, *number)
                .map(|pr| (*number, pr))
                .with_context(|| format!("PR {number}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut placed = Vec::new();
    let mut failed = None;
    for (number, pr) in admitted {
        match place(
            context, pr.url, pr.branch, pr.commit, pr.base, releases, retry, solo,
        ) {
            Ok((entry, _)) => placed.push((entry, pr.closes)),
            Err(error) => {
                let queued: Vec<&str> = placed
                    .iter()
                    .map(|(entry, _): &(QueueEntry, _)| entry.id.as_str())
                    .collect();
                failed = Some(error.context(if queued.is_empty() {
                    format!("PR {number}")
                } else {
                    format!("PR {number}; already queued: {}", queued.join(", "))
                }));
                break;
            }
        }
    }
    // Those already placed are checked even when a later one could not be.
    let entries: Vec<&QueueEntry> = placed.iter().map(|(entry, _)| entry).collect();
    start(context, &entries)?;
    failed.map_or(Ok(placed), Err)
}

/// Tell GitHub about the entries and see to it that somebody checks them.
fn start(context: &Context, entries: &[&QueueEntry]) -> Result<()> {
    for entry in entries {
        publish_pr_status(context, entry);
    }
    if entries.iter().any(|entry| !entry.settled()) {
        ensure_processor(context)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn place(
    context: &Context,
    worktree: String,
    branch: String,
    commit: String,
    base: String,
    releases: &str,
    retry: bool,
    solo: bool,
) -> Result<(QueueEntry, bool)> {
    let entry = QueueEntry {
        id: format!(
            "q-{}-{:04x}",
            crate::report::compact_utc(now()),
            crate::exec::random16()
        ),
        worktree,
        branch,
        agent: crate::exec::agent(),
        commit,
        base,
        releases: releases.to_owned(),
        solo,
        state: "queued".into(),
        note: String::new(),
        batch: String::new(),
        run: String::new(),
        merged: String::new(),
        started_releases: String::new(),
        added: now() as i64,
        updated: now() as i64,
        ended: None,
    };
    // An older commit of this worktree still waiting is replaced by this one.
    for waiting in context.store.queue_in(&["queued"])? {
        if waiting.worktree == entry.worktree
            && (waiting.base == entry.base || entry.base.starts_with(github::BASE_PREFIX))
            && (waiting.commit != entry.commit || waiting.base != entry.base)
        {
            context.store.queue_move(
                &waiting.id,
                &["queued"],
                "cancelled",
                &format!(
                    "replaced by {}",
                    &entry.commit[..12.min(entry.commit.len())]
                ),
            )?;
            publish_pr_status(context, &waiting);
        }
    }
    let (stored, inserted) = context.store.queue_add(&entry, retry)?;
    if solo && !stored.solo {
        bail!(
            "{} already exists as a regular entry ({}); cancel it if queued, then use queue add --retry --solo",
            stored.id,
            stored.state
        );
    }
    Ok((stored, inserted))
}

pub fn publish_pr_status(context: &Context, entry: &QueueEntry) {
    if entry.base.starts_with(github::BASE_PREFIX)
        && let Err(error) = github::publish(context, entry)
    {
        eprintln!("citrus: {} GitHub status: {error:#}", entry.id);
    }
}

/// Wait until `id` lands or fails (its releases are followed when `releases`).
pub fn wait(context: &Context, id: &str, releases: bool) -> Result<QueueEntry> {
    let mut last_note = String::new();
    loop {
        let entry = context
            .store
            .queue_entry(id)?
            .with_context(|| format!("no queue entry {id}"))?;
        let done = if releases {
            entry.settled()
        } else {
            entry.settled() || entry.landed()
        };
        if done {
            return Ok(entry);
        }
        let mut line = format!("{} {}", entry.state, entry.note);
        if let Some(reason) = paused(context) {
            line.push_str(&format!(" (the queue is paused: {reason})"));
        }
        if line != last_note {
            eprintln!("citrus: {id} {line}");
            last_note = line;
        }
        if matches!(entry.state.as_str(), "queued" | "checking" | "releasing") {
            ensure_processor(context)?;
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}

// ------------------------------------------------------------- processor

fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
    let output = crate::repo::git().arg("-C").arg(dir).args(args).output()?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn log(line: &str) {
    println!("{} {line}", crate::report::compact_utc(now()));
}

/// A checkout of the queue named `name`, detached at `commit` with nothing
/// else in it (ignored files such as build caches stay).
fn tree_at(context: &Context, name: &str, commit: &str) -> Result<PathBuf> {
    let path = dir(context).join(name);
    if !path.join(".git").exists() {
        fs::create_dir_all(dir(context))?;
        let _ = git_in(&context.repo.root, &["worktree", "prune"]);
        git_in(
            &context.repo.root,
            &[
                "worktree",
                "add",
                "--force",
                "--detach",
                &path.display().to_string(),
                commit,
            ],
        )?;
    }
    let _ = git_in(&path, &["merge", "--abort"]);
    git_in(
        &path,
        &["checkout", "--quiet", "--force", "--detach", commit],
    )?;
    git_in(&path, &["reset", "--quiet", "--hard", commit])?;
    git_in(&path, &["clean", "-q", "-fd"])?;
    Ok(path)
}

/// This binary in `dir`, with the Citrus that checkout pins.
fn citrus_in(dir: &Path) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .current_dir(dir)
        .env_remove("CITRUS_BIN")
        .stdin(Stdio::null());
    Ok(command)
}

/// The processor: lands batches while entries wait, follows releases, leaves
/// when nothing is left. One at a time per clone (a lock in the state dir).
pub fn work(context: &Context) -> Result<()> {
    let claimed = CLAIMED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let _lock = match claimed {
        Some(lock) => lock,
        None => match try_lock(&lock_path(context))? {
            Some(lock) => lock,
            None => return Ok(()),
        },
    };
    log("queue processor started");
    // Let more branches join the first batch (tests, a burst of agents).
    if let Some(seconds) = std::env::var("CITRUS_QUEUE_GATHER_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        std::thread::sleep(Duration::from_secs(seconds));
    }
    if let Err(error) = side::recover(context) {
        log(&format!("the batch left beside another one: {error:#}"));
    }
    // A stopped processor left its entries checking. A replacement added
    // while the old commit was checking takes precedence on restart.
    let waiting = context.store.queue_in(&["queued"])?;
    for entry in context.store.queue_in(&["checking"])? {
        let replacement = waiting.iter().find(|new| {
            new.added >= entry.added
                && new.worktree == entry.worktree
                && new.base == entry.base
                && new.commit != entry.commit
        });
        let (state, note) = match replacement {
            Some(new) => ("cancelled", format!("replaced by {}", new.id)),
            None => (
                "queued",
                "the queue processor restarted; checking again".to_owned(),
            ),
        };
        context
            .store
            .queue_move(&entry.id, &["checking"], state, &note)?;
    }
    let mut hold = github::Hold::default();
    loop {
        let releasing = advance_releases(context)?;
        // Paused: no next batch. What was merged is still followed to its release.
        let waiting = match paused(context) {
            Some(_) => Vec::new(),
            None => context.store.queue_in(&["queued"])?,
        };
        let queued = red::may_go(context, &hold.may_go(waiting.clone()))?;
        let Some((base, batch)) = pick_batch(context, &queued) else {
            if waiting.is_empty()
                && pause::reason(&context.repo.state_dir()).is_none()
                && !context.store.queue_in(&["queued"])?.is_empty()
            {
                // The pool is closed, or was a moment ago.
                std::thread::sleep(Duration::from_secs(15));
                continue;
            }
            if !waiting.is_empty() {
                red::wait();
                continue;
            }
            if releasing {
                std::thread::sleep(Duration::from_secs(15));
                continue;
            }
            break;
        };
        shadow_batch(context, &queued, &base, &batch);
        // The next batch goes with the Citrus its base pins, whoever started
        // this processor: a waiter on an older build (14.12: three times in
        // one night) or a processor that just landed a new pin.
        if let Some((pin, binary)) = base_pinned_build(context, &base) {
            drop(_lock);
            prebuild_cancel(None);
            return hand_over(&pin, &binary);
        }
        if base.starts_with(github::BASE_PREFIX) {
            // The PRs are not at fault: they wait for a processor that has gh.
            crate::repo::gh().context("the queue processor leaves, its PRs stay queued")?;
            let batch = hold.part(batch);
            let landed = github::land_all(context, &batch);
            hold.after(context, &batch, landed)?;
            continue;
        }
        if let Err(error) = land(context, &base, batch.clone(), true) {
            let text = format!("{error:#}");
            if crate::sched::transient_store_error(&text) {
                // The state database went away (a restart, a cutover): the
                // batch is not the branches' fault. Wait for the database, and
                // let a fresh processor with a fresh connection take over; its
                // start puts the batch back in the queue (13.12: a cutover at
                // 01:05 failed a whole batch and stopped both processors).
                log(&format!(
                    "the state database is unreachable ({text}); waiting for it, then checking the batch again"
                ));
                wait_for_store(context);
                drop(_lock);
                prebuild_cancel(None);
                return ensure_processor(context);
            }
            log(&format!("batch failed outside its checks: {text}"));
            for entry in &batch {
                context.store.queue_move(
                    &entry.id,
                    &["queued", "checking"],
                    "failed",
                    &format!("the queue could not land it: {error:#}"),
                )?;
            }
        }
    }
    prebuild_cancel(None);
    log("queue processor done");
    drop(_lock);
    // An entry queued while this processor was leaving gets the next one.
    if !context.store.queue_in(&["queued"])?.is_empty() {
        ensure_processor(context)?;
    }
    Ok(())
}

/// The build `base` pins (`.citrus/pin` at its fetched tip) when this
/// processor is another build, prepared on this machine. `None`: run on
/// (same build, no pin, `CITRUS_NO_PIN`, a handover to
/// this pin already tried, or the build could not be prepared).
fn base_pinned_build(context: &Context, base: &str) -> Option<(String, PathBuf)> {
    if std::env::var_os("CITRUS_NO_PIN").is_some_and(|value| !value.is_empty()) {
        return None;
    }
    // PRs queue one after another for days: without this the processor would
    // never take up a new pin.
    let pr_base = base
        .strip_prefix(github::BASE_PREFIX)
        .map(|branch| format!("origin/{branch}"));
    let base = pr_base.as_deref().unwrap_or(base);
    let (remote, branch) = crate::integrate::split_base(context, base);
    if let Some(remote) = remote {
        let _ = git_in(&context.repo.root, &["fetch", "--quiet", &remote, &branch]);
    }
    let pin = git_in(
        &context.repo.root,
        &["show", &format!("{base}:.citrus/pin")],
    )
    .ok()?;
    let pin = pin.trim();
    if !crate::pin::is_commit(pin) || pin == crate::pool::VERSION {
        return None;
    }
    // One handover per pin: a build that reports another version than its
    // pin must not bounce the processor forever.
    if std::env::var("CITRUS_QUEUE_HANDOVER").is_ok_and(|tried| tried == pin) {
        return None;
    }
    match crate::pin::prepare(&context.repo.root, pin) {
        Ok(binary) => {
            log(&format!(
                "{base} pins Citrus {}; this processor is {}: handing the queue to the pinned build",
                &pin[..12],
                &crate::pool::VERSION[..12.min(crate::pool::VERSION.len())]
            ));
            Some((pin.to_owned(), binary))
        }
        Err(error) => {
            log(&format!(
                "{base} pins Citrus {}, which could not be prepared ({error:#}); going on with {}",
                &pin[..12],
                crate::pool::VERSION
            ));
            None
        }
    }
}

/// Replace this processor with `binary queue work` (same log, same clone).
fn hand_over(pin: &str, binary: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt as _;
    let error = Command::new(binary)
        .args(["queue", "work"])
        .env("CITRUS_BIN", binary)
        .env("CITRUS_QUEUE_HANDOVER", pin)
        .exec();
    Err(error).with_context(|| format!("hand the queue to {}", binary.display()))
}

/// Choose the next batch exactly as the processor does for its foreground turn.
fn pick_batch(context: &Context, queued: &[QueueEntry]) -> Option<(String, Vec<QueueEntry>)> {
    Some(if let Some(solo) = queued.iter().find(|entry| entry.solo) {
        (solo.base.clone(), vec![solo.clone()])
    } else {
        let keys: Vec<crate::sched::Queued> = queued
            .iter()
            .map(|entry| queued_key(context, entry))
            .collect();
        let turn: Vec<usize> = if queued.len() < 2 || keys.iter().any(|key| key.urgent) {
            (0..queued.len()).collect()
        } else {
            let light: Vec<bool> = queued
                .iter()
                .map(|entry| is_light(context, entry))
                .collect();
            crate::sched::weight_turn(&light, last_batch(context, queued))
        };
        let keys: Vec<crate::sched::Queued> =
            turn.iter().map(|index| keys[*index].clone()).collect();
        let batch: Vec<QueueEntry> = crate::sched::pick_batch(&keys, batch_size())
            .into_iter()
            .map(|index| queued[turn[index]].clone())
            .collect();
        (batch.first()?.base.clone(), batch)
    })
}

/// Shadow of the kernel's batch rule: the entries it checks together, of the
/// same base. It has no rule yet for what `known` names.
fn shadow_batch(context: &Context, queued: &[QueueEntry], base: &str, batch: &[QueueEntry]) {
    let same: Vec<&QueueEntry> = queued.iter().filter(|entry| entry.base == base).collect();
    let ids: Vec<(String, i32)> = same
        .iter()
        .map(|entry| (entry.id.clone(), crate::lanes::MERGE_QUEUE))
        .collect();
    let Some(mut kernel) =
        crate::shadow::guarded(|| crate::kernel::asks::batch(&ids, batch_size()))
    else {
        return;
    };
    let mut did: Vec<String> = batch.iter().map(|entry| entry.id.clone()).collect();
    // One run checks them all: the order inside a batch is not a decision.
    kernel.sort();
    did.sort();
    let known = if batch.iter().any(|entry| entry.solo) {
        Some("alone")
    } else if batch.iter().any(|entry| only_ci_config(context, entry)) {
        Some("urgent")
    } else if same.len() > batch_size() {
        Some("product-order")
    } else if same.iter().any(|entry| is_light(context, entry)) {
        Some("weight-turn")
    } else {
        None
    };
    crate::shadow::record(
        "batch",
        &serde_json::json!(did),
        &serde_json::json!(kernel),
        known,
        serde_json::json!({"base": base, "queued": queued.len(), "same_base": same.len()}),
    );
}

fn light_seconds() -> i64 {
    std::env::var("CITRUS_QUEUE_LIGHT_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(crate::sched::LIGHT_SECONDS)
}

/// The weight of the batch checked last, from the entries' runs: run ids sort by time, and a
/// processor that took over (another build) reads the same answer.
fn last_batch(context: &Context, queued: &[QueueEntry]) -> Option<crate::sched::LastBatch> {
    let recent = context.store.queue_recent(now() as i64 - 86_400).ok()?;
    let last = recent
        .iter()
        // A batch checked beside another one was nobody's turn.
        .filter(|entry| !entry.run.is_empty() && !entry.batch.starts_with(side::BATCH_PREFIX))
        .max_by(|a, b| a.run.cmp(&b.run))?;
    // By what its run checked: once it landed, its own diff to the base is empty
    // and any entry looks light (23.12: two heavy batches in a row).
    let light = context.store.targets(&last.run).is_ok_and(|targets| {
        !targets.is_empty()
            && targets.iter().all(|target| {
                matches!(context.store.typical_seconds(&target.target),
                    Ok(Some(seconds)) if seconds <= light_seconds())
            })
    });
    Some(crate::sched::LastBatch {
        light,
        interrupted: (0..queued.len())
            .filter(|index| queued[*index].run == last.run)
            .collect(),
    })
}

/// Every check the entry's own change needs usually passes within `LIGHT_SECONDS`. Unknown
/// (no plan, a check without a pass, the commit is not here) or with a release: heavy.
/// Kept per commit for the life of the processor; it only orders the queue, the checks of a
/// batch are planned from its merged tree as before.
fn is_light(context: &Context, entry: &QueueEntry) -> bool {
    light_checks(context, entry).is_some()
}

/// The checks a light entry's own change needs; `None`: it is heavy.
fn light_checks(context: &Context, entry: &QueueEntry) -> Option<Vec<String>> {
    use std::collections::HashMap;
    type Known = HashMap<(String, String), Option<Vec<String>>>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    if !entry.releases.is_empty() {
        return None;
    }
    let key = (entry.base.clone(), entry.commit.clone());
    let known = || KNOWN.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(checks) = known().get_or_insert_default().get(&key) {
        return checks.clone();
    }
    let weigh = || -> Result<Option<Vec<String>>> {
        let base = match entry.base.strip_prefix(github::BASE_PREFIX) {
            Some(branch) => format!("origin/{branch}"),
            None => entry.base.clone(),
        };
        let root = &context.repo.root;
        let fork = git_in(root, &["merge-base", &base, &entry.commit])?;
        let files = git_in(root, &["diff", "--name-only", &fork, &entry.commit])?;
        let paths: Vec<String> = files.lines().map(str::to_owned).collect();
        let plan = crate::plan::for_paths(&context.repo, &context.manifest, &paths, &fork)?;
        for target in &plan.targets {
            match context.store.typical_seconds(target)? {
                Some(seconds) if seconds <= light_seconds() => {}
                _ => return Ok(None),
            }
        }
        Ok(Some(plan.targets))
    };
    let checks = weigh().unwrap_or(None);
    known().get_or_insert_default().insert(key, checks.clone());
    checks
}

/// The merge queue's view of an entry: its base and product (release units).
fn queued_key(context: &Context, entry: &QueueEntry) -> crate::sched::Queued {
    let mut units: Vec<String> = entry
        .release_units()
        .into_iter()
        .map(|(unit, _)| unit)
        .collect();
    units.sort();
    crate::sched::Queued {
        id: entry.id.clone(),
        base: entry.base.clone(),
        product: units.join(","),
        urgent: only_ci_config(context, entry),
    }
}

/// The entry changes only `.citrus/` (a Citrus pin or the CI's own settings).
fn only_ci_config(context: &Context, entry: &QueueEntry) -> bool {
    context
        .repo
        .git(&[
            "diff",
            "--name-only",
            &format!("{}...{}", entry.base, entry.commit),
        ])
        .is_ok_and(|files| {
            !files.trim().is_empty() && files.lines().all(|file| file.starts_with(".citrus/"))
        })
}

/// The entry changes the CI's settings, or it is not known what it changes.
fn changes_ci_config(context: &Context, entry: &QueueEntry) -> bool {
    let base = match entry.base.strip_prefix(github::BASE_PREFIX) {
        Some(branch) => format!("origin/{branch}"),
        None => entry.base.clone(),
    };
    context
        .repo
        .git(&["diff", "--name-only", &format!("{base}...{}", entry.commit)])
        .map_or(true, |files| {
            files
                .lines()
                .any(|file| file.starts_with(".citrus/") || file.ends_with("citrus.hrs"))
        })
}

/// Wait until the state database answers a fresh connection.
fn wait_for_store(context: &Context) {
    loop {
        std::thread::sleep(Duration::from_secs(15));
        if crate::state::Store::open(&context.repo.state_dir())
            .and_then(|store| store.queue_in(&["queued"]).map(|_| ()))
            .is_ok()
        {
            return;
        }
    }
}

struct Outcome {
    state: String,
    run: String,
    error: String,
    /// The checks that failed (empty when the run broke outside them).
    failed: Vec<String>,
}

// Each checkout keeps one exact merge commit and its check's idempotency key.
// This also covers a restart after spawning the detached run, before its ID
// makes it back to the processor.
#[derive(Deserialize, Serialize)]
struct SavedBatch {
    id: String,
    tip: String,
    head: String,
    entries: Vec<String>,
}

const RUN_KEY: &str = "queue-batch:";

impl SavedBatch {
    fn new(tip: &str, head: String, entries: &[QueueEntry]) -> Self {
        Self {
            id: format!(
                "b-{}-{:04x}",
                crate::report::compact_utc(now()),
                crate::exec::random16()
            ),
            tip: tip.to_owned(),
            head,
            entries: entries.iter().map(|entry| entry.id.clone()).collect(),
        }
    }

    fn run_key(&self) -> String {
        format!("{RUN_KEY}{}", self.id)
    }
}

type PreparedBatch = (PathBuf, SavedBatch, Vec<QueueEntry>);
const QUEUE_SLOTS: [&str; 2] = ["queue", "queue-next"];

fn batch_key(tree: &Path) -> String {
    format!("queue-checkout:{}", tree.display())
}

fn read_batch(context: &Context, tree: &Path) -> Result<Option<SavedBatch>> {
    context
        .store
        .fact(&batch_key(tree))?
        .filter(|(value, _)| !value.is_empty())
        .map(|(value, _)| serde_json::from_str(&value).map_err(Into::into))
        .transpose()
}

fn clear_batch(context: &Context, tree: &Path) -> Result<()> {
    context.store.set_fact(&batch_key(tree), "")
}

fn resume_batch(
    context: &Context,
    tip: &str,
    entries: &[QueueEntry],
) -> Result<Option<PreparedBatch>> {
    for slot in QUEUE_SLOTS {
        let tree = dir(context).join(slot);
        let Some(batch) = read_batch(context, &tree)? else {
            continue;
        };
        let len = batch.entries.len();
        if len == 0
            || batch.tip != tip
            || len > entries.len()
            || !batch
                .entries
                .iter()
                .zip(entries)
                .all(|(id, entry)| *id == entry.id)
            || git_in(&tree, &["rev-parse", "HEAD"]).as_deref().ok() != Some(batch.head.as_str())
        {
            continue;
        }
        if let Some(run) = context.store.run_by_key(&batch.run_key())? {
            let run = context.reconcile(run)?;
            if run.finished() && !matches!(run.state.as_str(), "passed" | "failed") {
                continue;
            }
        }
        return Ok(Some((tree, batch, entries[..len].to_vec())));
    }
    Ok(None)
}

/// The second checkout is only planning ahead. It never interrupts the first
/// or a check that might become the next one after the first batch lands.
fn queue_slot(
    context: &Context,
    active: Option<&Path>,
    foreground: bool,
) -> Result<Option<&'static str>> {
    let mut stale = None;
    for slot in QUEUE_SLOTS {
        let tree = dir(context).join(slot);
        if active == Some(tree.as_path()) {
            continue;
        }
        if let Some(batch) = read_batch(context, &tree)?
            && let Some(run) = context.store.run_by_key(&batch.run_key())?
        {
            let run = context.reconcile(run)?;
            if !run.finished() {
                stale.get_or_insert((slot, run));
                continue;
            }
        }
        return Ok(Some(slot));
    }
    if let Some((slot, run)) = stale.filter(|_| foreground) {
        context.cancel(&run)?;
        return Ok(Some(slot));
    }
    Ok(None)
}

fn prepare_batch(
    context: &Context,
    base: &str,
    branch: &str,
    tip: &str,
    entries: Vec<QueueEntry>,
    slot: &str,
    speculative: bool,
) -> Result<Option<PreparedBatch>> {
    let store = &context.store;
    let tree = tree_at(context, slot, tip)?;
    clear_batch(context, &tree)?;
    let mut merged = Vec::new();
    for entry in entries {
        let Some(entry) = store.queue_entry(&entry.id)? else {
            continue;
        };
        if !matches!(entry.state.as_str(), "queued" | "checking") {
            continue;
        }
        if git_in(&tree, &["merge-base", "--is-ancestor", &entry.commit, tip]).is_ok() {
            if speculative {
                return Ok(None);
            }
            finish_landed(context, &entry, tip, "already on the base")?;
            continue;
        }
        let message = format!(
            "Merge {} into {branch} (citrus queue {})",
            entry.branch, entry.id
        );
        let merge = crate::repo::git()
            .arg("-C")
            .arg(&tree)
            .args([
                "merge",
                "--no-edit",
                "--quiet",
                "-m",
                &message,
                &entry.commit,
            ])
            .output()?;
        if !merge.status.success() {
            let files =
                git_in(&tree, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
            let _ = git_in(&tree, &["merge", "--abort"]);
            if speculative {
                return Ok(None);
            }
            let ahead = if merged.is_empty() {
                String::new()
            } else {
                " (or a branch ahead of it in the queue)".to_owned()
            };
            store.queue_move(
                &entry.id,
                &["queued", "checking"],
                "conflict",
                &format!(
                    "conflicts with {base}{ahead}: {}; run citrus integrate, resolve, queue again",
                    files.lines().collect::<Vec<_>>().join(", ")
                ),
            )?;
            log(&format!("{} conflicts", entry.id));
            continue;
        }
        merged.push(entry);
    }
    if merged.is_empty() {
        return Ok(None);
    }
    let batch = SavedBatch::new(tip, git_in(&tree, &["rev-parse", "HEAD"])?, &merged);
    store.set_fact(&batch_key(&tree), &serde_json::to_string(&batch)?)?;
    Ok(Some((tree, batch, merged)))
}

fn check_next(context: &Context, base: &str, tip: &str, active: &Path) -> Result<bool> {
    let queued = context.store.queue_in(&["queued"])?;
    let Some((next_base, next)) = pick_batch(context, &queued) else {
        return Ok(false);
    };
    if next_base != base || next_base.starts_with(github::BASE_PREFIX) {
        return Ok(false);
    }
    if let Some((tree, batch, _)) = resume_batch(context, tip, &next)? {
        start_check(context, &tree, &batch)?;
        return Ok(true);
    }
    let Some(slot) = queue_slot(context, Some(active), false)? else {
        return Ok(false);
    };
    let (_, branch) = crate::integrate::split_base(context, base);
    if let Some((tree, batch, _)) = prepare_batch(context, base, &branch, tip, next, slot, true)? {
        let run = start_check(context, &tree, &batch)?;
        log(&format!(
            "{}: checking ahead of the base at {} in run {run}",
            batch.id,
            &tip[..12]
        ));
    }
    Ok(true)
}

/// Merge `entries` onto the tip of `base`, check, push; halve a red batch.
fn land(
    context: &Context,
    base: &str,
    mut entries: Vec<QueueEntry>,
    lookahead: bool,
) -> Result<()> {
    let store = &context.store;
    let (remote, branch) = crate::integrate::split_base(context, base);
    let remote = remote.context("the queue lands on a remote base")?;
    let mut retried = false;
    for attempt in 1..=PUSH_ATTEMPTS {
        git_in(&context.repo.root, &["fetch", "--quiet", &remote, &branch])?;
        let tip = git_in(&context.repo.root, &["rev-parse", base])?;
        let current: Vec<QueueEntry> = entries
            .iter()
            .map(|entry| store.queue_entry(&entry.id))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .flatten()
            .filter(|entry| matches!(entry.state.as_str(), "queued" | "checking"))
            .collect();
        if current.is_empty() {
            return Ok(());
        }
        let prepared = match resume_batch(context, &tip, &current)? {
            Some(candidate) => Some(candidate),
            None => {
                let slot = queue_slot(context, None, true)?.context("no queue checkout")?;
                prepare_batch(context, base, &branch, &tip, current, slot, false)?
            }
        };
        let Some((tree, saved, mut merged)) = prepared else {
            return Ok(());
        };
        let batch = &saved.id;
        let head = &saved.head;
        let names: Vec<&str> = merged.iter().map(|entry| entry.branch.as_str()).collect();
        log(&format!(
            "{batch}: {} on {} ({})",
            merged.len(),
            &tip[..12],
            names.join(", ")
        ));
        for entry in &merged {
            store.queue_move(
                &entry.id,
                &["queued", "checking"],
                "checking",
                &format!(
                    "checking with {} on {}",
                    if merged.len() > 1 {
                        format!("{} branches", merged.len())
                    } else {
                        "nothing else".into()
                    },
                    &tip[..12]
                ),
            )?;
            store.queue_set(&entry.id, "batch", batch)?;
        }
        if let Err(error) = crate::batch::observe(context, base, &merged) {
            log(&format!("batch alert: {error:#}"));
        }
        // The release units the batch asks for: their images build while it is checked.
        let mut units: Vec<String> = Vec::new();
        for (unit, _) in merged.iter().flat_map(QueueEntry::release_units) {
            if !units.contains(&unit) {
                units.push(unit);
            }
        }
        let deadline = split_after(context).filter(|_| merged.len() > 1);
        // A changed pin gets its own processor handover before the next batch.
        let same_pin = git_in(&tree, &["show", &format!("{tip}:.citrus/pin")]).ok()
            == git_in(&tree, &["show", &format!("{head}:.citrus/pin")]).ok();
        let outcome = check(
            context,
            if lookahead && same_pin {
                Meanwhile::Next(base)
            } else {
                Meanwhile::Nothing
            },
            &tree,
            &saved,
            &units,
            &merged,
            deadline,
        )?;
        log(&format!("{batch}: run {} {}", outcome.run, outcome.state));
        if outcome.state == "passed" {
            anyhow::ensure!(
                git_in(&tree, &["rev-parse", "HEAD"])? == *head,
                "batch checkout moved after checks"
            );
            let pushed = push(&tree, &remote, &branch, head)?;
            if pushed.status.success() {
                log(&format!("{batch}: pushed {} to {base}", &head[..12]));
                for entry in &merged {
                    finish_landed(context, entry, head, &format!("merged as {}", &head[..12]))?;
                }
                // Its prebuild goes on: the release of `head` waits for it.
                return Ok(());
            }
            prebuild_cancel(Some(head));
            let error = String::from_utf8_lossy(&pushed.stderr).into_owned();
            if !crate::integrate::base_moved(&error) {
                bail!("git push failed: {}", error.trim());
            }
            log(&format!(
                "{batch}: {base} moved (attempt {attempt}); merging again"
            ));
            entries = merged;
            continue;
        }
        // Not landed: what its prebuild builds is never used (a later batch of the same
        // inputs finds it by key), so the builder is free for the next one.
        prebuild_cancel(Some(head));
        if !matches!(outcome.state.as_str(), "failed" | "timed out") && !retried {
            // The run itself broke (lost worker, pool error): once more.
            clear_batch(context, &tree)?;
            retried = true;
            entries = merged;
            continue;
        }
        if merged.len() == 1 {
            let entry = &merged[0];
            store.queue_move(
                &entry.id,
                &["checking"],
                "failed",
                &format!(
                    "run {} {} on {}: {}",
                    outcome.run,
                    outcome.state,
                    &tip[..12],
                    outcome.error
                ),
            )?;
            return Ok(());
        }
        // Only one entry's changes select the failed checks: it is the one,
        // without halving; the others keep their place for the next batch.
        if let Some(culprit) =
            crate::sched::eject_by_inputs(&outcome.failed, &selected_alone(context, &tip, &merged))
        {
            let entry = merged.remove(culprit);
            store.queue_move(
                &entry.id,
                &["checking"],
                "failed",
                &format!(
                    "run {} {} on {}: {} (only this branch touches the failed checks)",
                    outcome.run,
                    outcome.state,
                    &tip[..12],
                    outcome.error
                ),
            )?;
            for other in &merged {
                store.queue_move(
                    &other.id,
                    &["checking"],
                    "queued",
                    &format!(
                        "batch {batch}: {} failed it alone; checking again",
                        entry.branch
                    ),
                )?;
            }
            log(&format!(
                "{batch}: {}; {} ejected by the failed checks' inputs",
                outcome.state, entry.branch
            ));
            return Ok(());
        }
        // Check both halves separately. The second keeps its place and cannot rejoin a big batch.
        let half = merged.len() / 2;
        let rest = merged.split_off(half);
        for entry in &rest {
            store.queue_move(
                &entry.id,
                &["checking"],
                "queued",
                &format!(
                    "batch {batch} {}; checking again in a smaller batch",
                    outcome.state
                ),
            )?;
        }
        log(&format!(
            "{batch}: {}; checking {} and {} apart",
            outcome.state,
            merged.len(),
            rest.len()
        ));
        warm_half(context, base, &branch, &tip, &rest);
        land(context, base, merged, false)?;
        advance_releases(context)?;
        return land(context, base, rest, false);
    }
    for entry in &entries {
        store.queue_move(
            &entry.id,
            &["queued", "checking"],
            "queued",
            &format!("{base} kept moving under the batch; trying again"),
        )?;
    }
    Ok(())
}

/// Landed: merged, or releasing when it asks for releases.
fn finish_landed(context: &Context, entry: &QueueEntry, commit: &str, note: &str) -> Result<()> {
    let store = &context.store;
    store.queue_set(&entry.id, "merged", commit)?;
    let state = if entry.releases.is_empty() {
        "merged"
    } else {
        "releasing"
    };
    if store.queue_move(&entry.id, &["queued", "checking"], state, note)? {
        wake_worktree_cleanup(&context.repo.common);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn wake_worktree_cleanup(common: &Path) {
    const JOB: &str = "local.machome.citrus-space-reclaim";
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    let code = home.join("Code");
    let managed = ["garvis", "telenok", "telenok-fork", "citrus"]
        .iter()
        .any(|repo| common == code.join(repo).join(".git"));
    if !managed
        || !home
            .join(format!("Library/LaunchAgents/{JOB}.plist"))
            .is_file()
    {
        return;
    }
    let uid = unsafe { libc::getuid() };
    // launchd coalesces requests while the sweeper is running. Leave its own
    // lane, age checks and hourly retry in charge of all removals.
    let result = Command::new("/bin/launchctl")
        .args(["kickstart", &format!("gui/{uid}/{JOB}")])
        .output();
    match result {
        Ok(output) if output.status.success() => {}
        Ok(output) => log(&format!(
            "worktree cleanup wake: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Err(error) => log(&format!("worktree cleanup wake: {error}")),
    }
}

#[cfg(not(target_os = "macos"))]
fn wake_worktree_cleanup(_: &Path) {}

fn start_check(context: &Context, tree: &Path, batch: &SavedBatch) -> Result<String> {
    start_check_at(context, tree, batch, run_priority())
}

fn start_check_at(
    context: &Context,
    tree: &Path,
    batch: &SavedBatch,
    priority: i32,
) -> Result<String> {
    let expected = git_in(tree, &["rev-parse", &format!("{}^{{tree}}", batch.head)])?;
    let key = batch.run_key();
    if let Some(run) = context.store.run_by_key(&key)? {
        anyhow::ensure!(
            run.snapshot == expected,
            "saved check covered a different tree"
        );
        return Ok(run.id);
    }
    anyhow::ensure!(
        crate::repo::Repo::discover_at(tree)?.snapshot()? == expected,
        "batch checkout changed before its check"
    );
    let mut command = citrus_in(tree)?;
    command
        .args([
            "run", "--base", &batch.tip, "--key", &key, "--detach", "--json",
        ])
        .env("CITRUS_PREFER_POOL", "1")
        .env("CITRUS_WAIT_DRAINED", "1")
        .env("CITRUS_RUN_PRIORITY", priority.to_string());
    let started = command.stderr(Stdio::inherit()).output()?;
    let value: Value = serde_json::from_slice(&started.stdout).unwrap_or(Value::Null);
    let run = value["run"]["id"]
        .as_str()
        .with_context(|| {
            format!(
                "start the batch's checks: {}",
                String::from_utf8_lossy(&started.stdout)
            )
        })?
        .to_owned();
    anyhow::ensure!(
        value["run"]["snapshot"] == expected,
        "batch check started on a different tree"
    );
    Ok(run)
}

/// What goes on while a batch is checked.
enum Meanwhile<'a> {
    Nothing,
    /// The next batch of this base starts against the exact head of this one.
    Next(&'a str),
    /// Light PRs land beside it.
    Light(Box<side::Side<'a>>),
}

#[derive(Clone, Copy, PartialEq)]
enum Red {
    No,
    /// A check failed, and somebody's own run still waits for another one.
    Held,
    Stopped,
}

/// Whether a run with the targets `theirs` waits for a check of `run` that is not over. One
/// that is over keeps its result when the rest is cancelled.
fn waits_for(run: &str, own: &[RunTarget], theirs: &[RunTarget]) -> bool {
    theirs.iter().any(|row| {
        row.result == "joined"
            && row.evidence_run.as_deref() == Some(run)
            && own.iter().any(|mine| {
                mine.target == row.target
                    && matches!(mine.result.as_str(), "pending" | "running" | "joined")
            })
    })
}

#[test]
fn only_a_check_that_is_not_over_is_waited_for() {
    let row = |target: &str, result: &str, leader: Option<&str>| RunTarget {
        target: target.into(),
        result: result.into(),
        reason: String::new(),
        fingerprint: None,
        evidence_run: leader.map(str::to_owned),
        seconds: None,
        exit: None,
        first_error: None,
    };
    let own = [
        row("order", "failed", None),
        row("done", "passed", None),
        row("slow", "pending", None),
    ];
    let joined = |target| {
        [
            row("theirs", "running", None),
            row(target, "joined", Some("r-1")),
        ]
    };
    assert!(waits_for("r-1", &own, &joined("slow")));
    // It has its result, however long the agent's own checks still go on.
    assert!(!waits_for("r-1", &own, &joined("done")));
    assert!(!waits_for("r-2", &own, &joined("slow")));
    assert!(!waits_for("r-1", &own, &[row("slow", "running", None)]));
}

/// Cancel the rest of `run` once a check of it failed. Not while somebody's own run waits
/// for one of its checks: a cancelled one would be red there without having been checked.
fn stop_at_red(context: &Context, run: &str) -> Result<Red> {
    let own = context.store.targets(run)?;
    let Some(first) = own.iter().find(|target| target.result == "failed") else {
        return Ok(Red::No);
    };
    let current = context.store.run(run)?.context("batch run disappeared")?;
    // Cancelled here already: the last look may have failed before the pool knew.
    if current.state != "cancelled" {
        if current.finished() {
            return Ok(Red::Stopped);
        }
        for other in context.store.active()? {
            // A red run beside this batch blames nobody: its entries wait for their turn.
            let beside = other
                .key
                .as_deref()
                .and_then(|key| key.strip_prefix(RUN_KEY))
                .is_some_and(|batch| batch.starts_with(side::BATCH_PREFIX));
            if !beside
                && waits_for(run, &own, &context.store.targets(&other.id)?)
                && !context.reconcile(other)?.finished()
            {
                return Ok(Red::Held);
            }
        }
        log(&format!(
            "run {run}: {} is red; cancelling the rest",
            first.target
        ));
    }
    context.cancel(&current)?;
    Ok(Red::Stopped)
}

/// Check the current batch. Several entries are halved at the first red check: the others
/// are cancelled, not waited for (25.12: a check of a second was red for 37 minutes while
/// the rest of its batch waited for the pool, and the queue with them). A single entry is
/// checked to the end: its author sees everything there is to mend.
fn check(
    context: &Context,
    mut meanwhile: Meanwhile,
    tree: &Path,
    batch: &SavedBatch,
    units: &[String],
    entries: &[QueueEntry],
    deadline: Option<Duration>,
) -> Result<Outcome> {
    let run = start_check(context, tree, batch)?;
    for entry in entries {
        context.store.queue_set(&entry.id, "run", &run)?;
    }
    let mut child = citrus_in(tree)?
        .args(["wait", &run, "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut stdout = child.stdout.take().context("stdout")?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        stdout.read_to_string(&mut text).map(|_| text)
    });
    let mut sampled = Instant::now();
    let mut clock = BatchClock::default();
    let mut prebuild_started = units.is_empty() || !prebuild_enabled();
    let checking_since = context
        .store
        .run(&run)?
        .context("batch run disappeared")?
        .started;
    let mut timed_out = false;
    let mut next_started = false;
    let mut red = Red::No;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if red != Red::Stopped && !timed_out && entries.len() > 1 {
            red = stop_at_red(context, &run).unwrap_or_else(|error| {
                // Asked again at the next look.
                log(&format!("run {run}: {error:#}"));
                red
            });
        }
        if !timed_out && let Some(limit) = deadline {
            let current = context.store.run(&run)?.context("batch run disappeared")?;
            let at = Instant::now();
            let elapsed = at.duration_since(sampled);
            sampled = at;
            if !current.finished() && clock.expired(elapsed, &current.state, limit) {
                log(&format!(
                    "run {run} reached the batch check time limit; cancelling"
                ));
                context.cancel(&current)?;
                timed_out = true;
            }
        }
        if !prebuild_started && !timed_out && red == Red::No {
            match prebuild_poll(context, tree, checking_since, &batch.head, units) {
                Ok(started) => prebuild_started = started,
                Err(error) => {
                    log(&format!("prebuild of {}: {error:#}", units.join(", ")));
                    prebuild_started = true;
                }
            }
        }
        if let Meanwhile::Next(base) = meanwhile
            && !next_started
            && !timed_out
            && red == Red::No
            && paused(context).is_none()
        {
            next_started = match check_next(context, base, &batch.head, tree) {
                Ok(started) => started,
                Err(error) => {
                    log(&format!("next batch: {error:#}"));
                    true
                }
            };
        }
        if let Meanwhile::Light(side) = &mut meanwhile {
            side.step(&run);
        }
        if let Err(error) = advance_releases(context) {
            log(&format!("releases: {error:#}"));
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    // What is still checked beside goes back to the queue before this batch lands.
    drop(meanwhile);
    let code = child.wait()?.code().unwrap_or(-1);
    let text = reader
        .join()
        .map_err(|_| anyhow::anyhow!("batch result reader stopped"))??;
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if timed_out {
        return Ok(Outcome {
            failed: Vec::new(),
            state: "timed out".into(),
            run,
            error: "batch check time limit".into(),
        });
    }
    let state = match (value["run"]["state"].as_str(), code) {
        _ if red != Red::No => "failed".to_owned(),
        (Some(state), _) => state.to_owned(),
        (None, _) => "error".to_owned(),
    };
    let error = value["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|target| target["result"] == "failed")
        .map(|target| {
            format!(
                "{} failed{}",
                target["target"].as_str().unwrap_or("?"),
                target["first_error"]
                    .as_str()
                    .and_then(|error| error.lines().next())
                    .map(|line| format!(": {line}"))
                    .unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let error = if !error.is_empty() {
        error
    } else if let Some(message) = value["error"].as_str() {
        message.to_owned()
    } else {
        "no result".to_owned()
    };
    let failed = value["targets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|target| target["result"] == "failed")
        .filter_map(|target| target["target"].as_str().map(str::to_owned))
        .collect();
    Ok(Outcome {
        state,
        run,
        error,
        failed,
    })
}

/// The checks each entry selects on its own (its changes since `tip`).
fn selected_alone(context: &Context, tip: &str, entries: &[QueueEntry]) -> Vec<Vec<String>> {
    entries
        .iter()
        .map(|entry| {
            let files = git_in(
                &context.repo.root,
                &["diff", "--name-only", &format!("{tip}...{}", entry.commit)],
            )
            .unwrap_or_default();
            let paths: Vec<String> = files.lines().map(str::to_owned).collect();
            crate::plan::for_paths(&context.repo, &context.manifest, &paths, tip)
                .map(|plan| plan.targets)
                .unwrap_or_default()
        })
        .collect()
}

/// Start the checks of `entries` merged on `tip` in a second checkout and do
/// not wait: while the first half is checked, the pool proves the second
/// half's checks, and its own turn reuses every pass (13.12: halves checked
/// one after the other took 16 hours to find one red branch).
fn warm_half(context: &Context, base: &str, branch: &str, tip: &str, entries: &[QueueEntry]) {
    let warm = || -> Result<()> {
        let Some(slot) = queue_slot(context, None, false)? else {
            return Ok(());
        };
        if let Some((tree, batch, _)) =
            prepare_batch(context, base, branch, tip, entries.to_vec(), slot, true)?
        {
            start_check(context, &tree, &batch)?;
        }
        Ok(())
    };
    if let Err(error) = warm() {
        log(&format!("second half not started early: {error:#}"));
    }
}

/// Push the checked commit without force; remote failures are retried.
fn push(tree: &Path, remote: &str, branch: &str, head: &str) -> Result<std::process::Output> {
    let mut delay = 2;
    loop {
        let output = crate::repo::git()
            .arg("-C")
            .arg(tree)
            .args([
                "push",
                "--quiet",
                "--no-force",
                "--no-follow-tags",
                "--recurse-submodules=no",
                remote,
                &format!("{head}:{branch}"),
            ])
            .output()?;
        let error = String::from_utf8_lossy(&output.stderr);
        if output.status.success() || !crate::integrate::transient_push_error(&error) || delay > 16
        {
            return Ok(output);
        }
        std::thread::sleep(Duration::from_secs(delay));
        delay *= 2;
    }
}

// --------------------------------------------------------------- releases

/// Move releasing entries on: settle the ones whose releases ended, start a
/// unit's release from the newest merged commit that asks for it once no
/// release of that unit runs. True while any entry is still releasing.
fn advance_releases(context: &Context) -> Result<bool> {
    let store = &context.store;
    let mut pending = false;
    let releasing = store.queue_in(&["releasing"])?;
    // Units by the entries waiting for them, newest merge last.
    let mut wanted: Vec<(String, Vec<QueueEntry>)> = Vec::new();
    for entry in &releasing {
        let started = entry.started();
        let mut done = true;
        let mut failed = Vec::new();
        let mut passed = Vec::new();
        for (unit, _) in entry.release_units() {
            match started.iter().find(|(name, _)| *name == unit) {
                Some((_, id)) if id.starts_with("error:") => failed.push(format!("{unit} {id}")),
                Some((_, id)) => match store.release(id)? {
                    Some(release) => {
                        let release = crate::release::reconcile(context, release)?;
                        if !release.finished() {
                            done = false;
                        } else if release.state == "passed" {
                            passed.push(format!("{unit} {} {id}", release.version));
                        } else {
                            failed.push(format!("{unit} {id} {}", release.state));
                        }
                    }
                    None => failed.push(format!("{unit} {id} missing")),
                },
                None => {
                    done = false;
                    match wanted.iter_mut().find(|(name, _)| *name == unit) {
                        Some((_, list)) => list.push(entry.clone()),
                        None => wanted.push((unit, vec![entry.clone()])),
                    }
                }
            }
        }
        if done {
            let (state, note) = if failed.is_empty() {
                ("released", format!("released {}", passed.join(", ")))
            } else {
                (
                    "release_failed",
                    format!(
                        "merged as {}; release failed: {}",
                        &entry.merged[..12.min(entry.merged.len())],
                        failed.join(", ")
                    ),
                )
            };
            store.queue_move(&entry.id, &["releasing"], state, &note)?;
        } else {
            pending = true;
        }
    }
    for (unit, entries) in wanted {
        let newest_merged = entries
            .iter()
            .max_by_key(|entry| (entry.ended.unwrap_or(0), entry.updated))
            .map(|entry| entry.merged.clone())
            .unwrap_or_default();
        // The images this release rolls are being built for it: the release waits rather than
        // build them a second time.
        if prebuilding(&newest_merged, &unit) {
            for entry in &entries {
                let note = format!("waiting for the images of {unit}, built while it was checked");
                if entry.note != note {
                    store.queue_move(&entry.id, &["releasing"], "releasing", &note)?;
                }
            }
            continue;
        }
        if let Some(last) = store.releases_of(&unit, 1)?.into_iter().next() {
            let last = crate::release::reconcile(context, last)?;
            if !last.finished() {
                for entry in &entries {
                    let note = format!("waiting for release {} of {unit} to end", last.id);
                    if entry.note != note {
                        store.queue_move(&entry.id, &["releasing"], "releasing", &note)?;
                    }
                }
                continue;
            }
        }
        // The newest merge carries the older ones.
        let newest = entries
            .iter()
            .max_by_key(|entry| (entry.ended.unwrap_or(0), entry.updated))
            .context("no entry")?;
        let bump = entries
            .iter()
            .flat_map(|entry| entry.release_units())
            .filter(|(name, _)| *name == unit)
            .map(|(_, bump)| BUMPS.iter().position(|level| *level == bump).unwrap_or(0))
            .max()
            .unwrap_or(0);
        let id = match start_release(context, &unit, &newest.merged, BUMPS[bump]) {
            Ok(id) => {
                log(&format!(
                    "release {id} of {unit} from {}",
                    &newest.merged[..12.min(newest.merged.len())]
                ));
                id
            }
            Err(error) => {
                log(&format!("release of {unit} did not start: {error:#}"));
                format!("error:{}", error.to_string().replace([',', '='], ";"))
            }
        };
        for entry in &entries {
            let mut started = entry.started_releases.clone();
            if !started.is_empty() {
                started.push(',');
            }
            started.push_str(&format!("{unit}={id}"));
            store.queue_set(&entry.id, "started_releases", &started)?;
            store.queue_move(
                &entry.id,
                &["releasing"],
                "releasing",
                &format!("release of {unit}: {id}"),
            )?;
        }
    }
    Ok(pending)
}

/// `citrus release start <unit> --approve --detach` from a checkout of the
/// queue at `commit`, prepared as any new checkout of the project.
fn start_release(context: &Context, unit: &str, commit: &str, bump: &str) -> Result<String> {
    let tree = prepared_tree(context, &format!("release-{unit}"), commit)?;
    let mut command = citrus_in(&tree)?;
    command.env("CITRUS_QUEUE_RELEASE", "1");
    if let Some(path) = crate::release::docker_config() {
        command.env("DOCKER_CONFIG", path);
    }
    let output = command
        .args([
            "release",
            "start",
            unit,
            "--approve",
            "--detach",
            "--bump",
            bump,
            "--json",
        ])
        .stderr(Stdio::inherit())
        .output()?;
    let value: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
    match value["release"]["id"].as_str() {
        Some(id) => Ok(id.to_owned()),
        None => bail!(
            "{}",
            value["error"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        ),
    }
}

/// A checkout of the queue at `commit` (`tree_at`), prepared once as any new checkout of the
/// project (`citrus do setup-worktree`, when the project has one).
fn prepared_tree(context: &Context, name: &str, commit: &str) -> Result<PathBuf> {
    let tree = tree_at(context, name, commit)?;
    let ready = dir(context).join(format!("{name}.ready"));
    let setup = !ready.exists()
        && context.project.as_ref().is_some_and(|project| {
            project
                .tasks
                .iter()
                .any(|task| matches!(task.name.as_str(), "setup-worktree" | "setup_worktree"))
        });
    if setup {
        let status = citrus_in(&tree)?
            .args(["do", "setup-worktree", "--text"])
            .status()?;
        if !status.success() {
            bail!("citrus do setup-worktree failed in {}", tree.display());
        }
        fs::write(&ready, commit)?;
    }
    Ok(tree)
}

// -------------------------------------------------------------- prebuild

/// The prebuild running now: `citrus release prebuild <units>` in the queue's `prebuild`
/// checkout of a batch's merge commit. One at a time: the images of a batch that landed finish
/// before the next batch's start, so a release never waits behind a newer batch's build.
struct Prebuild {
    commit: String,
    units: Vec<String>,
    child: Child,
    started: std::time::Instant,
}

static PREBUILD: Mutex<Option<Prebuild>> = Mutex::new(None);

/// Building beside the checks is off unless CITRUS_QUEUE_PREBUILD=1. A prebuild the queue
/// stops mid-build (its batch failed) leaves the builder's shared cache mounts half-written
/// with the dropped branch's sources, and the next build of another commit reused them: garvis
/// 0.249.28 (2026-11-25) rolled a backend image of d1f3bb8 holding code of a branch that had
/// left its batch. `citrus release prebuild` checks this too, so a processor started by an
/// older Citrus builds nothing either once a batch's pin carries this one.
pub fn prebuild_enabled() -> bool {
    std::env::var("CITRUS_QUEUE_PREBUILD").is_ok_and(|value| value == "1")
}

/// The running prebuild, after forgetting one that ended.
fn prebuild_reap(slot: &mut Option<Prebuild>) {
    let ended = match slot.as_mut() {
        Some(prebuild) => match prebuild.child.try_wait() {
            Ok(Some(status)) => Some(status.success()),
            Ok(None) => None,
            Err(_) => Some(false),
        },
        None => None,
    };
    if let Some(ok) = ended
        && let Some(prebuild) = slot.take()
    {
        log(&format!(
            "prebuild of {} at {} {}",
            prebuild.units.join(", "),
            &prebuild.commit[..12.min(prebuild.commit.len())],
            if ok {
                "done"
            } else {
                "failed; the release builds what is missing"
            }
        ));
    }
}

/// Start the prebuild of `units` at `head` (the batch checked in `tree` since `since`) when the
/// builder is free, the batch's run has queued its checks and no check of integrate priority
/// waits for a pool slot: the builds share the machine the pool checks on, and a batch's checks
/// take their slots first. True once started.
fn prebuild_poll(
    context: &Context,
    tree: &Path,
    since: i64,
    head: &str,
    units: &[String],
) -> Result<bool> {
    let mut slot = PREBUILD.lock().unwrap_or_else(|poison| poison.into_inner());
    prebuild_reap(&mut slot);
    if slot.is_some() {
        return Ok(false);
    }
    // A run that never shows up (it broke before recording) holds nothing back for long.
    if now() as i64 - since < PREBUILD_PATIENCE && !batch_run_queued(context, tree, since) {
        return Ok(false);
    }
    match crate::pool::waiting(INTEGRATE_PRIORITY) {
        Ok(0) => {}
        Ok(_) => return Ok(false),
        // An unreachable pool runs no checks to give way to.
        Err(_) => {}
    }
    let tree = prepared_tree(context, "prebuild", head)?;
    let mut command = citrus_in(&tree)?;
    if let Some(path) = crate::release::docker_config() {
        command.env("DOCKER_CONFIG", path);
    }
    command
        .args(["release", "prebuild"])
        .args(units)
        .arg("--text")
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // Its own process group: cancelling stops the builds it started too.
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let child = command.spawn().context("start the prebuild")?;
    log(&format!(
        "prebuild of {} at {} beside the checks (pid {})",
        units.join(", "),
        &head[..12.min(head.len())],
        child.id()
    ));
    *slot = Some(Prebuild {
        commit: head.to_owned(),
        units: units.to_vec(),
        child,
        started: std::time::Instant::now(),
    });
    Ok(true)
}

/// Whether the batch's run in `tree` (started since `since`) put its checks in the pool, or
/// ended, or runs without a pool.
fn batch_run_queued(context: &Context, tree: &Path, since: i64) -> bool {
    let worktree = fs::canonicalize(tree)
        .unwrap_or_else(|_| tree.to_path_buf())
        .display()
        .to_string();
    let Ok(runs) = context.store.recent(&worktree, 1) else {
        return false;
    };
    let Some(run) = runs.into_iter().next().filter(|run| run.started >= since) else {
        return false;
    };
    run.finished() || crate::pool::run_known(&run.id).unwrap_or(true)
}

/// Whether the images of `unit` at `commit` are being built now (a prebuild past
/// `PREBUILD_LIMIT` is stopped instead: the release builds what is missing).
fn prebuilding(commit: &str, unit: &str) -> bool {
    let overdue = {
        let mut slot = PREBUILD.lock().unwrap_or_else(|poison| poison.into_inner());
        prebuild_reap(&mut slot);
        let Some(prebuild) = slot.as_ref().filter(|prebuild| {
            prebuild.commit == commit && prebuild.units.iter().any(|name| name == unit)
        }) else {
            return false;
        };
        prebuild.started.elapsed() >= PREBUILD_LIMIT
    };
    if overdue {
        prebuild_cancel(Some(commit));
    }
    !overdue
}

/// Stop the prebuild of `commit` (any, for None): its batch did not land. What it published
/// stays under its input key and is simply not used.
fn prebuild_cancel(commit: Option<&str>) {
    let mut slot = PREBUILD.lock().unwrap_or_else(|poison| poison.into_inner());
    prebuild_reap(&mut slot);
    if slot
        .as_ref()
        .is_some_and(|prebuild| commit.is_none_or(|commit| prebuild.commit == commit))
        && let Some(mut prebuild) = slot.take()
    {
        // SAFETY: signals the process group this processor started for the prebuild.
        unsafe {
            libc::kill(-(prebuild.child.id() as i32), libc::SIGTERM);
        }
        let _ = prebuild.child.wait();
        log(&format!(
            "prebuild of {} at {} stopped",
            prebuild.units.join(", "),
            &prebuild.commit[..12.min(prebuild.commit.len())]
        ));
    }
}

/// One line about an entry for people.
pub fn describe(entry: &QueueEntry) -> String {
    let releases = if entry.releases.is_empty() {
        String::new()
    } else {
        format!(" → release {}", entry.releases)
    };
    let took = entry.ended.unwrap_or(now() as i64) - entry.added;
    format!(
        "{} {:<14} {} {}{}{} · {}{}",
        entry.id,
        entry.state,
        entry.branch,
        &entry.commit[..10.min(entry.commit.len())],
        if entry.solo { " [solo]" } else { "" },
        releases,
        crate::report::age(took),
        if entry.note.is_empty() {
            String::new()
        } else {
            format!(" · {}", entry.note)
        }
    )
}
