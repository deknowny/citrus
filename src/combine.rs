//! Build batches: one expensive build for every branch that waits for it.
//!
//! A repository declares kinds of expensive work (`ci::batch(json)` in
//! `citrus.hrs`: a simulator build, a device gate, an Android build). An agent
//! asks for one with `citrus batch run <kind>` from its committed worktree; the
//! request waits in a spool under `~/.local/state/citrus/batches` that every
//! worktree of the machine sees.
//!
//! - One waiter of a kind leads (a `flock`): it enters the kind's lane at once
//!   when the lane is busy, else after the kind's window (neighbours gather), and
//!   claims every waiting request of the kind the moment the lane is its own.
//! - The claimed branches are merged on top of the kind's base in a temporary
//!   tree and built once. Every requester gets the same result and artifacts.
//! - A branch that does not merge is built alone, at its own commit. A red
//!   batch is split in halves until the branch that breaks it is alone: the
//!   others still pass from their half's build.
//! - A group of one builds the requester's own commit, unmerged: the same as a
//!   build without batching. `--alone` asks for that (a release build).
//! - A request whose commit already has a passing result of the kind reuses it.

use crate::error::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const POLL: Duration = Duration::from_secs(2);
/// Batch directories (logs, artifacts) older than this are removed.
const KEEP_SECONDS: f64 = 3.0 * 86400.0;

fn default_lane() -> String {
    "mac-xcode".into()
}
fn default_window() -> u64 {
    300
}
fn default_base() -> String {
    "origin/main".into()
}
fn default_max() -> usize {
    8
}

/// A kind of expensive work that batches (`ci::batch`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Kind {
    pub name: String,
    /// Run in the merged tree; artifacts go to `$CITRUS_BATCH_OUT`.
    pub command: Vec<String>,
    #[serde(default = "default_lane")]
    pub lane: String,
    /// Seconds the oldest request waits for neighbours while the lane is free.
    #[serde(default = "default_window")]
    pub window: u64,
    /// The ref the branches are merged onto.
    #[serde(default = "default_base")]
    pub base: String,
    /// The most branches in one build.
    #[serde(default = "default_max")]
    pub max: usize,
    #[serde(default)]
    pub about: String,
}

