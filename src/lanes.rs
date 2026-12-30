//! Lanes: one queue for each scarce resource of a machine (Xcode and the
//! simulator on the Mac), with a capacity the project sets and priorities.
//!
//! `citrus lane run <lane> [--priority P] -- <command>` waits for its turn,
//! runs the command, and leaves. The queue is a file per lane under
//! `~/.local/state/citrus/lanes` guarded by `flock`: it needs no network,
//! survives any process, and every worktree on the machine sees the same one.
//!
//! - Order: a higher priority goes first (release > merge-queue > owner-build > integrate >
//!   agent-check), equal ones in arrival order. A running command is never
//!   interrupted.
//! - A waiter or holder whose process is gone, or that stopped beating for
//!   [`STALE`], leaves the queue on the next look of anyone: no lane stays
//!   taken by a dead process.
//! - Inside a lane (`CITRUS_LANE` set) the same lane is already held: nested
//!   `citrus lane run` and the shims run the command directly.
//! - The legacy lock file a lane names (`legacy_lock`) is taken too, so scripts
//!   that still use `lockf` on it keep excluding and being excluded; a
//!   descendant of the lane's command that waits for it gets it (the lane lets
//!   go of it), so old scripts run inside a lane do not deadlock.
//! - A command may ask for free disk (`--disk-free`, `--disk-stop`,
//!   [`crate::sched::DiskLimits`]). Its own process waits and stops by its own
//!   arguments; the queue file says only why it waits.
//! - Every finished entry is a line of `history.jsonl`: wait and run time by
//!   lane and priority for `citrus status` and `citrus stats`.

use crate::progress::Verdict;
use anyhow::{Context as _, Result, bail};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

const OWNER_BUILD: i32 = 30;
pub const MERGE_QUEUE: i32 = 40;
/// A light batch beside a heavy one: before the checks the heavy one still waits with.
pub const MERGE_QUEUE_SIDE: i32 = 45;
pub const RELEASE: i32 = 50;
/// The pool run that proves a release's checks: before everything, also what somebody raised
/// by hand (26.12: a gate at 50 waited 27 minutes behind runs raised to 99). Above
/// [`RELEASE`] only in the pool: in a lane its checks are a release's like any other.
pub const RELEASE_GATE: i32 = 1000;
/// The note of a holder that waits for the legacy lock.
const LEGACY_WAIT: &str = "waits for the legacy lock";

/// Priorities, highest first.
pub const PRIORITIES: &[(&str, i32)] = &[
    ("release", RELEASE),
    ("merge-queue", MERGE_QUEUE),
    ("owner-build", OWNER_BUILD),
    ("integrate", 10),
    ("agent-check", 0),
];

/// An entry that stopped beating this long is gone (its process hangs or
/// lives on another machine that stopped).
pub const STALE: f64 = 120.0;
/// But a command that runs here, with its holder alive, has this long: on a
/// Mac at load 300 a holder came to no beat in two minutes (25.12 19:44 and
/// 20:00), and its neighbours ended a live build and started beside it.
const SILENT: f64 = 900.0;
/// A holder whose own process is gone while its command still runs has this
/// long since its last beat (it beats every 5 s): then the command is stopped
/// and the place is free. 24.12 06:07: a killed booking kept mac-xcode for a
/// minute and a half more, though its Mac lock was free at once.
const ORPHAN: f64 = 15.0;
const BEAT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(500);

pub fn priority_value(name: &str) -> Result<i32> {
    PRIORITIES
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, value)| *value)
        .with_context(|| {
            format!(
                "unknown priority `{name}`; one of {}",
                PRIORITIES
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

pub fn priority_name(value: i32) -> &'static str {
    if (20..OWNER_BUILD).contains(&value) {
        return "release";
    }
    PRIORITIES
        .iter()
        .find(|(_, known)| value >= *known)
        .map_or("agent-check", |(name, _)| name)
}

/// Whether checks of this priority are a release's; older requesters send their release
/// gates at 20.
pub fn is_release(priority: i32) -> bool {
    priority >= RELEASE || priority == 20
}

pub fn inherited_priority() -> i32 {
    match std::env::var("CITRUS_RUN_PRIORITY")
        .ok()
        .and_then(|value| value.parse::<i32>().ok())
        .unwrap_or_default()
    {
        20 | RELEASE_GATE => RELEASE, // 20: release gates from older requesters
        value => value,
    }
}

/// The lane priority of a request. Release priority comes from a release
/// (`CITRUS_RELEASE_ID`) or a release-priority caller; asked for by anyone
/// else it is an owner build: ahead of agent checks, but it does not reserve
/// the Mac lease or stop the pool (13.12: game renders queued at release 46
/// times in 6 hours and held the pool each time).
pub(crate) fn lane_priority(requested: i32, inherited: i32, release: bool) -> i32 {
    if release {
        return requested.max(RELEASE);
    }
    let requested = if requested >= RELEASE && inherited < RELEASE {
        OWNER_BUILD
    } else {
        requested
    };
    if inherited >= OWNER_BUILD {
        requested.max(inherited)
    } else {
        requested
    }
}

/// A lane as the project declares it: `#![lane("mac-xcode", capacity = 1)]`.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Policy {
    pub name: String,
    pub capacity: usize,
    /// A lock file older scripts take with `lockf` for the same resource.
    #[serde(default)]
    pub legacy_lock: Option<String>,
    /// A file older scripts read as "an owner build waits": kept fresh while
    /// an owner-build waits in this lane.
    #[serde(default)]
    pub legacy_priority: Option<String>,
    /// What the lane is for (shown by `citrus lane status`).
    #[serde(default)]
    pub about: String,
    /// The longest a command may hold the lane, seconds (0: no limit): then its
    /// whole process group is stopped and the lane is free.
    #[serde(default)]
    pub ttl: u64,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub id: String,
    pub priority: i32,
    pub label: String,
    pub host: String,
    pub pid: i64,
    #[serde(default)]
    pub child: i64,
    pub cwd: String,
    pub enqueued: f64,
    #[serde(default)]
    pub started: Option<f64>,
    /// When a command past its lane's limit really started: `started` then
    /// moves with the clock, because Citrus builds of other checkouts take the
    /// lane away once `started` is older than the limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub began: Option<f64>,
    pub beat: f64,
    /// Why a started entry is not running its command yet (legacy lock).
    #[serde(default)]
    pub note: String,
    /// The Citrus check this command serves (`CITRUS_CHECK`), if any: a pool
    /// agent tells a check waiting for the lane from one running in it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub check: String,
    #[serde(default)]
    pub class: String,
    /// `lane run --perf`: a measurement that needs the machine quiet. The
    /// pool agent starts no new checks while it runs (for at most
    /// [`PERF_MAX_SECONDS`]); checks already running finish.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub perf: bool,
    /// An interactive release or a check already claimed by a pool agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub release_local: bool,
    /// The release this command is a step of (`CITRUS_RELEASE_ID`): its
    /// abandon or cancel stops it (18.12: two waiters of an abandoned release
    /// sat in heavy for 3 h 44 min).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release: String,
    /// Its last runs were short ([`known_short`]): it may take the lane's
    /// place for short commands.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub short: bool,
    /// It runs in that place, beside the lane's capacity.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub short_place: bool,
    /// What it uses at its last beat, with everything it started: memory in
    /// MiB and cores (none before the first look, and from older builds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cores: Option<f64>,
}

/// Cores used between two looks at the processes of a command. One that ended
/// in between is not counted, one that started counts from its start.
fn cores_between(before: &BTreeMap<i64, f64>, after: &BTreeMap<i64, f64>, seconds: f64) -> f64 {
    let used: f64 = after
        .iter()
        .map(|(pid, cpu)| (cpu - before.get(pid).copied().unwrap_or(0.0)).max(0.0))
        .sum();
    used / seconds.max(0.1)
}

/// The longest a `--perf` command keeps the pool from new checks (14.12:
/// `pool drain` by hand for measurements, resumed late or not at all, left
/// the pool idle at night; owner 12.12: no pause longer than that).
pub const PERF_MAX_SECONDS: f64 = 1800.0;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Finished {
    pub lane: String,
    pub priority: i32,
    pub label: String,
    pub wait: f64,
    pub run: f64,
    pub exit: Option<i32>,
    /// passed, failed, cancelled (left the queue), lost (process gone)
    pub outcome: String,
    pub ended: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak: Option<crate::resource_budget::Profile>,
    /// It ran in the lane's place for short commands.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub short_place: bool,
    /// The most memory its processes held together, by a look every
    /// [`MEMORY_LOOK`] (none for a command that ended sooner).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u64>,
    /// Processor time of the command and what it waited for; not of servers it
    /// talked to (Bazel, sccache) or left running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_seconds: Option<f64>,
    /// Seconds a device waited for the Mac, by [`device_hold`] (the rule of 24.12).
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub device_held: std::collections::BTreeMap<String, f64>,
}

/// Processor seconds of this process's ended children and theirs.
fn children_cpu() -> f64 {
    // SAFETY: getrusage fills the zeroed struct it is given.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_CHILDREN, &mut usage) != 0 {
            return 0.0;
        }
        usage
    };
    let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}

pub fn root() -> PathBuf {
    if let Some(dir) = std::env::var_os("CITRUS_LANES_DIR").filter(|value| !value.is_empty()) {
        return PathBuf::from(dir);
    }
    home().join(".local/state/citrus/lanes")
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

pub(crate) fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

pub(crate) fn host() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: gethostname writes at most the buffer's length.
    let ok = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0;
    let name = if ok {
        let end = buffer
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(buffer.len());
        String::from_utf8_lossy(&buffer[..end]).into_owned()
    } else {
        String::new()
    };
    name.split('.').next().unwrap_or_default().to_owned()
}

/// Whether this process is part of work that a lane, a pool agent, a local check or a release
/// already started: what it runs belongs to that work and does not wait on its own.
pub fn inside_started_work() -> bool {
    [
        "CITRUS_LANE",
        "CITRUS_POOL_RUN",
        "CITRUS_LOCAL_CHECK",
        "CITRUS_RELEASE_ID",
    ]
    .iter()
    .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()))
}

/// SIGTERM to a process group, SIGKILL if it is still there after 5 s.
fn stop_group(leader: i64) {
    if leader <= 1 {
        return;
    }
    // SAFETY: plain signal delivery to a process group this lane started.
    unsafe { libc::kill(-(leader as libc::pid_t), libc::SIGTERM) };
    for _ in 0..50 {
        if !alive(leader) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // SAFETY: as above.
    unsafe { libc::kill(-(leader as libc::pid_t), libc::SIGKILL) };
}

/// How often a running command's memory is measured.
const MEMORY_LOOK: Duration = Duration::from_secs(2);

/// The command's memory (MiB), and why it must stop for it
/// (`kernel::rules::memory_ceiling`) with its processes. `CITRUS_LANE_MEMORY_MIB` can only lower the ceiling.
fn over_memory(child: i64, class: &str, priority: i32) -> (u64, Vec<i32>, Option<String>) {
    use crate::kernel::rules;
    let Ok(child) = i32::try_from(child) else {
        return (0, Vec::new(), None);
    };
    let (used, pids) = crate::admission::tree_footprint(child);
    let own = std::env::var("CITRUS_LANE_MEMORY_MIB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok());
    if let Some(own) = own.filter(|own| used > *own) {
        let why = format!("uses {used} MiB, over its own CITRUS_LANE_MEMORY_MIB={own}");
        return (used, pids, Some(why));
    }
    let reserved = crate::admission::reserved_gib(class);
    // The system sample costs three commands: only a command well over its
    // reservation needs it.
    let free = (used > 2 * reserved * 1024)
        .then(crate::admission::sample)
        .flatten()
        .map(|memory| memory.pressure_free_percent);
    let total = crate::admission::total_gib();
    let why = rules::memory_ceiling(used, reserved, total, free, priority);
    (used, pids, why)
}

pub(crate) fn alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks for existence.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

// ---------------------------------------------------------------- policy

/// Remember the project's lanes where `citrus lane` finds them without the
/// project (a command in a checkout outside the repository uses them too).
pub fn sync_policy(lanes: &[Policy]) {
    if lanes.is_empty() {
        return;
    }
    let path = root().join("policy.json");
    let mut known = policies();
    for lane in lanes {
        let mut lane = lane.clone();
        // The file is shared by every checkout: one that is weeks behind must
        // not bring back a limit that was raised since (22.12: 9000 s over
        // 14400 s under a running iOS build). To lower a limit, edit the file.
        if let Some(before) = known.get(&lane.name) {
            lane.ttl = longer_limit(before.ttl, lane.ttl);
        }
        known.insert(lane.name.clone(), lane);
    }
    known.remove("heavy");
    let Ok(text) = serde_json::to_string_pretty(&known) else {
        return;
    };
    if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
        return;
    }
    let _ = std::fs::create_dir_all(root());
    let temporary = path.with_extension(format!("json.{}", std::process::id()));
    if std::fs::write(&temporary, text).is_ok() {
        let _ = std::fs::rename(&temporary, &path);
    }
}

pub fn policies() -> BTreeMap<String, Policy> {
    let mut known: BTreeMap<String, Policy> = std::fs::read_to_string(root().join("policy.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    known
        .entry(crate::devices::ANDROID_LANE.into())
        .or_insert_with(|| Policy {
            name: crate::devices::ANDROID_LANE.into(),
            capacity: 1,
            about: "Android emulators of the Citrus device pool (citrus device run --kind android)"
                .into(),
            ttl: 3600,
            ..Policy::default()
        });
    known
        .entry(crate::browser::LANE.into())
        .or_insert_with(|| Policy {
            name: crate::browser::LANE.into(),
            capacity: crate::browser::CAPACITY,
            about: "Safari on the Mac: one window per lease (citrus browser hold)".into(),
            ttl: crate::browser::MAX_MINUTES * 60,
            ..Policy::default()
        });
    known
        .entry(crate::browser::CHROME_LANE.into())
        .or_insert_with(|| Policy {
            name: crate::browser::CHROME_LANE.into(),
            capacity: crate::browser::CHROME_CAPACITY,
            about: "The signed-in Chrome on the Mac: one tab per lease (citrus browser hold --app chrome)"
                .into(),
            ttl: crate::browser::MAX_MINUTES * 60,
            ..Policy::default()
        });
    known.insert(
        "heavy".into(),
        Policy {
            name: "heavy".into(),
            // 17.12: two at once; heavy no longer takes the Mac lease, the CPU,
            // memory and disk headroom gates bound it instead.
            capacity: 2,
            legacy_lock: if cfg!(target_os = "macos") {
                known
                    .get("mac-xcode")
                    .and_then(|lane| lane.legacy_lock.clone())
                    .or_else(|| Some(IOS_BUILD_LOCK.into()))
            } else {
                None
            },
            about: "Ad hoc builds, benchmarks and end-to-end tests with host headroom".into(),
            // A forgotten command never holds the Mac (and a waiting release) for good.
            ttl: crate::sched::HEAVY_TTL_SECONDS,
            ..Policy::default()
        },
    );
    known
}

pub fn policy(lane: &str) -> Policy {
    policies().remove(lane).unwrap_or_else(|| Policy {
        name: lane.to_owned(),
        capacity: 1,
        ..Policy::default()
    })
}

fn valid_name(lane: &str) -> Result<()> {
    if lane.is_empty()
        || !lane
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        bail!("lane names are letters, digits, - and _: `{lane}`");
    }
    Ok(())
}

// ---------------------------------------------------------------- queue

/// The entries of a queue file. A file that cannot be read is an error, not an
/// empty lane: whoever asks "is a measurement running" must not hear "no". A
/// damaged one is set aside, and the holders' next beats write it anew.
fn read_entries(path: &Path) -> Result<Vec<Entry>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    match serde_json::from_str(&text) {
        Ok(entries) => Ok(entries),
        Err(error) => {
            let aside = path.with_extension("json.damaged");
            std::fs::rename(path, &aside)
                .with_context(|| format!("set aside {}", path.display()))?;
            bail!(
                "{} is damaged ({error}); set aside as {}",
                path.display(),
                aside.display()
            )
        }
    }
}

/// The lane's queue, locked while this value lives.
struct Queue {
    lane: String,
    ttl: u64,
    path: PathBuf,
    _lock: File,
    entries: Vec<Entry>,
}

impl Queue {
    fn open(lane: &str) -> Result<Queue> {
        valid_name(lane)?;
        let dir = root();
        std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(format!("{lane}.lock")))?;
        // SAFETY: flock on a descriptor this value owns; released when it drops.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
            bail!("lock the lane {lane}: {}", std::io::Error::last_os_error());
        }
        let path = dir.join(format!("{lane}.json"));
        let entries = read_entries(&path)?;
        let mut queue = Queue {
            lane: lane.to_owned(),
            ttl: policy(lane).ttl,
            path,
            _lock: lock,
            entries,
        };
        queue.prune();
        queue.sync_marker();
        Ok(queue)
    }

    /// The legacy priority marker says "an owner build waits" to old scripts
    /// (they hand the legacy lock back while it is fresh). It exists exactly
    /// while a live entry needs it: an owner build waiting for its turn, or a
    /// holder waiting for the legacy lock. Whoever looks at the lane next
    /// writes or removes it, so a cancelled, killed or timed-out writer never
    /// leaves it behind (2026-11-16: a stale marker starved old compile checks
    /// for an hour). A marker another tool wrote is left alone.
    fn sync_marker(&self) {
        let Some(marker) = policy(&self.lane).legacy_priority else {
            return;
        };
        let reason = self.entries.iter().find_map(|entry| {
            if entry.started.is_none() && entry.priority >= OWNER_BUILD && entry.note.is_empty() {
                Some(format!("owner build {} waits", entry.label))
            } else if entry.note.starts_with(LEGACY_WAIT) {
                Some(format!("{} waits for the legacy lock", entry.label))
            } else {
                None
            }
            .map(|why| {
                format!(
                    "citrus lane {} pid={} host={}: {why}\n",
                    self.lane, entry.pid, entry.host
                )
            })
        });
        let ours =
            || std::fs::read_to_string(&marker).is_ok_and(|text| text.starts_with("citrus lane"));
        match reason {
            Some(text) => {
                let _ = std::fs::write(&marker, text);
            }
            None if ours() => {
                let _ = std::fs::remove_file(&marker);
            }
            None => {}
        }
    }

    /// Entries whose process is gone leave the queue (and are recorded).
    fn prune(&mut self) {
        let here = host();
        let at = now();
        let (gone, kept): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|entry| {
                // The limit the holder itself keeps, not the lane's: a two-hour
                // build must not be ended here at minute 62.
                let ttl = effective_ttl(&self.lane, entry.priority, self.ttl, false);
                // Whoever looks here is alive: its own late beat must not end
                // its own command.
                if entry.host == here
                    && entry.pid == i64::from(std::process::id())
                    && entry.started.is_some()
                {
                    return false;
                }
                // No child yet: it is being started.
                let runs = entry.host == here
                    && entry.started.is_some()
                    && alive(entry.pid)
                    && (entry.child == 0 || alive(entry.child));
                // A live holder keeps the limit itself.
                let stale = if runs {
                    at - entry.beat > SILENT
                } else {
                    at - entry.beat > STALE
                        || (ttl > 0
                            && entry
                                .started
                                .is_some_and(|started| at - started > ttl as f64 + STALE))
                };
                let dead = entry.host == here
                    && !alive(entry.pid)
                    && (!alive(entry.child) || at - entry.beat > ORPHAN);
                stale || dead
            });
        self.entries = kept;
        for entry in &gone {
            // The holder is gone but its command runs on: the lease ended, so
            // its whole process group ends too. Nothing outlives its lease.
            if entry.host == here && entry.child > 0 && alive(entry.child) {
                stop_group(entry.child);
            }
        }
        for entry in gone {
            record(&Finished {
                lane: self.lane.clone(),
                priority: entry.priority,
                label: entry.label.clone(),
                wait: entry.started.unwrap_or(at) - entry.enqueued,
                run: entry.started.map_or(0.0, |started| at - started),
                exit: None,
                outcome: "lost".into(),
                ended: at,
                resource_key: None,
                peak: None,
                short_place: entry.short_place,
                memory_mib: None,
                cpu_seconds: None,
                device_held: Default::default(),
            });
        }
    }

    fn save(&self) -> Result<()> {
        let temporary = self.path.with_extension("json.new");
        std::fs::write(&temporary, serde_json::to_string_pretty(&self.entries)?)?;
        std::fs::rename(&temporary, &self.path)?;
        self.sync_marker();
        Ok(())
    }

    fn find(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| entry.id == id)
    }

    /// Whether `id` may start now: fewer running than the capacity and no
    /// waiter ahead of it beyond the free places.
    fn may_start(&self, id: &str, capacity: usize, eligible: impl Fn(&Entry) -> bool) -> bool {
        let running = self
            .entries
            .iter()
            .filter(|entry| entry.started.is_some() && !entry.short_place)
            .count();
        let free = capacity.max(1).saturating_sub(running);
        waiting_order(&self.lane, &self.entries, now())
            .into_iter()
            .filter(|entry| eligible(entry))
            .take(free)
            .any(|entry| entry.id == id)
    }

    /// Whether `id` may take the place for short commands: one at a time, in
    /// the lane's order among those known to be short.
    fn may_take_short_place(&self, id: &str, at: f64, eligible: impl Fn(&Entry) -> bool) -> bool {
        !self
            .entries
            .iter()
            .any(|entry| entry.started.is_some() && entry.short_place)
            && waiting_order(&self.lane, &self.entries, at)
                .into_iter()
                .find(|entry| entry.short && eligible(entry))
                .is_some_and(|entry| entry.id == id)
    }

    /// [`Queue::may_start`] for a command that does not need the Mac lock: a
    /// waiter ahead whose only obstacle is that lock does not hold it back.
    /// 22.12: a `swift test` waited for the Xcode build, and behind it fourteen
    /// commands stood for over an hour with both places of `heavy` empty.
    ///
    /// The lock's waiter keeps its place in line: it looks first at every
    /// place that frees, and after [`LOCK_WAIT_KEEPS_PLACE`] one place stays
    /// empty for it, so a stream of such commands cannot fill the lane each
    /// time the lock is free. A lane with one place keeps none: that place
    /// would stand empty for as long as the build runs.
    fn may_start_without_lock(
        &self,
        id: &str,
        capacity: usize,
        at: f64,
        eligible: impl Fn(&Entry) -> bool,
    ) -> bool {
        let capacity = capacity.max(1);
        let running = self
            .entries
            .iter()
            .filter(|entry| entry.started.is_some() && !entry.short_place)
            .count();
        let mut free = capacity.saturating_sub(running);
        let mut kept = false;
        for entry in waiting_order(&self.lane, &self.entries, at) {
            if free == 0 {
                return false;
            }
            if !eligible(entry) {
                continue;
            }
            if entry.id == id {
                return true;
            }
            if !waits_for_mac_lock(entry) {
                free -= 1;
            } else if !kept && capacity > 1 && at - entry.enqueued >= LOCK_WAIT_KEEPS_PLACE {
                kept = true;
                free -= 1;
            }
        }
        false
    }
}

/// A command is known to be short when this many of its last runs passed and
/// none of them, whatever its end, took longer than [`SHORT_SECONDS`].
const SHORT_RUNS: usize = 3;
const SHORT_SECONDS: f64 = 60.0;
/// How many last runs are looked at.
const SHORT_LOOK: usize = 10;

/// Whether the lane's journal (oldest first) shows that `label` is short. A
/// failure proves nothing by being quick: a test that does not compile ends at
/// once and runs for minutes when it does.
fn known_short(history: &[Finished], lane: &str, label: &str) -> bool {
    let runs: Vec<&Finished> = history
        .iter()
        .rev()
        .filter(|run| run.lane == lane && run.label == label)
        .filter(|run| {
            matches!(run.outcome.as_str(), "passed" | "failed") || run.run > SHORT_SECONDS
        })
        .take(SHORT_LOOK)
        .collect();
    runs.iter().all(|run| run.run <= SHORT_SECONDS)
        && runs.iter().filter(|run| run.outcome == "passed").count() >= SHORT_RUNS
}

/// Nothing opens the place for short commands beside a release of a Mac lane,
/// running or waiting, or beside a `--perf` measurement.
fn short_place_closed(entries: &[Entry]) -> bool {
    entries.iter().any(|entry| {
        entry.priority >= RELEASE && !disk_waits(entry) || entry.perf && entry.started.is_some()
    })
}

/// From this wait on, a waiter for the Mac lock keeps one place of its lane.
/// The same wait gives it the pool's turn on the lease.
const LOCK_WAIT_KEEPS_PLACE: f64 = 1200.0;

/// Everything but the Mac lock (or the old scripts' lock) lets it start, by
/// its last look: the gate reads memory, CPU and disk before the locks.
fn waits_for_mac_lock(entry: &Entry) -> bool {
    entry.started.is_none()
        && (entry.note.starts_with(MAC_BUSY) || entry.note.starts_with(LEGACY_WAIT))
}

/// A check that waited this long in the ad hoc queue takes turns with owner
/// builds (owner's lead 23.12). It was half an hour and then every old check
/// went before every build: seven owner builds stood behind an hour of them.
const AGED_CHECK: f64 = 7200.0;

/// Owner builds that start between two aged checks.
const BUILDS_PER_AGED_CHECK: u32 = 2;

fn aged(lane: &str, entry: &Entry, at: f64) -> bool {
    lane == "heavy" && entry.priority <= 10 && at - entry.enqueued >= AGED_CHECK
}

/// Waiters in the order they start, with one timestamp for the whole sort.
fn waiting_order<'a>(lane: &str, entries: &'a [Entry], at: f64) -> Vec<&'a Entry> {
    let turn = entries
        .iter()
        .any(|entry| entry.started.is_none() && aged(lane, entry, at));
    order_after(
        lane,
        entries,
        at,
        if turn { builds_since_aged() } else { 0 },
    )
}

/// [`waiting_order`] once `builds` owner builds started after the last aged
/// check. Merge and release work goes before both, fresh checks after both;
/// the turns never reach the iOS lock or the pool.
///
/// Who is [`kept_out`] keeps the place of its priority but takes no part in
/// the turns: an old check without disk would use up the turn of a ready one
/// behind it, and the count would never move.
fn order_after<'a>(lane: &str, entries: &'a [Entry], at: f64, builds: u32) -> Vec<&'a Entry> {
    let mut waiting: Vec<&Entry> = entries
        .iter()
        .filter(|entry| entry.started.is_none())
        .collect();
    waiting.sort_by(|left, right| {
        right
            .priority
            .cmp(&left.priority)
            .then(left.enqueued.total_cmp(&right.enqueued))
            .then(left.id.cmp(&right.id))
    });
    let (mut old, rest): (Vec<&Entry>, Vec<&Entry>) = waiting
        .into_iter()
        .partition(|entry| aged(lane, entry, at) && !kept_out(entry));
    if old.is_empty() {
        return rest;
    }
    // Priorities 0 and 10 age alike: the longest wait first.
    old.sort_by(|left, right| {
        left.enqueued
            .total_cmp(&right.enqueued)
            .then(left.id.cmp(&right.id))
    });
    let mut old = old.into_iter();
    let mut order = Vec::new();
    let mut builds = builds;
    let mut rest = rest.into_iter().peekable();
    while let Some(entry) = rest.next_if(|entry| entry.priority > OWNER_BUILD) {
        order.push(entry);
    }
    while let Some(entry) = rest.next_if(|entry| entry.priority == OWNER_BUILD) {
        if kept_out(entry) {
            order.push(entry);
            continue;
        }
        if builds >= BUILDS_PER_AGED_CHECK {
            if let Some(entry) = old.next() {
                order.push(entry);
            }
            builds = 0;
        }
        order.push(entry);
        builds += 1;
    }
    order.extend(old);
    order.extend(rest);
    order
}

