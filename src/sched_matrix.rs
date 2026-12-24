//! Case matrix of Citrus task organisation on a virtual clock
//! (docs/design/scheduling-matrix.md). One case: a Mac (CPU, memory, disk),
//! the pool agent `machome`, the Mac lanes, the Xcode lock and the Mac lease,
//! pool jobs and lane waiters; the agent and the lanes decide with the
//! production functions of `crate::sched` (policy `Now`) or with a replica of
//! the code before this change (policy `Before`). Time is virtual (5 s steps),
//! nothing is random: a case gives the same numbers every run.
//!
//! `cargo test sched_matrix -- --nocapture` prints one `MATRIX` line per case
//! with both policies; every case asserts its criterion under `Now`.
use crate::kernel::rules;
use crate::lanes::{MERGE_QUEUE, RELEASE};
use crate::sched::{self, AgentView, Gate, LaneView, Memory, Turn};

const STEP: i64 = 5;
const XC: &str = "/tmp/telenok-xc-build.lock";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Policy {
    Before,
    Now,
}

#[derive(Clone, Debug)]
pub struct Job {
    pub name: &'static str,
    pub class: &'static str,
    pub priority: i32,
    pub created: i64,
    pub duration: i64,
    /// Only a Mac with Xcode can take it (`macos`).
    pub macos: bool,
    /// Labels no agent here offers (`linux` native only): never claimable.
    pub unservable: bool,
    pub claimed: Option<i64>,
    pub done: Option<i64>,
}

pub fn job(
    name: &'static str,
    class: &'static str,
    priority: i32,
    created: i64,
    duration: i64,
) -> Job {
    Job {
        name,
        class,
        priority,
        created,
        duration,
        macos: matches!(class, "swift" | "sim"),
        unservable: false,
        claimed: None,
        done: None,
    }
}

#[derive(Clone, Debug)]
pub struct Waiter {
    pub name: &'static str,
    pub lane: &'static str,
    pub priority: i32,
    pub class: &'static str,
    pub enqueued: i64,
    pub duration: i64,
    /// The process lives until then (a dead one leaves on the next look).
    pub alive_until: i64,
    /// Alive but nobody waits for its result (a gone agent session).
    pub orphan: bool,
    pub started: Option<i64>,
    pub ended: Option<i64>,
    pub outcome: &'static str,
    /// `lane run --perf`.
    pub perf: bool,
}

pub fn waiter(
    name: &'static str,
    lane: &'static str,
    priority: i32,
    class: &'static str,
    enqueued: i64,
    duration: i64,
) -> Waiter {
    Waiter {
        name,
        lane,
        priority,
        class,
        enqueued,
        duration,
        alive_until: i64::MAX,
        orphan: false,
        started: None,
        ended: None,
        outcome: "",
        perf: false,
    }
}

#[derive(Clone, Debug)]
pub struct Case {
    pub id: &'static str,
    pub title: &'static str,
    pub horizon: i64,
    pub slots: usize,
    pub cpus: usize,
    pub mem_total: u64,
    /// Memory used outside Citrus (GiB).
    pub base_used: u64,
    pub base_load: f64,
    pub disk_free: u64,
    /// The agent's own disk floor (`CITRUS_AGENT_MIN_FREE_GIB`).
    pub agent_floor: u64,
    pub jobs: Vec<Job>,
    pub waiters: Vec<Waiter>,
    /// A process outside Citrus holds the Xcode lock until this time.
    pub outside_lock_until: i64,
    pub delivery_backlog: bool,
    pub governor_allowed: Option<usize>,
    pub headroom: Option<(u32, u64)>,
    /// The memory sample is unavailable.
    pub no_memory_sample: bool,
    /// A few pageouts per second with plenty of memory free (13.12: 1.9/s, 61%).
    pub light_paging: bool,
    /// The agent is drained.
    pub draining: bool,
}