impl Kind {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() || self.name.contains(['/', ' ']) {
            return Err(format!("invalid batch name `{}`", self.name));
        }
        if self.command.is_empty() {
            return Err(format!("batch `{}` has no command", self.name));
        }
        if self.max == 0 {
            return Err(format!("batch `{}`: max is at least 1", self.name));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    Waiting,
    Building,
    Pass,
    Fail,
    Cancelled,
}

impl State {
    fn done(&self) -> bool {
        matches!(self, State::Pass | State::Fail | State::Cancelled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub id: String,
    pub kind: String,
    pub branch: String,
    pub commit: String,
    /// The commit's tree: the same tree is the same build (`<kind>:<tree>` key).
    #[serde(default)]
    pub tree: String,
    pub worktree: String,
    pub enqueued: f64,
    /// The waiting process; a waiting request whose process is gone is cancelled.
    pub pid: i64,
    #[serde(default)]
    pub alone: bool,
    pub state: State,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Outcome>,
}

/// The build that decided a request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub build: String,
    /// Branches the build merged (the request's alone when it was split off).
    pub branches: Vec<String>,
    /// The commit built (a merge commit for a batch of several).
    pub commit: String,
    pub artifacts: String,
    pub log: String,
    pub finished: f64,
    pub seconds: f64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Batch {
    pub id: String,
    pub kind: String,
    pub members: Vec<String>,
    pub branches: Vec<String>,
    pub started: f64,
    pub pid: i64,
    /// What it does now: merging, building `<build>`, done.
    pub stage: String,
    #[serde(default)]
    pub builds: Vec<Build>,
    #[serde(default)]
    pub finished: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Build {
    pub id: String,
    pub branches: Vec<String>,
    pub commit: String,
    pub started: f64,
    #[serde(default)]
    pub passed: Option<bool>,
    #[serde(default)]
    pub seconds: f64,
}

// ---------------------------------------------------------------- the rule

/// The pure combine rule (no IO, no clock): what the leader does next. The
/// kernel (src/kernel) takes it over as its `combine` rule; the spool below is
/// the IO around it.
pub mod rule {
    /// A request or a running build, by its key `<kind>:<tree-sha>`.
    #[derive(Debug, Clone, PartialEq)]
    pub struct Work {
        pub key: String,
        pub class: String,
        pub lane: String,
        /// Seconds it has waited (the caller's clock).
        pub age: f64,
        /// Built on its own (a release build), never merged with others.
        pub alone: bool,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub struct View {
        /// Oldest first.
        pub waiting: Vec<Work>,
        pub running: Vec<Work>,
        /// The lane is full or has others waiting: entering its queue now costs nothing.
        pub lane_busy: bool,
        /// Seconds the oldest waits for neighbours while the lane is free.
        pub window: f64,
        pub max: usize,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub enum Decision {
        Idle,
        /// `waiting[index]` is the same tree as a running build: take its result.
        Join {
            index: usize,
            running: usize,
        },
        /// Neighbours may still come.
        Wait,
        /// One build for these (indices into `waiting`); the rest of `waiting`
        /// with the same key as a member ride along in `riders`.
        Start {
            members: Vec<usize>,
            riders: Vec<usize>,
        },
    }

    pub fn decide(view: &View) -> Decision {
        for (index, work) in view.waiting.iter().enumerate() {
            if let Some(running) = view.running.iter().position(|r| r.key == work.key) {
                return Decision::Join { index, running };
            }
        }
        let Some(oldest) = view.waiting.first() else {
            return Decision::Idle;
        };
        let distinct = {
            let mut keys: Vec<&str> = view.waiting.iter().map(|w| w.key.as_str()).collect();
            keys.sort_unstable();
            keys.dedup();
            keys.len()
        };
        let ready = oldest.alone
            || view.lane_busy
            || oldest.age >= view.window
            || distinct >= view.max.max(1);
        if !ready {
            return Decision::Wait;
        }
        let mut members: Vec<usize> = Vec::new();
        let mut riders = Vec::new();
        for (index, work) in view.waiting.iter().enumerate() {
            let same = members.iter().any(|&m| view.waiting[m].key == work.key);
            if same {
                riders.push(index);
                continue;
            }
            if oldest.alone {
                continue;
            }
            if work.alone || work.class != oldest.class || work.lane != oldest.lane {
                continue;
            }
            if members.len() < view.max.max(1) {
                members.push(index);
            }
        }
        if oldest.alone {
            members = vec![0];
            riders = (1..view.waiting.len())
                .filter(|&i| view.waiting[i].key == oldest.key)
                .collect();
        }
        Decision::Start { members, riders }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn work(key: &str, age: f64) -> Work {
            Work {
                key: key.into(),
                class: "swift".into(),
                lane: "mac-xcode".into(),
                age,
                alone: false,
            }
        }

        fn view(waiting: Vec<Work>, running: Vec<Work>, busy: bool) -> View {
            View {
                waiting,
                running,
                lane_busy: busy,
                window: 300.0,
                max: 3,
            }
        }

        #[test]
        fn waits_for_neighbours_while_the_lane_is_free() {
            assert_eq!(decide(&view(vec![], vec![], false)), Decision::Idle);
            assert_eq!(
                decide(&view(vec![work("s:a", 10.0)], vec![], false)),
                Decision::Wait
            );
            assert_eq!(
                decide(&view(
                    vec![work("s:a", 301.0), work("s:b", 5.0)],
                    vec![],
                    false
                )),
                Decision::Start {
                    members: vec![0, 1],
                    riders: vec![]
                }
            );
        }

        #[test]
        fn a_busy_lane_starts_at_once_and_max_caps_a_batch() {
            let waiting = vec![
                work("s:a", 1.0),
                work("s:b", 1.0),
                work("s:a", 1.0),
                work("s:c", 1.0),
                work("s:d", 1.0),
            ];
            assert_eq!(
                decide(&view(waiting, vec![], true)),
                Decision::Start {
                    members: vec![0, 1, 3],
                    riders: vec![2]
                }
            );
        }

        #[test]
        fn the_same_tree_joins_a_running_build() {
            assert_eq!(
                decide(&view(
                    vec![work("s:x", 1.0), work("s:a", 1.0)],
                    vec![work("s:a", 900.0)],
                    true
                )),
                Decision::Join {
                    index: 1,
                    running: 0
                }
            );
        }

        #[test]
        fn an_alone_request_builds_by_itself() {
            let mut first = work("s:r", 0.0);
            first.alone = true;
            assert_eq!(
                decide(&view(
                    vec![first, work("s:b", 0.0), work("s:r", 0.0)],
                    vec![],
                    false
                )),
                Decision::Start {
                    members: vec![0],
                    riders: vec![2]
                }
            );
            let mut later = work("s:r", 0.0);
            later.alone = true;
            assert_eq!(
                decide(&view(vec![work("s:a", 400.0), later], vec![], false)),
                Decision::Start {
                    members: vec![0],
                    riders: vec![]
                }
            );
        }
    }
}

// ---------------------------------------------------------------- spool

pub fn root() -> PathBuf {
    if let Some(dir) = std::env::var_os("CITRUS_BATCHES_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
    home.join(".local/state/citrus/batches")
}

/// The spool of one kind of one repository (all its worktrees).
#[derive(Debug, Clone)]
pub struct Spool {
    pub dir: PathBuf,
    /// A worktree of the repository, for git.
    pub repo: PathBuf,
}

impl Spool {
    pub fn new(common: &Path, worktree: &Path, kind: &str) -> Self {
        let name = common
            .parent()
            .and_then(Path::file_name)
            .map_or_else(|| "repository".into(), |n| n.to_string_lossy().into_owned());
        let repository = format!("{name}-{}", crate::repo::short_path_hash(common));
        Spool {
            dir: root().join(&repository).join(kind),
            repo: worktree.to_path_buf(),
        }
    }

    fn requests(&self) -> PathBuf {
        self.dir.join("requests")
    }
    fn batches(&self) -> PathBuf {
        self.dir.join("batches")
    }

    fn lock(&self) -> Result<File> {
        std::fs::create_dir_all(self.requests())?;
        std::fs::create_dir_all(self.batches())?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join("spool.lock"))?;
        // SAFETY: flock on a descriptor this function owns.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            bail!("lock {}", self.dir.display());
        }
        Ok(file)
    }

    /// The leader's lock: held while one process gathers and builds.
    fn try_lead(&self) -> Option<File> {
        std::fs::create_dir_all(&self.dir).ok()?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join("leader.lock"))
            .ok()?;
        // SAFETY: as above.
        (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0)
            .then_some(file)
    }

    fn led(&self) -> bool {
        let Ok(file) = File::open(self.dir.join("leader.lock")) else {
            return false;
        };
        // SAFETY: as above; a shared probe released at once.
        let free = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
        !free
    }

    pub fn read(&self, id: &str) -> Result<Request> {
        let path = self.requests().join(format!("{id}.json"));
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("no batch request {id} in {}", self.dir.display()))?;
        Ok(serde_json::from_str(&text)?)
    }

    fn write(&self, request: &Request) -> Result<()> {
        write_json(
            &self.requests().join(format!("{}.json", request.id)),
            request,
        )
    }

    pub fn all(&self) -> Vec<Request> {
        let mut requests: Vec<Request> = read_dir_json(&self.requests());
        requests.sort_by(|a, b| a.enqueued.total_cmp(&b.enqueued));
        requests
    }

    pub fn batch(&self, id: &str) -> Option<Batch> {
        read_json(&self.batches().join(id).join("batch.json"))
    }

    fn save_batch(&self, batch: &Batch) -> Result<()> {
        let dir = self.batches().join(&batch.id);
        std::fs::create_dir_all(&dir)?;
        write_json(&dir.join("batch.json"), batch)
    }

    pub fn running(&self) -> Option<Batch> {
        let mut batches: Vec<Batch> = std::fs::read_dir(self.batches())
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| read_json(&entry.path().join("batch.json")))
            .filter(|batch: &Batch| batch.finished.is_none() && alive(batch.pid))
            .collect();
        batches.sort_by(|a, b| a.started.total_cmp(&b.started));
        batches.pop()
    }

    /// Cancel waiters that are gone; put the requests of a batch whose builder
    /// died back in the queue.
    fn reclaim(&self) -> Result<()> {
        let _lock = self.lock()?;
        for mut request in self.all() {
            match request.state {
                // A detached request (pid 0) gets its waiter's pid within moments.
                State::Waiting
                    if !alive(request.pid)
                        && !(request.pid == 0 && crate::lanes::now() - request.enqueued < 60.0) =>
                {
                    request.state = State::Cancelled;
                    self.write(&request)?;
                }
                State::Building => {
                    let dead = request
                        .batch
                        .as_deref()
                        .and_then(|id| self.batch(id))
                        .is_none_or(|batch| batch.finished.is_some() || !alive(batch.pid));
                    if dead {
                        request.state = if alive(request.pid) {
                            State::Waiting
                        } else {
                            State::Cancelled
                        };
                        request.batch = None;
                        self.write(&request)?;
                    }
                }
                _ => {}
            }
        }
        // Old finished requests and batch directories go.
        let horizon = crate::lanes::now() - KEEP_SECONDS;
        for request in self.all() {
            let finished = request
                .result
                .as_ref()
                .map_or(request.enqueued, |r| r.finished);
            if request.state.done() && finished < horizon {
                let _ = std::fs::remove_file(self.requests().join(format!("{}.json", request.id)));
            }
        }
        for entry in std::fs::read_dir(self.batches())
            .into_iter()
            .flatten()
            .flatten()
        {
            let batch: Option<Batch> = read_json(&entry.path().join("batch.json"));
            if batch.is_some_and(|b| b.finished.is_some_and(|at| at < horizon)) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        Ok(())
    }
}

fn alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks for existence.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&temporary, path)?;
    Ok(())
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

fn read_dir_json<T: for<'de> Deserialize<'de>>(dir: &Path) -> Vec<T> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|entry| read_json(&entry.path()))
        .collect()
}