fn builds_since_aged() -> u32 {
    std::fs::read_to_string(root().join("heavy.builds-since-aged"))
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0)
}

/// The count after `entry` started at `at`; None when it does not change.
fn turn_after(lane: &str, entry: &Entry, at: f64, builds: u32) -> Option<u32> {
    if aged(lane, entry, at) {
        Some(0)
    } else if lane == "heavy" && entry.priority == OWNER_BUILD {
        Some(builds.saturating_add(1).min(BUILDS_PER_AGED_CHECK))
    } else {
        None
    }
}

/// Called with the lane's queue locked.
fn record_heavy_turn(lane: &str, entry: &Entry, at: f64) {
    let Some(builds) = turn_after(lane, entry, at, builds_since_aged()) else {
        return;
    };
    let path = root().join("heavy.builds-since-aged");
    let tmp = root().join(format!("heavy.builds-since-aged.{}", std::process::id()));
    if std::fs::write(&tmp, builds.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// Which exclusive Mac lane started work last (mac-sim or mac-xcode).
fn last_mac_turn() -> Option<String> {
    let text = std::fs::read_to_string(root().join("mac.last-turn")).ok()?;
    let lane = text.trim();
    matches!(lane, "mac-sim" | "mac-xcode").then(|| lane.to_owned())
}

fn record_mac_turn(lane: &str) {
    let path = root().join("mac.last-turn");
    let tmp = root().join(format!("mac.last-turn.{}", std::process::id()));
    if std::fs::write(&tmp, lane).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

/// A peer of equal priority that waited this long takes the next turn from
/// the lane that had the last one, so sim checks and Xcode builds alternate.
const MAC_TURN_WAIT: f64 = 900.0;

/// Compare only the heads that can contend for the shared Mac lease.
/// `had_last_turn`: Some(true) when the current lane took the last Mac turn,
/// Some(false) when the other lane did, None when unknown. Both heads must
/// reach the same answer, or each yields to the other and neither starts.
///
/// A peer its own lane passes over (a booking, a device behind a release or a
/// load) is no head of that lane.
fn yields_mac_lease<'a>(
    current: &Entry,
    peers: impl IntoIterator<Item = &'a Entry>,
    at: f64,
    had_last_turn: Option<bool>,
) -> bool {
    let Some(peer) = peers
        .into_iter()
        .filter(|entry| entry.started.is_none() && !passed_over(entry))
        .min_by(|left, right| {
            right
                .priority
                .cmp(&left.priority)
                .then(left.enqueued.total_cmp(&right.enqueued))
                .then(left.id.cmp(&right.id))
        })
    else {
        return false;
    };
    if (peer.note.starts_with("waiting for ") && !device_waits(peer))
        || peer.note.starts_with("delivery queue unavailable")
    {
        return false;
    }
    if peer.priority != current.priority {
        return peer.priority > current.priority;
    }
    match had_last_turn {
        Some(true) if at - peer.enqueued >= MAC_TURN_WAIT => return true,
        Some(false) if at - current.enqueued >= MAC_TURN_WAIT => return false,
        _ => {}
    }
    at - peer.enqueued >= 1200.0
        && peer
            .enqueued
            .total_cmp(&current.enqueued)
            .then(peer.id.cmp(&current.id))
            .is_lt()
}

/// A waiter that a booking, a quiet window or its own `--disk-free` keeps out.
fn kept_out(entry: &Entry) -> bool {
    entry.note.starts_with(crate::booking::NOTE)
        || entry.note.starts_with(crate::quiet::NOTE)
        || disk_waits(entry)
}

/// A waiter that cannot take the Mac lock when it frees: it is kept out, or its
/// device waits for a release or for the load to fall.
fn passed_over(entry: &Entry) -> bool {
    kept_out(entry) || (device_waits(entry) && !crate::sched::waits_for_build(&entry.note))
}

/// Its last look found the load above the limit.
fn waits_for_load(entry: &Entry) -> bool {
    entry.started.is_none() && entry.note.starts_with("load ")
}

/// `peers` without the load notes of `lane` when the command that starts there
/// has just measured a `load` within the limit: they are from an earlier look
/// (25.12 05:36). A release or a member of a batch measures none, and then a
/// note may well be true.
fn after_load(
    lane: &str,
    peers: &[(&'static str, Entry)],
    load: Option<f64>,
) -> Vec<(&'static str, Entry)> {
    let fell = load.is_some() && crate::sched::overloaded(load).is_none();
    let mut peers = peers.to_vec();
    for (peer, entry) in &mut peers {
        if fell && *peer == lane && waits_for_load(entry) {
            entry.note.clear();
        }
    }
    peers
}

/// The two lanes whose turn on the Mac the kernel can decide.
const TURN_LANES: &[&str] = &["mac-sim", "mac-xcode"];

fn kernel_turn_file() -> PathBuf {
    root().join("kernel-mac-turn")
}

/// Whether the kernel decides the turn between mac-sim and mac-xcode
/// (`citrus lane kernel-turn on`); without the file the lanes' rule does.
pub fn kernel_turn() -> bool {
    kernel_turn_file().exists()
}

/// Give the turn to the kernel or back to the lanes' own rule. Waiting
/// commands read it at their next look, a few seconds later.
pub fn set_kernel_turn(on: bool) -> Result<()> {
    let path = kernel_turn_file();
    if on {
        std::fs::create_dir_all(root())?;
        std::fs::write(&path, "on\n").with_context(|| format!("write {}", path.display()))
    } else {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(error).with_context(|| format!("remove {}", path.display()))
            }
            _ => Ok(()),
        }
    }
}

/// `entries` as the kernel sees them when `id` could start now: it has passed
/// every gate, so its note from an earlier look does not count (21.12 16:09).
/// Waiters their lane passes over stay out: to the kernel a held one closes
/// its whole lane, also for the ready one behind it.
fn kernel_waiters<'a>(
    id: &str,
    entries: impl IntoIterator<Item = &'a (&'static str, Entry)>,
) -> Vec<crate::kernel::shadow::Waiter> {
    let here = host();
    entries
        .into_iter()
        .filter(|(_, entry)| entry.host == here)
        .filter(|(_, entry)| entry.id == id || entry.started.is_some() || !passed_over(entry))
        .map(|(lane, entry)| crate::kernel::shadow::Waiter {
            lane: (*lane).to_owned(),
            id: entry.id.clone(),
            label: entry.label.clone(),
            priority: entry.priority,
            class: entry.class.clone(),
            enqueued: entry.enqueued,
            started: entry.id != id && entry.started.is_some(),
            note: if entry.id == id {
                String::new()
            } else {
                entry.note.clone()
            },
        })
        .collect()
}

/// The kernel's turn between the waiters of mac-sim and mac-xcode alone.
fn kernel_pair_turn<'a>(
    id: &str,
    peers: impl IntoIterator<Item = &'a (&'static str, Entry)>,
    last_turn: Option<&str>,
    at: f64,
) -> Option<String> {
    let pair = peers
        .into_iter()
        .filter(|(lane, _)| TURN_LANES.contains(lane));
    crate::kernel::shadow::mac_turn(
        &host(),
        &kernel_waiters(id, pair),
        &[],
        last_turn,
        0,
        None,
        at,
    )
}

/// Why the kernel may name `pick` for the Mac lock where the lanes started
/// `id`, when the reason is known. `first-to-poll`: no rule of the lanes
/// decides between the two, so the first to look takes the lock.
/// `heavy-lock-wait`: the kernel's own rule (`rules::HEAVY_LOCK_WAIT`).
fn known_difference(
    id: &str,
    pick: Option<&str>,
    peers: &[(&'static str, Entry)],
    last_turn: Option<&str>,
    at: f64,
) -> Option<&'static str> {
    let find = |want: &str| peers.iter().find(|(_, entry)| entry.id == want);
    let (lane, entry) = find(id)?;
    let (pick_lane, pick) = find(pick?)?;
    if lane == pick_lane {
        // A device that waits for a build does not hold back its own lane. Once the build
        // ends both may go, and the one behind may look first (26.12 14:53).
        return crate::sched::waits_for_build(&pick.note).then_some("first-to-poll");
    }
    let lock_wait = crate::kernel::rules::HEAVY_LOCK_WAIT as f64 / 1000.0;
    if *pick_lane == "heavy"
        && pick.priority <= 10
        && entry.priority < OWNER_BUILD
        && at - pick.enqueued >= lock_wait
    {
        return Some("heavy-lock-wait");
    }
    let yields = |lane: &str, entry: &Entry, other: &str| {
        let others = peers
            .iter()
            .filter(|(peer, _)| *peer == other)
            .map(|(_, peer)| peer);
        yields_mac_lease(entry, others, at, last_turn.map(|last| last == lane))
    };
    let undecided = if TURN_LANES.contains(lane) && TURN_LANES.contains(pick_lane) {
        !yields(lane, entry, pick_lane) && !yields(pick_lane, pick, lane)
    } else {
        // Between `heavy` and another Mac lane only this holds a waiter back: merge and
        // release work elsewhere, and for `heavy` a more urgent mac-xcode. An owner's
        // simulator run and an old check race for the lock (23.12 22:09).
        entry.priority == pick.priority
            || pick.priority < MERGE_QUEUE && (*lane, *pick_lane) != ("heavy", "mac-xcode")
    };
    undecided.then_some("first-to-poll")
}

/// Whether both mac-sim and mac-xcode had a command that could take the lock:
/// only then there was a turn to decide, and an agreement says something about
/// the kernel. One the lanes pass over is no rival.
fn contested(peers: &[(&'static str, Entry)]) -> bool {
    let here = host();
    TURN_LANES.iter().all(|lane| {
        peers.iter().any(|(peer, entry)| {
            peer == lane && entry.host == here && entry.started.is_none() && !passed_over(entry)
        })
    })
}

/// The start the shadow asks the kernel about.
struct ShadowStart<'a> {
    lane: &'a str,
    id: &'a str,
    /// The place for short commands let it go, not the lane's own order.
    only_short_place: bool,
}

/// Shadow mode of the scheduling kernel (owner 18.12): when a Mac-lane waiter
/// takes the free Mac lock, ask the kernel whom it would have given the lock
/// and log both to `kernel-shadow.jsonl`. Nothing here changes who runs.
fn shadow_mac_turn(
    start: &ShadowStart,
    peers: &[(&'static str, Entry)],
    last_turn: Option<&str>,
    heavy_builds: u32,
    load: Option<f64>,
    at: f64,
) {
    let ShadowStart {
        lane,
        id,
        only_short_place,
    } = *start;
    // What runs beside the waiters takes places of its lane.
    let running: Vec<(&'static str, Entry)> = MAC_LANES
        .iter()
        .flat_map(|lane| {
            entries(lane)
                .unwrap_or_default()
                .into_iter()
                .filter(|entry| entry.started.is_some() && !entry.short_place)
                .filter(|entry| entry.id != id)
                .filter(|entry| !peers.iter().any(|(_, peer)| peer.id == entry.id))
                .map(|entry| (*lane, entry))
        })
        .collect();
    let capacities: Vec<(&str, usize)> = MAC_LANES
        .iter()
        .map(|lane| (*lane, policy(lane).capacity))
        .collect();
    let fresh = after_load(lane, peers, load);
    let waiters = kernel_waiters(id, fresh.iter().chain(&running));
    let memory =
        crate::admission::sample().map(|memory| (memory.pressure_free_percent, memory.swapping()));
    let kernel = crate::kernel::shadow::mac_turn(
        &host(),
        &waiters,
        &capacities,
        last_turn,
        heavy_builds,
        memory,
        at,
    );
    // The rule that moves first, by itself: mac-sim against mac-xcode.
    let turn = TURN_LANES
        .contains(&lane)
        .then(|| kernel_pair_turn(id, peers, last_turn, at));
    let turn_agree = turn.as_ref().map(|turn| turn.as_deref() == Some(id));
    let turn_known = turn
        .flatten()
        .and_then(|pick| known_difference(id, Some(&pick), peers, last_turn, at));
    let label_of = |want: &str| {
        peers
            .iter()
            .find(|(_, entry)| entry.id == want)
            .map(|(lane, entry)| {
                format!(
                    "{} ({lane}, {})",
                    entry.label,
                    priority_name(entry.priority)
                )
            })
            .unwrap_or_default()
    };
    let agree = kernel.as_deref() == Some(id);
    // Two of `heavy` look by themselves, and the one behind may look first. Its
    // own name, to be counted apart: a real overtaking would look the same.
    let load_note = || {
        let cleared = |(peer, old): &(&'static str, Entry), new: &Entry| {
            !agree && *peer == lane && kernel.as_deref() == Some(&*old.id) && old.note != new.note
        };
        peers
            .iter()
            .zip(&fresh)
            .any(|(old, (_, new))| cleared(old, new))
            .then_some("load-note")
    };
    let short_note = || short_place_note(only_short_place, agree);
    // A difference keeps what the kernel saw: 22.12 its reasons had to be put
    // together from the lanes' history.
    let saw: Vec<serde_json::Value> = waiters
        .iter()
        .filter(|_| !agree || turn_agree == Some(false))
        .map(|waiter| {
            serde_json::json!({
                "id": waiter.id,
                "lane": waiter.lane,
                "class": waiter.class,
                "priority": waiter.priority,
                "waited": (at - waiter.enqueued).round(),
                "running": waiter.started,
                "note": waiter.note,
            })
        })
        .collect();
    let line = serde_json::json!({
        "at": at,
        "lane": lane,
        "started": id,
        "started_label": label_of(id),
        "kernel": kernel,
        "kernel_label": kernel.as_deref().map(label_of),
        "agree": agree,
        "known": known_difference(id, kernel.as_deref(), peers, last_turn, at)
            .or_else(short_note)
            .or_else(load_note),
        "turn_agree": turn_agree,
        "turn_known": turn_known,
        "contested": contested(peers),
        "kernel_turn": kernel_turn(),
        "waiters": waiters.iter().filter(|waiter| !waiter.started).count(),
        "saw": saw,
        "last_turn": last_turn,
        "heavy_builds": heavy_builds,
    });
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root().join("kernel-shadow.jsonl"))
    {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

/// A command known to be short passes a waiting head by the lane's extra place
/// ([`Queue::may_take_short_place`]); the shadow asks the kernel for the lane's
/// order only. 28.12: a `swiftc` of one second beside a build that waited for
/// CPU. A start the lane's own order allowed is not excused by this.
fn short_place_note(only_short_place: bool, agree: bool) -> Option<&'static str> {
    (only_short_place && !agree).then_some("short-place")
}

/// Shadow of the kernel's disk rule for a command that starts (`go`) or waits
/// for free space.
fn shadow_disk(cwd: &Path, lane: &str, class: &str, priority: i32, go: bool) {
    let free = [cwd, home().as_path()]
        .into_iter()
        .filter_map(crate::disk::free_bytes)
        .min()
        .unwrap_or(0);
    let mut machine = crate::kernel::asks::bare_machine(&host());
    machine.disk_free_gib = free >> 30;
    let Some(refused) =
        crate::shadow::guarded(|| crate::kernel::asks::disk(&machine, lane, class, priority))
    else {
        return;
    };
    let word = |go: bool| serde_json::json!(if go { "start" } else { "wait" });
    crate::shadow::record(
        "disk",
        &word(go),
        &word(refused.is_none()),
        None,
        serde_json::json!({
            "lane": lane, "class": class, "priority": priority,
            "free_gib": free >> 30, "refused": refused,
        }),
    );
}

/// Agreement of the kernel's shadow Mac turns with the lanes since `seconds` ago.
pub fn shadow_summary(seconds: f64) -> serde_json::Value {
    let since = now() - seconds;
    let text = std::fs::read_to_string(root().join("kernel-shadow.jsonl")).unwrap_or_default();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|line| line["at"].as_f64().is_some_and(|at| at >= since))
        .collect();
    let differ: Vec<&serde_json::Value> = lines
        .iter()
        .filter(|line| line["agree"] == serde_json::Value::Bool(false))
        .collect();
    let turn = |agree: bool| {
        lines
            .iter()
            .filter(|line| line["turn_agree"] == serde_json::Value::Bool(agree))
            .count()
    };
    let contested = lines
        .iter()
        .filter(|line| line["contested"] == true && line["turn_agree"].is_boolean())
        .count();
    // Differences whose reason is known, by reason ([`known_difference`]).
    let known = |agree: &str, reason: &str| {
        let mut counts = std::collections::BTreeMap::<&str, usize>::new();
        for line in &lines {
            if line[agree] == serde_json::Value::Bool(false)
                && let Some(reason) = line[reason].as_str()
            {
                *counts.entry(reason).or_default() += 1;
            }
        }
        counts
    };
    let (known, turn_known) = (known("agree", "known"), known("turn_agree", "turn_known"));
    serde_json::json!({
        "mac_turn": {
            "decided_by": if kernel_turn() { "kernel" } else { "lanes" },
            "agree": turn(true),
            "differ": turn(false),
            // Turns both lanes waited for (written since 24.12).
            "contested": contested,
            "known": turn_known,
            "unexplained": turn(false) - turn_known.values().sum::<usize>(),
        },
        "turns": lines.len(),
        "agree": lines.len() - differ.len(),
        "differ": differ.len(),
        "known": known,
        "unexplained": differ.len() - known.values().sum::<usize>(),
        "last_differences": differ.iter().rev().take(10).collect::<Vec<_>>(),
        // Claims, disk, devices, cleanup and batches: not decided by the kernel.
        "rules": crate::shadow::summary(since),
    })
}

pub(crate) fn record(finished: &Finished) {
    let Ok(line) = serde_json::to_string(finished) else {
        return;
    };
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root().join("history.jsonl"))
    {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

/// Stop every lane command of `release` on this host, waiting or running
/// (`citrus release abandon`): nothing of an ended release holds a place.
/// Returns how many it stopped.
pub fn stop_release(release: &str) -> usize {
    if release.is_empty() {
        return 0;
    }
    let here = host();
    let mut stopped = 0;
    for lane in lanes() {
        // Collect under the lane lock, signal after: the stopped command
        // takes the same lock to leave the queue.
        let Ok(queue) = Queue::open(&lane) else {
            continue;
        };
        let mine: Vec<Entry> = queue
            .entries
            .iter()
            .filter(|entry| entry.release == release && entry.host == here)
            .cloned()
            .collect();
        drop(queue);
        for entry in mine {
            if entry.child > 0 && alive(entry.child) {
                stop_group(entry.child);
            }
            if entry.pid > 1 && alive(entry.pid) {
                // SAFETY: plain signal delivery to the lane runner of this entry.
                unsafe { libc::kill(entry.pid as libc::pid_t, libc::SIGTERM) };
            }
            stopped += 1;
        }
    }
    stopped
}

/// The lane's entries now (dead ones removed).
pub fn entries(lane: &str) -> Result<Vec<Entry>> {
    let queue = Queue::open(lane)?;
    queue.save()?;
    Ok(queue.entries.clone())
}

const MAC_LANES: &[&str] = &["heavy", "mac-xcode", "mac-sim"];

pub fn mac_held() -> bool {
    std::env::var("CITRUS_LANE")
        .unwrap_or_default()
        .split(',')
        .any(|name| MAC_LANES.contains(&name))
}

const OWNER_RELEASE_WAIT: f64 = 5.0 * 60.0;
const RELEASE_UNAVAILABLE: &str = "release has no ready compatible pool agent";

#[derive(Default)]
enum ReleasePool {
    #[default]
    Local,
    Checking,
    Agents(Vec<crate::pool::ReleaseAgent>),
    Unavailable,
}

impl ReleasePool {
    fn sample(url: &str) -> Self {
        crate::pool::connect(url)
            .and_then(|mut client| crate::pool::release_agents(&mut client))
            .map_or(Self::Unavailable, Self::Agents)
    }

    fn reason(&self, lane: &str, entry: &Entry) -> Option<String> {
        if entry.release_local || !waiting_release(entry) {
            return None;
        }
        let agents = match self {
            Self::Local => return None,
            Self::Checking => {
                return Some("checking for a ready pool agent for the release".into());
            }
            Self::Unavailable => {
                return Some("release pool unavailable; Mac lease not reserved".into());
            }
            Self::Agents(agents) => agents,
        };
        let class = if entry.class.is_empty() {
            crate::admission::class(lane, &entry.label)
        } else {
            &entry.class
        };
        let here = entry.host.to_ascii_lowercase();
        let same_host = |agent: &crate::pool::ReleaseAgent| {
            if agent.host.is_empty() {
                // Older agents published only their name; Mac Home and MacBook
                // include their pool names in the local hostname.
                here.starts_with(&agent.name.to_ascii_lowercase())
            } else {
                agent.host.eq_ignore_ascii_case(&here)
            }
        };
        let local_xcode = xcode_lock_class(class) && agents.iter().any(same_host);
        let mut compatible = agents
            .iter()
            .filter(|agent| {
                let has = |label: &str| agent.labels.iter().any(|value| value == label);
                let fits = if xcode_lock_class(class) {
                    has("macos") && (!local_xcode || same_host(agent))
                } else if class == "docker" {
                    has("docker") || agent.container.iter().any(|value| value == "docker")
                } else {
                    true
                };
                fits && (entry.check.is_empty()
                    || !agent
                        .decline
                        .iter()
                        .any(|pattern| crate::pool::like_match(pattern, &entry.check)))
            })
            .peekable();
        if compatible.peek().is_none() {
            return Some(RELEASE_UNAVAILABLE.into());
        }
        let mut blocked = Vec::new();
        for agent in compatible {
            if agent.state == "ready" {
                return None;
            }
            blocked.push(format!("{} is {}", agent.name, agent.state));
        }
        Some(format!("{RELEASE_UNAVAILABLE} ({})", blocked.join(", ")))
    }
}

/// Poll outside the lane locks. A slow or unreachable pool loses its
/// reservation after two seconds, even if its connection remains pending.
#[derive(Default)]
struct ReleaseProbe {
    pool: ReleasePool,
    pending: Option<std::sync::mpsc::Receiver<ReleasePool>>,
    at: Option<std::time::Instant>,
}

impl ReleaseProbe {
    fn poll(&mut self, needed: bool) -> &ReleasePool {
        let interval = Duration::from_secs(2);
        if let Some(pending) = &self.pending {
            match pending.try_recv() {
                Ok(pool) => {
                    self.pool = pool;
                    self.pending = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.pool = ReleasePool::Unavailable;
                    self.pending = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if self.at.is_some_and(|at| at.elapsed() >= interval) {
                        self.pool = ReleasePool::Unavailable;
                    }
                    return &self.pool;
                }
            }
        }
        if needed
            && self.at.is_none_or(|at| at.elapsed() >= interval)
            && let Some(url) = crate::pool::url()
        {
            let (send, receive) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = send.send(ReleasePool::sample(&url));
            });
            if self.at.is_none() {
                self.pool = ReleasePool::Checking;
            }
            self.pending = Some(receive);
            self.at = Some(std::time::Instant::now());
        }
        &self.pool
    }
}

fn release_yields(pool: &ReleasePool, lane: &str, entry: &Entry, priority: i32, at: f64) -> bool {
    pool.reason(lane, entry).is_some() && !matches!(pool, ReleasePool::Checking)
        || release_bypassed(entry, priority, at)
}

fn release_bypassed(entry: &Entry, priority: i32, at: f64) -> bool {
    priority == OWNER_BUILD
        && !entry.release_local
        && waiting_release(entry)
        && at - entry.enqueued >= OWNER_RELEASE_WAIT
}

fn mac_waiters() -> Result<Vec<(&'static str, Entry)>> {
    let mut waiting = Vec::new();
    for &lane in MAC_LANES {
        waiting.extend(
            entries(lane)?
                .into_iter()
                .filter(|entry| entry.started.is_none())
                .map(|entry| (lane, entry)),
        );
    }
    Ok(waiting)
}

/// What runs in the other Mac lanes: a waiter is told who holds the Mac.
fn mac_holder(own: &str) -> Result<Option<String>> {
    for &lane in MAC_LANES {
        if lane == own {
            continue;
        }
        if let Some(entry) = entries(lane)?
            .into_iter()
            .find(|entry| entry.started.is_some())
        {
            return Ok(Some(format!("{} in {lane}", entry.label)));
        }
    }
    Ok(None)
}

/// How often a waiting command says so again. Said once, the line scrolled away
/// or was cut by `| tail`, and a simulator command behind an hour-long Xcode
/// build looked like a hung simulator (22.12).
const WAIT_NOTE_EVERY: f64 = 30.0;

#[derive(Default)]
struct WaitNote {
    last: Option<f64>,
}

impl WaitNote {
    fn due(&mut self, at: f64) -> bool {
        let due = self.last.is_none_or(|last| at - last >= WAIT_NOTE_EVERY);
        if due {
            self.last = Some(at);
        }
        due
    }

    fn said(&self) -> bool {
        self.last.is_some()
    }
}

fn waited_text(seconds: f64) -> String {
    match seconds {
        s if s < WAIT_NOTE_EVERY => String::new(),
        s if s < 120.0 => format!(" {s:.0} s"),
        s => format!(" {:.0} min", s / 60.0),
    }
}

fn wait_reason(blocked: Option<&str>, ahead: &[String], holder: Option<&str>) -> String {
    let reason = blocked.map_or_else(|| ahead.join("; "), str::to_owned);
    match holder {
        Some(holder) if reason.is_empty() => format!("the Mac is held by {holder}"),
        Some(holder) => format!("{reason}; the Mac is held by {holder}"),
        None => reason,
    }
}

/// The last line of a command stopped while it was still in the queue.
fn never_started(lane: &str, label: &str, waited: f64) -> String {
    format!(
        "citrus lane {lane}: {label} was stopped after{} in the queue and never started; this is the lane's wait, not a hang (`citrus lane status` shows the queue)",
        if waited < WAIT_NOTE_EVERY {
            format!(" {waited:.0} s")
        } else {
            waited_text(waited)
        }
    )
}

/// Only releases that can use the next lease reserve it against pool claims.
pub fn release_waiting_label(client: &mut postgres::Client) -> Result<Option<String>> {
    let releases: Vec<_> = mac_waiters()?
        .into_iter()
        .filter(|(_, entry)| waiting_release(entry) && !disk_waits(entry))
        .collect();
    if releases.is_empty() {
        return Ok(None);
    }
    let pool =
        crate::pool::release_agents(client).map_or(ReleasePool::Unavailable, ReleasePool::Agents);
    Ok(releases
        .into_iter()
        .find(|(lane, entry)| pool.reason(lane, entry).is_none())
        .map(|(lane, entry)| format!("{} ({lane})", entry.label)))
}

/// Who holds the Mac lease now: a started entry of a Mac lane.
pub fn mac_lease_holder() -> Option<String> {
    MAC_LANES.iter().find_map(|lane| {
        entries(lane)
            .ok()?
            .into_iter()
            .find(|e| e.started.is_some())
            .map(|e| format!("{} ({lane}, {})", e.label, priority_name(e.priority)))
    })
}

/// Whether this command inherited an exclusive slot from its Mac lane.
pub fn exclusive_held() -> bool {
    mac_held() && std::env::var_os("CITRUS_MAC_EXCLUSIVE").is_some_and(|value| value == "1")
}

/// A started `--perf` command of a Mac lane on this host that has not used up
/// [`PERF_MAX_SECONDS`]: its label, lane and minutes so far. A lane that cannot
/// be read counts as one (22.12: "no answer" was taken as "no measurement").
pub fn perf_holder() -> Option<String> {
    perf_in(MAC_LANES.iter().map(|lane| (*lane, entries(lane))), now())
}

fn perf_in<'a>(
    lanes: impl Iterator<Item = (&'a str, Result<Vec<Entry>>)>,
    at: f64,
) -> Option<String> {
    let mut unread = None;
    for (lane, entries) in lanes {
        match entries {
            Ok(entries) => {
                if let Some(e) = entries.iter().find(|e| perf_active(e, at)) {
                    return Some(format!(
                        "{} ({lane}, {} of {} min)",
                        e.label,
                        ((at - e.started.unwrap_or(at)) / 60.0) as u64,
                        (PERF_MAX_SECONDS / 60.0) as u64
                    ));
                }
            }
            Err(error) => {
                eprintln!("citrus: lane {lane} cannot be read, taken as busy: {error:#}");
                unread = Some(format!(
                    "unknown: lane {lane} cannot be read, taken as busy"
                ));
            }
        }
    }
    unread
}

/// A started `--perf` entry still within its limit.
pub fn perf_active(entry: &Entry, at: f64) -> bool {
    entry.perf
        && entry
            .started
            .is_some_and(|started| at - entry.began.unwrap_or(started) < PERF_MAX_SECONDS)
}

/// A heavy-lane waiter is short of disk.
pub fn heavy_disk_waiting() -> bool {
    entries("heavy").is_ok_and(|entries| {
        entries
            .iter()
            .any(|e| e.started.is_none() && e.note.starts_with("disk headroom"))
    })
}

/// A command of a Mac lane is short of the space it asked for (`--disk-free`).
pub fn own_disk_waiting() -> bool {
    MAC_LANES
        .iter()
        .any(|lane| entries(lane).is_ok_and(|entries| entries.iter().any(disk_waits)))
}

/// Delivery work waiting on a lease gets a turn ahead of regular checks.
fn waiting_delivery(entry: &Entry) -> bool {
    entry.priority >= MERGE_QUEUE
        && (entry.note.is_empty()
            || entry.note == MAC_BUSY
            || entry.note.starts_with(LEGACY_WAIT)
            || entry.note.starts_with("Mac lease reserved"))
}

/// The note of a waiter the Mac lease stops.
const MAC_BUSY: &str = "Mac build or simulator active";

/// An agent check in mac-sim holds the lane at most this long (an emulator
/// gate takes 8–12 minutes); other priorities keep the lane's own limit.
const SIM_AGENT_TTL: u64 = 900;

/// `contended`: more urgent work waits for the Mac. Without it an agent's
/// simulator session keeps the lane's own limit (22.12: a series of calls was
/// cut at minute 15 with nobody waiting).
fn effective_ttl(lane: &str, priority: i32, ttl: u64, contended: bool) -> u64 {
    if lane == "mac-sim" && priority < OWNER_BUILD && contended {
        if ttl == 0 {
            SIM_AGENT_TTL
        } else {
            ttl.min(SIM_AGENT_TTL)
        }
    } else if lane == "heavy" && priority >= MERGE_QUEUE && ttl > 0 {
        ttl.max(crate::sched::RELEASE_TTL_SECONDS)
    } else {
        ttl
    }
}

/// The release building in this host's heavy lane, for at most
/// [`crate::sched::RELEASE_QUIET_SECONDS`] of a step.
pub fn release_building() -> Option<String> {
    let at = now();
    entries("heavy").ok()?.into_iter().find_map(|entry| {
        let started = entry.started?;
        (entry.priority >= RELEASE
            && entry.host == host()
            && at - started < crate::sched::RELEASE_QUIET_SECONDS)
            .then_some(entry.label)
    })
}

/// Why a device must not boot on this machine now. It opens the queues of
/// other lanes: call it before opening one.
fn device_wait() -> Option<String> {
    let mut release = None;
    let mut build = None;
    for lane in ["mac-xcode", "heavy"] {
        for entry in entries(lane).unwrap_or_default() {
            if entry.host != host() {
                continue;
            }
            if entry.priority >= RELEASE && !disk_waits(&entry) {
                release.get_or_insert(entry.label);
            } else if entry.started.is_some() && xcode_build(lane, &entry) {
                build.get_or_insert(format!("{} in {lane}", entry.label));
            }
        }
    }
    crate::sched::device_wait(
        release.as_deref(),
        build.as_deref(),
        crate::pool::load_average(),
    )
}

/// An Xcode build, in its own lane or in heavy. Beside another heavy command a device may
/// boot: the load and the memory still hold it (lead 24.12: waiting for every heavy build
/// would have cost 11 minutes at the median).
fn xcode_build(lane: &str, entry: &Entry) -> bool {
    lane == "mac-xcode" || entry.class == "swift"
}

/// What kept a device waiting, for the history.
fn device_hold(why: &str, memory: Option<&str>) -> Option<&'static str> {
    match why.strip_prefix(crate::sched::DEVICE_WAIT) {
        Some(why) if why.starts_with("release ") => Some("release"),
        Some(why) if why.starts_with("load ") => Some("load"),
        Some(_) => Some("xcode"),
        // The first look at the memory takes two seconds: nothing is short yet.
        None => memory
            .filter(|short| *short == why && !short.starts_with("sampling"))
            .map(|_| "memory"),
    }
}

/// Every command of these lanes drives a simulator or an emulator, also one that came by
/// `citrus lane run` (24.12: 120 of 165 in three days, past the rule for `citrus device`).
fn device_lane(lane: &str) -> bool {
    matches!(lane, "mac-sim" | crate::devices::ANDROID_LANE)
}

/// A device that waits for the Mac. It must not hold back the lane: the heavy
/// build it waits for may itself ask for a device behind it.
fn device_waits(entry: &Entry) -> bool {
    entry.started.is_none() && entry.note.starts_with(crate::sched::DEVICE_WAIT)
}

/// It lacks only the free space it asked for. Whoever has enough goes past it,
/// and it reserves nothing on the Mac; with the space back it has its place in
/// line again at its next look.
fn disk_waits(entry: &Entry) -> bool {
    entry.started.is_none() && entry.note.starts_with(crate::sched::DISK_WAIT)
}

/// Free space for a command's own limits. `CITRUS_TEST_DISK_FREE` names a file
/// with the GiB to take instead: tests cannot fill a disk.
fn disk_free(cwd: &Path) -> crate::sched::DiskFree {
    if let Some(file) = std::env::var_os("CITRUS_TEST_DISK_FREE") {
        let gib = std::fs::read_to_string(file)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok());
        return [gib.map(|gib| gib << 30); 2];
    }
    [cwd, home().as_path()].map(crate::disk::free_bytes)
}

/// Why a command's own limits keep it from starting now.
fn own_disk(limits: &crate::sched::DiskLimits, cwd: &Path) -> Option<String> {
    if !limits.any() {
        return None;
    }
    limits.wait(disk_free(cwd))
}

/// The start other Citrus builds see: never older than the lane's limit, or
/// their next look at the lane would stop a command that may go on.
fn shown_start(started: f64, at: f64, ttl: u64) -> f64 {
    if ttl == 0 {
        started
    } else {
        started.max(at - ttl as f64)
    }
}

/// The longer of two limits; 0 is none.
fn longer_limit(a: u64, b: u64) -> u64 {
    if a == 0 || b == 0 { 0 } else { a.max(b) }
}

/// The shorter of two limits; 0 is none.
fn shorter_limit(a: u64, b: u64) -> u64 {
    if a == 0 || b == 0 { a.max(b) } else { a.min(b) }
}

/// Someone more urgent waits in a Mac lane.
fn more_urgent_waits(priority: i32) -> bool {
    mac_waiters().is_ok_and(|waiting| {
        waiting
            .iter()
            .any(|(_, entry)| entry.priority > priority && !kept_out(entry))
    })
}

/// CPU seconds used by the processes of a lane's command: its descendants, its
/// process group and the Bazel servers its clients talk to (the build's
/// compilers run under the server, not under the client).
fn command_cpu(leader: i64) -> Option<BTreeMap<i64, crate::progress::Cpu>> {
    let output = Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,time=,command="])
        .env("LC_ALL", "C")
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let text = String::from_utf8_lossy(&output.stdout);
    let table: BTreeMap<i64, (i64, i64, f64, &str)> = text
        .lines()
        .filter_map(|line| {
            let mut rest = line.trim_start();
            let mut next = || {
                let (word, tail) = rest.split_once(char::is_whitespace)?;
                rest = tail.trim_start();
                Some(word)
            };
            let pid = next()?.parse().ok()?;
            let parent = next()?.parse().ok()?;
            let group = next()?.parse().ok()?;
            let cpu = crate::progress::cpu_seconds(next()?)?;
            Some((pid, (parent, group, cpu, rest)))
        })
        .collect();
    let under = |pid: i64, roots: &[i64]| {
        let mut current = pid;
        for _ in 0..64 {
            if roots.contains(&current) {
                return true;
            }
            match table.get(&current) {
                Some((parent, ..)) if *parent > 1 && *parent != current => current = *parent,
                _ => return false,
            }
        }
        false
    };
    let own = |pid: i64| table[&pid].1 == leader || under(pid, &[leader]);
    let servers: Vec<(i64, &str)> = table
        .iter()
        .filter(|(_, row)| tool_name(row.3).starts_with("bazel("))
        .map(|(pid, row)| (*pid, row.3))
        .collect();
    let mut roots = Vec::new();
    if !servers.is_empty() {
        let clients: Vec<i64> = table
            .iter()
            .filter(|(pid, row)| bazel_client(tool_name(row.3)) && own(**pid))
            .map(|(pid, _)| *pid)
            .collect();
        if !clients.is_empty() {
            // Without an answer this look does not count.
            let sockets = bazel_client_connections(&clients)?;
            let connected = bazel_connected_endpoints(&sockets);
            roots.extend(
                servers
                    .into_iter()
                    .filter(|(pid, command)| {
                        bazel_server_endpoint(*pid, command)
                            .is_some_and(|endpoint| connected.contains(endpoint.as_str()))
                    })
                    .map(|(pid, _)| pid),
            );
        }
    }
    Some(
        table
            .iter()
            .filter(|(pid, _)| own(**pid) || under(**pid, &roots))
            .map(|(pid, row)| {
                let coarse = crate::progress::Cpu {
                    own: row.2,
                    reaped: 0.0,
                };
                (*pid, crate::progress::process_cpu(*pid).unwrap_or(coarse))
            })
            .collect(),
    )
}

/// Processes that use half a core or more, busiest first: what a measurement
/// should know about besides the lanes (22.12: Chrome renders).
pub fn busy_processes() -> Vec<String> {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,pcpu=,comm="])
        .env("LC_ALL", "C")
        .output()
    else {
        return vec!["process table unreadable".into()];
    };
    let own = std::process::id().to_string();
    let mut busy: Vec<(f64, String)> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
            let (cpu, command) = rest.trim_start().split_once(char::is_whitespace)?;
            let cpu: f64 = cpu.parse().ok()?;
            let name = command.trim().rsplit('/').next().unwrap_or_default();
            (cpu >= 50.0 && pid != own).then(|| (cpu, format!("{name} pid {pid} {cpu:.0}% CPU")))
        })
        .collect();
    busy.sort_by(|a, b| b.0.total_cmp(&a.0));
    busy.into_iter().take(6).map(|(_, text)| text).collect()
}