pub fn case(id: &'static str, title: &'static str) -> Case {
    Case {
        id,
        title,
        horizon: 4 * 3600,
        slots: 3,
        cpus: 11,
        mem_total: 18,
        base_used: 6,
        base_load: 2.0,
        disk_free: 60,
        agent_floor: 22,
        jobs: Vec::new(),
        waiters: Vec::new(),
        outside_lock_until: 0,
        delivery_backlog: false,
        governor_allowed: None,
        headroom: Some((6, 3)),
        no_memory_sample: false,
        light_paging: false,
        draining: false,
    }
}

#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// Seconds from creation to claim per job (None: never claimed).
    pub job_wait: Vec<(&'static str, Option<i64>)>,
    pub lane_wait: Vec<(&'static str, Option<i64>, &'static str)>,
    /// Steps where the agent had a free slot and claimable work, claimed
    /// nothing and said nothing (seconds).
    pub silent: i64,
    /// Seconds the agent could have taken work (free slot, work fits its
    /// labels and the memory) but took none.
    pub idle_with_work: i64,
    pub peak_memory_used: u64,
    pub statuses: Vec<String>,
    /// Two Xcode users at once (must never happen).
    pub xcode_overlap: bool,
    pub ends: i64,
}

impl Outcome {
    pub fn job(&self, name: &str) -> Option<i64> {
        self.job_wait
            .iter()
            .find(|(n, _)| *n == name)
            .and_then(|(_, w)| *w)
    }
    pub fn lane(&self, name: &str) -> Option<i64> {
        self.lane_wait
            .iter()
            .find(|(n, _, _)| *n == name)
            .and_then(|(_, w, _)| *w)
    }
    pub fn lane_outcome(&self, name: &str) -> &'static str {
        self.lane_wait
            .iter()
            .find(|(n, _, _)| *n == name)
            .map_or("", |(_, _, o)| *o)
    }
    pub fn max_job_wait(&self) -> Option<i64> {
        self.job_wait
            .iter()
            .map(|(_, w)| *w)
            .try_fold(0, |m, w| w.map(|w| m.max(w)))
    }
    pub fn said(&self, text: &str) -> bool {
        self.statuses.iter().any(|s| s.contains(text))
    }
}

fn mem_weight(class: &str) -> u64 {
    crate::admission::CLASSES
        .iter()
        .find(|(c, _)| *c == class)
        .map_or(3, |(_, w)| *w)
}

