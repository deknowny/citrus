//! Scheduling decisions of the Mac pool agent, the Mac lanes and the merge
//! queue as pure functions of what each one sees. `pool::serve`,
//! `lanes::run_at_priority` and `queue::work` measure the machine and call
//! these; the case matrix (`sched_matrix`) runs the same functions on a
//! virtual clock, so a case there is the production rule, not a copy.
//!
//! Rules (each one is a case of the matrix, docs/design/scheduling.md):
//! - A held Xcode lock (`--pause-while-locked`) stops only checks that use
//!   Xcode (`swift`, `sim`). Docker, Cargo and other checks keep running under
//!   memory admission; CPU headroom only decides whether more than one runs.
//! - A Docker check needs the Mac lease, or a healthy memory sample when a
//!   lane holds the lease. Docker work that waited [`TURN_WAIT_SECONDS`] queues
//!   for the lease: the next lane holder lets one pool batch go first.
//! - A release waiting in a Mac lane keeps the Mac lease for itself; the pool
//!   still runs what does not take the lease.
//! - Whenever the agent takes less than it could, it says why (`status`).
use crate::lanes::{MERGE_QUEUE, RELEASE};

/// Classes that use Xcode and the simulator: they need the Xcode lock.
pub const LOCK_CLASSES: &[&str] = &["swift", "sim"];
/// Pool Docker work older than this queues for the Mac lease (seconds).
pub const TURN_WAIT_SECONDS: u32 = 300;
/// A Docker check may run beside a lane holder without the Mac lease when
/// memory is healthy: no paging, this much free, and this share of memory free.
pub const BESIDE_MIN_AVAILABLE_GIB: u64 = 6;
pub const BESIDE_MIN_FREE_PERCENT: u8 = 35;
/// Pool work below the merge queue gains one level (10) per this many seconds
/// of waiting, up to [`AGED_CAP`]: an agent check never waits behind an
/// endless stream of integrate runs, and nothing ages past the merge queue.
pub const AGING_SECONDS: i64 = 1800;
pub const AGED_CAP: i32 = MERGE_QUEUE - 1;
/// An agent-check or integrate lane waiter that waited this long leaves the
/// lane (outcome `expired`, exit 75): a waiter of a gone session never holds a
/// place for a day. Owner builds and above never expire.
pub const LANE_WAIT_LIMIT_SECONDS: f64 = 4.0 * 3600.0;
/// The heavy lane's time limit when the project sets none (seconds).
pub const HEAVY_TTL_SECONDS: u64 = 3600;
/// A release or merge-queue command's limit in the heavy lane: a slow Mac must not throw away an
/// almost finished build (21.12: `garvis-backend` was stopped at minute 60).
pub const RELEASE_TTL_SECONDS: u64 = 2 * HEAVY_TTL_SECONDS;
/// While a release builds on this Mac nothing heavy starts beside it, at most
/// this long per build step: a stuck release does not idle the pool.
pub const RELEASE_QUIET_SECONDS: f64 = 3600.0;
/// Between two steps of one release the Mac stays its own.
pub const RELEASE_STEP_GAP_SECONDS: u64 = 60;
/// Above this 1-minute load a Mac starts nothing heavy but releases, also
/// with cores idle (owner 23.12: a simulator beside a release, load 800).
pub const LOAD_LIMIT: f64 = 60.0;
/// After this long above [`LOAD_LIMIT`] the merge queue gets one check at a
/// time and the machine's keeper is told what takes it.
pub const OVERLOAD_RELIEF_SECONDS: f64 = 600.0;
/// A dip under the limit shorter than this does not end an overload.
const OVERLOAD_CALM_SECONDS: f64 = 120.0;
const OVERLOAD_ALERT_EVERY: f64 = 3600.0;
/// The note of a device that waits; such a waiter holds nobody back.
pub const DEVICE_WAIT: &str = "waiting for the Mac before a device: ";
/// Free space the heavy lane needs on local volumes (GiB).
pub const HEAVY_DISK_GIB: u64 = 16;
pub const TRIM_BELOW_GIB: u64 = HEAVY_DISK_GIB + 4;
/// Two trees only with room for the second to fill its trimmed build cache: at the limit
/// above it would be emptied and filled in turns (25.12).
pub const TWO_TREES_GIB: u64 = TRIM_BELOW_GIB + 8;
/// The note of a waiter short of the free space it asked for itself
/// ([`DiskLimits`]); such a waiter holds nobody back. "waiting for": builds
/// that do not know it leave it out of the turn on the Mac lease.
pub const DISK_WAIT: &str = "waiting for disk: ";
/// Looks in a row under `--disk-stop` that stop a command, 2 seconds apart
/// (`lanes::MEMORY_LOOK`): about 10 seconds. A linker's temporary files or a
/// copy that is deleted at once are gone by then, and a build that writes
/// 300 MB/s takes 3 GiB meanwhile, far less than the limits asked for. Memory
/// has two looks because a Mac out of it panics within seconds.
pub const DISK_STOP_LOOKS: u32 = 5;
/// Branches merged into one batch at most.
pub const BATCH_CAP: usize = 8;
/// Pool agents unseen this long are shown as gone (seconds).
pub const AGENT_GONE_SECONDS: i64 = 3600;

/// The memory sample as admission sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Memory {
    pub available_gib: u64,
    /// Physical memory (GiB; 0 when unknown).
    pub total_gib: u64,
    pub free_percent: u8,
    pub paging: bool,
    /// `admission::Memory::blocked`: no ordinary work starts.
    pub blocked: Option<&'static str>,
}

impl Memory {
    pub fn of(m: &crate::admission::Memory) -> Memory {
        Memory {
            available_gib: m.available_gib,
            // A sample written by an older Citrus has no total.
            total_gib: if m.total_gib > 0 {
                m.total_gib
            } else {
                crate::admission::total_gib()
            },
            free_percent: m.pressure_free_percent,
            paging: m.paging(),
            blocked: m.blocked(),
        }
    }

    /// Free memory as macOS counts it: vm_stat's free and inactive pages
    /// understate it (compressed memory), the pressure share does not.
    pub fn effective_gib(&self) -> u64 {
        self.available_gib
            .max(self.total_gib * u64::from(self.free_percent) / 100)
    }

    /// A Docker check may run beside a lane holder without the Mac lease:
    /// memory not under pressure, and free memory (as macOS counts it) for a
    /// Docker check. A few pageouts are not pressure (14.12: 1.3/s with 39%
    /// free kept 91 Docker checks waiting); sustained paging is (`blocked`).
    pub fn room_beside(&self) -> bool {
        self.blocked.is_none()
            && self.effective_gib() >= BESIDE_MIN_AVAILABLE_GIB
            && self.free_percent >= BESIDE_MIN_FREE_PERCENT
    }
}