fn new_id(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{:x}",
        chrono_stamp(),
        ((crate::lanes::now() * 1_000_000.0) as u64 % 0x00ff_ffff) ^ u64::from(std::process::id())
    )
}

fn chrono_stamp() -> String {
    let seconds = crate::lanes::now() as i64;
    // UTC yyyymmdd-hhmmss without a date crate.
    let days = seconds.div_euclid(86400);
    let rest = seconds.rem_euclid(86400);
    let (y, m, d) = civil(days);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

// ---------------------------------------------------------------- requests

pub struct Ask<'a> {
    pub kind: &'a Kind,
    pub worktree: &'a Path,
    pub common: &'a Path,
    pub alone: bool,
    pub detach: bool,
}

/// File a request (or find the same commit's) and wait for its result.
pub fn run(ask: &Ask, json: bool) -> Result<i32> {
    let spool = Spool::new(ask.common, ask.worktree, &ask.kind.name);
    let dirty = git(
        ask.worktree,
        &["status", "--porcelain", "--untracked-files=no"],
    )?;
    if !dirty.is_empty() {
        bail!("commit first: a batch builds commits, and this worktree has uncommitted changes");
    }
    let commit = git(ask.worktree, &["rev-parse", "HEAD"])?;
    let branch = git(ask.worktree, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let tree = git(ask.worktree, &["rev-parse", "HEAD^{tree}"])?;
    spool.reclaim()?;
    write_json(&spool.dir.join("kind.json"), ask.kind)?;
    let id = {
        let _lock = spool.lock()?;
        let same = spool.all().into_iter().rev().find(|r| {
            (r.tree == tree || r.commit == commit)
                && r.alone == ask.alone
                && r.state != State::Cancelled
                && r.state != State::Fail
        });
        match same {
            Some(request) => {
                if !json {
                    eprintln!(
                        "citrus batch: {} already asked for {} ({:?})",
                        request.id,
                        &commit[..10.min(commit.len())],
                        request.state
                    );
                }
                request.id
            }
            None => {
                let request = Request {
                    id: new_id("b"),
                    kind: ask.kind.name.clone(),
                    branch,
                    commit,
                    tree,
                    worktree: ask.worktree.display().to_string(),
                    enqueued: crate::lanes::now(),
                    pid: if ask.detach {
                        0
                    } else {
                        std::process::id() as i64
                    },
                    alone: ask.alone,
                    state: State::Waiting,
                    batch: None,
                    result: None,
                };
                spool.write(&request)?;
                request.id
            }
        }
    };
    if ask.detach {
        let log = spool.dir.join(format!("{id}.waiter.log"));
        let out = File::create(&log)?;
        let child = Command::new(std::env::current_exe()?)
            .args(["batch", "wait", &id])
            .current_dir(ask.worktree)
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out)
            .process_group(0)
            .spawn()?;
        {
            let _lock = spool.lock()?;
            let mut request = spool.read(&id)?;
            if request.pid == 0 {
                request.pid = child.id() as i64;
                spool.write(&request)?;
            }
        }
        report(&spool, &spool.read(&id)?, json, true);
        return Ok(0);
    }
    wait(&spool, ask.kind, &id, json)
}