fn waiting_release(entry: &Entry) -> bool {
    entry.priority >= RELEASE && entry.started.is_none()
}

/// Keep this separate from the legacy lock. A child script may inherit
/// responsibility for the latter and release it before the command exits.
pub fn mac_lease() -> Option<File> {
    let dir = root();
    std::fs::create_dir_all(&dir).ok()?;
    try_flock(dir.join("mac.admission").to_str()?)
}

/// Coordinate exclusive lanes with pool claims that can run beside the
/// ordinary Mac lease. Hold a shared guard through each claim transaction.
pub fn mac_pool_claim() -> Option<File> {
    mac_claim_lock(libc::LOCK_SH)
}

fn mac_claim_lock(mode: libc::c_int) -> Option<File> {
    let dir = root();
    std::fs::create_dir_all(&dir).ok()?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("mac.pool-claims"))
        .ok()?;
    // SAFETY: flock on a descriptor this function owns.
    (unsafe { libc::flock(file.as_raw_fd(), mode | libc::LOCK_NB) } == 0).then_some(file)
}

/// The pool's turn file of the Mac lease, held exclusively: pool agents (which
/// try it shared first) take no new lease while a high-priority waiter holds it.
fn take_lease_turn() -> Option<File> {
    let turn = open_pool_turn(&root().join("mac.admission")).ok()?;
    // SAFETY: flock on a descriptor this function owns.
    (unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(turn)
}

/// The Mac lease for the holder of its turn (it skips the shared turn check).
fn mac_lease_in_turn() -> Option<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(root().join("mac.admission"))
        .ok()?;
    // SAFETY: flock on a descriptor this function owns.
    (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(file)
}

/// A command in a lane, started from under some directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Use {
    /// The check it serves (`CITRUS_CHECK`), else its label.
    pub check: String,
    /// It waits for its turn (or for the legacy lock) rather than runs.
    pub waiting: bool,
    /// The lane's time limit (0: none): the lane stops it then on its own.
    pub ttl: u64,
}

/// What commands of this machine started under `dir` (a pool slot's tree) do
/// in the lanes now: a pool agent stops a check as hung only while it runs,
/// not while it waits for a lane.
pub fn uses_under(dir: &Path) -> Vec<Use> {
    // The working directory a command records is the physical path.
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let here = host();
    let mut uses = Vec::new();
    for lane in lanes() {
        let Ok(entries) = entries(&lane) else {
            continue;
        };
        let limit = policy(&lane).ttl;
        for entry in entries {
            if entry.host != here
                || entry.cwd.is_empty()
                || !Path::new(&entry.cwd).starts_with(&dir)
            {
                continue;
            }
            uses.push(Use {
                check: if entry.check.is_empty() {
                    entry.label.clone()
                } else {
                    entry.check.clone()
                },
                waiting: entry.started.is_none() || entry.note.starts_with(LEGACY_WAIT),
                // Past its limit the lane itself watches the command.
                ttl: entry.began.map_or(limit, |began| {
                    limit.saturating_add((now() - began).max(0.0) as u64)
                }),
            });
        }
    }
    uses
}