/// What the pool agent sees at the top of its loop.
#[derive(Clone, Debug, Default)]
pub struct AgentView {
    pub resource_budget: bool,
    /// A Mac with memory admission (`admission::managed`).
    pub mac: bool,
    pub cpus: usize,
    pub slots: usize,
    pub free: usize,
    /// Slots the governor allows.
    pub allowed: usize,
    pub disk_short: Option<String>,
    /// A heavy-lane waiter is short of [`HEAVY_DISK_GIB`].
    pub heavy_disk_waiting: bool,
    /// A command of a Mac lane is short of the space it asked for itself.
    pub own_disk_waiting: bool,
    /// Free space on the cache disk (GiB).
    pub disk_free_gib: Option<u64>,
    /// Label of a release waiting in a Mac lane.
    pub release_waiting: Option<String>,
    /// `None` on a Mac: the sample is unavailable.
    pub memory: Option<Memory>,
    /// The Xcode lock another process holds.
    pub lock_held: Option<String>,
    /// The locks the agent pauses on (`--pause-while-locked`), for messages.
    pub pause_paths: String,
    /// The agent holds the Xcode lock itself (its handoff turn).
    pub lease: bool,
    pub handoff_pending: bool,
    /// One entry per running batch: whether it is the locked lane's own build.
    pub workers_lock_lane: Vec<bool>,
    /// `--locked-min-idle-cpus`, `--locked-min-free-gib`.
    pub headroom: Option<(u32, u64)>,
    pub load: Option<f64>,
    /// Cores that stood idle on average for ten seconds beside the held lock,
    /// none of them taken by a check of the last minute.
    pub idle_cores: Option<f64>,
    pub free_memory_gib: Option<u64>,
    /// The agent holds the Mac lease (taken for this turn or by its turn).
    pub mac_lease: bool,
    /// A lane holder has the Mac lease.
    pub mac_lease_holder: Option<String>,
    pub mac_turn_pending: bool,
    /// Queued work that needs the Xcode lock waited past `--lock-wait-seconds`.
    pub aged_lock_work: bool,
    /// Queued Docker work waited past [`TURN_WAIT_SECONDS`].
    pub aged_docker_work: bool,
    /// A `lane run --perf` measurement runs on this machine (its label).
    pub perf_holder: Option<String>,
    /// An exclusive Mac lane is running (its label).
    pub exclusive_holder: Option<String>,
    /// A release builds in the heavy lane of this machine (its label).
    pub release_building: Option<String>,
    /// The overload is long, and no check let through for that runs.
    pub overload_relief: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Turn {
    /// Checks to claim now (0: none this turn).
    pub limit: usize,
    pub min_priority: i32,
    /// Classes this turn may take (`None`: any).
    pub classes: Option<Vec<&'static str>>,
    /// After a long overload: one merge queue check of these classes, if the
    /// turn itself took nothing.
    pub relief: Option<Vec<&'static str>>,
    /// Image runs go native (the agent runs beside a held lock).
    pub low_priority: bool,
    /// Queue for the Xcode lock (a turn for work that needs it).
    pub queue_lock: bool,
    /// Queue for the Mac lease (a turn for Docker work).
    pub queue_mac_turn: bool,
    /// Cancel a pending turn (a release or memory pressure came first).
    pub cancel_turns: bool,
    /// Trim caches now.
    pub trim: bool,
    /// Keep the Mac lease taken for this turn (Docker may be claimed with it).
    pub keep_mac_lease: bool,
    /// Why the agent takes less than its free slots ("" when it takes all).
    pub status: String,
}

fn all_classes() -> Vec<&'static str> {
    crate::admission::CLASSES.iter().map(|(c, _)| *c).collect()
}

fn weight(class: &str) -> u64 {
    crate::admission::CLASSES
        .iter()
        .find(|(c, _)| *c == class)
        .map_or(3, |(_, w)| *w)
}