use std::os::unix::process::CommandExt as _;

/// Wait for a request; lead its kind whenever nobody else does.
pub fn wait(spool: &Spool, kind: &Kind, id: &str, json: bool) -> Result<i32> {
    {
        // A waiter adopts its request: the request lives while this process does.
        let _lock = spool.lock()?;
        let mut request = spool.read(id)?;
        if !request.state.done() && !alive(request.pid) {
            request.pid = std::process::id() as i64;
            spool.write(&request)?;
        }
    }
    let mut said = String::new();
    loop {
        let request = spool.read(id)?;
        if request.state.done() {
            report(spool, &request, json, false);
            return Ok(match request.state {
                State::Pass => 0,
                State::Fail => 1,
                _ => 3,
            });
        }
        if let Some(leader) = spool.try_lead() {
            lead(spool, kind)?;
            drop(leader);
            continue;
        }
        let line = progress(spool, &request);
        if !json && line != said {
            eprintln!("citrus batch: {line}");
            said = line;
        }
        std::thread::sleep(POLL);
    }
}

fn progress(spool: &Spool, request: &Request) -> String {
    match (
        &request.state,
        request.batch.as_deref().and_then(|b| spool.batch(b)),
    ) {
        (State::Building, Some(batch)) => format!(
            "{} in batch {} ({}): {}",
            request.id,
            batch.id,
            batch.branches.join(" + "),
            batch.stage
        ),
        _ => {
            let waiting = spool
                .all()
                .into_iter()
                .filter(|r| r.state == State::Waiting)
                .count();
            format!(
                "{} waits for a batch of {} ({waiting} waiting)",
                request.id, request.kind
            )
        }
    }
}

fn report(spool: &Spool, request: &Request, json: bool, detached: bool) {
    if json {
        let batch = request.batch.as_deref().and_then(|b| spool.batch(b));
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema": crate::SCHEMA,
                "request": request,
                "batch": batch,
                "next": [format!("citrus wait {}", request.id), "citrus batch status".to_string()],
            }))
            .unwrap_or_default()
        );
        return;
    }
    if detached {
        println!(
            "{} queued for a batch of {} · citrus wait {}",
            request.id, request.kind, request.id
        );
        return;
    }
    let state = match request.state {
        State::Pass => "PASS",
        State::Fail => "FAIL",
        State::Cancelled => "cancelled",
        _ => "waiting",
    };
    match &request.result {
        Some(outcome) => {
            println!(
                "{} {state} · build {} of {} ({:.0} min)",
                request.id,
                outcome.build,
                outcome.branches.join(" + "),
                outcome.seconds / 60.0
            );
            if !outcome.note.is_empty() {
                println!("  {}", outcome.note);
            }
            println!("  artifacts {}", outcome.artifacts);
            println!("  log {}", outcome.log);
        }
        None => println!("{} {state}", request.id),
    }
}

// ---------------------------------------------------------------- leading