/// Every lane with a queue file or a policy.
pub fn lanes() -> Vec<String> {
    let mut names: Vec<String> = policies().into_keys().collect();
    if let Ok(dir) = std::fs::read_dir(root()) {
        for entry in dir.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(lane) = name.strip_suffix(".json")
                && lane != "policy"
            {
                names.push(lane.to_owned());
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

pub fn history(since: f64) -> Vec<Finished> {
    std::fs::read_to_string(root().join("history.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Finished>(line).ok())
        .filter(|finished| finished.ended >= since)
        .collect()
}

// ---------------------------------------------------------------- legacy lock

/// The process table: pid → (parent, command).
fn processes() -> BTreeMap<i64, (i64, String)> {
    let Ok(output) = Command::new("ps")
        .args(PROCESSES)
        .stderr(Stdio::null())
        .output()
    else {
        return BTreeMap::new();
    };
    process_table(&String::from_utf8_lossy(&output.stdout))
}

const PROCESSES: [&str; 3] = ["-A", "-o", "pid=,ppid=,command="];

/// [`processes`] for a holder between two beats: the look comes again in a
/// second, and a `ps` that hangs on a busy Mac must not keep it from beating.
fn processes_soon() -> BTreeMap<i64, (i64, String)> {
    let mut command = Command::new("ps");
    command.args(PROCESSES);
    crate::budget::output_within(command, None, BEAT)
        .map(|(_, out, _)| process_table(&out))
        .unwrap_or_default()
}

fn process_table(text: &str) -> BTreeMap<i64, (i64, String)> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            let parent = words.next()?.parse().ok()?;
            Some((pid, (parent, words.collect::<Vec<_>>().join(" "))))
        })
        .collect()
}

fn takes_lock(command: &str, path: &str) -> bool {
    command.contains("lockf") && command.contains(path)
}

/// What `lsof` finds; its exit status says nothing (1 also when only one of
/// the pids is gone). None when it did not answer: it must not hang `citrus
/// status` or a lane, and its silence is no "nobody". Without `lsof` nothing
/// is found.
fn lsof(program: &str, args: &[&str]) -> Option<String> {
    let mut command = Command::new(program);
    command.args(args);
    match crate::budget::output_within(command, None, Duration::from_secs(15)) {
        Ok((_, out, _)) => Some(out),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Some(String::new())
        }
        Err(_) => None,
    }
}

/// Processes that have `path` open (a lock holder keeps it open).
fn holders(path: &str) -> Option<Vec<i64>> {
    let found = lsof("lsof", &["-t", "--", path])?;
    let pids = found.split_whitespace();
    Some(pids.filter_map(|pid| pid.parse().ok()).collect())
}

/// Whether an ancestor of this process holds `path`: an old script took the
/// lock (`lockf`, or any process that keeps the file open) and runs this
/// command inside it. Then the resource is already this command's.
fn ancestor_takes(table: &BTreeMap<i64, (i64, String)>, path: &str) -> Result<bool> {
    let mut ancestors = Vec::new();
    let mut pid = i64::from(std::process::id());
    while let Some((parent, _)) = table.get(&pid)
        && *parent > 1
        && ancestors.len() < 64
    {
        pid = *parent;
        ancestors.push(pid);
    }
    let by_command = |pid: &i64| {
        table
            .get(pid)
            .is_some_and(|(_, command)| takes_lock(command, path))
    };
    if ancestors.is_empty() {
        return Ok(false);
    }
    if ancestors.iter().any(by_command) {
        return Ok(true);
    }
    // Taking its silence for "no" would wait for the lock of an own ancestor.
    let open = holders(path)
        .or_else(|| holders(path))
        .with_context(|| format!("lsof does not say who holds {path}; try again"))?;
    Ok(ancestors.iter().any(|pid| open.contains(pid)))
}

/// Whether a descendant of `root_pid` waits for or holds `path` with `lockf`.
fn descendant_takes(table: &BTreeMap<i64, (i64, String)>, root_pid: i64, path: &str) -> bool {
    table.iter().any(|(pid, (_, command))| {
        if !takes_lock(command, path) {
            return false;
        }
        let mut current = *pid;
        for _ in 0..64 {
            let Some((parent, _)) = table.get(&current) else {
                return false;
            };
            if *parent == root_pid {
                return true;
            }
            if *parent <= 1 {
                return false;
            }
            current = *parent;
        }
        false
    })
}

/// A short admission lock shared by lane starters and held exclusively by a
/// pool agent waiting to take its turn on the legacy lock. Keep the inode stable.
pub fn open_pool_turn(path: &Path) -> std::io::Result<File> {
    let mut turn = path.as_os_str().to_os_string();
    turn.push(".citrus-pool-turn");
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(turn)
}

fn try_flock(path: &str) -> Option<File> {
    let turn = open_pool_turn(Path::new(path)).ok();
    // SAFETY: the admission descriptor stays open through the try on the legacy lock.
    if let Some(turn) = &turn
        && unsafe { libc::flock(turn.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0
    {
        return None;
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()?;
    // SAFETY: flock on a descriptor this function owns.
    (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(file)
}

// ---------------------------------------------------------------- run

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Ordering::SeqCst);
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub lane: &'a str,
    pub priority: i32,
    pub label: Option<&'a str>,
    pub command: &'a [String],
    pub quiet: bool,
    /// A measurement: the pool starts no new checks while it runs.
    pub perf: bool,
    /// A Mac lane that reserves host capacity for its entire command.
    pub exclusive: bool,
    /// The command boots a simulator or an emulator ([`device_wait`]).
    pub device: bool,
    /// Free space it needs to start and to go on (`--disk-free`, `--disk-stop`).
    pub disk: crate::sched::DiskLimits,
}

pub(crate) fn new_id() -> String {
    format!(
        "{}-{}-{:x}",
        host(),
        std::process::id(),
        (now() * 1000.0) as u64 % 0xffff_ffff
    )
}

/// The command's argv: one argument with a space is a shell command line.
pub(crate) fn argv(command: &[String]) -> Vec<String> {
    match command {
        [line] if line.contains(char::is_whitespace) && !Path::new(line).is_file() => {
            vec!["/bin/sh".into(), "-c".into(), line.clone()]
        }
        _ => command.to_vec(),
    }
}

fn needs_cpu_headroom(github_hosted: bool, priority: i32) -> bool {
    !github_hosted && priority < RELEASE
}

/// Two cores are free: by the load average, or because more than two stood
/// idle on average for ten seconds. 23.12: beside an Android build the load
/// stayed at 40-59 and the second place of `heavy` stood empty for hours, also
/// while a fifth of the processor was idle.
fn cpu_headroom(cpus: usize, load: Option<f64>, idle: Option<f64>) -> bool {
    load.is_some_and(|load| load <= cpus.saturating_sub(2).max(1) as f64)
        || idle.is_some_and(|idle| idle > 2.0)
}

/// Sample only for the first eligible waiter. Missing safety metrics keep the gate closed.
fn heavy_headroom(
    cwd: &Path,
    priority: i32,
    budgeted: bool,
    idle: &crate::admission::IdleCores,
) -> Option<&'static str> {
    let github_hosted = std::env::var("GITHUB_ACTIONS").ok().as_deref() == Some("true")
        && std::env::var("RUNNER_ENVIRONMENT").ok().as_deref() == Some("github-hosted");
    // A GitHub-hosted VM serves one job and has no co-located release queue.
    // Keep the lane and its lock and let the job use the VM's CPU and RAM.
    if !budgeted && needs_cpu_headroom(github_hosted, priority) {
        let Ok(cpus) = std::thread::available_parallelism() else {
            return Some("CPU count unavailable");
        };
        if !cpu_headroom(
            cpus.get(),
            crate::pool::load_average(),
            idle.average(cpus.get()),
        ) {
            return Some("CPU headroom (needs two idle cores on the Mac)");
        }
    }

    let disk_gib = if github_hosted {
        8
    } else {
        crate::sched::HEAVY_DISK_GIB
    };
    if [cwd, home().as_path()]
        .into_iter()
        .any(|path| !crate::disk::free_bytes(path).is_some_and(|free| free >= (disk_gib << 30)))
    {
        return Some(if github_hosted {
            "disk headroom (needs 8 GiB free on the GitHub-hosted runner)"
        } else {
            "disk headroom (needs 16 GiB free on the worktree and home volumes)"
        });
    }
    None
}

/// Whether a heavy or mac-sim command takes the Xcode lock: only Xcode builds
/// and the iOS simulator do (by the command, `admission::class` as in heavy).
/// Gradle, the Android emulator, Cargo, Docker and scripts of unknown class do
/// not stop the pool's Docker checks (13.12: an Android build in heavy and an
/// Android emulator session in mac-sim each held the lock and the pool paused
/// 61 checks); an Xcode tool they start goes through the xcodebuild/xcrun
/// shims and takes the lock itself.
pub fn xcode_lock_class(class: &str) -> bool {
    matches!(class, "swift" | "sim")
}

/// A nested Xcode or simulator command inside a lane that did not take the
/// Xcode lock: wait for the lock, run the command holding it.
fn run_with_xcode_lock(path: &str, argv: &[String], quiet: bool) -> Result<i32> {
    let mut said = false;
    let lock = loop {
        if let Some(file) = try_flock(path) {
            break file;
        }
        if !said && !quiet {
            eprintln!("citrus lane: waiting for {path} (Xcode build or pool turn)");
            said = true;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let status = Command::new(&argv[0])
        .args(&argv[1..])
        .env("CITRUS_XCODE_LOCK_HELD", "1")
        .status()
        .with_context(|| format!("run {}", argv[0]))?;
    drop(lock);
    Ok(status.code().unwrap_or_else(|| {
        use std::os::unix::process::ExitStatusExt;
        128 + status.signal().unwrap_or(0)
    }))
}

/// Wait for the lane, run the command, return its exit code.
pub fn run(request: &Request) -> Result<i32> {
    let priority = lane_priority(
        request.priority,
        inherited_priority(),
        std::env::var_os("CITRUS_RELEASE_ID").is_some(),
    );
    run_at_priority(
        &Request {
            priority,
            device: request.device || device_lane(request.lane),
            ..*request
        },
        None,
    )
}

pub fn run_local(request: &Request, workload: &[String]) -> Result<i32> {
    let priority = lane_priority(
        request.priority,
        inherited_priority(),
        std::env::var_os("CITRUS_RELEASE_ID").is_some(),
    );
    run_at_priority(
        &Request {
            priority,
            device: request.device || device_lane(request.lane),
            ..*request
        },
        Some(workload),
    )
}

fn run_at_priority(request: &Request, workload: Option<&[String]>) -> Result<i32> {
    use std::os::unix::process::CommandExt;
    let priority = request.priority;
    valid_name(request.lane)?;
    if request.command.is_empty() {
        bail!("citrus lane run {} -- <command>", request.lane);
    }
    let argv = argv(request.command);
    let held: Vec<String> = std::env::var("CITRUS_LANE")
        .unwrap_or_default()
        .split(',')
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    let mac = cfg!(target_os = "macos") && MAC_LANES.contains(&request.lane);
    if request.exclusive && !mac {
        bail!("--exclusive requires a Mac lane on macOS");
    }
    if request.exclusive && mac_held() && !exclusive_held() {
        bail!("start the outer Mac lane with --exclusive");
    }
    let workload = workload.unwrap_or(&argv);
    let command_line = workload.join(" ");
    let budgeted = crate::resource_budget::enabled() && (mac || request.lane == "local");
    let class = if budgeted && request.exclusive && request.lane == "heavy" {
        "heavy"
    } else if budgeted {
        crate::resource_budget::class(
            request.lane,
            request.label.unwrap_or_default(),
            &command_line,
        )
    } else {
        crate::admission::class(request.lane, &command_line)
    };
    let inherited_budget = budgeted && std::env::var_os(crate::resource_budget::CPUS_ENV).is_some();
    if request.exclusive && inherited_budget && !exclusive_held() {
        bail!("start the exclusive Mac lane before its resource reservation");
    }
    let heavy = request.exclusive || crate::resource_budget::heavy(class);
    let ios = argv.windows(2).any(|args| args == ["ios", "compile"]);
    // heavy and mac-sim take the Xcode lock only for Xcode and simulator
    // commands: an Android emulator session in mac-sim or a Gradle build in
    // heavy does not stop the pool (13.12: 30 minutes, 61 checks).
    let command_class = if ios {
        "swift"
    } else {
        crate::admission::class("heavy", &command_line)
    };
    let takes_lock_by_class = matches!(request.lane, "heavy" | "mac-sim");
    let exclusive_lane = matches!(request.lane, "mac-sim" | "mac-xcode");
    // Ordinary heavy work uses the resource gates. Xcode work and explicit
    // exclusive requests still take the same lease as the simulator.
    let parallel_heavy =
        mac && request.lane == "heavy" && !request.exclusive && !xcode_lock_class(command_class);
    let needs_mac_lease =
        mac && !inherited_budget && (!budgeted || heavy || exclusive_lane) && !parallel_heavy;
    if mac
        && request.lane == "mac-sim"
        && matches!(
            crate::admission::class("heavy", &argv.join(" ")),
            "swift" | "docker"
        )
    {
        bail!("a build cannot use mac-sim");
    }
    if mac
        && ((request.lane == "mac-sim" && held.iter().any(|l| l == "mac-xcode"))
            || (request.lane == "mac-xcode" && held.iter().any(|l| l == "mac-sim")))
    {
        bail!("mac-sim and mac-xcode cannot nest");
    }
    // Its wait would hold what is taken already: a lane, a slot of the pool.
    let disk_inside = |what: &str| {
        anyhow::anyhow!(
            "--disk-free and --disk-stop do not work inside {what}: waiting for disk here would hold it; give them to the outer `citrus lane run`"
        )
    };
    if request.disk.any() {
        if !held.is_empty() {
            return Err(disk_inside(&format!("the lane {}", held.join(", "))));
        }
        if std::env::var_os("CITRUS_POOL_RUN").is_some_and(|run| !run.is_empty()) {
            return Err(disk_inside("a pool job"));
        }
    }
    if held
        .iter()
        .any(|name| name == request.lane || (mac && MAC_LANES.contains(&name.as_str())))
    {
        // Already inside this lane: run in place. Xcode and the simulator
        // still need the Xcode lock when the outer lane did not take it (a
        // heavy command that is not an Xcode build, `xcode_lock_class`).
        if mac
            && matches!(request.lane, "mac-xcode" | "mac-sim")
            && std::env::var("CITRUS_XCODE_LOCK_HELD")
                .unwrap_or_default()
                .is_empty()
        {
            let path = policies()
                .get("mac-xcode")
                .and_then(|lane| lane.legacy_lock.clone())
                .unwrap_or_else(|| IOS_BUILD_LOCK.into());
            if !ancestor_takes(&processes(), &path)? {
                return run_with_xcode_lock(&path, &argv, request.quiet);
            }
        }
        let error = Command::new(&argv[0]).args(&argv[1..]).exec();
        bail!("run {}: {error}", argv[0]);
    }
    let here = std::env::current_dir().unwrap_or_default();
    // A native pool job already passed the agent's admission check. Blocking
    // it here would hold a pool slot for the work it is waiting on.
    let in_batch = std::env::var_os("CITRUS_POOL_RUN").is_some_and(|run| !run.is_empty());
    let release_local = in_batch
        || (std::env::var_os("CITRUS_RELEASE_ID").is_some()
            && std::env::var_os("CITRUS_QUEUE_RELEASE").is_none());
    let gated_xcode = request.lane == "mac-xcode" && request.priority < MERGE_QUEUE && !in_batch;
    if gated_xcode
        && let Ok(repo) = crate::repo::Repo::discover_at(&here)
        && let Ok(Some(entry)) = crate::queue::matching_lane_entry(&repo)
    {
        bail!(
            "commit {} is being handled by the merge queue ({}); follow it with `citrus queue wait {}`",
            &entry.commit[..12.min(entry.commit.len())],
            entry.id,
            entry.id
        );
    }
    // A pool batch's own command checks its slot's tree once it holds the
    // lane; anyone else in a slot's tree must hold the slot's lock, or a batch
    // checks out its commit under them (and theirs under a waiting batch).
    let guard = crate::slots::Guard::of(&here);
    if !in_batch && let Some(why) = crate::slots::unheld(&here) {
        bail!("{why}");
    }
    let mut policy = policy(request.lane);
    if mac && policy.legacy_lock.is_none() {
        policy.legacy_lock = crate::lanes::policy("heavy").legacy_lock;
    }
    // Inside an old script that holds the legacy lock the resource is already
    // held: run in place. Waiting for the lane here deadlocks (the lane's
    // holder waits for that same lock, 2026-11-16).
    if let Some(path) = &policy.legacy_lock
        && ancestor_takes(&processes(), path)?
    {
        if request.exclusive {
            bail!("start the exclusive Mac lane before taking the legacy Xcode lock");
        }
        if request.disk.any() {
            return Err(disk_inside(&format!("a script that holds {path}")));
        }
        let mut lanes = held.clone();
        lanes.push(request.lane.to_owned());
        let error = Command::new(&argv[0])
            .args(&argv[1..])
            .env("CITRUS_LANE", lanes.join(","))
            .exec();
        bail!("run {}: {error}", argv[0]);
    }
    let label = request.label.map_or_else(
        || {
            argv.iter()
                .map(|word| word.rsplit('/').next().unwrap_or(word))
                .take(4)
                .collect::<Vec<_>>()
                .join(" ")
        },
        str::to_owned,
    );
    let label: String = label.chars().take(120).collect();
    let id = new_id();
    let check = std::env::var("CITRUS_CHECK").unwrap_or_default();
    let release = std::env::var("CITRUS_RELEASE_ID").unwrap_or_default();
    let cwd = std::env::current_dir()
        .map(|dir| dir.to_string_lossy().into_owned())
        .unwrap_or_default();
    let enqueued = now();
    let resource_key = Some(crate::resource_budget::key(
        &crate::resource_budget::local_repo(&here),
        request.lane,
        &label,
        class,
    ));
    let profiles = budgeted.then(crate::resource_budget::Profiles::load);
    let declared = crate::resource_budget::declared_jobs(workload);
    let mut monitor = crate::resource_budget::Monitor::default();
    // Commands that end within a minute waited twenty for builds of an hour
    // (23.12: 212 of 522 in three days ran under 30 s).
    let short = parallel_heavy
        && cfg!(target_os = "macos")
        && !needs_mac_lease
        && !budgeted
        && !request.exclusive
        && !request.perf
        && known_short(&history(enqueued - 30.0 * 86400.0), request.lane, &label);
    let expected =
        crate::booking::expected(&history(enqueued - 30.0 * 86400.0), request.lane, &label);
    let in_short_place = std::cell::Cell::new(false);
    let memory_mib = std::cell::Cell::new(None::<u64>);
    let cpu_before = std::cell::Cell::new(None::<f64>);
    // SAFETY: the handler only stores to an atomic.
    unsafe {
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, on_signal as *const () as libc::sighandler_t);
    }
    {
        let mut queue = Queue::open(request.lane)?;
        queue.entries.push(Entry {
            id: id.clone(),
            priority: request.priority,
            label: label.clone(),
            host: host(),
            pid: i64::from(std::process::id()),
            child: 0,
            cwd: cwd.clone(),
            enqueued,
            started: None,
            began: None,
            beat: enqueued,
            note: String::new(),
            check: check.clone(),
            class: class.into(),
            perf: request.perf,
            release_local,
            release: release.clone(),
            short,
            short_place: in_short_place.get(),
            memory_mib: None,
            cores: None,
        });
        queue.save()?;
    }
    let device_held = std::cell::RefCell::new(std::collections::BTreeMap::new());
    let leave = |outcome: &str, started: Option<f64>, exit: Option<i32>, peak| {
        if let Ok(mut queue) = Queue::open(request.lane) {
            queue.entries.retain(|entry| entry.id != id);
            let _ = queue.save();
            let at = now();
            record(&Finished {
                lane: request.lane.to_owned(),
                priority: request.priority,
                label: label.clone(),
                wait: started.unwrap_or(at) - enqueued,
                run: started.map_or(0.0, |started| at - started),
                exit,
                outcome: outcome.to_owned(),
                ended: at,
                resource_key: resource_key.clone(),
                peak,
                short_place: in_short_place.get(),
                memory_mib: memory_mib.get(),
                cpu_seconds: cpu_before
                    .get()
                    .map(|before| (children_cpu() - before).max(0.0)),
                device_held: device_held.borrow().clone(),
            });
        }
    };
    // Wait for the turn.
    let mut note = WaitNote::default();
    let mut held_since = None::<(&'static str, f64)>;
    let mut legacy: Option<File> = None;
    // An owner build, the merge queue, a release or any Mac waiter that aged
    // past half an hour (17.12: mac-sim waited 98 min behind back-to-back
    // mac-xcode builds), first in its lane, holds the pool's turn on the Mac lease: the pool agent takes no new lease (its next
    // Docker batch waits) and the lease comes here when the current holder
    // ends (13.12: back-to-back pool Docker batches held a merge-queue run in
    // heavy for 35 minutes).
    let mut lease_turn: Option<File> = None;
    let mut disk_wait_told = false;
    let gate_heavy = cfg!(target_os = "macos") && request.lane == "heavy";
    // Work that already runs is let through: in a lane it would wait for its
    // own holder, in a pool batch it would hold a slot.
    let hosted = std::env::var("RUNNER_ENVIRONMENT").is_ok_and(|kind| kind == "github-hosted");
    let new_work = held.is_empty() && !in_batch && !inherited_budget && !hosted;
    let mut idle_cores = crate::admission::IdleCores::default();
    let not_measured = crate::admission::IdleCores::default();
    let _mac_guard;
    let _exclusive_guard;
    let mut reservation;
    let mut backlog = None;
    let mut last_probe = None::<std::time::Instant>;
    let mut pool_probe = ReleaseProbe::default();
    let mut backlog_includes_releases = true;
    let mut disk = request.disk;
    let mut disk_of: Option<String> = None;
    let started = loop {
        if SIGNAL.load(Ordering::SeqCst) != 0 {
            leave("cancelled", None, None, None);
            if !request.quiet {
                eprintln!("{}", never_started(request.lane, &label, now() - enqueued));
            }
            return Ok(130);
        }
        if gate_heavy {
            idle_cores.look();
        }
        let peers = if mac { mac_waiters()? } else { Vec::new() };
        let pool = pool_probe.poll(
            peers
                .iter()
                .any(|(_, entry)| waiting_release(entry) && !entry.release_local),
        );
        let at = now();
        let skip_release =
            |lane: &str, entry: &Entry| release_yields(pool, lane, entry, priority, at);
        let owner_bypass = priority == OWNER_BUILD
            && peers
                .iter()
                .any(|(lane, entry)| waiting_release(entry) && skip_release(lane, entry));
        let include_releases = !owner_bypass;
        if gated_xcode
            && (backlog_includes_releases != include_releases
                || last_probe.is_none_or(|at| at.elapsed() >= Duration::from_secs(2)))
        {
            backlog = match crate::queue::priority_backlog(include_releases) {
                Ok(backlog) => backlog.map(|queue| format!("waiting for {queue}")),
                Err(error) => Some(format!("delivery queue unavailable: {error:#}")),
            };
            last_probe = Some(std::time::Instant::now());
            backlog_includes_releases = include_releases;
        }
        let competes = mac && !inherited_budget && (!budgeted || heavy);
        let release_reserved = competes
            && peers.iter().any(|(lane, entry)| {
                *lane != request.lane
                    && !disk_waits(entry)
                    && !skip_release(lane, entry)
                    && ((priority < RELEASE && waiting_release(entry))
                        || (priority < MERGE_QUEUE && waiting_delivery(entry)))
            });
        let owner_waiting = competes
            && gate_heavy
            && peers.iter().any(|(lane, entry)| {
                *lane == "mac-xcode"
                    && entry.priority > priority
                    && !skip_release(lane, entry)
                    && !passed_over(entry)
                    && !entry.note.starts_with("waiting for ")
                    && !entry.note.starts_with("delivery queue unavailable")
            });
        // Read before this lane's queue is opened: both take the queue lock.
        let release_building = (competes && priority < OWNER_BUILD)
            .then(release_building)
            .flatten();
        let short_closed = short
            && MAC_LANES
                .iter()
                .any(|lane| entries(lane).map_or(true, |entries| short_place_closed(&entries)));
        let device_wait = (request.device && new_work && priority < RELEASE)
            .then(device_wait)
            .flatten();
        // Without limits of its own it has its booking's (a release never: it
        // must not stop halfway for a plan). They stay when the booking ends:
        // the command needs the space all the same.
        if !request.disk.any()
            && priority < RELEASE
            && let Some((limits, id)) = crate::booking::disk_limits(request.lane, &cwd)
        {
            (disk, disk_of) = (limits, Some(id));
        }
        let own_disk_wait = own_disk(&disk, &here).map(|why| match &disk_of {
            Some(id) => format!("{why} (booking {id})"),
            None => why,
        });
        let mut queue = Queue::open(request.lane)?;
        // Read again on every look: a limit raised while this command waits
        // lets it in at once (24.12: one waited on under the old limit while
        // a newcomer took the new place).
        let capacity = crate::lanes::policy(request.lane).capacity;
        if queue.find(&id).is_none() {
            // Removed as stale (this process was suspended): queue again.
            queue.entries.push(Entry {
                id: id.clone(),
                priority: request.priority,
                label: label.clone(),
                host: host(),
                pid: i64::from(std::process::id()),
                child: 0,
                cwd: cwd.clone(),
                enqueued,
                started: None,
                began: None,
                beat: now(),
                note: String::new(),
                check: check.clone(),
                class: class.into(),
                perf: request.perf,
                release_local,
                release: release.clone(),
                short,
                short_place: in_short_place.get(),
                memory_mib: None,
                cores: None,
            });
        }
        let release_block = if mac {
            queue
                .find(&id)
                .and_then(|entry| pool.reason(request.lane, entry))
        } else {
            None
        };
        let quiet_window = crate::quiet::mine(request.perf, &cwd);
        let eligible = |entry: &Entry| {
            (!mac || !skip_release(request.lane, entry))
                && (entry.id == id
                    || !(device_waits(entry)
                        || disk_waits(entry)
                        || entry.note.starts_with(crate::booking::NOTE)))
                && (entry.id == id
                    || quiet_window.as_ref().is_none_or(|window| {
                        !crate::quiet::keeps_out(window, entry.perf, &entry.cwd)
                    }))
        };
        let first = if inherited_budget {
            true
        } else if budgeted && (!heavy || request.lane == "heavy") {
            waiting_order(request.lane, &queue.entries, now())
                .into_iter()
                .filter(|entry| eligible(entry))
                .find(|entry| crate::resource_budget::heavy(&entry.class) == heavy)
                .is_some_and(|entry| entry.id == id)
        } else if parallel_heavy {
            queue.may_start_without_lock(&id, capacity, at, eligible)
        } else {
            queue.may_start(&id, capacity, eligible)
        };
        let by_short_place =
            short && !short_closed && queue.may_take_short_place(&id, at, eligible);
        let only_short_place = by_short_place && !first;
        let first = first || by_short_place;
        let yield_to = if first && needs_mac_lease && exclusive_lane {
            let other = if request.lane == "mac-sim" {
                "mac-xcode"
            } else {
                "mac-sim"
            };
            let entries = peers
                .iter()
                .filter(|(lane, entry)| *lane == other && !skip_release(lane, entry))
                .map(|(_, entry)| entry);
            let last_turn = last_mac_turn();
            let yields = if kernel_turn() {
                let ready = peers
                    .iter()
                    .filter(|(lane, entry)| *lane == request.lane || !skip_release(lane, entry));
                // Nobody (this command is not in the snapshot yet): no yielding.
                kernel_pair_turn(&id, ready, last_turn.as_deref(), at).is_some_and(|to| to != id)
            } else {
                let had_last_turn = last_turn.map(|lane| lane == request.lane);
                queue
                    .find(&id)
                    .is_some_and(|entry| yields_mac_lease(entry, entries, at, had_last_turn))
            };
            yields.then(|| format!("yields to the mac lease head in {other}"))
        } else {
            None
        };
        let waited = at - enqueued;
        let mut view = crate::sched::LaneView {
            mac,
            lane: request.lane.to_owned(),
            priority,
            class: command_class.to_owned(),
            first,
            release_waiting_elsewhere: release_reserved,
            release_building: release_building.clone(),
            quiet: crate::quiet::blocks(request.perf, &cwd).or_else(|| {
                (new_work && priority < RELEASE)
                    .then(|| crate::booking::blocks(request.lane, &cwd, expected))
                    .flatten()
            }),
            backlog: release_block.or_else(|| backlog.clone()).or(yield_to),
            memory_blocked: None,
            cpu_short: false,
            load: (gate_heavy && new_work)
                .then(crate::pool::load_average)
                .flatten(),
            device_wait,
            disk_short: false,
            own_disk: own_disk_wait,
            owner_waiting,
            mac_lease_free: true,
            legacy_lock_free: true,
            waited,
        };
        let mut guard = None;
        let mut exclusive_guard = None;
        let mut claim_guard = None;
        let mut reserved = None;
        // Measure only what the gate reads, in its order (each measure may
        // take a lease); the gate decides.
        let mut gate = crate::sched::lane_gate(&view);
        // The browser lane is no Mac lane (no lease), but a window is memory:
        // it waits like a build when the Mac is short (owner 20.12, hub 24836).
        if first && crate::browser::is_lane(request.lane) && gate == crate::sched::Gate::Go {
            let class = crate::admission::class(request.lane, "");
            view.memory_blocked = crate::admission::blocked_for(priority, class);
            gate = crate::sched::lane_gate(&view);
        }
        // Neither is the lane of emulators, and one takes as much as a build.
        if first && !mac && request.device && new_work && gate == crate::sched::Gate::Go {
            view.memory_blocked = crate::admission::blocked_for(priority, "sim");
            gate = crate::sched::lane_gate(&view);
        }
        if first && mac && gate == crate::sched::Gate::Go {
            if !budgeted {
                // Erasing a simulator starts none (29.12: an erase stood three minutes for
                // swap, and the build that needed its space with it).
                let class = if crate::devices::only_clears(workload) {
                    ""
                } else if request.device {
                    "sim"
                } else {
                    command_class
                };
                view.memory_blocked = crate::admission::blocked_for(priority, class);
            }
            if gate_heavy && (!budgeted || heavy) {
                let none_running = !queue
                    .entries
                    .iter()
                    .any(|entry| entry.started.is_some() && !entry.short_place);
                // What started a moment ago does not show in the average yet.
                let fresh = queue
                    .entries
                    .iter()
                    .any(|entry| entry.started.is_some_and(|started| at - started < 15.0));
                let idle = if fresh { &not_measured } else { &idle_cores };
                // A minute of one more command does not hold up a busy Mac;
                // its memory and the disk are still looked at.
                match heavy_headroom(&here, priority, budgeted || by_short_place, idle) {
                    Some(why) if why.starts_with("disk") => view.disk_short = true,
                    Some(_) if parallel_heavy && none_running && waited >= 1200.0 => {}
                    Some(_) => view.cpu_short = true,
                    None => {}
                }
            }
            gate = crate::sched::lane_gate(&view);
            if gate == crate::sched::Gate::Go {
                if needs_mac_lease
                    && lease_turn.is_none()
                    && (request.exclusive || priority >= OWNER_BUILD || waited >= 1200.0)
                {
                    lease_turn = take_lease_turn();
                }
                if needs_mac_lease {
                    guard = if lease_turn.is_some() || owner_bypass {
                        mac_lease_in_turn()
                    } else {
                        mac_lease()
                    };
                }
                if request.exclusive && guard.is_some() {
                    exclusive_guard = mac_claim_lock(libc::LOCK_EX);
                }
                view.mac_lease_free = (!needs_mac_lease || guard.is_some())
                    && (!request.exclusive || exclusive_guard.is_some());
                if view.mac_lease_free
                    && let Some(path) = &policy.legacy_lock
                    && (!takes_lock_by_class || xcode_lock_class(command_class))
                {
                    legacy = try_flock(path);
                    view.legacy_lock_free = legacy.is_some();
                }
                gate = crate::sched::lane_gate(&view);
            }
        }
        if budgeted && gate == crate::sched::Gate::Go && !inherited_budget {
            if !request.exclusive {
                claim_guard = mac_pool_claim();
            }
            if heavy && !mac {
                guard = mac_lease();
            }
            if (request.exclusive || claim_guard.is_some())
                && (!heavy || guard.is_some() || parallel_heavy)
            {
                let host = crate::resource_budget::Host::open()?;
                let peak = profiles
                    .as_ref()
                    .zip(resource_key.as_ref())
                    .and_then(|(profiles, key)| profiles.peak(key));
                let profile = crate::resource_budget::estimate(peak, class, host.cpus);
                let profile = if ios {
                    host.budget
                        .ios(declared.map(|jobs| jobs.min(host.cpus)))
                        .map(|ios| crate::resource_budget::Profile {
                            rss_mib: ios
                                .rss_mib
                                .max(peak.map_or(0, |p| p.rss_mib + p.rss_mib / 4)),
                            ..ios
                        })
                } else {
                    Some(crate::resource_budget::Profile {
                        cores: declared.map_or(profile.cores, |jobs| {
                            if class != "docker" {
                                jobs.max(peak.map_or(0, |p| p.cores))
                            } else {
                                jobs.max(profile.cores)
                            }
                            .min(host.cpus)
                        }),
                        ..profile
                    })
                };
                if let Some(profile) = profile.filter(|profile| host.budget.fits(*profile)) {
                    reserved = Some(host.reserve(profile)?);
                }
            }
            if reserved.is_none() {
                gate = crate::sched::Gate::Wait("waiting for RAM or CPU budget".into());
            }
        }
        // The pool's turn is held only while nothing but the lease (or the
        // legacy lock) stops this waiter: waiting for disk, memory or a
        // release, it lets the pool and the release go (13.12: a merge-queue
        // build waiting for disk held it 20 minutes).
        // A device that waits for an Xcode build waits for the same lock.
        let after_build = first
            && needs_mac_lease
            && !view.release_waiting_elsewhere
            && view.backlog.is_none()
            && (request.exclusive || priority >= OWNER_BUILD || waited >= 1200.0)
            && matches!(&gate, crate::sched::Gate::Wait(why) if crate::sched::waits_for_build(why));
        if after_build && lease_turn.is_none() {
            lease_turn = take_lease_turn();
        }
        if !after_build
            && !matches!(&gate, crate::sched::Gate::Wait(why)
                if why == "Mac build or simulator active" || why == LEGACY_WAIT)
        {
            drop(lease_turn.take());
        }
        if gate == crate::sched::Gate::Expire {
            drop(queue);
            eprintln!(
                "citrus lane {}: {label} waited {:.0} min without a turn; left the lane (queue again if still needed)",
                request.lane,
                waited / 60.0
            );
            leave("expired", None, None, None);
            return Ok(75);
        }
        let blocked: Option<String> = match &gate {
            crate::sched::Gate::Wait(why) if !why.is_empty() => Some(why.clone()),
            _ => None,
        };
        let blocked = blocked.as_deref();
        let go = first && blocked.is_none();
        let at = now();
        if let Some((why, since)) = held_since.take() {
            *device_held
                .borrow_mut()
                .entry(why.to_owned())
                .or_insert(0.0) += at - since;
        }
        if request.device && new_work {
            held_since = blocked
                .and_then(|why| device_hold(why, view.memory_blocked))
                .map(|why| (why, at));
        }
        let ahead: Vec<String> = queue
            .entries
            .iter()
            .filter(|entry| entry.started.is_some())
            .chain(
                waiting_order(request.lane, &queue.entries, at)
                    .into_iter()
                    .take_while(|entry| entry.id != id),
            )
            .map(|entry| {
                format!(
                    "{} ({}{})",
                    entry.label,
                    priority_name(entry.priority),
                    if entry.started.is_some() {
                        ", running"
                    } else {
                        ""
                    }
                )
            })
            .collect();
        // For the shadow, before this start is counted.
        let heavy_builds = if go { builds_since_aged() } else { 0 };
        if let Some(entry) = queue.find(&id) {
            entry.beat = at;
            entry.note = blocked.unwrap_or_default().into();
            if go {
                in_short_place.set(by_short_place);
                entry.short_place = by_short_place;
                record_heavy_turn(request.lane, entry, at);
                entry.started = Some(at);
            }
        }
        queue.save()?;
        // Before this turn is written down: until 22.12 the shadow read the
        // winner's own lane as the previous turn.
        let last_turn = last_mac_turn();
        if go && needs_mac_lease && exclusive_lane {
            record_mac_turn(request.lane);
        }
        drop(queue);
        // The disk rule beside the gate above: at the start, and once per wait.
        if mac && gate_heavy && (!budgeted || heavy) && (go || view.disk_short && !disk_wait_told) {
            disk_wait_told |= view.disk_short;
            shadow_disk(&here, request.lane, command_class, priority, go);
        }
        if go && needs_mac_lease {
            shadow_mac_turn(
                &ShadowStart {
                    lane: request.lane,
                    id: &id,
                    only_short_place,
                },
                &peers,
                last_turn.as_deref(),
                heavy_builds,
                view.load,
                at,
            );
        }
        if go {
            _mac_guard = guard;
            _exclusive_guard = exclusive_guard;
            reservation = reserved;
            drop(lease_turn.take());
            crate::booking::started(request.lane, &cwd);
            break at;
        }
        if !first {
            drop(lease_turn.take());
        }
        drop(claim_guard);
        drop(exclusive_guard);
        drop(guard);
        drop(legacy.take());
        if !request.quiet && note.due(at) {
            let holder = if mac { mac_holder(request.lane)? } else { None };
            eprintln!(
                "citrus lane {}: waiting{} ({} {}): {}",
                request.lane,
                waited_text(at - enqueued),
                priority_name(request.priority),
                label,
                wait_reason(blocked, &ahead, holder.as_deref())
            );
        }
        std::thread::sleep(POLL);
    };
    // Older scripts' lock: held beside the lane until they all use lanes.
    if !mac && let Some(path) = &policy.legacy_lock {
        {
            let mut said = false;
            loop {
                if SIGNAL.load(Ordering::SeqCst) != 0 {
                    leave("cancelled", None, None, None);
                    return Ok(130);
                }
                if let Some(file) = try_flock(path) {
                    legacy = Some(file);
                    break;
                }
                if !said && !request.quiet {
                    eprintln!(
                        "citrus lane {}: waiting for {path} (build or pool turn)",
                        request.lane
                    );
                    said = true;
                }
                // While this holder waits, the marker makes old scripts hand
                // the legacy lock back (Queue::sync_marker): no starvation
                // behind a stream of lockf waiters.
                if let Ok(mut queue) = Queue::open(request.lane) {
                    if let Some(entry) = queue.find(&id) {
                        entry.beat = now();
                        entry.note = format!("{LEGACY_WAIT} {path}");
                    }
                    let _ = queue.save();
                }
                // Short polls: a blocked lockf wakes at once when the lock frees.
                for _ in 0..5 {
                    if let Some(file) = try_flock(path) {
                        legacy = Some(file);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                if legacy.is_some() {
                    break;
                }
            }
        }
        // Holding it now: the note (and with it the marker) goes at once.
        if let Ok(mut queue) = Queue::open(request.lane) {
            if let Some(entry) = queue.find(&id) {
                entry.note.clear();
            }
            let _ = queue.save();
        }
    }
    if !request.quiet && note.said() {
        eprintln!(
            "citrus lane {}: running after {:.0} s in the queue",
            request.lane,
            now() - enqueued
        );
    }
    // Hours may have passed in the queue: the tree must still be the run's.
    if let Some(guard) = &guard
        && let Err(why) = guard.verify(true)
    {
        eprintln!("citrus lane {}: {why}", request.lane);
        drop(legacy);
        leave("failed", Some(started), Some(crate::exec::SWAPPED), None);
        return Ok(crate::exec::SWAPPED);
    }
    let mut lanes = held.clone();
    lanes.push(request.lane.to_owned());
    // The command and everything it starts form one process group: when the
    // lease ends (done, cancelled, TTL, holder gone) the whole group ends.
    let mut command = Command::new(&argv[0]);
    if let Some(reservation) = &reservation {
        reservation.configure(&mut command);
    }
    let cpu_at_start = children_cpu();
    let mut child = match command
        .args(&argv[1..])
        .env("CITRUS_LANE", lanes.join(","))
        .env("CITRUS_LANE_ID", &id)
        .env(
            "CITRUS_MAC_EXCLUSIVE",
            if request.exclusive || exclusive_held() {
                "1"
            } else {
                ""
            },
        )
        .env(
            "CITRUS_XCODE_LOCK_HELD",
            if legacy.is_some() { "1" } else { "" },
        )
        .process_group(0)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            leave("failed", Some(started), Some(127), None);
            bail!("run {}: {error}", argv[0]);
        }
    };
    let child_pid = i64::from(child.id());
    if let Some(reservation) = &mut reservation
        && let Err(error) = reservation.attach(child.id())
    {
        stop_group(child_pid);
        let _ = child.wait();
        leave("failed", Some(started), Some(127), None);
        return Err(error);
    }
    cpu_before.set(Some(cpu_at_start));
    let mut progress = crate::progress::Progress::new(policy.ttl as f64);
    let mut extended = false;
    let mut last_beat = std::time::Instant::now() - BEAT;
    let mut last_look = std::time::Instant::now();
    let mut last_memory = std::time::Instant::now();
    let mut over = 0;
    let mut disk_watch = crate::sched::DiskWatch::default();
    // For `lane status`: what the command uses now.
    let mut memory_now = None;
    let mut own_pids: Vec<i32> = Vec::new();
    let mut cpu_seen: Option<(std::time::Instant, BTreeMap<i64, f64>)> = None;
    let mut forwarded = 0;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if budgeted {
            monitor.tick(child.id());
        }
        let signal = SIGNAL.load(Ordering::SeqCst);
        if signal != 0 && signal != forwarded {
            // SAFETY: plain signal delivery to our own child's group.
            unsafe { libc::kill(-(child_pid as libc::pid_t), signal) };
            forwarded = signal;
        }
        let elapsed = now() - started;
        let limit =
            |contended| effective_ttl(request.lane, request.priority, policy.ttl, contended) as f64;
        // Only a command past the shorter limit has to know who waits.
        let limit = if limit(true) < limit(false) && elapsed > limit(true) {
            limit(more_urgent_waits(request.priority))
        } else {
            limit(false)
        };
        if limit > 0.0
            && progress.due(elapsed, limit)
            && let Some(cpu) = command_cpu(child_pid)
        {
            progress.add(elapsed, cpu);
        }
        let verdict = progress.verdict(elapsed, limit);
        if verdict == Verdict::Extended && !extended {
            extended = true;
            eprintln!(
                "citrus lane {}: {label} is past the lane's {:.0} min and still works; it goes on while it works, {:.0} min at most",
                request.lane,
                limit / 60.0,
                limit * crate::progress::HARD_FACTOR / 60.0
            );
        }
        if matches!(verdict, Verdict::Idle | Verdict::TooLong) {
            eprintln!(
                "citrus lane {}: {label} held the lane longer than its {limit:.0} s{}; stopped",
                request.lane,
                if verdict == Verdict::Idle {
                    " and no longer works"
                } else {
                    ", the longest a working command may take"
                }
            );
            stop_group(child_pid);
            let _ = child.wait();
            leave("ttl", Some(started), Some(124), Some(monitor.peak));
            return Ok(124);
        }
        if last_memory.elapsed() >= MEMORY_LOOK {
            last_memory = std::time::Instant::now();
            // Two looks in a row: a short peak of a linker is not a runaway.
            let (used, pids, found) = over_memory(child_pid, command_class, request.priority);
            if used > 0 {
                memory_now = Some(used);
                memory_mib.set(memory_mib.get().max(Some(used)));
            }
            over = if found.is_some() { over + 1 } else { 0 };
            let stop = if let Some(why) = found
                && over >= 2
            {
                Some((
                    "memory",
                    format!(
                        "{why} in {} processes; stopped to keep the Mac alive. \
                         Run fewer workers or a smaller model",
                        pids.len()
                    ),
                ))
            } else if disk.any() {
                disk_watch.look(&disk, disk_free(&here)).map(|why| {
                    let of = disk_of
                        .as_ref()
                        .map_or_else(String::new, |id| format!(" (booking {id})"));
                    let why = format!("{why}{of}; stopped before the disk fills up");
                    ("disk", why)
                })
            } else {
                None
            };
            if let Some((outcome, why)) = stop {
                eprintln!("citrus lane {}: {label} {why}", request.lane);
                stop_group(child_pid);
                // Workers that ignored SIGTERM or moved to a group of their own.
                for pid in pids {
                    // SAFETY: plain signal delivery to processes the command started.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                let _ = child.wait();
                leave(outcome, Some(started), Some(137), Some(monitor.peak));
                return Ok(137);
            }
            own_pids = pids;
        }
        if last_beat.elapsed() >= BEAT {
            last_beat = std::time::Instant::now();
            let cpu: BTreeMap<i64, f64> = own_pids
                .iter()
                .map(|pid| i64::from(*pid))
                .filter_map(|pid| Some((pid, crate::progress::process_cpu(pid)?.own)))
                .collect();
            let cores = cpu_seen
                .as_ref()
                .map(|(at, before)| cores_between(before, &cpu, at.elapsed().as_secs_f64()));
            cpu_seen = (!cpu.is_empty()).then(|| (std::time::Instant::now(), cpu));
            if let Ok(mut queue) = Queue::open(request.lane) {
                let at = now();
                // An older checkout may have put its own shorter limit into the
                // shared policy meanwhile: others judge by that one.
                let judged = shorter_limit(policy.ttl, crate::lanes::policy(request.lane).ttl);
                let shown = shown_start(started, at, judged);
                // The whole entry, not only its beat: an older Citrus build of
                // another checkout drops the fields it does not know whenever
                // it looks at the lane (22.12: `perf` went that way, and the
                // agent took four checks beside a measurement).
                let entry = Entry {
                    id: id.clone(),
                    priority: request.priority,
                    label: label.clone(),
                    host: host(),
                    pid: i64::from(std::process::id()),
                    child: child_pid,
                    cwd: cwd.clone(),
                    enqueued,
                    started: Some(shown),
                    began: (shown > started).then_some(started),
                    beat: at,
                    note: if extended {
                        "past its limit, still working".into()
                    } else {
                        String::new()
                    },
                    check: check.clone(),
                    class: class.into(),
                    perf: request.perf,
                    release_local,
                    release: release.clone(),
                    short,
                    short_place: in_short_place.get(),
                    memory_mib: memory_now,
                    cores,
                };
                match queue.find(&id) {
                    Some(known) => *known = entry,
                    // Pruned while this process was stopped: take the place back.
                    None => queue.entries.push(entry),
                }
                let _ = queue.save();
            }
        }
        // An old script inside the lane waits for the legacy lock: it is ours.
        if let (Some(path), Some(_)) = (&policy.legacy_lock, &legacy)
            && last_look.elapsed() >= Duration::from_secs(1)
        {
            last_look = std::time::Instant::now();
            if descendant_takes(&processes_soon(), child_pid, path) {
                legacy = None;
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    drop(legacy);
    // What the command left running in its group ends with the lease.
    // SAFETY: the group is the command's own.
    unsafe { libc::kill(-(child_pid as libc::pid_t), libc::SIGTERM) };
    let code = status.code().unwrap_or_else(|| {
        use std::os::unix::process::ExitStatusExt;
        128 + status.signal().unwrap_or(0)
    });
    let code = match &guard {
        Some(guard) => match guard.verify(false) {
            Ok(()) => {
                guard.record();
                code
            }
            Err(why) => {
                eprintln!("citrus lane {}: {why}", request.lane);
                crate::exec::SWAPPED
            }
        },
        None => code,
    };
    if !request.quiet
        && let Some(line) = monitor.report(&label)
    {
        eprintln!("{line}");
    }
    leave(
        if code == 0 { "passed" } else { "failed" },
        Some(started),
        Some(code),
        budgeted.then_some(monitor.peak),
    );
    Ok(code)
}

// ---------------------------------------------------------------- report

#[derive(Debug, Clone, serde::Serialize)]
pub struct LaneState {
    pub lane: String,
    pub capacity: usize,
    pub about: String,
    pub running: Vec<Entry>,
    pub waiting: Vec<Entry>,
}

pub fn states() -> Vec<LaneState> {
    let policies = policies();
    lanes()
        .into_iter()
        .filter_map(|lane| {
            let entries = entries(&lane).ok()?;
            let policy = policies.get(&lane).cloned().unwrap_or_default();
            Some(LaneState {
                capacity: policy.capacity.max(1),
                about: policy.about,
                running: entries
                    .iter()
                    .filter(|entry| entry.started.is_some())
                    .cloned()
                    .collect(),
                waiting: waiting_order(&lane, &entries, now())
                    .into_iter()
                    .cloned()
                    .collect(),
                lane,
            })
        })
        .collect()
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Times {
    pub lane: String,
    pub priority: String,
    pub count: usize,
    pub lost: usize,
    pub wait_avg: f64,
    pub wait_max: f64,
    pub run_avg: f64,
    pub run_max: f64,
}

/// Wait and run time by lane and priority since `since`.
pub fn times(since: f64) -> Vec<Times> {
    let mut groups: BTreeMap<(String, i32), Vec<Finished>> = BTreeMap::new();
    for finished in history(since) {
        groups
            .entry((finished.lane.clone(), -finished.priority))
            .or_default()
            .push(finished);
    }
    groups
        .into_iter()
        .map(|((lane, priority), items)| {
            let ran: Vec<&Finished> = items
                .iter()
                .filter(|item| matches!(item.outcome.as_str(), "passed" | "failed"))
                .collect();
            let count = items.len().max(1) as f64;
            Times {
                lane,
                priority: priority_name(-priority).to_owned(),
                count: items.len(),
                lost: items.iter().filter(|item| item.outcome == "lost").count(),
                wait_avg: items.iter().map(|item| item.wait).sum::<f64>() / count,
                wait_max: items.iter().map(|item| item.wait).fold(0.0, f64::max),
                run_avg: ran.iter().map(|item| item.run).sum::<f64>() / ran.len().max(1) as f64,
                run_max: ran.iter().map(|item| item.run).fold(0.0, f64::max),
            }
        })
        .collect()
}

/// Says what a waiter without a reason of its own waits for. Only for showing:
/// the queue file keeps the note empty, the lanes read that as "ready to go".
pub fn explain(states: &mut [LaneState]) {
    for state in states {
        let holders: Vec<&str> = state
            .running
            .iter()
            .filter(|entry| !entry.short_place)
            .map(|entry| entry.label.as_str())
            .collect();
        let full = (holders.len() >= state.capacity).then(|| {
            format!(
                "{} of {} places taken: {}",
                holders.len(),
                state.capacity,
                holders.join(", ")
            )
        });
        for (ahead, entry) in state.waiting.iter_mut().enumerate() {
            if !entry.note.is_empty() {
                continue;
            }
            if let Some(full) = &full {
                entry.note = full.clone();
            } else if ahead > 0 {
                entry.note = format!("{ahead} ahead in the queue");
            }
        }
    }
}

/// ` · 3.2 GiB, 4.1 cores`, as far as known.
fn uses(entry: &Entry) -> String {
    let memory = entry
        .memory_mib
        .map(|mib| format!("{:.1} GiB", mib as f64 / 1024.0));
    let cores = entry.cores.map(|cores| format!("{cores:.1} cores"));
    let known: Vec<String> = memory.into_iter().chain(cores).collect();
    if known.is_empty() {
        String::new()
    } else {
        format!(" · {}", known.join(", "))
    }
}

pub fn describe_entry(entry: &Entry) -> String {
    let at = now();
    let age = |seconds: f64| crate::report::age(seconds.max(0.0) as i64);
    let place = Path::new(&entry.cwd)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match entry.started {
        Some(started) => format!(
            "{} · {} · {} · running {}{}{}{}",
            entry.label,
            priority_name(entry.priority),
            place,
            age(at - entry.began.unwrap_or(started)),
            uses(entry),
            if entry.note.is_empty() { "" } else { " · " },
            entry.note
        ),
        None => format!(
            "{} · {} · {} · waiting {}{}{}",
            entry.label,
            priority_name(entry.priority),
            place,
            age(at - entry.enqueued),
            if entry.note.is_empty() { "" } else { " · " },
            entry.note
        ),
    }
}

// ---------------------------------------------------------------- guard

/// The Mac's heavy tools: what a direct call in an agent's shell must not
/// start outside `mac-xcode`.
const LIGHT_XCODEBUILD: &[&str] = &[
    "-version",
    "-list",
    "-showsdks",
    "-showBuildSettings",
    "-showdestinations",
    "-help",
    "-usage",
    "-find",
    "-checkFirstLaunchStatus",
    "-runFirstLaunch",
];
// xc-build.sh takes the lane itself.
const HEAVY_SCRIPTS: &[&str] = &[
    "ship.sh",
    "perf-sim.sh",
    "perf-device.sh",
    "test-smoke.sh",
    "test-fast.sh",
    "build-core.sh",
    "run-device.sh",
    "testflight.sh",
];

/// Whether `citrus lane install` put a shim for `name` in ~/.local/bin.
fn shimmed(name: &str) -> bool {
    std::fs::read_to_string(home().join(".local/bin").join(name))
        .is_ok_and(|text| text.contains("Citrus lane shim"))
}

/// What in a shell command line needs the Mac's Xcode lane, if anything.
/// Only words in command position count (after `;`, `|`, `&&`, wrappers such
/// as `timeout`, `env`, `lockf`, `bash`), so `grep xcodebuild` is not a build.
/// A bare `xcodebuild` or `xcrun` passes when its shim takes the lane itself.
pub fn heavy(command: &str) -> Option<String> {
    heavy_with(command, &shimmed)
}

/// The command line without here-document bodies: they are a program's
/// input (a Python script, a file), not commands of this shell.
pub(crate) fn without_heredocs(command: &str) -> String {
    without_heredocs_if(command, &|_| true)
}

/// The command line without the here-documents that become a text or data
/// file (`cat > notes.md <<'E'`): prose that names a command starts nothing.
/// Scripts stay, whoever reads them next runs them.
pub(crate) fn without_written_text(command: &str) -> String {
    without_heredocs_if(command, &|line| {
        line.split('>').skip(1).any(|target| {
            let target = target.split_whitespace().next().unwrap_or("");
            let name = target.trim_matches(['"', '\'']);
            [".md", ".txt", ".json", ".jsonl", ".xml", ".csv", ".tsv"]
                .iter()
                .any(|end| name.ends_with(end))
        })
    })
}

/// Without the here-documents whose opening line `skip` accepts.
fn without_heredocs_if(command: &str, skip: &dyn Fn(&str) -> bool) -> String {
    let mut out = String::new();
    let mut terminator: Option<String> = None;
    for line in command.lines() {
        if let Some(end) = &terminator {
            if line.trim() == end {
                terminator = None;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
        if let Some(at) = line.find("<<").filter(|_| skip(line)) {
            let rest = line[at + 2..].trim_start_matches('-').trim_start();
            let word: String = rest
                .trim_start_matches(['\'', '"'])
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !word.is_empty() {
                terminator = Some(word);
            }
        }
    }
    out
}

/// Quoted text is data (an `echo`, a commit message, JSON), except the
/// script of `sh -c '…'` / `bash -c "…"`, which is a command line itself.
fn unquote(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        if c != '\'' && c != '"' {
            out.push(c);
            continue;
        }
        let mut inner = String::new();
        let mut escaped = false;
        for next in chars.by_ref() {
            if c == '"' && next == '\\' && !escaped {
                escaped = true;
                continue;
            }
            if next == c && !escaped {
                break;
            }
            escaped = false;
            inner.push(next);
        }
        let before = out.trim_end();
        if before.ends_with(" -c") || before.ends_with("\t-c") || before == "-c" {
            out.push_str(" ;");
            out.push_str(&unquote(&inner));
            out.push_str(" ;");
        } else {
            out.push_str("QUOTED");
        }
    }
    out
}

fn heavy_with(command: &str, shimmed: &dyn Fn(&str) -> bool) -> Option<String> {
    calls(command).iter().find_map(|call| {
        let base = call.base();
        let next = call.arg(1);
        if base == "xcodebuild"
            && !next.is_empty()
            && !LIGHT_XCODEBUILD.contains(&next)
            && !(call.through_shim && shimmed("xcodebuild"))
        {
            return Some("xcodebuild".into());
        }
        if base == "xcrun" {
            let heavy = next == "xcodebuild" || (next == "simctl" && call.arg(2) == "boot");
            if heavy && !(call.through_shim && shimmed("xcrun")) {
                return Some(format!("xcrun {next}"));
            }
        }
        if base == "simctl" && next == "boot" {
            return Some("simctl boot".into());
        }
        HEAVY_SCRIPTS.contains(&base).then(|| base.to_owned())
    })
}

/// A build that no shim sends to the lane `heavy`: Gradle and Ninja have none
/// (`./gradlew` is called by its path), and `cargo`, `rustc` or `swift` called
/// by a full path or with another PATH goes around theirs.
fn build_outside(command: &str) -> Option<String> {
    calls(command).iter().find_map(|call| {
        let base = call.base();
        let rest: Vec<&str> = call.words.iter().skip(1).map(String::as_str).collect();
        let gradle = matches!(base, "gradlew" | "gradle");
        let verb = if gradle {
            gradle_work(&rest)
        } else {
            rest.iter()
                .find(|word| !word.starts_with(['-', '+']))
                .copied()
        }
        .unwrap_or("");
        let heavy = match base {
            "gradlew" | "gradle" => !verb.is_empty(),
            "ninja" => {
                let asks = |word: &&str| matches!(*word, "--version" | "-h" | "--help" | "-t");
                !rest.iter().any(asks)
            }
            "cmake" => rest.contains(&"--build"),
            _ if call.through_shim => false,
            "cargo" => matches!(
                verb,
                "build"
                    | "b"
                    | "check"
                    | "c"
                    | "clippy"
                    | "test"
                    | "t"
                    | "nextest"
                    | "run"
                    | "r"
                    | "bench"
                    | "doc"
                    | "rustc"
                    | "install"
            ),
            "rustc" | "swiftc" => !verb.is_empty() && !rest.contains(&"--print"),
            "swift" => matches!(verb, "build" | "test" | "run") || verb.ends_with(".swift"),
            _ => false,
        };
        heavy.then(|| format!("{base} {verb}").trim_end().to_owned())
    })
}

/// The first task of a Gradle call that does work: not a value of an option,
/// not a report about the project.
fn gradle_work<'a>(words: &[&'a str]) -> Option<&'a str> {
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match *word {
            "-p" | "--project-dir" | "-b" | "--build-file" | "-c" | "--settings-file" | "-g"
            | "--gradle-user-home" | "-I" | "--init-script" | "-x" | "--exclude-task"
            | "--console" | "--warning-mode" | "--max-workers" | "--priority" | "--task"
            | "--group" | "--configuration" | "--dependency" => {
                // The rest of `-p $(pwd)/app build` is cut off: taken for a build.
                if let Some(value) = words.next().filter(|value| value.ends_with('$')) {
                    return Some(value);
                }
            }
            // The same of `-Pversion=${V} build`: what follows is not seen.
            word if word.starts_with('-') && word.ends_with('$') => return Some(word),
            "-v" | "--version" | "-h" | "-?" | "--help" | "--stop" | "--status" => return None,
            // A redirection, with its file apart or not.
            word if word.contains(['<', '>']) => {
                if word.ends_with(['<', '>']) {
                    words.next();
                }
            }
            word if word.starts_with('-') => {}
            word => {
                let task = word.rsplit(':').next().unwrap_or(word);
                if !matches!(
                    task,
                    "help"
                        | "tasks"
                        | "projects"
                        | "properties"
                        | "dependencies"
                        | "dependencyInsight"
                        | "buildEnvironment"
                        | "javaToolchains"
                ) {
                    return Some(word);
                }
            }
        }
    }
    None
}

/// A command in command position of a shell line.
pub(crate) struct Call {
    /// The command and its arguments, without assignments and wrappers.
    pub(crate) words: Vec<String>,
    /// Under `bash -n`: read, not run.
    pub(crate) syntax_only: bool,
    /// Found through PATH as the session has it, so a shim sees it.
    through_shim: bool,
}

impl Call {
    pub(crate) fn base(&self) -> &str {
        let word = self.arg(0);
        word.rsplit('/').next().unwrap_or(word)
    }

    pub(crate) fn arg(&self, index: usize) -> &str {
        self.words.get(index).map_or("", String::as_str)
    }
}

/// The commands of a shell line; none when it already goes through Citrus.
pub(crate) fn calls(command: &str) -> Vec<Call> {
    if [
        "citrus lane run",
        "citrus-lane",
        "citrus device",
        "citrus batch",
    ]
    .iter()
    .any(|own| command.contains(own))
    {
        return Vec::new();
    }
    let mut found = Vec::new();
    let command = unquote(&without_heredocs(command));
    let segments = command.split([';', '|', '&', '(', ')', '`', '\n', '{', '}']);
    for segment in segments {
        let words: Vec<String> = segment
            .split_whitespace()
            .map(|word| word.trim_matches(|c| c == '"' || c == '\'').to_owned())
            .filter(|word| !word.is_empty())
            .collect();
        let mut index = 0;
        let mut path_changed = false;
        let mut syntax_only = false;
        // Assignments and wrappers before the command.
        while let Some(word) = words.get(index) {
            let base = word.rsplit('/').next().unwrap_or(word);
            if word.contains('=') && !word.starts_with('-') && !word.starts_with('/') {
                path_changed |= word.starts_with("PATH=");
                index += 1;
                continue;
            }
            match base {
                // `command -v ninja` asks where it is.
                "command"
                    if words
                        .get(index + 1)
                        .is_some_and(|word| matches!(word.as_str(), "-v" | "-V")) =>
                {
                    index = words.len();
                }
                "env" | "exec" | "time" | "nice" | "nohup" | "caffeinate" | "command" | "sudo" => {
                    index += 1;
                    while words.get(index).is_some_and(|word| word.starts_with('-')) {
                        index += 1;
                        if base == "nice" {
                            index += 1;
                        }
                    }
                }
                "timeout" | "gtimeout" => {
                    index += 1;
                    while words.get(index).is_some_and(|word| word.starts_with('-')) {
                        index += 1;
                    }
                    index += 1; // the duration
                }
                "lockf" => {
                    index += 1;
                    while let Some(word) = words.get(index).filter(|word| word.starts_with('-')) {
                        index += if word == "-t" { 2 } else { 1 };
                    }
                    index += 1; // the lock file
                }
                "bash" | "sh" | "zsh" => {
                    index += 1;
                    while let Some(word) = words.get(index).filter(|word| word.starts_with('-')) {
                        syntax_only |= word == "-n";
                        index += 1;
                    }
                }
                _ => break,
            }
        }
        let Some(word) = words.get(index) else {
            continue;
        };
        found.push(Call {
            syntax_only,
            through_shim: !word.contains('/') && !path_changed,
            words: words[index..].to_vec(),
        });
    }
    found
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// A Claude Code `PreToolUse` hook on Bash: a heavy Mac command outside the
/// lane is refused with the command that runs it in the lane.
pub fn hook(input: &str) -> (i32, String) {
    let value: serde_json::Value = serde_json::from_str(input).unwrap_or_default();
    if value["tool_name"].as_str().unwrap_or("Bash") != "Bash" {
        return (0, String::new());
    }
    let command = value["tool_input"]["command"].as_str().unwrap_or_default();
    if let Some(what) = crate::devices::unmanaged(command) {
        record_violation(&what, command);
        return deny(&crate::devices::refusal(&what));
    }
    if crate::own_output::unbounded(command) {
        return deny(crate::own_output::REFUSAL);
    }
    let cwd = PathBuf::from(value["cwd"].as_str().unwrap_or("/"));
    let window = crate::browser::unmanaged(command, &cwd);
    if let Some(what) = window {
        record_violation(what, command);
    }
    let window = window.filter(|_| crate::browser::enforced());
    let (what, reason) = if let Some(what) = window {
        (what.to_owned(), crate::browser::refusal(what))
    } else if let Some(what) = heavy(command) {
        let reason = format!(
            "{what} on the Mac runs only in the Citrus lane mac-xcode (one at a time, queue and release builds first). Run instead:\n  citrus-lane mac-xcode -- {}\n(owner build: citrus-lane mac-xcode --priority owner-build -- …; queue: citrus-lane status)",
            shell_quote(command)
        );
        (what, reason)
    } else if let Some(what) = build_outside(command) {
        let reason = format!(
            "{what} is a build: it runs only in the Citrus lane heavy, which counts its memory and cores. Run instead:\n  citrus lane run heavy -- sh -c {}\n(who runs and waits: citrus lane status)",
            shell_quote(command)
        );
        (what, reason)
    } else {
        return (0, String::new());
    };
    if window.is_none() {
        record_violation(&what, command);
    }
    deny(&reason)
}

/// The hook's answer that keeps the command from running and tells the agent why.
fn deny(reason: &str) -> (i32, String) {
    let output = serde_json::json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    });
    (0, output.to_string())
}

fn record_violation(what: &str, command: &str) {
    let line = serde_json::json!({
        "at": now(),
        "what": what,
        "command": command.chars().take(200).collect::<String>(),
        "cwd": std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_default(),
    });
    let _ = std::fs::create_dir_all(root());
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root().join("violations.jsonl"))
    {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

pub fn violations(since: f64) -> Vec<serde_json::Value> {
    std::fs::read_to_string(root().join("violations.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|value| value["at"].as_f64().unwrap_or(0.0) >= since)
        .collect()
}

const IOS_BUILD_LOCK: &str = "/tmp/telenok-xc-build.lock";

fn bazel_client(tool: &str) -> bool {
    matches!(tool, "bazel" | "bazelisk") || tool.starts_with("bazel-")
}

fn tool_name(command: &str) -> &str {
    command
        .split_whitespace()
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("")
}

#[cfg(target_os = "macos")]
fn legacy_ios_holders() -> Vec<i64> {
    let Ok(file) = File::open(IOS_BUILD_LOCK) else {
        return Vec::new();
    };
    // SAFETY: this only tries the existing lock, and the descriptor is closed
    // immediately. A queue waiter holding the pool-turn lock is not enough.
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EWOULDBLOCK);
    drop(file);
    if locked {
        holders(IOS_BUILD_LOCK).unwrap_or_default()
    } else {
        Vec::new()
    }
}

#[cfg(not(target_os = "macos"))]
fn legacy_ios_holders() -> Vec<i64> {
    Vec::new()
}

fn bazel_server_flag<'a>(command: &'a str, flag: &str) -> Option<&'a str> {
    let (_, args) = command.split_once(flag)?;
    args.split(" --").next()
}

/// Bazel records its local gRPC endpoint in this server's output base. Verify
/// the PID too, since an old output base can retain files from a previous server.
fn bazel_server_endpoint(pid: i64, command: &str) -> Option<String> {
    let base = bazel_server_flag(command, " --output_base=")?;
    let server = Path::new(base).join("server");
    let recorded = std::fs::read_to_string(server.join("server.pid.txt")).ok()?;
    if recorded.trim().parse::<i64>().ok()? != pid {
        return None;
    }
    let endpoint = std::fs::read_to_string(server.join("command_port")).ok()?;
    Some(endpoint.trim().to_owned())
}

fn bazel_connected_endpoints(lsof: &str) -> std::collections::BTreeSet<&str> {
    lsof.lines()
        .filter_map(|line| line.strip_prefix('n')?.split_once("->"))
        .filter(|(local, remote)| {
            let loopback = |endpoint: &str| {
                endpoint.starts_with("[::1]:") || endpoint.starts_with("127.0.0.1:")
            };
            loopback(local) && loopback(remote)
        })
        .map(|(_, remote)| remote)
        .collect()
}

fn bazel_client_connections(clients: &[i64]) -> Option<String> {
    if clients.is_empty() {
        return Some(String::new());
    }
    let pids = clients
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let program = if cfg!(target_os = "macos") {
        "/usr/sbin/lsof"
    } else {
        "lsof"
    };
    let established = "-sTCP:ESTABLISHED";
    lsof(
        program,
        &["-nP", "-a", "-p", &pids, "-iTCP", established, "-Fn"],
    )
}

/// Process titles can become generic (Node) or survive their clients (Bazel).
/// Require CPU activity for those rather than reporting an idle daemon.
fn heavy_process(command: &str, cpu: f64) -> Option<&'static str> {
    let mut args = command.split_whitespace();
    let tool = args.next()?.rsplit('/').next()?;
    let mut flags = args.clone();
    let subcommand = args.find(|arg| !arg.starts_with(['-', '+'])).unwrap_or("");
    match tool {
        "node" | "next-server" if cpu >= 25.0 => Some("node"),
        "cargo" | "cargo-build" | "cargo-test" | "cargo-clippy"
            if matches!(
                subcommand,
                "build"
                    | "b"
                    | "test"
                    | "t"
                    | "check"
                    | "c"
                    | "run"
                    | "bench"
                    | "clippy"
                    | "rustc"
                    | "doc"
                    | "install"
            ) || tool != "cargo" =>
        {
            Some("cargo")
        }
        "rustc" if cpu >= 10.0 => Some("rustc"),
        "swift"
            if matches!(subcommand, "build" | "test" | "run")
                || (subcommand.ends_with(".swift") && cpu >= 10.0) =>
        {
            Some("swift")
        }
        "swiftc" | "swift-build" | "swift-test" | "swift-run" | "swift-driver"
        | "swift-frontend"
            if !flags.any(|arg| {
                matches!(
                    arg,
                    "--version"
                        | "-version"
                        | "--help"
                        | "-help"
                        | "-print-target-info"
                        | "--print-target-info"
                        | "--show-bin-path"
                )
            }) =>
        {
            Some("swift")
        }
        "xcodebuild" if !flags.any(|arg| LIGHT_XCODEBUILD.contains(&arg)) => Some("xcodebuild"),
        name if bazel_client(name)
            && (matches!(subcommand, "build" | "test" | "run" | "coverage") || cpu >= 25.0) =>
        {
            Some("bazel")
        }
        name if name.starts_with("bazel(") && cpu >= 25.0 => Some("bazel"),
        // The client lives as long as its build; the daemon outlives it.
        "java"
            if [
                "org.gradle.wrapper.GradleWrapperMain",
                "org.gradle.launcher.GradleMain",
                "gradle-wrapper.jar",
            ]
            .iter()
            .any(|main| command.contains(main)) =>
        {
            Some("gradle")
        }
        "ninja" => Some("ninja"),
        _ => None,
    }
}

#[derive(Debug, serde::Serialize)]
pub struct OutsideProcess {
    pub pid: i64,
    pub tool: &'static str,
    pub cwd: Option<String>,
    /// The PID that supplied the cwd, which can be a surviving ancestor.
    pub cwd_pid: Option<i64>,
    /// For a Bazel worker, the checkout behind the server's execroot.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Who started it, when nobody went around the lanes: Citrus itself (a pool
    /// check, a run), the shared sccache server, whose client is the build, or
    /// a script that holds the old lock of iOS builds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_by: Option<&'static str>,
    /// Another heavy process of this list started it.
    #[serde(skip)]
    pub inner: bool,
}

/// Whether this ancestor explains a heavy process without a lane. `citrus
/// budget` and `citrus do` start whatever they are given; `citrus quiet` runs
/// its command beside the lanes on purpose.
fn starter(command: &str, parent: i64) -> Option<&'static str> {
    let mut words = command.split_whitespace();
    let program = words.next()?.rsplit('/').next()?;
    if program == "sccache" && parent <= 1 {
        return Some("sccache");
    }
    let citrus = program == "citrus"
        || program.strip_prefix("citrus-").is_some_and(|commit| {
            commit.len() >= 7 && commit.bytes().all(|b| b.is_ascii_hexdigit())
        });
    let mut subcommand = words.next()?;
    while subcommand.starts_with('-') {
        if subcommand == "--profile" {
            words.next();
        }
        subcommand = words.next()?;
    }
    (citrus && !matches!(subcommand, "budget" | "do")).then_some("citrus")
}

/// Builds that went around the lanes, for `citrus status`, each once: not the
/// compilers under it. A Node process may be anything, so it is not named there.
pub fn strays() -> Vec<OutsideProcess> {
    outside_heavy()
        .into_iter()
        .filter(|process| process.started_by.is_none() && process.tool != "node" && !process.inner)
        .collect()
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: i64) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: proc_pidinfo gets a buffer of the size and type required by the flavor.
    let read = unsafe {
        libc::proc_pidinfo(
            pid.try_into().ok()?,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    // SAFETY: a full successful read initialized the complete structure.
    let info = unsafe { info.assume_init() };
    let bytes: Vec<u8> = info
        .pvi_cdir
        .vip_path
        .iter()
        .flatten()
        .take_while(|byte| **byte != 0)
        .map(|byte| *byte as u8)
        .collect();
    (!bytes.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
}

#[cfg(target_os = "linux")]
fn process_cwd(pid: i64) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_cwd(_pid: i64) -> Option<PathBuf> {
    None
}

pub fn outside_heavy() -> Vec<OutsideProcess> {
    use std::collections::BTreeSet;
    let Ok(output) = Command::new("/bin/ps")
        .args(["-A", "-o", "pid=,ppid=,pgid=,pcpu=,command="])
        .env("LC_ALL", "C")
        .output()
    else {
        return Vec::new();
    };
    let snapshot = String::from_utf8_lossy(&output.stdout);
    let table: BTreeMap<i64, _> = snapshot
        .lines()
        .filter_map(|line| {
            // ps pads each numeric column. Parse it without splitting argv.
            let mut rest = line.trim_start();
            let mut next = || {
                let (word, tail) = rest.split_once(char::is_whitespace)?;
                rest = tail.trim_start();
                Some(word)
            };
            let pid = next()?.parse().ok()?;
            let parent = next()?.parse::<i64>().ok()?;
            let group = next()?.parse::<i64>().ok()?;
            let cpu = next()?.parse().ok()?;
            Some((pid, (parent, group, heavy_process(rest, cpu), rest)))
        })
        .collect();
    let here = host();
    let active: Vec<Entry> = lanes()
        .iter()
        .filter_map(|lane| entries(lane).ok())
        .flatten()
        .filter(|entry| entry.host == here && entry.started.is_some())
        .collect();
    let holders: BTreeSet<_> = active.iter().map(|entry| entry.pid).collect();
    let groups: BTreeSet<_> = active
        .iter()
        .map(|entry| entry.child)
        .filter(|pid| *pid > 1)
        .collect();
    let ancestry = |pid| {
        let mut current = pid;
        let mut path = Vec::new();
        while let Some(&(parent, _, _, _)) = table.get(&current) {
            path.push(current);
            if parent <= 1 || parent == current || path.len() == 64 {
                break;
            }
            current = parent;
        }
        path
    };
    let in_lane = |path: &[i64]| {
        path.iter()
            .any(|pid| holders.contains(pid) || groups.contains(&table[pid].1))
    };
    let servers: Vec<_> = table
        .iter()
        .filter(|(_, (_, _, _, cmd))| tool_name(cmd).starts_with("bazel("))
        .collect();
    let mut covered_servers = BTreeSet::new();
    if !servers.is_empty() {
        let lock_holders = legacy_ios_holders();
        let clients: Vec<_> = table
            .iter()
            .filter(|(_, (_, _, _, cmd))| bazel_client(tool_name(cmd)))
            .filter(|(pid, _)| {
                let path = ancestry(**pid);
                in_lane(&path) || path.iter().any(|pid| lock_holders.contains(pid))
            })
            .map(|(pid, _)| *pid)
            .collect();
        let sockets = bazel_client_connections(&clients).unwrap_or_default();
        let connected = bazel_connected_endpoints(&sockets);
        for (&pid, (_, _, _, command)) in servers {
            if bazel_server_endpoint(pid, command)
                .is_some_and(|endpoint| connected.contains(endpoint.as_str()))
            {
                covered_servers.insert(pid);
            }
        }
    }

    let mut found = Vec::new();
    let mut old_lock: Option<Vec<i64>> = None;
    for (&pid, &(_, _, tool, _)) in &table {
        let Some(tool) = tool else { continue };
        let ancestry = ancestry(pid);
        if in_lane(&ancestry) || ancestry.iter().any(|pid| covered_servers.contains(pid)) {
            continue;
        }
        let workspace = ancestry.iter().find_map(|pid| {
            let command = table[pid].3;
            tool_name(command)
                .starts_with("bazel(")
                .then(|| bazel_server_flag(command, " --workspace_directory="))
                .flatten()
                .map(str::to_owned)
        });
        let mut started_by = ancestry.iter().find_map(|pid| {
            let (parent, _, _, command) = table[pid];
            starter(command, parent)
        });
        if started_by.is_none() && matches!(tool, "xcodebuild" | "bazel") {
            let holders = old_lock.get_or_insert_with(legacy_ios_holders);
            if ancestry.iter().any(|pid| holders.contains(pid)) {
                started_by = Some("lockf");
            }
        }
        let inner = ancestry
            .iter()
            .skip(1)
            .any(|pid| table[pid].2.is_some_and(|tool| tool != "node"));
        let location = ancestry.into_iter().find_map(|candidate| {
            process_cwd(candidate).map(|cwd| (cwd.to_string_lossy().into_owned(), candidate))
        });
        let (cwd, cwd_pid) = location.unzip();
        found.push(OutsideProcess {
            pid,
            tool,
            cwd,
            cwd_pid,
            workspace,
            started_by,
            inner,
        });
    }
    found
}

// ---------------------------------------------------------------- install

const SHIM_XCODEBUILD: &str = r#"#!/bin/sh
# Citrus lane shim (citrus lane install): Xcode builds and tests on this Mac
# take turns in the lane mac-xcode. Light queries run directly.
case "$1" in
  ""|-version|-list|-showsdks|-showBuildSettings|-showdestinations|-help|-usage|-find|-checkFirstLaunchStatus|-runFirstLaunch)
    exec /usr/bin/xcodebuild "$@" ;;
esac
case ",$CITRUS_LANE," in *,mac-xcode,*) exec /usr/bin/xcodebuild "$@" ;; esac
CITRUS_NO_PIN=1 exec "$HOME/.local/lib/citrus/lane/citrus" lane run mac-xcode --label "xcodebuild $*" -- /usr/bin/xcodebuild "$@"
"#;

const SHIM_XCRUN: &str = r#"#!/bin/sh
# Citrus lane shim (citrus lane install): `xcrun xcodebuild` and `xcrun simctl
# boot` use mutually exclusive build and simulator lanes.
if [ "$1" = simctl ] && [ -z "$CITRUS_DEVICE_ADMIN" ]; then
  case "$2" in
    create|clone|delete)
      echo "xcrun simctl $2: simulators belong to the Citrus device pool; use \`citrus device run|hold --kind iphone|iphone-max|ipad\` (citrus device list)" >&2
      exit 64 ;;
    boot|erase)
      case ",$CITRUS_DEVICE_IDS," in *",$3,"*) ;; *)
        echo "xcrun simctl $2 $3: boot only leased devices: \`citrus device run --kind iphone -- '<command using \$CITRUS_DEVICE_UDID>'\` (citrus device list)" >&2
        exit 64 ;;
      esac ;;
  esac