/// The pool agent's turn.
pub fn agent_turn(v: &AgentView) -> Turn {
    let mut turn = Turn {
        min_priority: i32::MIN,
        ..Turn::default()
    };
    let mut why: Vec<String> = Vec::new();
    if let Some(short) = &v.disk_short {
        turn.trim = true;
        turn.cancel_turns = true;
        turn.status = format!("{short}; trimming caches, taking no checks");
        return turn;
    }
    if v.heavy_disk_waiting {
        turn.trim = true;
        why.push(format!(
            "heavy lane needs {HEAVY_DISK_GIB} GiB free; trimming caches"
        ));
    } else if v.own_disk_waiting {
        turn.trim = true;
        why.push("a lane command waits for the disk it asked for; trimming caches".into());
    } else if v.disk_free_gib.is_some_and(|free| free < TRIM_BELOW_GIB) {
        turn.trim = true;
        why.push(format!(
            "{} GiB free, under {TRIM_BELOW_GIB} (heavy needs {HEAVY_DISK_GIB}); trimming caches",
            v.disk_free_gib.unwrap_or_default()
        ));
    }
    if let Some(holder) = &v.exclusive_holder {
        turn.cancel_turns = true;
        why.push(format!(
            "exclusive Mac lane {holder}: no new checks, running ones finish"
        ));
        turn.status = why.join("; ");
        return turn;
    }
    // A measurement wants the machine quiet: no new checks, pending turns
    // cancelled, running checks finish. `lanes::PERF_MAX_SECONDS` bounds it,
    // so a forgotten one cannot idle the pool the way a forgotten
    // `pool drain` did (12.12, 14.12).
    if let Some(perf) = &v.perf_holder {
        turn.cancel_turns = true;
        why.push(format!(
            "perf measurement {perf}: no new checks, running ones finish"
        ));
        turn.status = why.join("; ");
        return turn;
    }
    let pressure = if v.mac {
        v.memory
            .map_or(Some("memory sample unavailable"), |m| m.blocked)
    } else {
        None
    };
    let in_use = v.slots - v.free;
    let mut limit = v.free.min(v.allowed.saturating_sub(in_use));
    if limit < v.free {
        why.push(format!(
            "governor allows {} of {} slots",
            v.allowed, v.slots
        ));
    }
    if let Some(p) = pressure {
        turn.cancel_turns = true;
        if v.resource_budget {
            turn.status = p.into();
            return turn;
        }
        turn.min_priority = RELEASE;
        why.push(format!("{p}: release checks only"));
    }
    // 21.12: garvis took 64 minutes instead of 13-19 beside pool checks (load 48
    // on 11 cores). Running checks finish; new ones go to the MacBook or wait.
    if let Some(release) = &v.release_building {
        turn.min_priority = RELEASE;
        why.push(format!(
            "release {release} builds here: release checks only"
        ));
    }
    let overloaded = overloaded(v.load).filter(|_| v.mac);
    if let Some(why_load) = &overloaded {
        turn.min_priority = RELEASE;
        // A turn on a lock for work that may not start only holds others up.
        turn.cancel_turns = true;
        why.push(format!("{why_load}: release checks only"));
    }
    let locked = v.lock_held.as_deref().filter(|_| !v.lease);
    let mut classes = if v.resource_budget {
        crate::resource_budget::CLASSES.to_vec()
    } else if v.mac {
        all_classes()
    } else {
        Vec::new()
    };
    // Without Mac classes the agent waits out its own lock turn entirely, as
    // before: a turn queued, running or just released stops other claims.
    if !v.mac && v.handoff_pending && !v.lease && !v.pause_paths.is_empty() {
        turn.limit = 0;
        turn.low_priority = true;
        turn.status = format!("queued for flock on {}", v.pause_paths);
        return turn;
    }
    if let Some(path) = locked
        && !v.mac
    {
        // Without check classes (no Mac admission) any check may need the
        // lock: pause, and give work that waited its threshold a turn, as
        // before. One more check may still go beside the agent's own build.
        turn.low_priority = true;
        if pressure.is_none() && !v.handoff_pending && v.aged_lock_work && limit > 0 {
            turn.queue_lock = true;
        }
        if v.handoff_pending || turn.queue_lock {
            turn.limit = 0;
            turn.status = format!("queued for flock on {path}");
            return turn;
        }
        let allows = v.headroom.is_some_and(|(idle, free_gib)| {
            v.workers_lock_lane.iter().all(|own| *own)
                && v.load.is_some_and(|load| {
                    load.is_finite() && load >= 0.0 && v.cpus as f64 - load >= f64::from(idle)
                })
                && v.free_memory_gib.is_some_and(|free| free >= free_gib)
        });
        if !allows {
            turn.limit = 0;
            turn.status = format!("paused while {path} is held");
            return turn;
        }
        limit = limit.min(1);
    } else if let Some(path) = locked {
        turn.low_priority = true;
        classes.retain(|c| !LOCK_CLASSES.contains(c));
        // Work that needs the lock gets a turn; the rest does not wait for it.
        if pressure.is_none()
            && overloaded.is_none()
            && !v.handoff_pending
            && v.aged_lock_work
            && limit > 0
        {
            turn.queue_lock = true;
        }
        let extra = v.workers_lock_lane.iter().filter(|own| !**own).count();
        let cpu_ok = v.resource_budget
            || v.headroom.is_none_or(|(idle, free_gib)| {
                v.load.is_some_and(|load| {
                    load.is_finite() && load >= 0.0 && v.cpus as f64 - load >= f64::from(idle)
                }) && v.free_memory_gib.is_some_and(|free| free >= free_gib)
            });
        // 23.12: at a load of 35-50 the line above never holds, also with cores
        // idle. One more check at a time: the next one waits for a new look.
        let idle_ok = v.headroom.is_some_and(|(idle, free_gib)| {
            v.idle_cores.is_some_and(|cores| cores >= f64::from(idle))
                && v.free_memory_gib.is_some_and(|free| free >= free_gib)
        });
        if !cpu_ok && idle_ok && extra > 0 {
            limit = limit.min(1);
            why.push(format!(
                "{path} is held: Xcode checks wait, others start one by one on idle cores"
            ));
        } else if !cpu_ok {
            // One check always goes on beside the lock; more need idle CPUs.
            limit = limit.min(1usize.saturating_sub(extra));
            why.push(format!(
                "{path} is held: Xcode checks wait, one other check at a time (CPU busy)"
            ));
        } else {
            why.push(format!("{path} is held: Xcode checks wait, others run"));
        }
    }
    if v.resource_budget {
        turn.keep_mac_lease = v.mac_lease && v.release_waiting.is_none();
        if !turn.keep_mac_lease {
            classes.retain(|class| !crate::resource_budget::heavy(class));
        }
        turn.classes = Some(classes);
    } else if v.mac {
        // Docker: with the Mac lease, or beside a lane holder on healthy memory.
        let beside = v.memory.is_some_and(|m| m.room_beside());
        let lease = v.mac_lease && v.release_waiting.is_none();
        turn.keep_mac_lease = lease;
        if !lease && !beside {
            classes.retain(|c| *c != "docker");
            let holder = if let Some(release) = &v.release_waiting {
                format!("Mac lease reserved for release {release}")
            } else if let Some(lane) = &v.mac_lease_holder {
                format!("Mac lease held by {lane}")
            } else {
                "Mac lease held by this agent's Docker batch".to_owned()
            };
            // A turn is taken only from a lane holder: queued behind its own
            // batch, the agent kept the turn and every lane out (14.12).
            if v.aged_docker_work
                && v.mac_lease_holder.is_some()
                && v.release_waiting.is_none()
                && pressure.is_none()
                && overloaded.is_none()
                && !v.mac_turn_pending
                && limit > 0
            {
                turn.queue_mac_turn = true;
                why.push(format!("{holder}: Docker checks queued for the next turn"));
            } else {
                why.push(format!("{holder}: Docker checks wait"));
            }
        }
        if let Some(m) = v.memory {
            let max = classes.iter().map(|c| weight(c)).max();
            if let Some(max) = max {
                // The sample already leaves out what running checks use: the
                // checks that fit are those the free memory holds now, without
                // taking the running ones off again (13.12: one check at a time
                // on the 18 GiB Mac). One check always goes when none runs.
                let fits = (m.effective_gib() / max) as usize;
                let fits = if in_use == 0 { fits.max(1) } else { fits };
                if fits == 0 && limit > 0 {
                    limit = 1;
                    turn.min_priority = RELEASE;
                    why.push(format!(
                        "memory: {} GiB free, a check needs {max}: release checks only",
                        m.effective_gib()
                    ));
                } else {
                    limit = limit.min(fits);
                }
            }
        }
        turn.classes = Some(classes);
    }
    // The last slot stays for delivery (aged agent checks count as integrate).
    if !v.resource_budget && v.slots > 1 && v.free == 1 && turn.min_priority < 10 {
        turn.min_priority = 10;
        why.push("last slot kept for integrate and above".into());
    }
    if v.handoff_pending {
        why.push(format!(
            "queued for flock on {}",
            v.lock_held.as_deref().unwrap_or("the Xcode lock")
        ));
    }
    if overloaded.is_some()
        && v.overload_relief
        && limit > 0
        && pressure.is_none()
        && v.release_building.is_none()
        && v.release_waiting.is_none()
    {
        let mut light = turn.classes.clone().unwrap_or_default();
        light.retain(|class| !matches!(*class, "heavy" | "sim" | "swift" | "docker"));
        turn.relief = Some(light);
        why.push("over 10 minutes: one merge queue check at a time".into());
    }
    turn.limit = limit;
    turn.status = why.join("; ");
    turn
}