/// Gather and build until no request of the kind waits.
fn lead(spool: &Spool, kind: &Kind) -> Result<()> {
    loop {
        spool.reclaim()?;
        let waiting: Vec<Request> = spool
            .all()
            .into_iter()
            .filter(|r| r.state == State::Waiting)
            .collect();
        if waiting.is_empty() {
            return Ok(());
        }
        let busy = crate::lanes::states().into_iter().any(|lane| {
            lane.lane == kind.lane
                && (lane.running.len() >= lane.capacity || !lane.waiting.is_empty())
        });
        let running = spool.running();
        let running_requests: Vec<Request> = running
            .as_ref()
            .map(|batch| {
                spool
                    .all()
                    .into_iter()
                    .filter(|r| r.batch.as_deref() == Some(batch.id.as_str()))
                    .collect()
            })
            .unwrap_or_default();
        let view = rule::View {
            waiting: waiting.iter().map(|r| work(kind, r)).collect(),
            running: running_requests.iter().map(|r| work(kind, r)).collect(),
            lane_busy: busy,
            window: kind.window as f64,
            max: kind.max,
        };
        match rule::decide(&view) {
            rule::Decision::Idle => return Ok(()),
            rule::Decision::Wait => {
                std::thread::sleep(POLL);
                continue;
            }
            rule::Decision::Join { index, running: at } => {
                join(spool, &waiting[index], &running_requests[at])?;
                continue;
            }
            rule::Decision::Start { .. } => {}
        }
        let names = waiting
            .iter()
            .take(kind.max)
            .map(|r| r.branch.as_str())
            .collect::<Vec<_>>()
            .join(" + ");
        let label = format!("batch {}: {names}", kind.name);
        let command = vec![
            std::env::current_exe()?.to_string_lossy().into_owned(),
            "batch".into(),
            "exec".into(),
            spool.dir.display().to_string(),
            spool.repo.display().to_string(),
            serde_json::to_string(kind)?,
        ];
        let code = crate::lanes::run(&crate::lanes::Request {
            lane: &kind.lane,
            priority: 0,
            label: Some(&label),
            command: &command,
            quiet: true,
            perf: false,
            exclusive: false,
            device: false,
            disk: Default::default(),
        })?;
        if code != 0 {
            eprintln!("citrus batch: the batch builder exited {code}");
        }
        // Whatever the builder left unfinished goes back to the queue (or is
        // failed if its builder keeps dying: three attempts).
        spool.reclaim()?;
    }
}

fn work(kind: &Kind, request: &Request) -> rule::Work {
    rule::Work {
        key: format!(
            "{}:{}",
            kind.name,
            if request.tree.is_empty() {
                &request.commit
            } else {
                &request.tree
            }
        ),
        class: kind.name.clone(),
        lane: kind.lane.clone(),
        age: crate::lanes::now() - request.enqueued,
        alone: request.alone,
    }
}

/// `joiner` is the same tree as `host`, which a running batch builds: it takes
/// the host's result (now, if the host is decided already).
fn join(spool: &Spool, joiner: &Request, host: &Request) -> Result<()> {
    let _lock = spool.lock()?;
    let mut joiner = spool.read(&joiner.id)?;
    let host = spool.read(&host.id)?;
    if joiner.state != State::Waiting {
        return Ok(());
    }
    if host.state.done() {
        joiner.state = host.state.clone();
        joiner.result = host.result.clone();
    } else {
        joiner.state = State::Building;
    }
    joiner.batch = host.batch.clone();
    spool.write(&joiner)
}

/// Claim the waiting requests (the lane is held), merge, build, split red ones.
pub fn exec(spool_dir: &Path, repo: &Path, kind: &Kind) -> Result<i32> {
    let spool = Spool {
        dir: spool_dir.to_path_buf(),
        repo: repo.to_path_buf(),
    };
    let batch_id = new_id("batch");
    let members = {
        let _lock = spool.lock()?;
        let waiting: Vec<Request> = spool
            .all()
            .into_iter()
            .filter(|r| r.state == State::Waiting)
            .collect();
        let view = rule::View {
            waiting: waiting.iter().map(|r| work(kind, r)).collect(),
            running: Vec::new(),
            lane_busy: true,
            window: 0.0,
            max: kind.max,
        };
        let (members, riders) = match rule::decide(&view) {
            rule::Decision::Start { members, riders } => (members, riders),
            _ => (Vec::new(), Vec::new()),
        };
        for &index in &riders {
            let mut rider = waiting[index].clone();
            rider.state = State::Building;
            rider.batch = Some(batch_id.clone());
            spool.write(&rider)?;
        }
        let chosen: Vec<Request> = members.iter().map(|&i| waiting[i].clone()).collect();
        for request in &chosen {
            let mut request = request.clone();
            request.state = State::Building;
            request.batch = Some(batch_id.clone());
            spool.write(&request)?;
        }
        chosen
    };
    if members.is_empty() {
        return Ok(0);
    }
    let mut batch = Batch {
        id: batch_id.clone(),
        kind: kind.name.clone(),
        members: members.iter().map(|r| r.id.clone()).collect(),
        branches: members.iter().map(|r| r.branch.clone()).collect(),
        started: crate::lanes::now(),
        pid: std::process::id() as i64,
        stage: "merging".into(),
        builds: Vec::new(),
        finished: None,
    };
    spool.save_batch(&batch)?;
    let mut builder = Builder {
        spool: &spool,
        kind,
        batch: &mut batch,
        fetched: false,
    };
    builder.group(members, "")?;
    batch.finished = Some(crate::lanes::now());
    batch.stage = "done".into();
    spool.save_batch(&batch)?;
    Ok(0)
}