fi
case ",$CITRUS_LANE," in *,mac-xcode,*) exec /usr/bin/xcrun "$@" ;; esac
if [ "$1" = simctl ]; then
  case ",$CITRUS_LANE," in *,mac-sim,*) exec /usr/bin/xcrun "$@" ;; esac
  # A device leased by `citrus device hold` is driven directly: its lease holds the lane.
  case "$2" in install|uninstall|launch|terminate|io|spawn|openurl|addmedia|privacy|status_bar|ui|push|location|keychain|get_app_container|listapps|pbcopy|pbpaste|sendpostnotification)
    # The device may follow options: `simctl launch --console-pty <udid> <app>`.
    for arg do
      case "$arg" in booted|????????-????-????-????-????????????)
        if CITRUS_NO_PIN=1 "$HOME/.local/lib/citrus/lane/citrus" device leased "$arg" >/dev/null 2>&1; then exec /usr/bin/xcrun "$@"; fi
        break ;;
      esac
    done ;;
  esac
  case "$2" in
    boot|install|launch|io|spawn)
      CITRUS_NO_PIN=1 exec "$HOME/.local/lib/citrus/lane/citrus" lane run mac-sim --label "xcrun $*" -- /usr/bin/xcrun "$@" ;;
  esac
fi
if [ "$1" = xcodebuild ]; then
  CITRUS_NO_PIN=1 exec "$HOME/.local/lib/citrus/lane/citrus" lane run mac-xcode --label "xcrun $*" -- /usr/bin/xcrun "$@"