/// What a lane waiter that is first in its lane sees.
#[derive(Clone, Debug, Default)]
pub struct LaneView {
    pub mac: bool,
    pub lane: String,
    pub priority: i32,
    pub class: String,
    /// `class` is the command's class as in heavy (`admission::class`).
    /// It is the first waiter that may start (`Queue::may_start`).
    pub first: bool,
    pub release_waiting_elsewhere: bool,
    /// A release builds in the heavy lane now (its label).
    pub release_building: Option<String>,
    /// A quiet window of this machine that does not let the command through.
    pub quiet: Option<String>,
    pub backlog: Option<String>,
    pub memory_blocked: Option<&'static str>,
    pub cpu_short: bool,
    /// The load of the Mac, for a command it may hold back.
    pub load: Option<f64>,
    /// Why this command's device must not boot now ([`device_wait`]).
    pub device_wait: Option<String>,
    pub disk_short: bool,
    /// Why the command's own limit keeps it waiting ([`DiskLimits::wait`]).
    pub own_disk: Option<String>,
    pub owner_waiting: bool,
    pub mac_lease_free: bool,
    pub legacy_lock_free: bool,
    pub waited: f64,
}

/// Whether a heavy-lane command takes the Xcode lock (`lanes::xcode_lock_class`).
pub fn heavy_takes_xcode_lock(class: &str) -> bool {
    crate::lanes::xcode_lock_class(class)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Gate {
    Go,
    Wait(String),
    /// Leave the lane: waited past [`LANE_WAIT_LIMIT_SECONDS`].
    Expire,
}

/// Why nothing heavy starts at this load. Rounded up: 60.2 reads "61 > 60".
pub fn overloaded(load: Option<f64>) -> Option<String> {
    load.filter(|load| *load > LOAD_LIMIT)
        .map(|load| format!("load {:.0} > {LOAD_LIMIT:.0}", load.ceil()))
}

/// How long this machine has been over [`LOAD_LIMIT`].
#[derive(Debug, Default)]
pub struct Overload {
    since: Option<f64>,
    last_over: f64,
    alerted: Option<f64>,
}

impl Overload {
    /// Whether the overload has lasted [`OVERLOAD_RELIEF_SECONDS`].
    pub fn look(&mut self, load: Option<f64>, at: f64) -> bool {
        if overloaded(load).is_some() {
            self.since.get_or_insert(at);
            self.last_over = at;
        } else if at - self.last_over >= OVERLOAD_CALM_SECONDS {
            *self = Self::default();
        }
        self.since
            .is_some_and(|since| at - since >= OVERLOAD_RELIEF_SECONDS)
    }

    /// Whether to tell the keeper now: once as the relief starts, then hourly.
    pub fn alert(&mut self, long: bool, at: f64) -> bool {
        let due = long
            && self
                .alerted
                .is_none_or(|last| at - last >= OVERLOAD_ALERT_EVERY);
        if due {
            self.alerted = Some(at);
        }
        due
    }
}

/// How the reason names the build a device waits for. Until 24.12 it did not say
/// what kind: such a note may mean any command of `heavy`, which holds no lock.
const XCODE_BUILD: &str = "Xcode build ";

/// Whether a device with this note waits only for a running Xcode build. That
/// build holds the Mac lock, so the device is next for the lock like any other
/// waiter of a Mac lane; behind a release or a load it is not.
pub fn waits_for_build(note: &str) -> bool {
    note.strip_prefix(DEVICE_WAIT)
        .is_some_and(|why| why.starts_with(XCODE_BUILD))
}

/// Why a simulator or an emulator does not boot now: a release, an Xcode
/// build, another heavy command, or the load.
pub fn device_wait(
    release: Option<&str>,
    build: Option<&str>,
    load: Option<f64>,
) -> Option<String> {
    let why = release
        .map(|label| format!("release {label}"))
        .or_else(|| build.map(|label| format!("{XCODE_BUILD}{label}")))
        .or_else(|| overloaded(load))?;
    Some(format!("{DEVICE_WAIT}{why}"))
}

/// Free space one lane command asked for (`lane run --disk-free`,
/// `--disk-stop`), GiB. It adds to the floor of the heavy lane
/// ([`HEAVY_DISK_GIB`]): both must hold, so the larger one decides.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DiskLimits {
    free: Option<u64>,
    stop: Option<u64>,
}

/// Free bytes on the volumes of the working directory and of home; None where
/// they cannot be read.
pub type DiskFree = [Option<u64>; 2];

/// GiB with one digit, rounded down: 21.96 must not read "22.0, needs 22".
fn gib_down(bytes: u64) -> f64 {
    (bytes.saturating_mul(10) >> 30) as f64 / 10.0
}

impl DiskLimits {
    pub fn new(free: Option<u64>, stop: Option<u64>) -> Result<Self, String> {
        if let (Some(free), Some(stop)) = (free, stop)
            && stop > free
        {
            return Err(format!(
                "--disk-stop {stop} is over --disk-free {free}: the command would be stopped as soon as it starts"
            ));
        }
        Ok(Self { free, stop })
    }

    pub fn any(&self) -> bool {
        self.free.is_some() || self.stop.is_some()
    }

    /// Why the command does not start now. `--disk-stop` alone is a floor for
    /// the start too. Unreadable space keeps the gate closed.
    pub fn wait(&self, free: DiskFree) -> Option<String> {
        let need = self.free.max(self.stop)?;
        let [Some(cwd), Some(home)] = free else {
            return Some(format!(
                "{DISK_WAIT}free space cannot be read, needs {need} GiB on the worktree and home volumes"
            ));
        };
        let free = cwd.min(home);
        (free < need << 30).then(|| {
            format!(
                "{DISK_WAIT}{:.1} GiB free, needs {need} GiB on the worktree and home volumes",
                gib_down(free)
            )
        })
    }
}

/// A running command's looks at the free space.
#[derive(Debug, Default)]
pub struct DiskWatch {
    low: u32,
}

impl DiskWatch {
    /// Why the command must stop: [`DISK_STOP_LOOKS`] in a row found less than
    /// `--disk-stop`. Space that cannot be read stops nothing (the command may
    /// have removed its own directory): the other volume decides.
    pub fn look(&mut self, limits: &DiskLimits, free: DiskFree) -> Option<String> {
        let low = limits
            .stop
            .zip(free.into_iter().flatten().min())
            .filter(|(stop, free)| *free < stop << 30);
        self.low = if low.is_some() { self.low + 1 } else { 0 };
        low.filter(|_| self.low >= DISK_STOP_LOOKS)
            .map(|(stop, free)| {
                format!(
                    "has {:.1} GiB of disk left, under its --disk-stop {stop}",
                    gib_down(free)
                )
            })
    }
}