fn cpu_weight(class: &str) -> f64 {
    match class {
        "swift" => 8.0,
        "cargo" => 6.0,
        "docker" => 3.0,
        "sim" => 2.0,
        _ => 4.0,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Holder {
    Lane(usize),
    PoolTurn,
}

struct Running {
    job: usize,
    until: i64,
    own_lock: bool,
    mac_turn: bool,
    with_lease: bool,
}

// ------------------------------------------------------------ the code before

/// `pool::serve` before this change, decision for decision.
fn turn_before(v: &AgentView, aged_any: bool) -> Turn {
    let mut t = Turn {
        min_priority: i32::MIN,
        ..Turn::default()
    };
    if v.disk_short.is_some() {
        t.trim = true;
        t.cancel_turns = true;
        // The throttle line lived until the next heartbeat (10 s): silent.
        t.status = if v.lock_held.is_some() {
            "flock handoff deferred while disk is low".into()
        } else {
            String::new()
        };
        return t;
    }
    let pressure = if v.mac {
        v.memory
            .map_or(Some("memory sample unavailable"), |m| m.blocked)
    } else {
        None
    };
    let release_reserved = v.release_waiting.is_some() || pressure.is_some();
    if release_reserved {
        t.cancel_turns = true;
    }
    let locked = v.lock_held.as_deref().filter(|_| !v.lease);
    if let Some(path) = locked {
        if !release_reserved
            && !v.handoff_pending
            && v.workers_lock_lane.is_empty()
            && v.allowed > 0
            && aged_any
        {
            t.queue_lock = true;
        }
        if v.handoff_pending || t.queue_lock {
            t.status = format!("queued for flock on {path} (pool work waited 900s)");
            return t;
        }
        let allows = v.headroom.is_some_and(|(idle, free_gib)| {
            v.workers_lock_lane.is_empty()
                && v.load.is_some_and(|l| v.cpus as f64 - l >= f64::from(idle))
                && v.free_memory_gib.is_some_and(|f| f >= free_gib)
        });
        if !allows {
            t.status = format!("paused while {path} is held");
            return t;
        }
    }
    t.status = pressure.unwrap_or_default().into();
    let in_use = v.slots - v.free;
    let mut limit = v.free.min(v.allowed.saturating_sub(in_use));
    if locked.is_some() {
        limit = limit.min(1);
        t.low_priority = true;
    }
    let lease = v.mac && limit > 0 && locked.is_none() && v.mac_lease;
    t.keep_mac_lease = lease;
    let mut release_only = release_reserved;
    if v.mac {
        let classes: Vec<&'static str> = crate::admission::CLASSES
            .iter()
            .map(|(c, _)| *c)
            .filter(|c| *c != "docker" || lease)
            .collect();
        if let Some(m) = v.memory
            && let Some(max) = classes.iter().map(|c| mem_weight(c)).max()
        {
            let capacity = if m.paging {
                1
            } else {
                (m.available_gib / max).max(1) as usize
            };
            if capacity <= in_use && limit > 0 {
                limit = 1;
                release_only = true;
            } else {
                limit = limit.min(capacity.saturating_sub(in_use));
            }
        }
        t.classes = Some(classes);
    }
    t.min_priority = if release_only {
        RELEASE
    } else if v.slots > 1 && v.free == 1 {
        10
    } else {
        i32::MIN
    };
    t.limit = limit;
    t
}

/// `lanes::run_at_priority`'s gate before this change.
fn gate_before(v: &LaneView) -> Gate {
    let mut blocked: Option<String> =
        if v.mac && v.priority < RELEASE && v.release_waiting_elsewhere {
            Some("Mac lease reserved for a waiting release".into())
        } else {
            v.backlog.clone()
        };
    if v.first && v.mac && blocked.is_none() {
        let pf = v.priority >= RELEASE;
        blocked = if !pf && v.memory_blocked.is_some() {
            v.memory_blocked.map(str::to_owned)
        } else if v.lane == "heavy" && !pf && v.cpu_short {
            Some("CPU headroom".into())
        } else if v.lane == "heavy" && v.disk_short {
            Some("disk headroom".into())
        } else if v.lane == "heavy" && v.owner_waiting {
            Some("higher-priority iOS waiter".into())
        } else if !v.mac_lease_free {
            Some("Mac build or simulator active".into())
        } else if !v.legacy_lock_free {
            Some("waits for the legacy lock".into())
        } else {
            None
        };
    }
    match blocked {
        None if v.first => Gate::Go,
        None => Gate::Wait(String::new()),
        Some(w) => Gate::Wait(w),
    }
}

fn effective_before(priority: i32, _age: i64) -> i32 {
    if priority == 20 { RELEASE } else { priority }
}

/// `queue::work` batch before: the oldest `cap` entries of the base.
fn pick_before(queued: &[sched::Queued], cap: usize) -> Vec<usize> {
    let Some(first) = queued.first() else {
        return Vec::new();
    };
    (0..queued.len())
        .filter(|i| queued[*i].base == first.base)
        .take(cap)
        .collect()
}

// ------------------------------------------------------------ the simulator

/// An old agent check of `heavy` takes turns with owner builds (`lanes::aged`).
fn aged(w: &Waiter, at: i64) -> bool {
    w.lane == "heavy" && w.priority <= 10 && at - w.enqueued >= 7200
}

/// The first waiter asks for the pool's turn of the Mac lease
/// (`lanes::take_lease_turn`).
fn asks_for_turn(w: &Waiter, at: i64) -> bool {
    w.priority >= 30 || at - w.enqueued >= 1200
}

pub fn simulate(c: &Case, policy: Policy) -> Outcome {
    let mut jobs = c.jobs.clone();
    let mut waiters = c.waiters.clone();
    let mut running: Vec<Running> = Vec::new();
    let mut out = Outcome::default();
    let mut mac_lease: Option<Holder> = None;
    let mut xc_lane: Option<usize> = None;
    let mut handoff_pending = false;
    let mut handoff_running = false;
    let mut turn_pending = false;
    let mut turn_running = false;
    let mut heavy_builds = 0;
    let mut last_status = String::new();
    let mut t = 0;
    while t <= c.horizon {
        // Finished work leaves.
        let mut freed_lock = false;
        running.retain(|r| {
            if r.until <= t {
                jobs[r.job].done = Some(t);
                if r.own_lock {
                    freed_lock = true;
                }
                false
            } else {
                true
            }
        });
        if handoff_running && !running.iter().any(|r| r.own_lock) {
            handoff_running = false;
        }
        if turn_running && !running.iter().any(|r| r.mac_turn) {
            turn_running = false;
            if mac_lease == Some(Holder::PoolTurn) {
                mac_lease = None;
            }
        }
        let _ = freed_lock;
        let pool_had_lease = mac_lease == Some(Holder::PoolTurn);
        if !running.iter().any(|r| r.with_lease)
            && mac_lease == Some(Holder::PoolTurn)
            && !turn_running
        {
            mac_lease = None;
        }
        // The agent loops at once when its batch ends; a lane polls every
        // 500 ms. With Docker work queued the agent takes the freed lease again
        // unless a lane waiter holds the pool's turn.
        let pool_freed = pool_had_lease && mac_lease.is_none();
        let docker_waiting = jobs
            .iter()
            .any(|j| j.claimed.is_none() && j.class == "docker" && j.created <= t);
        let heavy_ttl = if policy == Policy::Now {
            sched::HEAVY_TTL_SECONDS as i64
        } else {
            0
        };
        for (i, w) in waiters.iter_mut().enumerate() {
            if let Some(s) = w.started
                && w.ended.is_none()
            {
                let ttl = match w.lane {
                    "heavy" => heavy_ttl,
                    "mac-sim" if policy == Policy::Now && w.priority < 30 => 900,
                    "mac-sim" => 1800,
                    _ => 9000,
                };
                let over = ttl > 0 && t - s > ttl;
                if t - s >= w.duration || over {
                    w.ended = Some(t);
                    w.outcome = if over { "ttl" } else { "passed" };
                    if mac_lease == Some(Holder::Lane(i)) {
                        mac_lease = None;
                    }
                    if xc_lane == Some(i) {
                        xc_lane = None;
                    }
                }
            }
            // A dead waiter or holder leaves on the next look.
            if w.ended.is_none() && t >= w.alive_until && t >= w.enqueued {
                w.ended = Some(t);
                w.outcome = "lost";
                if mac_lease == Some(Holder::Lane(i)) {
                    mac_lease = None;
                }
                if xc_lane == Some(i) {
                    xc_lane = None;
                }
            }
        }
        let outside = t < c.outside_lock_until;
        let used: u64 = c.base_used
            + running
                .iter()
                .map(|r| mem_weight(jobs[r.job].class))
                .sum::<u64>()
            + waiters
                .iter()
                .filter(|w| w.started.is_some() && w.ended.is_none())
                .map(|w| mem_weight(w.class))
                .sum::<u64>();
        out.peak_memory_used = out.peak_memory_used.max(used);
        let available = c.mem_total.saturating_sub(used);
        let memory = Memory {
            available_gib: available,
            total_gib: c.mem_total,
            free_percent: (available * 100 / c.mem_total.max(1)) as u8,
            paging: available < 3 || c.light_paging,
            // Before: the agent that ran on 13.12 (a9ca5224) blocked on any
            // pageout; now only pressure or paging sustained for a minute
            // (`admission::Memory::blocked`) does.
            blocked: if available < 2 || (policy == Policy::Before && c.light_paging) {
                Some("active pageouts or swapouts")
            } else {
                None
            },
        };
        let load = c.base_load
            + running
                .iter()
                .map(|r| cpu_weight(jobs[r.job].class))
                .sum::<f64>()
            + waiters
                .iter()
                .filter(|w| w.started.is_some() && w.ended.is_none())
                .map(|w| cpu_weight(w.class))
                .sum::<f64>();
        let xcode_users = usize::from(xc_lane.is_some())
            + running.iter().filter(|r| jobs[r.job].macos).count()
            + usize::from(outside);
        if xcode_users > 1 {
            out.xcode_overlap = true;
        }
        // ---- lanes
        let release_waiting_in = |lane: &str, ws: &[Waiter]| {
            ws.iter().any(|w| {
                w.lane != lane
                    && w.priority >= RELEASE
                    && w.started.is_none()
                    && w.ended.is_none()
                    && w.enqueued <= t
            })
        };
        for lane in ["mac-xcode", "mac-sim", "heavy"] {
            if waiters
                .iter()
                .any(|w| w.lane == lane && w.started.is_some() && w.ended.is_none())
            {
                continue;
            }
            let mut order: Vec<usize> = (0..waiters.len())
                .filter(|i| {
                    let w = &waiters[*i];
                    w.lane == lane && w.started.is_none() && w.ended.is_none() && w.enqueued <= t
                })
                .collect();
            order.sort_by_key(|i| waiters[*i].enqueued);
            let order = rules::heavy_turns(
                order
                    .into_iter()
                    .map(|i| (i, waiters[i].priority, aged(&waiters[i], t)))
                    .collect(),
                heavy_builds,
            );
            // Only the first waiter may start (`Queue::may_start` with capacity 1).
            if let Some(&i) = order.first() {
                let first = i;
                let w = waiters[i].clone();
                let owner_waiting = lane == "heavy"
                    && waiters.iter().any(|o| {
                        o.lane == "mac-xcode"
                            && o.priority > w.priority
                            && o.started.is_none()
                            && o.ended.is_none()
                            && o.enqueued <= t
                    });
                let takes_lock = !matches!(lane, "heavy" | "mac-sim")
                    || policy == Policy::Before
                    || sched::heavy_takes_xcode_lock(w.class);
                let lock_free =
                    !outside && xc_lane.is_none() && !handoff_running && !handoff_pending;
                let has_turn = policy == Policy::Now && asks_for_turn(&w, t);
                let lease_free = mac_lease.is_none()
                    && !turn_pending
                    && (has_turn || !(pool_freed && docker_waiting));
                let view = LaneView {
                    mac: true,
                    lane: lane.into(),
                    priority: w.priority,
                    class: w.class.into(),
                    first: i == first,
                    release_waiting_elsewhere: (w.priority < RELEASE
                        && release_waiting_in(lane, &waiters))
                        || (policy == Policy::Now
                            && w.priority < MERGE_QUEUE
                            && waiters.iter().any(|o| {
                                o.lane != lane
                                    && o.priority >= MERGE_QUEUE
                                    && o.started.is_none()
                                    && o.ended.is_none()
                                    && o.enqueued <= t
                            })),
                    release_building: None,
                    quiet: None,
                    backlog: None,
                    memory_blocked: if w.priority >= RELEASE {
                        None
                    } else {
                        memory.blocked
                    },
                    cpu_short: lane == "heavy"
                        && w.priority < RELEASE
                        && load > (c.cpus - 2) as f64,
                    load: Some(load),
                    device_wait: None,
                    disk_short: lane == "heavy" && c.disk_free < sched::HEAVY_DISK_GIB,
                    own_disk: None,
                    owner_waiting,
                    mac_lease_free: lease_free,
                    legacy_lock_free: lock_free,
                    waited: (t - w.enqueued) as f64,
                };
                let gate = match policy {
                    Policy::Before => gate_before(&view),
                    Policy::Now => sched::lane_gate(&view),
                };
                match gate {
                    Gate::Go => {
                        let w = &mut waiters[i];
                        if lane == "heavy" {
                            heavy_builds =
                                rules::builds_after(w.priority, aged(w, t), heavy_builds);
                        }
                        w.started = Some(t);
                        mac_lease = Some(Holder::Lane(i));
                        if takes_lock {
                            if xc_lane.is_some() || outside || handoff_running {
                                out.xcode_overlap = true;
                            }
                            xc_lane = Some(i);
                        }
                    }
                    Gate::Expire => {
                        let w = &mut waiters[i];
                        w.ended = Some(t);
                        w.outcome = "expired";
                    }
                    Gate::Wait(_) => {}
                }
            }
        }
        // The lock as the agent sees it after the lanes moved this step.
        let xc_held = outside || xc_lane.is_some() || handoff_running;
        // ---- the pool turns that came through
        let mut lease_now = false;
        if handoff_pending && !outside && xc_lane.is_none() {
            handoff_pending = false;
            lease_now = true;
        }
        // A first waiter of owner-build or above holds the pool's turn on the
        // Mac lease (`lanes::take_lease_turn`): the pool takes no new lease.
        let lane_turn = policy == Policy::Now
            && waiters.iter().any(|w| {
                asks_for_turn(w, t) && w.started.is_none() && w.ended.is_none() && w.enqueued <= t
            });
        let mut turn_now = false;
        if turn_pending && mac_lease.is_none() && !lane_turn {
            turn_pending = false;
            turn_now = true;
            mac_lease = Some(Holder::PoolTurn);
        }
        // ---- the agent
        let release_label = waiters
            .iter()
            .find(|w| {
                w.priority >= RELEASE && w.started.is_none() && w.ended.is_none() && w.enqueued <= t
            })
            .map(|w| w.name.to_owned());
        let in_use = running.len();
        let free = c.slots.saturating_sub(in_use);
        let lock_held = if lease_now {
            None
        } else if xc_held {
            Some(XC.to_owned())
        } else {
            None
        };
        let lease_free = mac_lease.is_none() && !turn_now;
        let aged = |classes: Option<&[&str]>, min_age: i64| {
            jobs.iter().any(|j| {
                j.claimed.is_none()
                    && !j.unservable
                    && j.created <= t - min_age
                    && classes.is_none_or(|cs| cs.contains(&j.class))
            })
        };
        let disk_short =
            (c.disk_free < c.agent_floor).then(|| format!("disk low: {} GiB free", c.disk_free));
        let heavy_disk_waiting = waiters.iter().any(|w| {
            w.lane == "heavy" && w.started.is_none() && w.ended.is_none() && w.enqueued <= t
        }) && c.disk_free < sched::HEAVY_DISK_GIB;
        let view = AgentView {
            resource_budget: false,
            mac: true,
            cpus: c.cpus,
            slots: c.slots,
            free,
            allowed: c.governor_allowed.unwrap_or(c.slots),
            disk_short,
            heavy_disk_waiting,
            own_disk_waiting: false,
            disk_free_gib: Some(c.disk_free),
            release_waiting: release_label,
            memory: if c.no_memory_sample {
                None
            } else {
                Some(memory)
            },
            lock_held: lock_held.clone(),
            pause_paths: XC.to_owned(),
            lease: lease_now,
            handoff_pending: handoff_pending || handoff_running,
            workers_lock_lane: running.iter().map(|r| r.own_lock).collect(),
            headroom: c.headroom,
            load: Some(load),
            idle_cores: None,
            free_memory_gib: Some(available),
            mac_lease: (lease_free && !lane_turn) || turn_now,
            mac_lease_holder: mac_lease.and_then(|h| match h {
                Holder::Lane(i) => Some(waiters[i].name.to_owned()),
                Holder::PoolTurn => None,
            }),
            mac_turn_pending: turn_pending || turn_running,
            aged_lock_work: lock_held.is_some() && aged(Some(sched::LOCK_CLASSES), 900),
            aged_docker_work: !lease_free
                && !turn_now
                && aged(Some(&["docker"][..]), i64::from(sched::TURN_WAIT_SECONDS)),
            exclusive_holder: None,
            release_building: None,
            overload_relief: false,
            perf_holder: waiters
                .iter()
                .find(|w| {
                    w.perf
                        && w.ended.is_none()
                        && w.started
                            .is_some_and(|s| ((t - s) as f64) < crate::lanes::PERF_MAX_SECONDS)
                })
                .map(|w| w.name.to_owned()),
        };
        let turn = if c.draining {
            Turn {
                status: String::new(),
                ..Turn::default()
            }
        } else {
            match policy {
                Policy::Before => turn_before(&view, lock_held.is_some() && aged(None, 900)),
                Policy::Now => sched::agent_turn(&view),
            }
        };
        if turn.cancel_turns {
            handoff_pending = false;
            if turn_pending {
                turn_pending = false;
            }
        }
        if turn.queue_lock {
            handoff_pending = true;
        }
        if turn.queue_mac_turn {
            turn_pending = true;
        }
        let status = if lease_now {
            "holding the Xcode lock".to_owned()
        } else if turn_now {
            "holding the Mac lease for one Docker batch".to_owned()
        } else {
            turn.status.clone()
        };
        if status != last_status && !status.is_empty() {
            out.statuses.push(status.clone());
        }
        last_status = status.clone();
        // Claim: the oldest run first by effective priority.
        let classes: Option<Vec<&str>> = if turn_now {
            Some(vec!["docker"])
        } else {
            turn.classes.clone()
        };
        let min_age = if lease_now { 900 } else { 0 };
        let effective = |j: &Job| match policy {
            Policy::Before => effective_before(j.priority, t - j.created),
            Policy::Now => sched::effective_priority(j.priority, t - j.created),
        };
        let fits = |j: &Job| {
            j.claimed.is_none()
                && !j.unservable
                && j.created <= t - min_age
                && classes.as_ref().is_none_or(|cs| cs.contains(&j.class))
                && (!c.delivery_backlog || j.priority >= 10 || !j.macos)
        };
        let mut candidates: Vec<usize> = (0..jobs.len())
            .filter(|i| {
                jobs[*i].created <= t
                    && fits(&jobs[*i])
                    && effective(&jobs[*i]) >= turn.min_priority
            })
            .collect();
        candidates.sort_by_key(|i| (-effective(&jobs[*i]), jobs[*i].created, *i));
        let mut took = 0;
        for i in candidates.into_iter().take(turn.limit) {
            let own_lock = lease_now;
            let mac_turn = turn_now && jobs[i].class == "docker";
            let with_lease = turn.keep_mac_lease && jobs[i].class == "docker";
            if jobs[i].macos && (outside || xc_lane.is_some()) && !own_lock {
                out.xcode_overlap = true;
            }
            jobs[i].claimed = Some(t);
            running.push(Running {
                job: i,
                until: t + jobs[i].duration,
                own_lock,
                mac_turn,
                with_lease,
            });
            if own_lock {
                handoff_running = true;
            }
            if mac_turn {
                turn_running = true;
            }
            if with_lease && mac_lease.is_none() {
                mac_lease = Some(Holder::PoolTurn);
            }
            took += 1;
            if own_lock || turn_now {
                break; // one batch per turn
            }
        }
        if turn_now && !turn_running && mac_lease == Some(Holder::PoolTurn) {
            mac_lease = None;
        }
        // Could it have taken work? A free slot, work it can serve, memory for it.
        if took == 0 && free > 0 && !c.draining && c.governor_allowed.is_none_or(|a| a > in_use) {
            let could = jobs.iter().any(|j| {
                j.created <= t
                    && j.claimed.is_none()
                    && !j.unservable
                    && mem_weight(j.class) + 2 <= available
                    && c.disk_free >= c.agent_floor
                    && (!j.macos || !xc_held)
                    && !(c.delivery_backlog && j.macos && j.priority < 10)
            });
            if could {
                out.idle_with_work += STEP;
                if status.is_empty() {
                    out.silent += STEP;
                }
            }
        }
        if jobs.iter().all(|j| j.done.is_some() || j.unservable)
            && waiters.iter().all(|w| w.ended.is_some())
        {
            break;
        }
        t += STEP;
    }
    out.ends = t;
    out.job_wait = jobs
        .iter()
        .map(|j| (j.name, j.claimed.map(|c| c - j.created)))
        .collect();
    out.lane_wait = waiters
        .iter()
        .map(|w| {
            (
                w.name,
                w.started.map(|s| s - w.enqueued),
                if w.outcome.is_empty() {
                    "waiting"
                } else {
                    w.outcome
                },
            )
        })
        .collect();
    out
}

// ------------------------------------------------------------ merge queue model

/// A queued branch: product and whether it breaks the batch.
#[derive(Clone)]
pub struct Branch {
    pub product: &'static str,
    pub red: bool,
    /// Changes only `.citrus/` (a Citrus pin).
    pub urgent: bool,
}

/// Lands every branch: each batch is one pool run of `run` seconds; a red
/// batch is halved (as `queue::land`). Returns (seconds until every green
/// branch landed, pool runs).
pub fn land_all(branches: &[Branch], policy: Policy, cap: usize, run: i64) -> (i64, usize) {
    let mut queue: Vec<(usize, Branch)> = branches.iter().cloned().enumerate().collect();
    let mut clock = 0;
    let mut runs = 0;
    fn check(batch: Vec<(usize, Branch)>, clock: &mut i64, runs: &mut usize, run: i64) {
        *clock += run;
        *runs += 1;
        if batch.iter().any(|(_, b)| b.red) && batch.len() > 1 {
            let mut first = batch;
            let rest = first.split_off(first.len() / 2);
            check(first, clock, runs, run);
            check(rest, clock, runs, run);
        }
    }
    while !queue.is_empty() {
        let keys: Vec<sched::Queued> = queue
            .iter()
            .map(|(i, b)| sched::Queued {
                id: i.to_string(),
                base: "main".into(),
                product: b.product.into(),
                urgent: b.urgent,
            })
            .collect();
        let picked = match policy {
            Policy::Before => pick_before(&keys, cap),
            Policy::Now => sched::pick_batch(&keys, cap),
        };
        let batch: Vec<(usize, Branch)> = picked.iter().map(|i| queue[*i].clone()).collect();
        let mut sorted = picked.clone();
        sorted.sort_unstable_by(|a, b| b.cmp(a));
        for i in sorted {
            queue.remove(i);
        }
        check(batch, &mut clock, &mut runs, run);
    }
    (clock, runs)
}

/// `pool::overview` lists this agent (state, seconds since seen).
pub fn listed(state: &str, seen_age: i64, policy: Policy) -> bool {
    match policy {
        Policy::Before => true,
        Policy::Now => state != "gone" || seen_age < 86400,
    }
}

/// The state `maintain` leaves an agent in.
pub fn agent_state(state: &str, seen_age: i64, policy: Policy) -> &'static str {
    match (policy, state) {
        (Policy::Now, "ready") if seen_age > sched::AGENT_GONE_SECONDS => "gone",
        (_, "draining") => "draining",
        (_, "gone") => "gone",
        _ => "ready",
    }
}

/// What a 12-hour-old run's queued check becomes (state, result, a log line).
pub fn expired_check(policy: Policy) -> (&'static str, &'static str, bool) {
    match policy {
        Policy::Before => ("queued", "", false),
        Policy::Now => ("done", "expired", true),
    }
}

mod tests;