struct Builder<'a> {
    spool: &'a Spool,
    kind: &'a Kind,
    batch: &'a mut Batch,
    fetched: bool,
}

impl Builder<'_> {
    /// Build a group: one build for several (merged on the base), split when red.
    fn group(&mut self, members: Vec<Request>, note: &str) -> Result<()> {
        if members.len() == 1 {
            let member = &members[0];
            let (passed, outcome) = self.build(
                std::slice::from_ref(&member.branch),
                &member.commit,
                false,
                note,
            )?;
            return self.decide(&members, passed, outcome);
        }
        if !self.fetched {
            if let Some((remote, _)) = self.kind.base.split_once('/') {
                let _ = git(&self.spool.repo, &["fetch", "-q", remote]);
            }
            self.fetched = true;
        }
        let base = git(
            &self.spool.repo,
            &["rev-parse", &format!("{}^{{commit}}", self.kind.base)],
        )
        .with_context(|| format!("batch base {}", self.kind.base))?;
        let tree = self.tree(&base)?;
        self.batch.stage = format!("merging {} branches", members.len());
        self.spool.save_batch(self.batch)?;
        let mut merged = Vec::new();
        let mut conflicted = Vec::new();
        for member in members {
            let message = format!("citrus batch {}: {}", self.batch.id, member.branch);
            let result = git(
                &tree,
                &[
                    "-c",
                    "user.name=citrus",
                    "-c",
                    "user.email=citrus@localhost",
                    "merge",
                    "-q",
                    "--no-ff",
                    "--no-edit",
                    "-m",
                    &message,
                    &member.commit,
                ],
            );
            if result.is_err() {
                let _ = git(&tree, &["merge", "--abort"]);
                conflicted.push(member);
            } else {
                merged.push(member);
            }
        }
        let commit = git(&tree, &["rev-parse", "HEAD"])?;
        match merged.len() {
            0 => {}
            1 => self.group(merged, note)?,
            _ => {
                let branches: Vec<String> = merged.iter().map(|r| r.branch.clone()).collect();
                let (passed, outcome) = self.build(&branches, &commit, true, note)?;
                if passed {
                    self.decide(&merged, true, outcome)?;
                } else {
                    let half = merged.len() / 2;
                    let right = merged.split_off(half);
                    let note = format!("the batch {} was red; split", outcome.build);
                    self.group(merged, &note)?;
                    self.group(right, &note)?;
                }
            }
        }
        for member in conflicted {
            self.group(
                vec![member],
                "did not merge with the others on the base: built alone",
            )?;
        }
        Ok(())
    }

    /// The kind's own worktree, kept between batches (what a build prepares in
    /// it, like exported submodules, stays), checked out clean at `commit`.
    fn tree(&self, commit: &str) -> Result<PathBuf> {
        let tree = self.spool.dir.join("tree");
        let path = tree.display().to_string();
        if tree.join(".git").exists() && git(&tree, &["rev-parse", "--git-dir"]).is_ok() {
            let _ = git(&tree, &["merge", "--abort"]);
            git(&tree, &["reset", "-q", "--hard"])?;
            git(&tree, &["clean", "-fdq"])?;
            git(&tree, &["checkout", "-q", "--detach", commit])?;
        } else {
            let _ = std::fs::remove_dir_all(&tree);
            let _ = git(&self.spool.repo, &["worktree", "prune"]);
            git(
                &self.spool.repo,
                &["worktree", "add", "-q", "--detach", &path, commit],
            )?;
        }
        Ok(tree)
    }

    fn dir(&self) -> PathBuf {
        self.spool.batches().join(&self.batch.id)
    }

    /// One build in `tree` (made here at `commit` when absent).
    fn build(
        &mut self,
        branches: &[String],
        commit: &str,
        merged: bool,
        note: &str,
    ) -> Result<(bool, Outcome)> {
        let number = self.batch.builds.len() + 1;
        let build_id = format!("{}.{number}", self.batch.id);
        let dir = self.dir();
        let tree = if merged {
            self.spool.dir.join("tree")
        } else {
            self.tree(commit)?
        };
        let out = dir.join(format!("out-{number}"));
        std::fs::create_dir_all(&out)?;
        let log_path = dir.join(format!("build-{number}.log"));
        let started = crate::lanes::now();
        self.batch.builds.push(Build {
            id: build_id.clone(),
            branches: branches.to_vec(),
            commit: commit.to_owned(),
            started,
            passed: None,
            seconds: 0.0,
        });
        self.batch.stage = format!("building {build_id}: {}", branches.join(" + "));
        self.spool.save_batch(self.batch)?;
        let log = File::create(&log_path)?;
        let status = Command::new(&self.kind.command[0])
            .args(&self.kind.command[1..])
            .current_dir(&tree)
            .env("CITRUS_BATCH_OUT", &out)
            .env("CITRUS_BATCH_ID", &build_id)
            .env("CITRUS_BATCH_BRANCHES", branches.join(","))
            .env("CITRUS_BATCH_COMMIT", commit)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .status();
        let passed = status.as_ref().is_ok_and(|s| s.success());
        if let Err(error) = &status {
            let _ = std::fs::write(&log_path, format!("could not start the command: {error}\n"));
        }
        let seconds = crate::lanes::now() - started;
        if let Some(build) = self.batch.builds.last_mut() {
            build.passed = Some(passed);
            build.seconds = seconds;
        }
        self.spool.save_batch(self.batch)?;
        Ok((
            passed,
            Outcome {
                build: build_id,
                branches: branches.to_vec(),
                commit: commit.to_owned(),
                artifacts: out.display().to_string(),
                log: log_path.display().to_string(),
                finished: crate::lanes::now(),
                seconds,
                note: note.to_owned(),
            },
        ))
    }

    fn decide(&self, members: &[Request], passed: bool, outcome: Outcome) -> Result<()> {
        let _lock = self.spool.lock()?;
        let state = if passed { State::Pass } else { State::Fail };
        for member in members {
            let mut request = self.spool.read(&member.id)?;
            request.state = state.clone();
            request.result = Some(outcome.clone());
            self.spool.write(&request)?;
        }
        // Riders and joiners: the same tree in this batch.
        for mut request in self.spool.all() {
            let same = members.iter().any(|m| {
                (!m.tree.is_empty() && m.tree == request.tree) || m.commit == request.commit
            });
            if request.state == State::Building
                && request.batch.as_deref() == Some(self.batch.id.as_str())
                && same
            {
                request.state = state.clone();
                request.result = Some(outcome.clone());
                self.spool.write(&request)?;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- status

/// Every spool on this machine: what waits, what builds, what finished lately.
pub fn spools() -> Vec<(String, String, PathBuf)> {
    let mut found = Vec::new();
    for repository in std::fs::read_dir(root()).into_iter().flatten().flatten() {
        for kind in std::fs::read_dir(repository.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            if kind.path().join("requests").is_dir() {
                found.push((
                    repository.file_name().to_string_lossy().into_owned(),
                    kind.file_name().to_string_lossy().into_owned(),
                    kind.path(),
                ));
            }
        }
    }
    found.sort();
    found
}

pub fn status_value() -> serde_json::Value {
    let horizon = crate::lanes::now() - 86400.0;
    let kinds: Vec<serde_json::Value> = spools()
        .into_iter()
        .map(|(repository, kind, dir)| {
            let spool = Spool {
                dir,
                repo: PathBuf::new(),
            };
            let requests = spool.all();
            let waiting: Vec<&Request> = requests
                .iter()
                .filter(|r| r.state == State::Waiting && alive(r.pid))
                .collect();
            let recent: Vec<&Request> = requests
                .iter()
                .filter(|r| {
                    r.state.done() && r.result.as_ref().is_some_and(|o| o.finished > horizon)
                })
                .collect();
            serde_json::json!({
                "repository": repository,
                "kind": kind,
                "led": spool.led(),
                "waiting": waiting,
                "building": spool.running(),
                "recent": recent,
            })
        })
        .filter(|value| {
            value["waiting"].as_array().is_some_and(|a| !a.is_empty())
                || !value["building"].is_null()
                || value["recent"].as_array().is_some_and(|a| !a.is_empty())
        })
        .collect();
    serde_json::json!(kinds)
}

/// Short lines for `citrus batch status` and `citrus pool`.
pub fn status_lines() -> Vec<String> {
    let now = crate::lanes::now();
    let mut lines = Vec::new();
    for kind in status_value().as_array().cloned().unwrap_or_default() {
        let name = format!(
            "{} {}",
            kind["repository"].as_str().unwrap_or_default(),
            kind["kind"].as_str().unwrap_or_default()
        );
        if let Some(batch) = kind["building"].as_object() {
            let started = batch.get("started").and_then(|v| v.as_f64()).unwrap_or(now);
            lines.push(format!(
                "batch {name}: {} · {} · {:.0} min",
                batch.get("id").and_then(|v| v.as_str()).unwrap_or_default(),
                batch
                    .get("stage")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default(),
                (now - started) / 60.0
            ));
        }
        let waiting = kind["waiting"].as_array().cloned().unwrap_or_default();
        if !waiting.is_empty() {
            let oldest = waiting
                .iter()
                .filter_map(|r| r["enqueued"].as_f64())
                .fold(now, f64::min);
            lines.push(format!(
                "batch {name}: {} waiting ({}), oldest {:.0} min",
                waiting.len(),
                waiting
                    .iter()
                    .filter_map(|r| r["branch"].as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                (now - oldest) / 60.0
            ));
        }
        for request in kind["recent"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .rev()
            .take(5)
        {
            let result = &request["result"];
            lines.push(format!(
                "batch {name}: {} {} {} · build {} of {}",
                request["id"].as_str().unwrap_or_default(),
                request["branch"].as_str().unwrap_or_default(),
                request["state"].as_str().unwrap_or_default(),
                result["build"].as_str().unwrap_or_default(),
                result["branches"]
                    .as_array()
                    .map(|b| b
                        .iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(" + "))
                    .unwrap_or_default()
            ));
        }
    }
    lines
}

/// The kind a spool was last asked for (its waiters lead with it).
pub fn kind_of(spool: &Spool, request: &Request) -> Result<Kind> {
    read_json(&spool.dir.join("kind.json"))
        .with_context(|| format!("no kind.json for batch {}", request.kind))
}

/// The spool and kind of a request id, found on this machine.
pub fn find(id: &str) -> Option<(Spool, Request)> {
    for (_, _, dir) in spools() {
        let spool = Spool {
            dir,
            repo: PathBuf::new(),
        };
        if let Ok(request) = spool.read(id) {
            let repo = PathBuf::from(&request.worktree);
            return Some((Spool { repo, ..spool }, request));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, line: &str) {
        let status = Command::new("/bin/sh")
            .args(["-c", line])
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "{line}");
    }

    fn request(spool: &Spool, branch: &str, commit: &str, worktree: &Path) -> Request {
        let request = Request {
            id: new_id("b") + branch,
            kind: "sim".into(),
            branch: branch.into(),
            commit: commit.into(),
            tree: git(worktree, &["rev-parse", &format!("{commit}^{{tree}}")]).unwrap(),
            worktree: worktree.display().to_string(),
            enqueued: crate::lanes::now(),
            pid: std::process::id() as i64,
            alone: false,
            state: State::Waiting,
            batch: None,
            result: None,
        };
        let _lock = spool.lock().unwrap();
        spool.write(&request).unwrap();
        request
    }

    /// Three branches: two merge and build green together; the third conflicts
    /// and builds alone; with a breaking branch the batch splits.
    #[test]
    fn merges_builds_once_and_splits_red() {
        let temp = std::env::temp_dir().join(format!("citrus-batch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp);
        let repo = temp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh(
            &repo,
            "git init -q -b main . && echo base > f && echo 0 > n && git add . && git commit -qm base",
        );
        sh(
            &repo,
            "git branch a && git branch b && git branch c && git branch d",
        );
        sh(
            &repo,
            "git checkout -q a && echo a > a && git add a && git commit -qm a",
        );
        sh(
            &repo,
            "git checkout -q b && echo b > b && git add b && git commit -qm b",
        );
        sh(
            &repo,
            "git checkout -q c && echo c > f && git add f && git commit -qm c",
        );
        sh(
            &repo,
            "git checkout -q d && echo broken > broken && git add broken && git commit -qm d",
        );
        sh(
            &repo,
            "git checkout -q main && echo main > f && git commit -qam main",
        );
        let head = |branch: &str| git(&repo, &["rev-parse", branch]).unwrap();
        let spool = Spool {
            dir: temp.join("spool"),
            repo: repo.clone(),
        };
        let kind = Kind {
            name: "sim".into(),
            // Counts builds; red when the tree has `broken`.
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "echo $CITRUS_BATCH_BRANCHES >> {0}/builds; ls > $CITRUS_BATCH_OUT/files; test ! -e broken",
                    temp.display()
                ),
            ],
            lane: "test".into(),
            window: 0,
            base: "main".into(),
            max: 8,
            about: String::new(),
        };
        let a = request(&spool, "a", &head("a"), &repo);
        let b = request(&spool, "b", &head("b"), &repo);
        let c = request(&spool, "c", &head("c"), &repo);
        exec(&spool.dir, &repo, &kind).unwrap();
        let builds = std::fs::read_to_string(temp.join("builds")).unwrap();
        assert_eq!(builds, "a,b\nc\n", "{builds}");
        for id in [&a.id, &b.id, &c.id] {
            assert_eq!(spool.read(id).unwrap().state, State::Pass);
        }
        let ab = spool.read(&a.id).unwrap().result.unwrap();
        let files = std::fs::read_to_string(Path::new(&ab.artifacts).join("files")).unwrap();
        assert!(files.contains('a') && files.contains('b'), "{files}");
        assert_eq!(spool.read(&b.id).unwrap().result.unwrap().build, ab.build);

        std::fs::remove_file(temp.join("builds")).unwrap();
        let a2 = request(&spool, "a", &head("a"), &repo);
        let b2 = request(&spool, "b", &head("b"), &repo);
        let d = request(&spool, "d", &head("d"), &repo);
        exec(&spool.dir, &repo, &kind).unwrap();
        let builds = std::fs::read_to_string(temp.join("builds")).unwrap();
        // a+b+d red → [a] and [b, d]; b+d red → [b], [d].
        assert_eq!(builds, "a,b,d\na\nb,d\nb\nd\n", "{builds}");
        assert_eq!(spool.read(&a2.id).unwrap().state, State::Pass);
        assert_eq!(spool.read(&b2.id).unwrap().state, State::Pass);
        assert_eq!(spool.read(&d.id).unwrap().state, State::Fail);
        // One kept tree for the kind, beside the repository's own.
        assert_eq!(
            git(&repo, &["worktree", "list"]).unwrap().lines().count(),
            2
        );
        let _ = std::fs::remove_dir_all(&temp);
    }
}