/// The gate of a lane waiter (`lanes::run_at_priority`).
pub fn lane_gate(v: &LaneView) -> Gate {
    if v.priority < 30 && v.waited >= LANE_WAIT_LIMIT_SECONDS {
        return Gate::Expire;
    }
    if let Some(quiet) = &v.quiet {
        return Gate::Wait(quiet.clone());
    }
    // Before any lock is tried, at every priority: the caller asked for it.
    if let Some(why) = &v.own_disk {
        return Gate::Wait(why.clone());
    }
    if v.priority < RELEASE
        && let Some(why) = &v.device_wait
    {
        return Gate::Wait(why.clone());
    }
    let mut blocked: Option<String> =
        if v.mac && v.priority < RELEASE && v.release_waiting_elsewhere {
            Some("Mac lease reserved for a waiting release".into())
        } else if let Some(release) = v
            .release_building
            .as_ref()
            .filter(|_| v.priority < 30 && matches!(v.lane.as_str(), "heavy" | "mac-xcode"))
        {
            // "waiting for": it does not contend for the Mac lease meanwhile.
            Some(format!("waiting for the release build {release}"))
        } else {
            v.backlog.clone()
        };
    if v.first
        && !v.mac
        && matches!(
            v.lane.as_str(),
            crate::browser::LANE | crate::browser::CHROME_LANE | crate::devices::ANDROID_LANE
        )
        && v.priority < RELEASE
        && blocked.is_none()
    {
        blocked = v.memory_blocked.map(str::to_owned);
    }
    if v.first && v.mac && blocked.is_none() {
        let priority_free = v.priority >= RELEASE;
        blocked = if !priority_free && v.memory_blocked.is_some() {
            v.memory_blocked.map(str::to_owned)
        } else if let Some(why) = overloaded(v.load).filter(|_| v.lane == "heavy" && !priority_free)
        {
            Some(why)
        } else if v.lane == "heavy" && !priority_free && v.cpu_short {
            Some("CPU headroom (needs two idle cores on the Mac)".into())
        } else if v.lane == "heavy" && v.disk_short {
            Some(format!(
                "disk headroom (needs {HEAVY_DISK_GIB} GiB free on the worktree and home volumes)"
            ))
        } else if v.lane == "heavy" && v.owner_waiting {
            Some("higher-priority iOS waiter".into())
        } else if !v.mac_lease_free {
            Some("Mac build or simulator active".into())
        } else if !v.legacy_lock_free
            && (!matches!(v.lane.as_str(), "heavy" | "mac-sim") || heavy_takes_xcode_lock(&v.class))
        {
            Some("waits for the legacy lock".into())
        } else {
            None
        };
    }
    match blocked {
        None if v.first => Gate::Go,
        None => Gate::Wait(String::new()),
        Some(why) => Gate::Wait(why),
    }
}

/// A check that usually takes no longer is cheap; one that takes longer is
/// heavy ([`result_lost`]).
pub const CHEAP_SECONDS: f64 = 120.0;

/// Whether a heavy check's result is worth nothing once a cheap check of the
/// same run has failed (lead 21.12: a run red by `rust.fmt` held two places of
/// four for two hours). A pass is reused while the files the check reads stay
/// the same, so it is lost only when the fix changes one of them. `fault`: the
/// run's changed files the failed check reads; `named`: those its output names.
/// Without a name every candidate must be read, or the pass may survive.
pub fn result_lost(
    fault: &[String],
    named: &[String],
    cached: bool,
    reads: impl Fn(&str) -> bool,
) -> bool {
    if !cached {
        return true;
    }
    if named.is_empty() {
        return !fault.is_empty() && fault.iter().all(|path| reads(path));
    }
    named.iter().any(|path| reads(path))
}

#[test]
fn a_heavy_result_is_lost_only_when_the_fix_changes_what_it_reads() {
    let paths = |list: &[&str]| -> Vec<String> { list.iter().map(|p| (*p).to_owned()).collect() };
    let rust = |path: &str| path.ends_with(".rs");
    let fault = paths(&["crates/a/src/lib.rs", "docs/a.md"]);
    // rust.fmt names the file it wants changed; the unit tests read it.
    assert!(result_lost(&fault, &fault[..1], true, rust));
    // A broken link in the docs: the tests' pass is still good after the fix.
    assert!(!result_lost(&fault, &fault[1..], true, rust));
    // Nothing named: only when every candidate is read.
    assert!(!result_lost(&fault, &[], true, rust));
    assert!(result_lost(&fault[..1], &[], true, rust));
    // Nothing changed that the failed check reads (a broken machine): keep.
    assert!(!result_lost(&[], &[], true, rust));
    // A pass that is never reused is run again after any fix.
    assert!(result_lost(&[], &[], false, rust));
}

/// Pool claim order: the effective priority of a run that waited `age` seconds
/// (the matrix's model of [`effective_priority_sql`]).
#[cfg_attr(not(test), allow(dead_code))]
pub fn effective_priority(priority: i32, age_seconds: i64) -> i32 {
    let priority = if priority == 20 { RELEASE } else { priority };
    if priority >= MERGE_QUEUE {
        return priority;
    }
    (priority + 10 * (age_seconds.max(0) / AGING_SECONDS) as i32).min(AGED_CAP.max(priority))
}

/// The same rule in SQL for `pool::claim` (`r` is `citrus.runs`).
pub fn effective_priority_sql() -> String {
    format!(
        "(case when r.priority = 20 then {RELEASE} when r.priority >= {MERGE_QUEUE} then r.priority
          else greatest(r.priority, least({AGED_CAP}, r.priority + 10 * floor(extract(epoch from now() - r.created) / {AGING_SECONDS})::int)) end)"
    )
}

/// A queued branch as the merge queue batches it.
#[derive(Clone, Debug, PartialEq)]
pub struct Queued {
    #[cfg_attr(not(test), allow(dead_code))]
    pub id: String,
    pub base: String,
    /// The product it changes: its release units, else "".
    pub product: String,
    /// It changes only the CI's own configuration (`.citrus/`: the pin of a
    /// Citrus fix): it goes first, alone with other such entries.
    pub urgent: bool,
}

/// The next batch (OD-360: ready changes are checked once together): every
/// queued entry of the oldest one's base up to `cap`, the oldest one's product
/// first and each product contiguous, so halving a red batch splits products
/// apart before it splits a product.
pub fn pick_batch(queued: &[Queued], cap: usize) -> Vec<usize> {
    // A fix of the delivery itself never waits behind the backlog it unblocks
    // (13.12: the pin of the queue-add fix was 16th in line).
    if let Some(first) = queued.iter().find(|q| q.urgent) {
        return (0..queued.len())
            .filter(|i| queued[*i].urgent && queued[*i].base == first.base)
            .take(cap.max(1))
            .collect();
    }
    let Some(first) = queued.first() else {
        return Vec::new();
    };
    let mut picked: Vec<usize> = (0..queued.len())
        .filter(|i| queued[*i].base == first.base)
        .collect();
    // Products in order of their oldest entry, the first entry's product first.
    let mut order: Vec<&str> = Vec::new();
    for i in &picked {
        if !order.contains(&queued[*i].product.as_str()) {
            order.push(&queued[*i].product);
        }
    }
    picked.sort_by_key(|i| {
        (
            order
                .iter()
                .position(|p| *p == queued[*i].product)
                .unwrap_or(usize::MAX),
            *i,
        )
    });
    picked.truncate(cap.max(1));
    picked
}