fi
exec /usr/bin/xcrun "$@"
"#;

const CITRUS_LANE: &str = r#"#!/bin/sh
# citrus-lane <lane> [--priority release|merge-queue|owner-build|integrate|agent-check] -- <command>
# citrus-lane status
if [ "$1" = status ]; then shift; CITRUS_NO_PIN=1 exec "$HOME/.local/lib/citrus/lane/citrus" lane status "$@"; fi
CITRUS_NO_PIN=1 exec "$HOME/.local/lib/citrus/lane/citrus" lane run "$@"
"#;

fn install_binary() -> Result<PathBuf> {
    let own = std::env::current_exe()?;
    let dir = home().join(".local/lib/citrus/lane");
    std::fs::create_dir_all(&dir)?;
    let target = dir.join("citrus");
    let temporary = dir.join(format!("citrus.{}", std::process::id()));
    std::fs::copy(&own, &temporary)?;
    std::fs::rename(&temporary, &target)?;
    Ok(target)
}

pub fn install_agent_shims() -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let target = install_binary()?;
    let dir = target.parent().expect("installed binary has a parent");
    let bin = dir.join("agent-bin");
    std::fs::create_dir_all(&bin)?;
    for name in [
        "citrus",
        "cargo",
        "rustc",
        "rustup",
        "pnpm",
        "npm",
        "npx",
        "node",
        "xcodebuild",
        "xcrun",
        "bazel",
        "bazelisk",
        "swift",
        "swiftc",
        "swift-frontend",
        "docker",
        "playwright",
        "next",
        "osascript",
    ] {
        let temporary = bin.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&temporary, include_str!("../scripts/agent-shim.sh"))?;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&temporary, bin.join(name))?;
    }
    let activation = dir.join("agent-path.zsh");
    let temporary = activation.with_extension(format!("zsh.{}", std::process::id()));
    std::fs::write(&temporary, include_str!("../scripts/agent-path.zsh"))?;
    std::fs::rename(&temporary, &activation)?;
    Ok(activation)
}