/// A waiting entry is light when each check its change needs usually passes within this.
pub const LIGHT_SECONDS: i64 = 180;

/// A light entry goes beside a heavy batch while the checks the heavy one then passes again
/// on the moved base are quick in total: those both need, and those of the heavy batch whose
/// passes are never reused. In the week before 23.12 a bound of zero would have kept four of
/// five such PRs waiting for `docs.lint`.
pub const REPEAT_SECONDS: i64 = 60;

/// `repeated`: the usual seconds of the checks to pass again, `None` when unknown.
pub fn may_go_beside(repeated: &[Option<i64>], bound: i64) -> bool {
    repeated
        .iter()
        .try_fold(0, |sum, seconds| seconds.map(|seconds| sum + seconds))
        .is_some_and(|sum| sum <= bound)
}

/// What the merge queue checked last.
#[derive(Clone, Debug, PartialEq)]
pub struct LastBatch {
    pub light: bool,
    /// Its entries that wait again without a verdict (its processor stopped).
    pub interrupted: Vec<usize>,
}

/// Which waiting entries the next batch is picked from (`light[i]`: entry i needs only quick
/// checks). Light entries do not wait for the builds of heavy ones: they go first and among
/// themselves, then a heavy batch has its turn, so neither side starves. An interrupted batch
/// goes on with the same entries: what it proved may have changed their weight meanwhile.
/// 22.12: 50 light PRs waited 39 minutes (p90 six hours) for 3 minutes of checks.
pub fn weight_turn(light: &[bool], last: Option<LastBatch>) -> Vec<usize> {
    let turn = match last {
        Some(last) if !last.interrupted.is_empty() => return last.interrupted,
        Some(last) => !last.light,
        None => true,
    };
    let picked: Vec<usize> = (0..light.len()).filter(|i| light[*i] == turn).collect();
    if picked.is_empty() {
        (0..light.len()).collect()
    } else {
        picked
    }
}

/// After a red batch: the one entry to eject without halving, when exactly one
/// entry's changes select the failed checks (`touches[i]`: the checks entry i
/// selects on its own). `None`: halve as before (several or none touch them,
/// or the batch failed outside a check).
pub fn eject_by_inputs(failed: &[String], touches: &[Vec<String>]) -> Option<usize> {
    if failed.is_empty() {
        return None;
    }
    let culprits: Vec<usize> = touches
        .iter()
        .enumerate()
        .filter(|(_, selected)| failed.iter().any(|check| selected.contains(check)))
        .map(|(i, _)| i)
        .collect();
    match culprits.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// An error of the state database itself (gone, restarted, refusing), not of
/// the batch: the queue waits for it instead of failing the branches.
pub fn transient_store_error(text: &str) -> bool {
    [
        "terminating connection",
        "connection closed",
        "connection refused",
        "no pg_hba.conf entry",
        "the database system is shutting down",
        "the database system is starting up",
        "server closed the connection",
        "connect to the pool",
        "broken pipe",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// `gh` or git said that GitHub, or the way to it, is gone for a while, and nothing about the PR.
pub fn github_is_away(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    [
        "http 5",
        "returned error: 5",
        "http 429",
        "rate limit",
        "bad credentials",
        "error connecting to",
        "failed to connect",
        "could not resolve host",
        "no such host",
        "network is unreachable",
        "no route to host",
        "connection refused",
        "connection reset",
        "connection closed",
        "connection timed out",
        "operation timed out",
        "i/o timeout",
        "handshake timeout",
        "deadline exceeded",
        "unexpected eof",
        "early eof",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outage_of_github_is_told_from_its_answer_about_the_pull_request() {
        for away in [
            "gh: Server Error (HTTP 502)",
            "gh: API rate limit exceeded for user ID 1. (HTTP 403)",
            "error connecting to api.github.com\ncheck your internet connection",
            "Get \"https://api.github.com/x\": dial tcp: lookup api.github.com: no such host",
            "net/http: TLS handshake timeout",
            "fatal: unable to access 'https://github.com/o/r/': The requested URL returned error: 503",
            "ssh: Could not resolve hostname github.com: nodename nor servname provided",
        ] {
            assert!(github_is_away(away), "{away}");
        }
        for answer in [
            "gh: Not Found (HTTP 404)",
            "gh: Pull Request is not mergeable (HTTP 405)",
            "gh: Head branch was modified. Review and try the merge again. (HTTP 409)",
            "gh: Validation Failed (HTTP 422)",
            "git merge failed: CONFLICT (content): Merge conflict in src/a.rs",
        ] {
            assert!(!github_is_away(answer), "{answer}");
        }
    }

    #[test]
    fn light_entries_go_first_and_then_heavy_ones_have_their_turn() {
        let stopped = |light, interrupted: &[usize]| {
            Some(LastBatch {
                light,
                interrupted: interrupted.to_vec(),
            })
        };
        let last = |light| stopped(light, &[]);
        let mixed = [false, true, false, true];
        assert_eq!(weight_turn(&mixed, None), [1, 3]);
        assert_eq!(weight_turn(&mixed, last(false)), [1, 3]);
        assert_eq!(weight_turn(&mixed, last(true)), [0, 2]);
        // A stopped processor resumes the batch it was checking, whatever its entries weigh now.
        assert_eq!(weight_turn(&mixed, stopped(false, &[0, 1])), [0, 1]);
        assert_eq!(weight_turn(&mixed, stopped(true, &[0, 1])), [0, 1]);
        // Nothing of that weight waits: whoever does.
        assert_eq!(weight_turn(&[false, false], None), [0, 1]);
        assert_eq!(weight_turn(&[true, true], last(true)), [0, 1]);
        assert!(weight_turn(&[], None).is_empty());
    }

    #[test]
    fn a_light_entry_goes_beside_a_heavy_batch_only_while_repeated_checks_are_quick() {
        let beside = |repeated: &[Option<i64>]| may_go_beside(repeated, REPEAT_SECONDS);
        assert!(beside(&[]));
        assert!(beside(&[Some(12), Some(3)]));
        assert!(beside(&[Some(REPEAT_SECONDS)]));
        assert!(!beside(&[Some(REPEAT_SECONDS), Some(1)]));
        assert!(!beside(&[Some(1), None]));
    }

    #[test]
    fn an_exclusive_mac_lane_pauses_all_new_pool_claims() {
        let view = AgentView {
            mac: true,
            slots: 4,
            free: 4,
            allowed: 4,
            mac_lease: true,
            exclusive_holder: Some("App Store (mac-xcode)".into()),
            ..AgentView::default()
        };
        let turn = agent_turn(&view);
        assert!(turn.cancel_turns);
        assert_eq!(turn.limit, 0);
        assert!(!turn.keep_mac_lease);
        assert!(turn.status.contains("App Store"));
        assert!(
            agent_turn(&AgentView {
                exclusive_holder: None,
                ..view
            })
            .limit
                > 0
        );
    }

    #[test]
    fn idle_cores_let_one_more_check_run_beside_the_xcode_lock() {
        let view = AgentView {
            mac: true,
            cpus: 11,
            slots: 4,
            free: 3,
            allowed: 4,
            memory: Some(Memory {
                available_gib: 12,
                total_gib: 18,
                free_percent: 60,
                ..Memory::default()
            }),
            lock_held: Some("/tmp/xc.lock".into()),
            workers_lock_lane: vec![false],
            headroom: Some((6, 3)),
            load: Some(45.0),
            free_memory_gib: Some(12),
            ..AgentView::default()
        };
        let limit = |idle_cores, free_memory_gib| {
            agent_turn(&AgentView {
                idle_cores,
                free_memory_gib: Some(free_memory_gib),
                ..view.clone()
            })
            .limit
        };
        assert_eq!(limit(None, 12), 0, "not measured: the load decides");
        assert_eq!(limit(Some(5.9), 12), 0);
        assert_eq!(limit(Some(6.0), 12), 1);
        assert_eq!(limit(Some(9.0), 12), 1, "one by one");
        assert_eq!(limit(Some(9.0), 2), 0, "memory is asked as before");
    }

    /// 21.12: `garvis-backend` built for 64 minutes beside pool checks.
    #[test]
    fn a_release_build_keeps_new_heavy_work_off_its_mac() {
        let view = AgentView {
            mac: true,
            cpus: 11,
            slots: 4,
            free: 3,
            allowed: 4,
            memory: Some(Memory {
                available_gib: 12,
                total_gib: 18,
                free_percent: 60,
                ..Memory::default()
            }),
            release_building: Some("garvis-backend OCI".into()),
            ..AgentView::default()
        };
        let turn = agent_turn(&view);
        assert_eq!(turn.min_priority, RELEASE);
        assert!(turn.limit > 0, "the release's own checks still start");
        assert!(turn.status.contains("garvis-backend OCI"));
        let after = agent_turn(&AgentView {
            release_building: None,
            ..view
        });
        assert!(after.min_priority < RELEASE);

        let waiter = |lane: &str, priority| LaneView {
            mac: true,
            lane: lane.into(),
            priority,
            first: true,
            mac_lease_free: true,
            legacy_lock_free: true,
            release_building: Some("garvis-backend OCI".into()),
            ..LaneView::default()
        };
        assert!(matches!(lane_gate(&waiter("heavy", 0)), Gate::Wait(_)));
        assert!(matches!(lane_gate(&waiter("mac-xcode", 10)), Gate::Wait(_)));
        // Another part of the release and the owner's own build go on.
        assert_eq!(lane_gate(&waiter("heavy", RELEASE)), Gate::Go);
        assert_eq!(lane_gate(&waiter("mac-xcode", 30)), Gate::Go);
    }

    /// Owner 23.12: load 800, a simulator booted beside a release.
    #[test]
    fn an_overloaded_mac_starts_only_releases() {
        let waiter = |lane: &str, priority, load| LaneView {
            mac: true,
            lane: lane.into(),
            priority,
            first: true,
            mac_lease_free: true,
            legacy_lock_free: true,
            load: Some(load),
            ..LaneView::default()
        };
        assert_eq!(
            lane_gate(&waiter("heavy", 0, 84.6)),
            Gate::Wait("load 85 > 60".into())
        );
        assert_eq!(
            lane_gate(&waiter("heavy", MERGE_QUEUE, 60.2)),
            Gate::Wait("load 61 > 60".into())
        );
        assert_eq!(lane_gate(&waiter("heavy", 0, 60.0)), Gate::Go);
        assert_eq!(lane_gate(&waiter("heavy", RELEASE, 800.0)), Gate::Go);
        assert_eq!(lane_gate(&waiter("mac-xcode", 0, 85.0)), Gate::Go);

        let view = AgentView {
            mac: true,
            cpus: 11,
            slots: 4,
            free: 3,
            allowed: 4,
            memory: Some(Memory {
                available_gib: 12,
                total_gib: 18,
                free_percent: 60,
                ..Memory::default()
            }),
            idle_cores: Some(9.0),
            aged_docker_work: true,
            mac_lease_holder: Some("ios".into()),
            load: Some(84.6),
            ..AgentView::default()
        };
        let turn = agent_turn(&view);
        assert_eq!(turn.min_priority, RELEASE);
        assert!(turn.limit > 0, "a release's own checks still start");
        assert!(turn.cancel_turns && !turn.queue_mac_turn && !turn.queue_lock);
        assert!(turn.status.contains("load 85 > 60"), "{}", turn.status);
        assert_eq!(turn.relief, None);

        // Lead 23.12: after ten minutes the merge queue gets one check at a time.
        let long = AgentView {
            overload_relief: true,
            ..view.clone()
        };
        let relief = agent_turn(&long);
        assert_eq!(relief.min_priority, RELEASE, "the turn itself stays shut");
        let classes = relief.relief.unwrap();
        assert!(classes.contains(&"cargo"));
        for heavy in ["heavy", "sim", "swift", "docker"] {
            assert!(!classes.contains(&heavy), "{heavy}");
        }
        for beside_release in [
            AgentView {
                release_building: Some("garvis".into()),
                ..long.clone()
            },
            AgentView {
                release_waiting: Some("garvis".into()),
                ..long
            },
        ] {
            assert_eq!(agent_turn(&beside_release).relief, None);
        }
        let calm = agent_turn(&AgentView {
            load: Some(59.0),
            ..view
        });
        assert!(calm.min_priority < RELEASE && !calm.cancel_turns);
    }

    #[test]
    fn a_long_overload_is_told_once_an_hour_and_a_short_dip_does_not_end_it() {
        let mut overload = Overload::default();
        let mut look = |load: f64, at: f64| {
            let long = overload.look(Some(load), at);
            (long, overload.alert(long, at))
        };
        assert_eq!(look(90.0, 1000.0), (false, false));
        assert_eq!(look(90.0, 1500.0), (false, false));
        assert_eq!(look(55.0, 1550.0), (false, false), "a dip");
        assert_eq!(look(90.0, 1600.0), (true, true));
        assert_eq!(look(90.0, 1601.0), (true, false));
        assert_eq!(look(90.0, 5200.0), (true, true), "an hour later");
        assert_eq!(look(40.0, 5330.0), (false, false), "it is over");
        assert_eq!(look(90.0, 5340.0), (false, false), "and counts anew");
    }

    #[test]
    fn a_device_waits_for_releases_builds_and_the_load() {
        let why = |release, build, load| device_wait(release, build, Some(load));
        assert_eq!(why(None, None, 60.0), None);
        for (wait, reason) in [
            (
                why(Some("garvis"), Some("gradle in heavy"), 90.0),
                "release garvis",
            ),
            (why(None, Some("gradle in heavy"), 90.0), "gradle in heavy"),
            (why(None, None, 84.6), "load 85 > 60"),
        ] {
            let wait = wait.unwrap();
            assert!(wait.ends_with(reason), "{wait}");
            // Android's lane is no Mac lane, and the place in line is no matter.
            for (lane, mac) in [("mac-sim", true), ("android-emu", false)] {
                let view = |priority| LaneView {
                    mac,
                    lane: lane.into(),
                    priority,
                    first: true,
                    mac_lease_free: true,
                    legacy_lock_free: true,
                    device_wait: Some(wait.clone()),
                    ..LaneView::default()
                };
                assert_eq!(lane_gate(&view(30)), Gate::Wait(wait.clone()));
                assert_eq!(lane_gate(&view(RELEASE)), Gate::Go);
                let short = LaneView {
                    device_wait: None,
                    memory_blocked: Some("no memory"),
                    ..view(30)
                };
                assert_eq!(lane_gate(&short), Gate::Wait("no memory".into()));
            }
        }
    }

    const GIB: u64 = 1 << 30;

    #[test]
    fn a_command_waits_for_the_disk_it_asked_for() {
        let limits = |free, stop| DiskLimits::new(free, stop).unwrap();
        let both = |gib: u64| [Some(gib * GIB), Some(gib * GIB)];
        let ios = limits(Some(22), Some(15));
        assert_eq!(ios.wait(both(22)), None);
        // The fuller volume decides, and the number never reads as enough.
        assert_eq!(
            ios.wait([Some(400 * GIB), Some(22 * GIB - 1)]).unwrap(),
            "waiting for disk: 21.9 GiB free, needs 22 GiB on the worktree and home volumes"
        );
        assert!(ios.wait([Some(400 * GIB), None]).is_some());
        // Under --disk-stop alone it would be stopped at once.
        assert!(limits(None, Some(15)).wait(both(14)).is_some());
        assert_eq!(limits(None, Some(15)).wait(both(15)), None);
        // Without the flags nothing is asked.
        assert!(!DiskLimits::default().any());
        assert_eq!(DiskLimits::default().wait([None, None]), None);

        assert!(DiskLimits::new(Some(15), Some(15)).is_ok());
        let error = DiskLimits::new(Some(15), Some(16)).unwrap_err();
        assert!(
            error.contains("--disk-stop 16 is over --disk-free 15"),
            "{error}"
        );
    }

    #[test]
    fn the_pool_trims_for_a_command_that_waits_for_its_disk() {
        let turn = |own_disk_waiting| {
            agent_turn(&AgentView {
                own_disk_waiting,
                // Above the agent's own threshold.
                disk_free_gib: Some(TRIM_BELOW_GIB + 1),
                slots: 2,
                free: 2,
                allowed: 2,
                ..AgentView::default()
            })
        };
        assert!(!turn(false).trim);
        assert!(turn(true).trim);
        assert!(turn(true).status.contains("waits for the disk"));
        assert_eq!(turn(true).limit, turn(false).limit, "checks go on");
    }

    #[test]
    fn a_short_dip_of_the_disk_does_not_stop_a_command() {
        let limits = DiskLimits::new(Some(22), Some(15)).unwrap();
        let low = [Some(14 * GIB), Some(400 * GIB)];
        let fine = [Some(15 * GIB), Some(400 * GIB)];
        let mut watch = DiskWatch::default();
        for free in [fine, [None, None]] {
            for _ in 1..DISK_STOP_LOOKS {
                assert_eq!(watch.look(&limits, low), None);
            }
            // The next look finds room, or nothing: the count starts again.
            assert_eq!(watch.look(&limits, free), None);
        }
        for _ in 1..DISK_STOP_LOOKS {
            assert_eq!(watch.look(&limits, low), None);
        }
        assert_eq!(
            watch.look(&limits, low).unwrap(),
            "has 14.0 GiB of disk left, under its --disk-stop 15"
        );
        // Its directory is gone: home still counts.
        assert!(watch.look(&limits, [None, Some(GIB)]).is_some());
        for unlimited in [
            DiskLimits::default(),
            DiskLimits::new(Some(22), None).unwrap(),
        ] {
            let mut watch = DiskWatch::default();
            for _ in 0..2 * DISK_STOP_LOOKS {
                assert_eq!(watch.look(&unlimited, [Some(0), Some(0)]), None);
            }
        }
    }

    #[test]
    fn the_larger_of_the_two_disk_floors_decides() {
        let view = |own_disk: Option<&str>, disk_short| LaneView {
            mac: true,
            lane: "heavy".into(),
            priority: RELEASE,
            first: true,
            mac_lease_free: true,
            legacy_lock_free: true,
            own_disk: own_disk.map(str::to_owned),
            disk_short,
            ..LaneView::default()
        };
        assert_eq!(lane_gate(&view(None, false)), Gate::Go);
        // 18 GiB free: enough for the lane, not for the command.
        assert_eq!(
            lane_gate(&view(Some("own"), false)),
            Gate::Wait("own".into())
        );
        // 12 GiB free, the command asked for 10: the lane's floor holds.
        assert!(matches!(lane_gate(&view(None, true)),
            Gate::Wait(why) if why.starts_with("disk headroom")));
        // A command behind a full lane says what it lacks too.
        let behind = LaneView {
            first: false,
            ..view(Some("own"), false)
        };
        assert_eq!(lane_gate(&behind), Gate::Wait("own".into()));
    }

    /// 22.12: jobs of the heavy lane started beside a call measurement.
    #[test]
    fn a_quiet_window_stops_every_lane() {
        for (lane, priority) in [
            ("heavy", 0),
            ("mac-sim", 30),
            ("heavy", RELEASE),
            ("android", 0),
        ] {
            let view = LaneView {
                mac: lane != "android",
                lane: lane.into(),
                priority,
                first: true,
                mac_lease_free: true,
                legacy_lock_free: true,
                quiet: Some("quiet window: calls".into()),
                ..LaneView::default()
            };
            assert_eq!(lane_gate(&view), Gate::Wait("quiet window: calls".into()));
            assert_eq!(
                lane_gate(&LaneView {
                    quiet: None,
                    ..view
                }),
                Gate::Go
            );
        }
    }
}