/// Put this build where the shims call it and write the shims into `bin`.
pub fn install(bin: &Path) -> Result<Vec<String>> {
    let target = install_binary()?;
    std::fs::create_dir_all(bin)?;
    let mut written = vec![target.to_string_lossy().into_owned()];
    for (name, text) in [
        ("xcodebuild", SHIM_XCODEBUILD),
        ("xcrun", SHIM_XCRUN),
        ("citrus-lane", CITRUS_LANE),
    ] {
        use std::os::unix::fs::PermissionsExt;
        let path = bin.join(name);
        let temporary = bin.join(format!(".{name}.{}", std::process::id()));
        std::fs::write(&temporary, text)?;
        std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&temporary, &path)?;
        written.push(path.to_string_lossy().into_owned());
    }
    Ok(written)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    #[test]
    fn a_waiting_command_repeats_why_it_waits() {
        let mut note = WaitNote::default();
        assert!(!note.said());
        assert!(note.due(100.0));
        assert!(note.said());
        assert!(!note.due(129.0));
        assert!(note.due(130.0));
        assert!(!note.due(131.0));
        assert_eq!(waited_text(0.4), "");
        assert_eq!(waited_text(31.0), " 31 s");
        assert_eq!(waited_text(3700.0), " 62 min");
        assert_eq!(
            wait_reason(
                Some("Mac build or simulator active"),
                &[],
                Some("ios-check in mac-xcode")
            ),
            "Mac build or simulator active; the Mac is held by ios-check in mac-xcode"
        );
        assert_eq!(wait_reason(None, &["a".into(), "b".into()], None), "a; b");
        assert!(never_started("mac-sim", "xcrun simctl", 600.0).contains("10 min in the queue"));
        assert!(never_started("mac-sim", "xcrun simctl", 5.0).contains("after 5 s in the queue"));
    }

    /// Tests that take the Mac lease share one lanes directory: one at a time.
    static MAC_LEASE_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A child forked by another test holds a copy of a just-dropped lock
    /// until it execs: give the lease a moment to come free.
    fn lease_soon(claim: impl Fn() -> Option<File>) -> Option<File> {
        for _ in 0..50 {
            if let Some(lease) = claim() {
                return Some(lease);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[test]
    fn mac_exclusion_lasts_until_the_owner_leaves() {
        let _one = MAC_LEASE_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        isolate();
        let lease = lease_soon(mac_lease).unwrap();
        assert!(mac_lease().is_none());
        drop(lease);
        assert!(lease_soon(mac_lease).is_some());
    }

    #[test]
    fn exclusive_mac_lane_and_pool_claims_cannot_overlap() {
        let _one = MAC_LEASE_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        isolate();
        let claim = lease_soon(mac_pool_claim).unwrap();
        assert!(mac_claim_lock(libc::LOCK_EX).is_none());
        drop(claim);
        let release = lease_soon(|| mac_claim_lock(libc::LOCK_EX)).unwrap();
        assert!(mac_pool_claim().is_none());
        drop(release);
        assert!(lease_soon(mac_pool_claim).is_some());
    }

    #[test]
    fn only_xcode_work_in_heavy_takes_the_xcode_lock() {
        use crate::admission::class;
        assert!(!xcode_lock_class(class(
            "heavy",
            "telenok/build-mac.sh android"
        )));
        assert!(!xcode_lock_class(class("heavy", "cargo test -p x")));
        assert!(!xcode_lock_class(class("heavy", "docker buildx build .")));
        assert!(!xcode_lock_class(class("heavy", "./gradlew assembleDebug")));
        assert!(xcode_lock_class(class(
            "heavy",
            "xcodebuild -scheme Telenok build"
        )));
        assert!(xcode_lock_class(class(
            "heavy",
            "bazel build //Telegram:Telegram"
        )));
        assert!(xcode_lock_class(class("heavy", "xcrun simctl boot X")));
        assert!(xcode_lock_class(class("mac-xcode", "anything")));
        assert!(!xcode_lock_class(class(
            "heavy",
            "telenok/emulator-session.sh telenok36 12"
        )));
        assert!(xcode_lock_class(class(
            "heavy",
            "xcrun simctl install booted App.app"
        )));
    }

    #[test]
    fn a_turn_holder_keeps_the_pool_off_the_mac_lease() {
        let _one = MAC_LEASE_TESTS.lock().unwrap_or_else(|p| p.into_inner());
        let _dir = isolate();
        let turn = take_lease_turn().expect("turn");
        // The pool agent's way in (shared turn, then the lease) is closed.
        assert!(mac_lease().is_none());
        // The turn holder takes the lease.
        let lease = mac_lease_in_turn().expect("lease");
        drop(turn);
        // The lease is held: nobody else takes it.
        assert!(mac_lease().is_none());
        drop(lease);
        assert!(lease_soon(mac_lease).is_some());
    }

    #[test]
    fn an_unreadable_lane_is_a_measurement() {
        let mut perf = entry("calls", 0, 1000.0, true);
        perf.perf = true;
        let quiet = || ("mac-sim", Ok(vec![entry("build", 0, 1000.0, true)]));
        assert_eq!(perf_in([quiet()].into_iter(), 1100.0), None);
        let unread = || ("heavy", Err(anyhow::anyhow!("too many open files")));
        assert!(
            perf_in([unread(), quiet()].into_iter(), 1100.0)
                .unwrap()
                .contains("taken as busy")
        );
        // A lane that fails does not hide the measurement of the next one.
        let seen = perf_in(
            [unread(), ("mac-sim", Ok(vec![perf.clone()]))].into_iter(),
            1100.0,
        );
        assert!(seen.unwrap().starts_with("calls (mac-sim"));
        assert_eq!(
            perf_in([("mac-sim", Ok(vec![perf]))].into_iter(), 2900.0),
            None
        );
    }

    #[test]
    fn a_damaged_queue_file_is_an_error_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heavy.json");
        assert!(read_entries(&path).unwrap().is_empty());
        std::fs::write(&path, "[{").unwrap();
        assert!(read_entries(&path).is_err());
        assert!(dir.path().join("heavy.json.damaged").exists());
        assert!(read_entries(&path).unwrap().is_empty());
    }

    /// Checkouts pinned to older builds stop a holder whose `started` is older
    /// than the lane's limit plus `STALE`.
    #[test]
    fn older_builds_leave_an_extended_command_alone() {
        assert_eq!(shown_start(100.0, 200.0, 3600), 100.0);
        assert_eq!(shown_start(100.0, 9000.0, 3600), 5400.0);
        assert_eq!(shown_start(100.0, 9000.0, 0), 100.0);
        assert!(9000.0 - shown_start(100.0, 9000.0, 3600) < 3600.0 + STALE);
        assert_eq!(longer_limit(14400, 9000), 14400);
        assert_eq!(longer_limit(9000, 14400), 14400);
        assert_eq!(longer_limit(9000, 0), 0);
        assert_eq!(shorter_limit(14400, 9000), 9000);
        assert_eq!(shorter_limit(0, 9000), 9000);
        assert_eq!(shorter_limit(0, 0), 0);
    }

    /// Ends a test's process group also when the test fails before its end.
    struct Group(std::process::Child);

    impl Drop for Group {
        fn drop(&mut self) {
            stop_group(i64::from(self.0.id()));
            let _ = self.0.wait();
        }
    }

    #[test]
    fn the_cpu_of_a_command_includes_its_children() {
        // The MacBook's check sandbox does not let `ps` (setuid) start; the
        // lanes then keep the plain limit, and there is nothing to measure.
        if Command::new("/bin/ps").arg("-A").output().is_err() {
            return;
        }
        // The loop ends by itself too: two of them ran on the MacBook for four
        // days after this test had failed there (22.12).
        let script = "(e=$((SECONDS+30)); while [ $SECONDS -lt $e ]; do :; done) & wait";
        let group = Group(
            Command::new("/bin/bash")
                .args(["-c", script])
                .process_group(0)
                .spawn()
                .unwrap(),
        );
        let leader = i64::from(group.0.id());
        let total =
            |cpu: BTreeMap<i64, crate::progress::Cpu>| cpu.values().map(|cpu| cpu.own).sum::<f64>();
        let first = command_cpu(leader).unwrap();
        std::thread::sleep(Duration::from_millis(2500));
        let second = command_cpu(leader).unwrap();
        drop(group);
        assert!(second.len() >= 2, "{second:?}");
        assert!(total(second) > total(first) + 0.5);
    }

    #[test]
    fn agent_check_sim_sessions_end_at_fifteen_minutes() {
        assert_eq!(effective_ttl("mac-sim", 0, 1800, true), 900);
        assert_eq!(effective_ttl("mac-sim", 0, 600, true), 600);
        assert_eq!(effective_ttl("mac-sim", OWNER_BUILD, 1800, true), 1800);
        // Nobody more urgent waits: the lane's own limit.
        assert_eq!(effective_ttl("mac-sim", 0, 1800, false), 1800);
        assert_eq!(effective_ttl("heavy", 0, 3600, true), 3600);
        // 21.12: a release build was stopped at minute 60, almost done.
        assert_eq!(effective_ttl("heavy", RELEASE, 3600, false), 7200);
        // 23.12: a cold Android bundle for the store needs more than an hour.
        assert_eq!(effective_ttl("heavy", MERGE_QUEUE, 3600, false), 7200);
        assert_eq!(effective_ttl("heavy", OWNER_BUILD, 3600, false), 3600);
        assert_eq!(effective_ttl("heavy", RELEASE, 0, false), 0);
    }

    #[test]
    fn releases_do_not_wait_for_idle_cpu_cores() {
        assert!(!needs_cpu_headroom(false, RELEASE));
        assert!(needs_cpu_headroom(false, MERGE_QUEUE));
        assert!(needs_cpu_headroom(false, 0));
        assert!(!needs_cpu_headroom(true, 0));
    }

    #[test]
    fn a_release_waiter_reserves_the_next_lease() {
        assert!(waiting_release(&entry("release", RELEASE, 1.0, false)));
        assert!(!waiting_release(&entry("release", RELEASE, 1.0, true)));
        assert!(!waiting_release(&entry("merge", MERGE_QUEUE, 1.0, false)));
    }

    #[test]
    fn drained_or_gone_mac_does_not_reserve_a_release() {
        let make_pool = |state: &str| {
            ReleasePool::Agents(vec![
                crate::pool::ReleaseAgent {
                    name: "machome".into(),
                    state: state.into(),
                    host: host(),
                    labels: vec!["macos".into()],
                    container: Vec::new(),
                    decline: Vec::new(),
                },
                crate::pool::ReleaseAgent {
                    name: "macbook".into(),
                    state: "ready".into(),
                    host: "different-mac".into(),
                    labels: vec!["macos".into()],
                    container: Vec::new(),
                    decline: Vec::new(),
                },
            ])
        };
        let mut release = entry("queued-release", RELEASE, 10.0, false);
        release.class = "swift".into();
        for state in ["draining", "gone"] {
            let pool = make_pool(state);
            release.note = pool.reason("mac-xcode", &release).unwrap();
            assert!(describe_entry(&release).contains(&format!("machome is {state}")));
            assert!(release_yields(&pool, "mac-xcode", &release, 0, 11.0));
            assert!(release_yields(
                &pool,
                "mac-xcode",
                &release,
                OWNER_BUILD,
                11.0
            ));
        }
        let pool = make_pool("ready");
        assert!(pool.reason("mac-xcode", &release).is_none());
        assert!(!release_yields(
            &pool,
            "mac-xcode",
            &release,
            OWNER_BUILD,
            11.0
        ));
        release.release_local = true;
        assert!(
            make_pool("draining")
                .reason("mac-xcode", &release)
                .is_none()
        );
    }

    #[test]
    fn owner_can_pass_an_aged_release_but_not_a_running_holder() {
        isolate();
        let pool = ReleasePool::Local;
        let release = entry("queued-release", RELEASE, 10.0, false);
        let owner = entry("owner", OWNER_BUILD, 20.0, false);
        let mut queue = Queue::open("test-queued-release").unwrap();
        queue.entries = vec![release, owner];
        let first = |at| {
            queue.may_start("owner", 1, |entry| {
                !release_yields(&pool, "mac-xcode", entry, OWNER_BUILD, at)
            })
        };
        let threshold = 10.0 + OWNER_RELEASE_WAIT;
        assert!(!first(threshold - 1.0));
        assert!(first(threshold));
        assert!(!release_yields(
            &pool,
            "mac-xcode",
            &queue.entries[0],
            0,
            threshold
        ));
        queue.entries[0].started = Some(threshold);
        assert!(!queue.may_start("owner", 1, |_| true));
    }

    #[test]
    fn bazel_coverage_matches_the_connected_output_base_and_live_server() {
        let root = tempfile::tempdir().unwrap();
        let create_server = |base: &str, pid: i64, endpoint: &str| {
            let directory = root.path().join(base);
            let server = directory.join("server");
            std::fs::create_dir_all(&server).unwrap();
            std::fs::write(server.join("server.pid.txt"), pid.to_string()).unwrap();
            std::fs::write(server.join("command_port"), endpoint).unwrap();
            format!(
                "bazel(ios) --output_base={} --workspace_directory=/repo",
                directory.display()
            )
        };
        let first = create_server("first base", 20, "[::1]:62593");
        let second = create_server("second", 21, "127.0.0.1:62594");
        let connected = bazel_connected_endpoints(
            "p30\nf8\nn[::1]:62595->[::1]:62593\nn127.0.0.1:62597->192.0.2.1:62594\n",
        );
        assert!(connected.contains(bazel_server_endpoint(20, &first).unwrap().as_str()));
        assert!(!connected.contains(bazel_server_endpoint(21, &second).unwrap().as_str()));
        assert_eq!(bazel_server_endpoint(21, &first), None);
        assert!(bazel_client("bazel-9.2.0-darwin-arm64"));
        assert_eq!(
            bazel_server_flag(&first, " --workspace_directory="),
            Some("/repo")
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn reads_cwd_of_a_live_process() {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let process = process_cwd(i64::from(std::process::id())).unwrap();
        assert_eq!(process.canonicalize().unwrap(), cwd);
    }

    #[test]
    fn identifies_heavy_workers_but_ignores_queries_and_idle_servers() {
        assert_eq!(
            heavy_process("/bin/cargo +stable test --quiet", 0.0),
            Some("cargo")
        );
        assert_eq!(heavy_process("cargo metadata --no-deps", 50.0), None);
        assert_eq!(
            heavy_process("node node_modules/next/dist/bin/next build", 99.0),
            Some("node")
        );
        assert_eq!(heavy_process("node server.js", 0.1), None);
        assert_eq!(
            heavy_process(
                "/toolchain/bin/swift-frontend -frontend -emit-module a.swift",
                0.0
            ),
            Some("swift")
        );
        assert_eq!(
            heavy_process("/toolchain/bin/swiftc -print-target-info", 50.0),
            None
        );
        assert_eq!(
            heavy_process("/usr/bin/xcodebuild -version -sdk", 0.0),
            None
        );
        assert_eq!(
            heavy_process("/toolchain/bin/cargo check", 0.0),
            Some("cargo")
        );
        assert_eq!(heavy_process("/usr/bin/swift build", 0.0), Some("swift"));
        assert_eq!(heavy_process("bazel(ios) --server", 1.0), None);
        assert_eq!(heavy_process("bazel(ios) --server", 95.0), Some("bazel"));
    }

    /// Every test's lane files in one temporary directory, never the user's.
    pub(crate) fn isolate() -> &'static Path {
        static DIR: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
        let dir = DIR.get_or_init(|| tempfile::tempdir().unwrap());
        // SAFETY: every test sets the same value before reading it.
        unsafe { std::env::set_var("CITRUS_LANES_DIR", dir.path()) };
        dir.path()
    }

    fn entry(id: &str, priority: i32, enqueued: f64, started: bool) -> Entry {
        Entry {
            id: id.into(),
            priority,
            label: id.into(),
            host: host(),
            pid: i64::from(std::process::id()),
            child: 0,
            cwd: String::new(),
            enqueued,
            started: started.then_some(enqueued),
            began: None,
            beat: now(),
            note: String::new(),
            check: String::new(),
            class: String::new(),
            perf: false,
            release_local: false,
            release: String::new(),
            short: false,
            short_place: false,
            memory_mib: None,
            cores: None,
        }
    }

    #[test]
    fn a_higher_priority_goes_first_and_equal_ones_by_arrival() {
        let entries = vec![
            entry("check-a", 0, 1.0, false),
            entry("owner", 30, 3.0, false),
            entry("check-b", 0, 2.0, false),
            entry("release", 20, 4.0, false),
        ];
        let order: Vec<&str> = waiting_order("mac-xcode", &entries, 5.0)
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(order, ["owner", "release", "check-a", "check-b"]);
    }

    #[test]
    fn exclusive_mac_lanes_do_not_yield_to_each_others_followers() {
        let sim = [
            entry("old-sim", 0, 0.0, false),
            entry("b59-gate-stand", OWNER_BUILD, 1500.0, false),
        ];
        let mut xcode = [entry("sim131.sh", 0, 600.0, false)];
        let at = 1900.0;
        // The old follower and sim131.sh are both aged. Only the gate
        // and sim131.sh can acquire their respective lane slots.
        assert!(!yields_mac_lease(&sim[1], &xcode, at, None));
        assert!(yields_mac_lease(&xcode[0], &sim, at, None));

        assert!(yields_mac_lease(&xcode[0], &sim[..1], at, None));
        assert!(!yields_mac_lease(&sim[0], &xcode, at, None));

        xcode[0].priority = RELEASE;
        assert!(yields_mac_lease(&sim[1], &xcode, at, None));
        assert!(!yields_mac_lease(&xcode[0], &sim, at, None));
        xcode[0].note = "waiting for delivery".into();
        assert!(!yields_mac_lease(&sim[1], &xcode, at, None));
    }

    #[test]
    fn a_booked_waiter_is_no_head_of_its_lane() {
        // Both lanes are booked; an owner's build outside the booking waits in
        // mac-xcode. The booking's own check in mac-sim must not yield to it.
        let own = entry("calls", 0, 1000.0, false);
        let ready = entry("release", RELEASE, 1500.0, false);
        for note in [crate::booking::NOTE, crate::quiet::NOTE] {
            let outsider = Entry {
                note: format!("{note} until 23:50: calls"),
                ..entry("outsider", OWNER_BUILD, 0.0, false)
            };
            assert!(!yields_mac_lease(&own, [&outsider], 2000.0, None));
            // It does not hide the one behind it that is ready.
            assert!(yields_mac_lease(&own, [&outsider, &ready], 2000.0, None));
        }
    }

    /// The note of a command short of the space it asked for.
    fn no_disk() -> String {
        crate::sched::DiskLimits::new(Some(22), None)
            .unwrap()
            .wait([Some(0), Some(0)])
            .unwrap()
    }

    #[test]
    fn a_command_without_disk_does_not_hide_the_ready_one_behind_it() {
        // mac-sim had the last turn, and X in mac-xcode waited long enough for
        // the next one. Before it in its lane stands a build without disk.
        let at = 2000.0;
        let sim = entry("s", 0, 200.0, false);
        let ready = entry("x", 0, 100.0, false);
        let short = |priority| Entry {
            note: no_disk(),
            ..entry("d", priority, 0.0, false)
        };
        for priority in [0, OWNER_BUILD, RELEASE] {
            let short = short(priority);
            assert!(yields_mac_lease(&sim, [&short, &ready], at, Some(true)));
            assert!(!yields_mac_lease(&sim, [&short], at, Some(true)));
            // The kernel says the same, in its own turn and in the shadow's.
            let mut peers = vec![("mac-xcode", short), ("mac-sim", sim.clone())];
            let turn =
                |peers: &[(&'static str, Entry)]| kernel_pair_turn("s", peers, Some("mac-sim"), at);
            assert_eq!(turn(&peers).as_deref(), Some("s"));
            peers.push(("mac-xcode", ready.clone()));
            assert_eq!(turn(&peers).as_deref(), Some("x"));
        }
        // Its own note is from an earlier look, and what runs is always seen.
        let mut peers = [("mac-xcode", short(0)), ("mac-sim", sim)];
        assert_eq!(kernel_waiters("d", &peers).len(), 2);
        assert_eq!(kernel_waiters("s", &peers).len(), 1);
        peers[0].1.started = Some(1.0);
        assert_eq!(kernel_waiters("s", &peers).len(), 2);
    }

    #[test]
    fn a_device_behind_a_build_keeps_its_turn_for_the_mac() {
        // 24.12: with the wait of a device for every command of mac-sim, one
        // Xcode build after another passed a simulator that waited longer.
        let at = 100.0 + MAC_TURN_WAIT + 1.0;
        let next_build = entry("next", 0, 0.0, false);
        let sim = |release, build, load| Entry {
            note: crate::sched::device_wait(release, build, load).unwrap(),
            ..entry("shots", 0, 100.0, false)
        };
        let behind_build = sim(None, Some("app in mac-xcode"), None);
        assert!(yields_mac_lease(
            &next_build,
            [&behind_build],
            at,
            Some(true)
        ));
        for elsewhere in [
            sim(Some("garvis"), Some("app in mac-xcode"), None),
            sim(None, None, Some(84.0)),
        ] {
            assert!(!yields_mac_lease(&next_build, &[elsewhere], at, Some(true)));
        }
        // The note of a process started before the reason named the kind of
        // build: a Cargo command holds no lock, the lock would stand idle.
        let old = Entry {
            note: format!("{}cargo test in heavy", crate::sched::DEVICE_WAIT),
            ..entry("shots", OWNER_BUILD, 100.0, false)
        };
        assert!(!yields_mac_lease(&next_build, [&old], at, Some(true)));
        // The kernel's shadow reads the note the same way.
        let peers = [("mac-xcode", next_build), ("mac-sim", behind_build)];
        assert_eq!(
            kernel_pair_turn("next", &peers, Some("mac-xcode"), at).as_deref(),
            Some("shots")
        );
    }

    #[test]
    fn mac_lanes_alternate_when_the_other_waited_fifteen_minutes() {
        // An Xcode build chain enqueued first keeps the lease by age alone.
        let xcode = [entry("appstore-build", 0, 0.0, false)];
        let sim = [entry("attach-sheet", 0, 100.0, false)];
        let at = 100.0 + MAC_TURN_WAIT;
        assert!(!yields_mac_lease(&xcode[0], &sim, at, None));
        // After an Xcode turn the aged sim head goes next, then Xcode again.
        assert!(yields_mac_lease(&xcode[0], &sim, at, Some(true)));
        assert!(!yields_mac_lease(&sim[0], &xcode, at, None));
        assert!(yields_mac_lease(&sim[0], &xcode, at, Some(true)));
        // Not before fifteen minutes, and never over a higher priority.
        assert!(!yields_mac_lease(&xcode[0], &sim, at - 1.0, Some(true)));
        let mut release = [entry("release", RELEASE, 0.0, false)];
        assert!(!yields_mac_lease(&release[0], &sim, at, Some(true)));
        release[0].priority = 0;
        assert!(yields_mac_lease(&release[0], &sim, at, Some(true)));
    }

    #[test]
    fn mac_lanes_never_yield_to_each_other_at_once() {
        // 18.12: Xcode heads enqueued before the sim heads, Xcode had the last
        // turn. The Xcode head yields by the turn; the sim head must not yield
        // back by arrival order.
        let xcode = [entry("ios-141-shots", 0, 0.0, false)];
        let sim = [entry("demo-call", 0, 600.0, false)];
        for at in [1600.0, 1800.0, 3000.0, 9000.0] {
            for turn in [None, Some(true), Some(false)] {
                let x = yields_mac_lease(&xcode[0], &sim, at, turn);
                let s = yields_mac_lease(&sim[0], &xcode, at, turn.map(|mine: bool| !mine));
                assert!(!(x && s), "both yield at={at} turn={turn:?}");
            }
        }
        assert!(yields_mac_lease(&xcode[0], &sim, 1600.0, Some(true)));
        assert!(!yields_mac_lease(&sim[0], &xcode, 1600.0, Some(false)));
    }

    #[test]
    fn the_kernels_mac_turn_agrees_wherever_the_lanes_rule_decides() {
        let lanes = ["mac-sim", "mac-xcode"];
        let at = 10_000.0;
        let waits = [1.0, 600.0, 899.0, 901.0, 1199.0, 1201.0, 3000.0];
        let mut decided = 0;
        for sim_waited in waits {
            for xcode_waited in waits.map(|wait| wait + 0.5) {
                for (sim_priority, xcode_priority) in [
                    (0, 0),
                    (OWNER_BUILD, 0),
                    (0, MERGE_QUEUE),
                    (RELEASE, RELEASE),
                ] {
                    for last in [None, Some("mac-sim"), Some("mac-xcode")] {
                        let sim = entry("sim", sim_priority, at - sim_waited, false);
                        let xcode = entry("xcode", xcode_priority, at - xcode_waited, false);
                        let had = |lane| last.map(|last| last == lane);
                        let sim_yields = yields_mac_lease(&sim, [&xcode], at, had("mac-sim"));
                        let xcode_yields = yields_mac_lease(&xcode, [&sim], at, had("mac-xcode"));
                        let peers = [(lanes[0], sim), (lanes[1], xcode)];
                        // Both waiters ask with the same peers: one answer.
                        let turn = kernel_pair_turn("sim", &peers, last, at);
                        assert_eq!(turn, kernel_pair_turn("xcode", &peers, last, at));
                        let turn = turn.expect("a ready waiter gets the free Mac");
                        // Where neither yields, the first to poll the lock wins
                        // in the lanes; the kernel names the one that came first.
                        let other = if turn == "sim" { "xcode" } else { "sim" };
                        let known = known_difference(other, Some(&turn), &peers, last, at);
                        if sim_yields != xcode_yields {
                            decided += 1;
                            let lanes = if sim_yields { "xcode" } else { "sim" };
                            assert_eq!(turn, lanes, "{peers:?} last={last:?}");
                            assert_eq!(known, None, "{peers:?} last={last:?}");
                        } else {
                            assert_eq!(known, Some("first-to-poll"), "{peers:?}");
                        }
                    }
                }
            }
        }
        assert!(decided > 300, "{decided}");
    }

    #[test]
    fn a_turn_is_contested_when_both_lanes_wait() {
        let here = |id: &str, started: bool| Entry {
            host: host(),
            ..entry(id, 0, 1.0, started)
        };
        let sim = ("mac-sim", here("sim", false));
        assert!(!contested(std::slice::from_ref(&sim)));
        assert!(!contested(&[sim.clone(), ("heavy", here("h", false))]));
        assert!(!contested(&[sim.clone(), ("mac-xcode", here("x", true))]));
        assert!(contested(&[sim.clone(), ("mac-xcode", here("x", false))]));
        let kept_out = Entry {
            note: format!("{} until 23:50: calls", crate::quiet::NOTE),
            ..here("x", false)
        };
        assert!(!contested(&[sim, ("mac-xcode", kept_out)]));
    }

    #[test]
    fn the_kernels_own_rule_for_an_old_heavy_command_is_a_known_difference() {
        let known = |waited: f64, priority| {
            let peers = [
                ("heavy", entry("old", 0, 9000.0 - waited, false)),
                ("mac-sim", entry("sim", priority, 8990.0, false)),
            ];
            known_difference("sim", Some("old"), &peers, None, 9000.0)
        };
        assert_eq!(known(1800.0, 0), Some("heavy-lock-wait"));
        assert_eq!(known(1799.0, 0), Some("first-to-poll"));
        // The lanes let an owner build and an old check race.
        assert_eq!(known(1800.0, OWNER_BUILD), Some("first-to-poll"));
    }

    #[test]
    fn a_race_of_heavy_with_another_mac_lane_is_a_known_difference() {
        let known = |started: &'static str, lane: &'static str, priority| {
            let peers = [
                (started, entry("started", 0, 1000.0, false)),
                (lane, entry("pick", priority, 9000.0, false)),
            ];
            known_difference("started", Some("pick"), &peers, None, 10_000.0)
        };
        // 23.12 22:09: an old check started before the owner's simulator run.
        assert_eq!(
            known("heavy", "mac-sim", OWNER_BUILD),
            Some("first-to-poll")
        );
        assert_eq!(
            known("mac-xcode", "heavy", OWNER_BUILD),
            Some("first-to-poll")
        );
        // Here the lanes have a rule, and a difference is one.
        assert_eq!(known("heavy", "mac-xcode", OWNER_BUILD), None);
        assert_eq!(known("heavy", "mac-sim", MERGE_QUEUE), None);
        assert_eq!(known("mac-xcode", "heavy", RELEASE), None);
    }

    #[test]
    fn a_device_passed_when_its_build_ends_is_a_known_difference() {
        let known = |note: &str| {
            let xcode = |id: &str, waited: f64, note: &str| {
                let entry = Entry {
                    host: host(),
                    class: "swift".into(),
                    note: note.into(),
                    ..entry(id, 0, 10_000.0 - waited, false)
                };
                ("mac-xcode", entry)
            };
            let peers = [xcode("ahead", 181.0, note), xcode("started", 108.0, "")];
            let turn = kernel_pair_turn("started", &peers, Some("mac-xcode"), 10_000.0);
            assert_eq!(turn.as_deref(), Some("ahead"));
            known_difference("started", Some("ahead"), &peers, None, 10_000.0)
        };
        // 26.12 14:53:49: the swiftc in heavy ended in that second.
        let build = crate::sched::device_wait(None, Some("xcrun swift in heavy"), None).unwrap();
        assert_eq!(known(&build), Some("first-to-poll"));
        // A plain overtaking in one lane stays without a name.
        assert_eq!(known(""), None);
        assert_eq!(known("Mac build or simulator active"), None);
    }

    /// The three differences of 25.12, as the lanes saw them.
    #[test]
    fn a_waiter_held_by_the_load_does_not_close_its_lane_to_the_kernel() {
        let waits = |lane, class: &str, id: &str, priority, waited: f64, note: &str| {
            let entry = Entry {
                host: host(),
                class: class.into(),
                note: note.into(),
                ..entry(id, priority, 10_000.0 - waited, false)
            };
            (lane, entry)
        };
        let device = |load| format!("{}load {load} > 60", crate::sched::DEVICE_WAIT);
        let kernel = |id: &str, peers: &[(&'static str, Entry)]| {
            crate::kernel::shadow::mac_turn(
                &host(),
                &kernel_waiters(id, peers),
                &[("heavy", 2), ("mac-sim", 1), ("mac-xcode", 1)],
                Some("mac-sim"),
                2,
                None,
                10_000.0,
            )
        };
        // 13:51: the simulator ahead waits for the load, the one behind started.
        let mut peers = vec![
            waits("mac-sim", "sim", "ahead", OWNER_BUILD, 245.0, &device(63)),
            waits("mac-sim", "sim", "started", OWNER_BUILD, 235.0, ""),
        ];
        assert_eq!(kernel("started", &peers).as_deref(), Some("started"));
        let turn = kernel_pair_turn("started", &peers, Some("mac-sim"), 10_000.0);
        assert_eq!(turn.as_deref(), Some("started"));
        // 10:00: the same with a heavy command that waits for the load too.
        peers.push(waits("heavy", "heavy", "heavy", 0, 445.0, "load 61 > 60"));
        assert_eq!(kernel("started", &peers).as_deref(), Some("started"));
        // 05:36: heavy has two places. The one ahead needs no Mac lock and takes
        // the first; the swiftc behind it looked before it once the load fell.
        let mut peers = [
            waits("heavy", "heavy", "ahead", 0, 198.0, "load 61 > 60"),
            waits("heavy", "swift", "started", 0, 51.0, ""),
            waits("mac-sim", "sim", "device", 0, 42.0, &device(61)),
        ];
        let fresh = |peers: &[(&'static str, Entry)], load| after_load("heavy", peers, load);
        assert_eq!(kernel("started", &peers), None);
        let after = fresh(&peers, Some(59.0));
        assert_eq!(kernel("started", &after).as_deref(), Some("started"));
        assert_eq!(after[2], peers[2], "a device keeps its own note");
        // A release passes at any load, a batch measures none: the notes hold.
        for load in [Some(85.0), None] {
            assert_eq!(fresh(&peers, load), peers);
        }
        // Another lane's start says nothing about heavy.
        assert_eq!(after_load("mac-sim", &peers, Some(59.0)), peers);
        // Two that need the lock: the kernel names the one ahead.
        peers[0].1.class = "swift".into();
        let after = fresh(&peers, Some(59.0));
        assert_eq!(kernel("started", &after).as_deref(), Some("ahead"));
    }

    #[test]
    fn short_commands_are_known_by_their_last_passes() {
        let run = |label: &str, outcome: &str, run: f64| Finished {
            lane: "heavy".into(),
            priority: 0,
            label: label.into(),
            wait: 0.0,
            run,
            exit: None,
            outcome: outcome.into(),
            ended: 0.0,
            resource_key: None,
            peak: None,
            short_place: false,
            memory_mib: None,
            cpu_seconds: None,
            device_held: Default::default(),
        };
        let mut history = vec![run("types", "passed", 20.0), run("types", "passed", 5.0)];
        assert!(!known_short(&history, "heavy", "types"), "two are too few");
        history.push(run("types", "failed", 1.0));
        assert!(!known_short(&history, "heavy", "types"), "a quick failure");
        history.push(run("types", "passed", 60.0));
        assert!(known_short(&history, "heavy", "types"));
        assert!(!known_short(&history, "mac-sim", "types"));
        assert!(!known_short(&history, "heavy", "other"));
        // One long run, also one that was stopped, and it is short no more.
        history.push(run("types", "cancelled", 600.0));
        assert!(!known_short(&history, "heavy", "types"));
        // Until ten newer ones say otherwise.
        history.extend((0..10).map(|_| run("types", "passed", 4.0)));
        assert!(known_short(&history, "heavy", "types"));
    }

    #[test]
    fn one_short_command_runs_beside_a_full_lane() {
        let short = |id: &str, at: f64| Entry {
            short: true,
            ..entry(id, 0, at, false)
        };
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue {
            lane: "heavy".into(),
            entries: vec![
                entry("build-1", OWNER_BUILD, 0.0, true),
                entry("build-2", OWNER_BUILD, 1.0, true),
                entry("build-3", OWNER_BUILD, 2.0, false),
                short("types", 3.0),
                short("lint", 4.0),
            ],
            ttl: 0,
            path: dir.path().join("heavy.json"),
            _lock: File::create(dir.path().join("lock")).unwrap(),
        };
        let all = |_: &Entry| true;
        let may = |queue: &Queue, id: &str| queue.may_take_short_place(id, 5.0, all);
        assert!(may(&queue, "types"));
        assert!(!may(&queue, "lint"), "one at a time, by arrival");
        assert!(!may(&queue, "build-3"), "not known to be short");
        let types = queue.find("types").unwrap();
        (types.started, types.short_place) = (Some(5.0), true);
        assert!(!may(&queue, "lint"));
        // It takes no place of the lane: a build ends, the next one starts.
        assert!(!queue.may_start_without_lock("build-3", 2, 5.0, all));
        queue.entries.retain(|entry| entry.id != "build-1");
        assert!(queue.may_start_without_lock("build-3", 2, 5.0, all));
        // Never beside a release or a measurement.
        assert!(!short_place_closed(&queue.entries));
        let release = entry("release", RELEASE, 6.0, false);
        assert!(short_place_closed(&[release]));
        let perf = |started| Entry {
            perf: true,
            ..entry("calls", 0, 6.0, started)
        };
        assert!(short_place_closed(&[perf(true)]));
        assert!(!short_place_closed(&[perf(false)]));
    }

    /// 28.12: a `swiftc` of one second passed a build that waited for CPU. The
    /// shadow knows the reason; the same start without the extra place stays a
    /// difference nobody explained.
    #[test]
    fn the_shadow_names_a_start_from_the_short_place() {
        isolate();
        let build = Entry {
            class: "heavy".into(),
            note: "CPU headroom (needs two idle cores on the Mac)".into(),
            ..entry("shadow-build", 0, 100.0, false)
        };
        let types = Entry {
            class: "swift".into(),
            ..entry("shadow-types", 0, 111.0, false)
        };
        let peers = [("heavy", build), ("heavy", types)];
        let known = |only_short_place, at: f64| {
            let start = ShadowStart {
                lane: "heavy",
                id: "shadow-types",
                only_short_place,
            };
            shadow_mac_turn(&start, &peers, None, 0, None, at);
            let text = std::fs::read_to_string(root().join("kernel-shadow.jsonl")).unwrap();
            let line = text
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .find(|line| line["started"] == "shadow-types" && line["at"] == at)
                .unwrap();
            assert_eq!(line["agree"], false, "{line}");
            line["known"].clone()
        };
        assert_eq!(known(true, 139.0), "short-place");
        assert_eq!(known(false, 140.0), serde_json::Value::Null);
        // Where the kernel agrees there is nothing to excuse.
        assert_eq!(short_place_note(true, true), None);
    }

    #[test]
    fn a_device_waits_for_xcode_and_not_for_other_heavy_builds() {
        let of = |class: &str| Entry {
            class: class.into(),
            ..entry("build", 0, 1.0, true)
        };
        assert!(xcode_build("mac-xcode", &of("")));
        assert!(xcode_build("heavy", &of("swift")));
        for class in ["heavy", "cargo", "docker", "browser"] {
            assert!(!xcode_build("heavy", &of(class)), "{class}");
        }
        let why = |release, build, load| crate::sched::device_wait(release, build, load).unwrap();
        for (note, held) in [
            (why(Some("garvis"), None, None), "release"),
            (why(None, Some("app in heavy"), None), "xcode"),
            (why(None, None, Some(84.0)), "load"),
        ] {
            assert_eq!(device_hold(&note, None), Some(held));
        }
        let short = "not enough free memory for this class";
        assert_eq!(device_hold(short, Some(short)), Some("memory"));
        let first_look = "sampling paging activity";
        assert_eq!(device_hold(first_look, Some(first_look)), None);
        assert_eq!(device_hold("Mac build or simulator active", None), None);
    }

    #[test]
    fn a_waiting_device_does_not_hold_back_the_one_behind_it() {
        isolate();
        let mut queue = Queue::open("device-order").unwrap();
        queue.entries = vec![
            entry("outside", 0, 1.0, false),
            entry("in-the-build", 0, 2.0, false),
        ];
        let may = |queue: &Queue| {
            queue.may_start("in-the-build", 1, |entry| {
                entry.id == "in-the-build" || !device_waits(entry)
            })
        };
        assert!(!may(&queue));
        queue.find("outside").unwrap().note =
            crate::sched::device_wait(None, Some("gradle in heavy"), None).unwrap();
        assert!(may(&queue));
    }

    #[test]
    fn a_command_short_of_its_own_disk_holds_nobody_back() {
        isolate();
        let mut queue = Queue::open("disk-order").unwrap();
        queue.entries = vec![
            entry("ios", RELEASE, 1.0, false),
            entry("check", 0, 2.0, false),
        ];
        let may = |queue: &Queue, id: &str| {
            queue.may_start(id, 1, |entry| entry.id == id || !disk_waits(entry))
        };
        assert!(!may(&queue, "check"));
        assert!(short_place_closed(&queue.entries));
        queue.find("ios").unwrap().note = no_disk();
        assert!(may(&queue, "check"));
        assert!(!short_place_closed(&queue.entries));
        // The Mac's turn passes it by, also in builds that do not know the note.
        let check = queue.find("check").unwrap().clone();
        let ios = queue.find("ios").unwrap().clone();
        assert!(!yields_mac_lease(&check, [&ios], 5000.0, None));
        // With the space back it is first again.
        queue.find("ios").unwrap().note.clear();
        assert!(may(&queue, "ios") && !may(&queue, "check"));
    }

    #[test]
    fn two_idle_cores_open_heavy_below_the_load_limit() {
        // Mac Home has 11 cores.
        assert!(cpu_headroom(11, Some(9.0), None));
        assert!(!cpu_headroom(11, Some(9.1), None));
        assert!(cpu_headroom(11, Some(48.0), Some(2.4)));
        assert!(!cpu_headroom(11, Some(48.0), Some(2.0)));
        assert!(!cpu_headroom(11, None, None), "no measurement: closed");
    }

    #[test]
    fn harness_heavy_aging_is_local_and_preserves_delivery_priority() {
        let entries = vec![
            entry("owner", OWNER_BUILD, 7199.0, false),
            entry("old", 0, 0.0, false),
            entry("new", 0, 7190.0, false),
            entry("merge", MERGE_QUEUE, 7200.0, false),
            entry("release", RELEASE, 7200.0, false),
        ];
        let order = |lane: &str, at, builds| {
            order_after(lane, &entries, at, builds)
                .into_iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>()
        };
        let normal = ["release", "merge", "owner", "old", "new"];
        // Under two hours a check waits behind owner builds, whatever the count.
        assert_eq!(order("heavy", 7199.0, 2), normal);
        assert_eq!(order("mac-xcode", 7200.0, 2), normal);
        assert_eq!(order("heavy", 7200.0, 0), normal);
        assert_eq!(
            order("heavy", 7200.0, 2),
            ["release", "merge", "old", "owner", "new"]
        );
        assert_eq!(entries[1].priority, 0);
    }

    #[test]
    fn an_old_check_that_is_kept_out_leaves_its_turn_to_the_next() {
        let first = |entries: &[Entry], builds| {
            order_after("heavy", entries, 9000.0, builds)
                .into_iter()
                .find(|entry| !kept_out(entry))
                .map(|entry| entry.id.clone())
                .unwrap()
        };
        for note in [
            no_disk(),
            format!("{} until 23:50: calls", crate::booking::NOTE),
            format!("{}: calls", crate::quiet::NOTE),
        ] {
            let held = |id: &str, priority, enqueued| Entry {
                note: note.clone(),
                ..entry(id, priority, enqueued, false)
            };
            let mut entries = vec![
                held("d", 0, 0.0),
                entry("a", 0, 1.0, false),
                entry("b1", OWNER_BUILD, 8500.0, false),
                entry("b2", OWNER_BUILD, 8501.0, false),
            ];
            assert_eq!(first(&entries, 2), "a", "{note}");
            assert_eq!(first(&entries, 0), "b1");
            // A build that is kept out does not count as one that went.
            entries.push(held("b0", OWNER_BUILD, 8400.0));
            assert_eq!(first(&entries, 1), "b1");
            assert_eq!(first(&entries, 2), "a");
            // Everybody stays in the line that is shown.
            assert_eq!(order_after("heavy", &entries, 9000.0, 2).len(), 5);
        }
    }

    #[test]
    fn one_aged_check_goes_for_every_two_owner_builds() {
        // 23.12: checks one to two hours old all went before seven owner builds.
        let at = 9000.0;
        let mut entries = vec![
            entry("old1", 0, 0.0, false),
            entry("old2", 10, 1.0, false),
            entry("old3", 0, 2.0, false),
            entry("fresh", 0, 8000.0, false),
        ];
        entries.extend(
            ["b1", "b2", "b3", "b4", "b5"]
                .iter()
                .enumerate()
                .map(|(i, id)| entry(id, OWNER_BUILD, 8500.0 + i as f64, false)),
        );
        // Starting one at a time follows the line shown at the start.
        let shown: Vec<String> = order_after("heavy", &entries, at, 0)
            .into_iter()
            .map(|e| e.id.clone())
            .collect();
        assert_eq!(
            shown,
            [
                "b1", "b2", "old1", "b3", "b4", "old2", "b5", "old3", "fresh"
            ]
        );
        let mut all = entries.clone();
        all.push(entry("merge", MERGE_QUEUE, 8600.0, false));
        all.push(entry("release", RELEASE, 8700.0, false));
        all.push(entry("integrate", 10, 8800.0, false));
        let mut builds = 0;
        let mut started = Vec::new();
        while !entries.is_empty() {
            let next = order_after("heavy", &entries, at, builds)[0].id.clone();
            let index = entries.iter().position(|e| e.id == next).unwrap();
            let entry = entries.remove(index);
            builds = turn_after("heavy", &entry, at, builds).unwrap_or(builds);
            started.push(next);
        }
        assert_eq!(started, shown);
        // The kernel gives the same line and the same count.
        for at in [7199.0, 7200.0, 7202.0, 9000.0, 15_200.0] {
            for builds in 0..=2 {
                let line: Vec<&str> = order_after("heavy", &all, at, builds)
                    .into_iter()
                    .map(|entry| entry.id.as_str())
                    .collect();
                let mut arrival: Vec<&Entry> = all.iter().collect();
                arrival.sort_by(|a, b| a.enqueued.total_cmp(&b.enqueued));
                let waiting = arrival
                    .into_iter()
                    .map(|entry| (entry.id.as_str(), entry.priority, aged("heavy", entry, at)))
                    .collect();
                assert_eq!(crate::kernel::rules::heavy_turns(waiting, builds), line);
                for entry in &all {
                    let old = aged("heavy", entry, at);
                    assert_eq!(
                        crate::kernel::rules::builds_after(entry.priority, old, builds),
                        turn_after("heavy", entry, at, builds).unwrap_or(builds)
                    );
                }
            }
        }
        assert_eq!(
            turn_after("mac-xcode", &entry("x", 0, 0.0, false), at, 1),
            None
        );
    }

    #[test]
    fn a_running_entry_is_not_overtaken_and_capacity_holds() {
        let dir = tempfile::tempdir().unwrap();
        let lock = File::create(dir.path().join("x.lock")).unwrap();
        let queue = Queue {
            lane: "x".into(),
            ttl: 0,
            path: dir.path().join("x.json"),
            _lock: lock,
            entries: vec![entry("check", 0, 1.0, true), entry("owner", 30, 2.0, false)],
        };
        assert!(
            !queue.may_start("owner", 1, |_| true),
            "a running check is never interrupted"
        );
        assert!(queue.may_start("owner", 2, |_| true));
    }

    #[test]
    fn a_waiter_for_the_mac_lock_holds_back_only_those_who_need_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue {
            lane: "heavy".into(),
            ttl: 0,
            path: dir.path().join("heavy.json"),
            _lock: File::create(dir.path().join("heavy.lock")).unwrap(),
            entries: vec![
                entry("swift-1", 0, 0.0, false),
                entry("swift-2", 0, 1.0, false),
                entry("vitest", 0, 2.0, false),
                entry("tsc", 0, 3.0, false),
            ],
        };
        let free = |queue: &Queue, id: &str, at| queue.may_start_without_lock(id, 2, at, |_| true);
        // Before their first look nobody knows what they wait for.
        assert!(!free(&queue, "vitest", 10.0));
        for swift in ["swift-1", "swift-2"] {
            queue.find(swift).unwrap().note = MAC_BUSY.into();
        }
        assert!(free(&queue, "vitest", 10.0));
        assert!(free(&queue, "tsc", 10.0));
        // Those who need the lock too stay in line behind them.
        assert!(!queue.may_start("vitest", 2, |_| true));
        // Another obstacle stops everybody: the line holds.
        queue.find("swift-1").unwrap().note = "CPU headroom".into();
        queue.find("swift-2").unwrap().note = "CPU headroom".into();
        assert!(!free(&queue, "vitest", 10.0));
    }

    #[test]
    fn a_waiter_for_the_mac_lock_gets_a_place_when_the_lock_frees() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = Queue {
            lane: "heavy".into(),
            ttl: 0,
            path: dir.path().join("heavy.json"),
            _lock: File::create(dir.path().join("heavy.lock")).unwrap(),
            entries: vec![
                entry("swift", 0, 0.0, false),
                entry("vitest", 0, 1.0, false),
                entry("tsc", 0, 2.0, false),
            ],
        };
        queue.find("swift").unwrap().note = MAC_BUSY.into();
        let late = LOCK_WAIT_KEEPS_PLACE;
        // After twenty minutes one place is for it: one command passes, not two.
        assert!(queue.may_start_without_lock("tsc", 2, late - 1.0, |_| true));
        assert!(queue.may_start_without_lock("vitest", 2, late, |_| true));
        assert!(!queue.may_start_without_lock("tsc", 2, late, |_| true));
        queue.find("vitest").unwrap().started = Some(late);
        assert!(!queue.may_start_without_lock("tsc", 2, late + 1.0, |_| true));
        // The lock is free: its place is there, whatever still runs.
        assert!(queue.may_start("swift", 2, |_| true));

        // A young waiter meets a full lane; the place that frees is offered to
        // it first, because a full lane cleared its note.
        queue.entries = vec![
            entry("swift", 0, 0.0, false),
            entry("a", 0, 1.0, true),
            entry("next", 0, 2.0, false),
        ];
        assert!(!queue.may_start_without_lock("next", 2, 60.0, |_| true));
        assert!(queue.may_start("swift", 2, |_| true));

        // With one place the lane does not stand empty for the whole build.
        queue.entries = vec![
            entry("swift", 0, 0.0, false),
            entry("vitest", 0, 1.0, false),
        ];
        queue.find("swift").unwrap().note = MAC_BUSY.into();
        assert!(queue.may_start_without_lock("vitest", 1, late, |_| true));
    }

    #[test]
    fn priorities_parse_and_name() {
        assert_eq!(priority_value("owner-build").unwrap(), 30);
        assert!(priority_value("urgent").is_err());
        assert_eq!(priority_name(20), "release");
        assert_eq!(priority_name(RELEASE_GATE), "release");
        assert!(is_release(RELEASE_GATE));
        assert_eq!(priority_name(10), "integrate");
        assert_eq!(priority_name(0), "agent-check");
        assert_eq!(priority_name(-5), "agent-check");
    }

    #[test]
    fn owner_build_keeps_its_place_when_a_check_enters_mac_xcode() {
        let priority = lane_priority(0, OWNER_BUILD, false);
        let entries = [
            entry("ordinary", 0, 1.0, false),
            entry("owner gate", priority, 2.0, false),
        ];
        assert_eq!(
            waiting_order("mac-xcode", &entries, 3.0)[0].id,
            "owner gate"
        );
        assert_eq!(lane_priority(0, RELEASE, false), RELEASE);
        // Release only from a release or a release-priority caller.
        assert_eq!(lane_priority(RELEASE, OWNER_BUILD, false), OWNER_BUILD);
        assert_eq!(lane_priority(RELEASE, 0, false), OWNER_BUILD);
        assert_eq!(lane_priority(RELEASE, MERGE_QUEUE, false), MERGE_QUEUE);
        assert_eq!(lane_priority(RELEASE, RELEASE, false), RELEASE);
        assert_eq!(lane_priority(0, 0, true), RELEASE);
    }

    #[test]
    fn heavy_commands_are_found_and_wrapped_ones_pass() {
        let none = |_: &str| false;
        let all = |_: &str| true;
        let heavy = |command: &str| heavy_with(command, &none);
        assert_eq!(
            heavy("cd x && xcodebuild build -scheme T").as_deref(),
            Some("xcodebuild")
        );
        assert_eq!(
            heavy("/usr/bin/xcodebuild test-without-building").as_deref(),
            Some("xcodebuild")
        );
        assert_eq!(
            heavy("xcrun simctl boot 655C").as_deref(),
            Some("xcrun simctl")
        );
        assert_eq!(
            heavy("telenok/scripts/ship.sh --release").as_deref(),
            Some("ship.sh")
        );
        assert_eq!(
            heavy("bash -x scripts/perf-sim.sh").as_deref(),
            Some("perf-sim.sh")
        );
        assert_eq!(
            heavy("timeout 590 /usr/bin/xcodebuild test").as_deref(),
            Some("xcodebuild")
        );
        assert_eq!(
            heavy("/usr/bin/lockf -t 3600 /tmp/l xcodebuild build").as_deref(),
            Some("xcodebuild")
        );
        assert_eq!(heavy("xcodebuild -version"), None);
        assert_eq!(heavy("xcrun simctl list devices"), None);
        assert_eq!(heavy("citrus-lane mac-xcode -- 'xcodebuild build'"), None);
        assert_eq!(heavy("grep -rn xcodebuild scripts/"), None);
        assert_eq!(heavy("cat telenok/scripts/ship.sh | head"), None);
        assert_eq!(heavy("git log --oneline"), None);
        assert_eq!(
            heavy("echo '{\"command\":\"PATH=/usr/bin xcodebuild test\"}' | jq ."),
            None
        );
        assert_eq!(
            heavy("git commit -m 'run xcodebuild test via ship.sh'"),
            None
        );
        assert_eq!(
            heavy("python3 - <<'EOF'\nrun('sh -c \"/usr/bin/xcodebuild build\"')\nEOF\nls"),
            None
        );
        assert_eq!(
            heavy("sh -c 'cd t && /usr/bin/xcodebuild build'").as_deref(),
            Some("xcodebuild")
        );
        assert_eq!(
            heavy("bash -c \"scripts/ship.sh --release\"").as_deref(),
            Some("ship.sh")
        );
        // A bare call goes through the shim, which takes the lane.
        assert_eq!(heavy_with("timeout 590 xcodebuild test", &all), None);
        assert_eq!(heavy_with("xcrun simctl boot X", &all), None);
        assert_eq!(
            heavy_with("/usr/bin/xcodebuild build", &all).as_deref(),
            Some("xcodebuild")
        );
        assert_eq!(
            heavy_with("PATH=/usr/bin:/bin xcodebuild build", &all).as_deref(),
            Some("xcodebuild")
        );
    }

    #[test]
    fn a_build_around_the_shims_is_found() {
        let found = |command: &str| build_outside(command);
        for (command, what) in [
            ("./gradlew assembleDebug", "gradlew assembleDebug"),
            (
                "cd app && ./gradlew --offline :app:test",
                "gradlew :app:test",
            ),
            ("gradle build", "gradle build"),
            (
                "./gradlew -p android assembleRelease",
                "gradlew assembleRelease",
            ),
            ("./gradlew tasks assembleDebug", "gradlew assembleDebug"),
            ("command ninja -C out", "ninja out"),
            (
                "./gradlew > build.log assembleDebug",
                "gradlew assembleDebug",
            ),
            ("./gradlew -p $(pwd)/android assembleRelease", "gradlew $"),
            (
                "./gradlew -Pversion=${V} assembleRelease",
                "gradlew -Pversion=$",
            ),
            ("~/.cargo/bin/cargo +1.98 test -p x", "cargo test"),
            (
                "PATH=/usr/bin:$HOME/.cargo/bin cargo clippy",
                "cargo clippy",
            ),
            ("/usr/bin/swift build", "swift build"),
            ("bash -c './gradlew bundleRelease'", "gradlew bundleRelease"),
            ("ninja -C out", "ninja out"),
            ("cmake --build out", "cmake out"),
        ] {
            assert_eq!(found(command).as_deref(), Some(what), "{command}");
        }
        for command in [
            // The shim takes the lane.
            "cargo test -p x",
            "swift build",
            "./gradlew --version",
            "./gradlew --stop",
            "./gradlew tasks",
            "./gradlew -p android tasks",
            "./gradlew -q :app:dependencies --configuration releaseRuntimeClasspath",
            "./gradlew tasks --group build > tasks.txt 2>&1 | head",
            "command -v ninja",
            "command -v gradle ninja",
            "~/.cargo/bin/cargo fmt --all --check",
            "ninja --version",
            "cmake -S . -B out",
            "citrus lane run heavy -- ./gradlew assembleDebug",
            "bin/citrus batch run android-apk",
            "grep -rn gradlew scripts",
            "git commit -m './gradlew build'",
            "cat > run.sh <<'E'\n./gradlew build\nE",
        ] {
            assert_eq!(found(command), None, "{command}");
        }
    }

    #[test]
    fn a_gradle_client_outside_the_lanes_is_named() {
        let wrapper = "/usr/bin/java -Xmx64m -classpath /p/gradle/wrapper/gradle-wrapper.jar org.gradle.wrapper.GradleWrapperMain assembleDebug";
        assert_eq!(heavy_process(wrapper, 0.0), Some("gradle"));
        let daemon = "/usr/bin/java org.gradle.launcher.daemon.bootstrap.GradleDaemon 9.2";
        assert_eq!(heavy_process(daemon, 90.0), None);
        assert_eq!(heavy_process("/usr/bin/java -jar server.jar", 90.0), None);
    }

    #[test]
    fn what_citrus_or_the_compile_cache_started_went_around_nothing() {
        for (command, parent, by) in [
            ("/opt/homebrew/bin/sccache", 1, Some("sccache")),
            // A client: its build is asked, not the cache.
            ("sccache /rust/bin/rustc --crate-name x", 700, None),
            (
                "/lib/40c5a23e/citrus agent --text --slots 4",
                1,
                Some("citrus"),
            ),
            ("/cache/bin/citrus-40c5a23e run --local", 1, Some("citrus")),
            ("citrus --text run rust", 1, Some("citrus")),
            ("citrus budget run -- claude", 1, None),
            ("citrus do web-build", 1, None),
            ("citrus --profile run do web-build", 1, None),
            ("citrus quiet 20 -- cargo bench", 1, Some("citrus")),
            ("citrus-wrapper run", 1, None),
            ("/bin/zsh -c cargo build", 1, None),
        ] {
            assert_eq!(starter(command, parent), by, "{command}");
        }
    }

    #[test]
    fn text_written_to_a_file_is_not_a_command() {
        let kept = |command: &str| without_written_text(command).contains("simctl boot");
        assert!(!kept("cat > notes.md <<'E'\nxcrun simctl boot X\nE\nls"));
        assert!(!kept("cat <<E > \"a.json\"\nsimctl boot X\nE"));
        // A script is run later, and a shell runs it now.
        assert!(kept("cat > run.sh <<'E'\nxcrun simctl boot X\nE"));
        assert!(kept("bash <<'E'\nxcrun simctl boot X\nE"));
        assert!(kept("cat > notes.md <<'E'\ntext\nE\nxcrun simctl boot X"));
    }

    #[test]
    fn a_holder_without_its_process_frees_the_lane_in_seconds() {
        isolate();
        let dir = tempfile::tempdir().unwrap();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60"]);
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().unwrap();
        let mut queue = Queue {
            lane: "x".into(),
            ttl: 0,
            path: dir.path().join("x.json"),
            _lock: File::create(dir.path().join("x.lock")).unwrap(),
            entries: vec![entry("orphan", 0, 1.0, true)],
        };
        queue.entries[0].pid = 999_999;
        queue.entries[0].child = i64::from(child.id());
        // It beat a moment ago: maybe it is only being replaced.
        queue.entries[0].beat = now();
        queue.prune();
        assert_eq!(queue.entries.len(), 1);
        assert!(child.try_wait().unwrap().is_none());
        queue.entries[0].beat = now() - ORPHAN - 1.0;
        queue.prune();
        assert!(queue.entries.is_empty());
        // Its command ended with it.
        assert!(!child.wait().unwrap().success());
    }

    #[test]
    fn a_running_entry_shows_what_it_uses() {
        let mut entry = entry("build", 0, now(), true);
        assert!(!describe_entry(&entry).contains("GiB"));
        entry.memory_mib = Some(3277);
        entry.cores = Some(4.06);
        assert!(describe_entry(&entry).contains(" · 3.2 GiB, 4.1 cores"));
        // One process went on, one ended, one started.
        let before = BTreeMap::from([(1, 10.0), (2, 50.0)]);
        let after = BTreeMap::from([(1, 15.0), (3, 5.0)]);
        assert_eq!(cores_between(&before, &after, 5.0), 2.0);
    }

    /// Releases and launchd jobs run `citrus lane run` in a session of its own,
    /// with no terminal and no parent left: only its own process counts.
    #[test]
    fn a_detached_holder_keeps_its_lane() {
        isolate();
        let dir = tempfile::tempdir().unwrap();
        // The shell that started it ends at once; the holder goes on without it.
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 60 >/dev/null 2>&1 & echo $!"]);
        // SAFETY: setsid is async-signal-safe and touches no parent state.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut command, || {
                libc::setsid();
                Ok(())
            });
        }
        let output = command.output().unwrap();
        let pid: i64 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap();
        let mut queue = Queue {
            lane: "x".into(),
            ttl: 0,
            path: dir.path().join("x.json"),
            _lock: File::create(dir.path().join("x.lock")).unwrap(),
            entries: vec![entry("detached", 0, 1.0, true)],
        };
        queue.entries[0].pid = pid;
        queue.entries[0].child = pid;
        // Late beats of a busy Mac are no reason either, nor is the lane's
        // limit: a live holder keeps that itself.
        queue.ttl = 3600;
        let mut kept = true;
        for silent in [ORPHAN * 3.0, STALE * 3.0] {
            queue.entries[0].beat = now() - silent;
            queue.entries[0].started = Some(now() - 3600.0 - STALE - 60.0);
            queue.prune();
            kept &= queue.entries.len() == 1 && alive(pid);
        }
        // Between its start and the first beat with the command's pid.
        queue.entries[0].child = 0;
        queue.prune();
        kept &= queue.entries.len() == 1;
        // One that only waits is not worth a wait of the others.
        let mut waiter = entry("waiter", 0, 2.0, false);
        waiter.beat = now() - STALE - 1.0;
        queue.entries.push(waiter);
        queue.prune();
        kept &= queue.entries.len() == 1;
        // Silent for good: it hangs, and the lane goes on.
        queue.entries[0].beat = now() - SILENT - 1.0;
        queue.prune();
        let freed = queue.entries.is_empty();
        // But never by its own look, after a sleep of the Mac.
        let mut own = entry("own", 0, 1.0, true);
        own.beat = now() - SILENT * 4.0;
        queue.entries.push(own);
        queue.prune();
        kept &= queue.entries.len() == 1;
        // SAFETY: the process this test started.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        assert!(kept);
        assert!(freed);
    }

    #[test]
    fn the_hook_denies_with_the_lane_command() {
        isolate();
        let (code, output) = hook(
            r#"{"tool_name":"Bash","tool_input":{"command":"/usr/bin/xcodebuild build -scheme T"}}"#,
        );
        assert_eq!(code, 0);
        let value: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["hookSpecificOutput"]["permissionDecision"], "deny");
        assert!(
            value["hookSpecificOutput"]["permissionDecisionReason"]
                .as_str()
                .unwrap()
                .contains("citrus-lane mac-xcode -- '/usr/bin/xcodebuild build -scheme T'")
        );
        let (_, output) = hook(r#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#);
        assert!(output.is_empty());
        let (_, output) = hook(
            r#"{"tool_name":"Bash","tool_input":{"command":"cat tasks/*.output | grep GiB"}}"#,
        );
        assert!(
            output.contains("deny") && output.contains("tail -n 100"),
            "{output}"
        );
        assert!(!violations(0.0).is_empty());
    }

    #[test]
    fn a_dead_process_leaves_the_queue_and_is_recorded() {
        isolate();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        let mut dead = entry("dead", 0, 1.0, true);
        dead.pid = 999_999;
        let fresh = entry("alive", 0, 2.0, false);
        let mut stale = entry("stale", 0, 3.0, false);
        stale.beat = now() - STALE - 1.0;
        let lock = File::create(dir.path().join("x.lock")).unwrap();
        let mut queue = Queue {
            lane: "x".into(),
            ttl: 0,
            path,
            _lock: lock,
            entries: vec![dead, fresh, stale],
        };
        queue.prune();
        let left: Vec<&str> = queue
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(left, ["alive"]);
        let lost = history(0.0)
            .into_iter()
            .filter(|item| item.lane == "x" && item.outcome == "lost")
            .count();
        assert_eq!(lost, 2);
    }

    #[test]
    fn the_sweep_keeps_a_command_to_its_own_limit() {
        isolate();
        let dir = tempfile::tempdir().unwrap();
        // 70 minutes in: past the lane's hour, inside a release's two.
        let running = |id: &str, priority: i32| {
            let mut entry = entry(id, priority, 1.0, true);
            entry.started = Some(now() - 4200.0);
            // A live holder of this machine keeps the limit itself.
            entry.host = "elsewhere".into();
            entry
        };
        let mut queue = Queue {
            lane: "heavy".into(),
            ttl: 3600,
            path: dir.path().join("heavy.json"),
            _lock: File::create(dir.path().join("heavy.lock")).unwrap(),
            entries: vec![
                running("release", RELEASE),
                running("bundle", MERGE_QUEUE),
                running("check", 0),
            ],
        };
        queue.prune();
        let left: Vec<&str> = queue
            .entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(left, ["release", "bundle"]);
    }

    #[test]
    fn the_priority_marker_lives_exactly_while_an_owner_build_needs_it() {
        let dir = isolate();
        let marker = dir.join("marker-prio");
        let foreign = dir.join("foreign-prio");
        sync_policy(&[
            Policy {
                name: "mk".into(),
                capacity: 1,
                legacy_priority: Some(marker.to_string_lossy().into_owned()),
                ..Policy::default()
            },
            Policy {
                name: "mk-foreign".into(),
                capacity: 1,
                legacy_priority: Some(foreign.to_string_lossy().into_owned()),
                ..Policy::default()
            },
        ]);
        let mut queue = Queue::open("mk").unwrap();
        queue.entries.push(entry("running-check", 0, 1.0, true));
        queue.entries.push(entry("owner", OWNER_BUILD, 2.0, false));
        queue.save().unwrap();
        drop(queue);
        let text = std::fs::read_to_string(&marker).unwrap();
        assert!(text.starts_with("citrus lane mk pid="), "{text}");

        // The owner build starts: nobody waits any more, the marker goes.
        let mut queue = Queue::open("mk").unwrap();
        queue.entries.retain(|entry| entry.id != "running-check");
        queue.find("owner").unwrap().started = Some(now());
        queue.save().unwrap();
        drop(queue);
        assert!(!marker.exists(), "no waiting owner build, no marker");

        // A killed waiter (dead pid) leaves the queue and its marker with it.
        let mut queue = Queue::open("mk").unwrap();
        queue.entries.clear();
        let mut dead = entry("killed-owner", OWNER_BUILD, 3.0, false);
        dead.pid = 999_999;
        queue.entries.push(dead);
        queue.save().unwrap();
        drop(queue);
        assert!(marker.exists());
        let queue = Queue::open("mk").unwrap();
        assert!(queue.entries.is_empty());
        drop(queue);
        assert!(!marker.exists(), "a dead writer's marker is removed");

        // A marker some other tool wrote is not ours to remove.
        std::fs::write(&foreign, "ship.sh\n").unwrap();
        drop(Queue::open("mk-foreign").unwrap());
        assert!(foreign.exists());
    }

    #[test]
    fn a_lane_runs_the_command_and_records_its_times() {
        isolate();
        // Exercise the fixed priorities even when the suite itself is queued.
        let code = run_at_priority(
            &Request {
                lane: "test-run",
                priority: 0,
                label: Some("true"),
                command: &["true".to_owned()],
                quiet: true,
                perf: false,
                exclusive: false,
                device: false,
                disk: Default::default(),
            },
            None,
        )
        .unwrap();
        assert_eq!(code, 0);
        let code = run_at_priority(
            &Request {
                lane: "test-run",
                priority: 30,
                label: Some("exit 3"),
                command: &["exit 3".to_owned()],
                quiet: true,
                perf: false,
                exclusive: false,
                device: false,
                disk: Default::default(),
            },
            None,
        )
        .unwrap();
        assert_eq!(code, 3);
        assert!(
            entries("test-run").unwrap().is_empty(),
            "nothing stays in the lane"
        );
        let times = times(0.0);
        assert!(
            times
                .iter()
                .any(|row| row.lane == "test-run" && row.priority == "owner-build")
        );
        assert!(
            times
                .iter()
                .any(|row| row.lane == "test-run" && row.priority == "agent-check")
        );
    }
}
