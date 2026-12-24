//! The scheduling kernel: the whole pool's decisions as one state machine
//! without IO (owner 18.12: sans-IO, every case testable). No network, disk,
//! processes or clock: the shell feeds [`Event`]s with their time and carries
//! out the [`Decision`]s [`Kernel::step`] returns. The same kernel runs in the
//! deterministic simulator (`sim`) and, in shadow mode, beside the lanes
//! (`shadow`), so a case tested here is the production rule, not a copy.
//!
//! What it weighs (each one a rule in `rules`):
//! - lanes and their capacity per machine; mac-xcode, mac-sim and exclusive
//!   or Xcode work in heavy share one Mac lock per machine;
//! - priorities (release 50 > merge-queue 40 > owner-build 30 > integrate 10 >
//!   agent-check 0) with aging, and a fair Mac turn between mac-xcode and
//!   mac-sim (opus-pool2, 18.12);
//! - a blocked high-priority or long-waiting head reserves the Mac lock
//!   against lower work (no backfill past a waiting release);
//! - machines coming and going, the borrowed MacBook's battery, free disk
//!   (floor, heavy headroom, LRU trim norm), CPU cores, devices;
//! - joining identical builds (one key, one run), merge-queue batches,
//!   "after" dependencies (a release never overtakes its check), time-to-live,
//!   expiry of forgotten waiters and a limit on concurrent agent runs.
//!
//! Everything iterates `BTreeMap`s: the same events give the same decisions.

pub mod asks;
#[cfg(test)]
mod replay;
pub mod rules;
pub mod shadow;
pub mod sim;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};

/// Milliseconds on the shell's clock (the simulator's virtual one).
pub type Ms = i64;
pub type Id = String;

pub const SECOND: Ms = 1000;
pub const MINUTE: Ms = 60 * SECOND;
pub const HOUR: Ms = 60 * MINUTE;

/// How a lane uses the machine's Mac lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacLock {
    /// mac-xcode, mac-sim: every command holds it.
    Always,
    /// heavy: Xcode and simulator classes, and exclusive commands.
    ByClass,
    Never,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LanePolicy {
    /// Commands at once per machine.
    pub capacity: usize,
    /// Longest a command holds the lane (0: no limit).
    pub ttl: Ms,
    pub mac_lock: MacLock,
    /// Pool work: not pinned to a host, retried elsewhere when its machine goes.
    pub pool: bool,
    /// Merge-queue entries: up to [`Config::batch_cap`] start as one run.
    pub batches: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub lanes: BTreeMap<String, LanePolicy>,
    /// Running commands below owner-build at once (0: no limit).
    pub max_agent_runs: usize,
    /// Below this free space a machine takes no work (GiB).
    pub disk_floor_gib: u64,
    /// Heavy work needs this much free (GiB).
    pub heavy_disk_gib: u64,
    /// Below this free space the shell trims LRU caches (GiB).
    pub disk_norm_gib: u64,
    pub batch_cap: usize,
    /// Pool work that lost its machine is retried this many times.
    pub retries: u32,
}

impl Config {
    /// The pool as it runs (docs/citrus, lanes.rs, sched.rs constants).
    pub fn citrus() -> Config {
        let lane = |capacity, ttl, mac_lock, pool, batches| LanePolicy {
            capacity,
            ttl,
            mac_lock,
            pool,
            batches,
        };
        let lanes = [
            ("mac-xcode", lane(1, 0, MacLock::Always, false, false)),
            ("mac-sim", lane(1, 0, MacLock::Always, false, false)),
            ("heavy", lane(1, HOUR, MacLock::ByClass, false, false)),
            ("local", lane(4, 0, MacLock::Never, false, false)),
            ("pool", lane(8, 0, MacLock::ByClass, true, false)),
            ("merge-queue", lane(1, 0, MacLock::ByClass, true, true)),
            // Safari windows (owner 20.12): two at once, forgotten after 4 h.
            ("browser", lane(2, 4 * HOUR, MacLock::Never, false, false)),
        ];
        Config {
            lanes: lanes
                .into_iter()
                .map(|(name, policy)| (name.to_owned(), policy))
                .collect(),
            max_agent_runs: 0,
            disk_floor_gib: 10,
            heavy_disk_gib: 16,
            disk_norm_gib: 70,
            batch_cap: 8,
            retries: 2,
        }
    }

    pub fn lane(&self, name: &str) -> LanePolicy {
        self.lanes.get(name).cloned().unwrap_or(LanePolicy {
            capacity: 1,
            ttl: 0,
            mac_lock: MacLock::Never,
            pool: false,
            batches: false,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Machine {
    pub name: String,
    /// `macos`, `docker`, ...
    pub labels: Vec<String>,
    /// The owner's MacBook: lent to the pool, battery policy applies.
    pub borrowed: bool,
    pub cpus: u32,
    pub disk_free_gib: u64,
    pub battery: Option<Battery>,
    /// (id, kind): `iphone`, `ipad`, `android`, ...
    pub devices: Vec<(String, String)>,
    /// Physical memory (0: not counted).
    pub ram_gib: u64,
    /// Memory pressure: share free as macOS counts it (`None`: not measured).
    pub memory_free_percent: Option<u8>,
    /// Swap growing by 256 MiB or more in five minutes (owner 20.12, hub
    /// 24836: the Mac going to swap is an alarm, work must fit in RAM; the
    /// rate counts, not the size, 21.12).
    pub swapping: bool,
    /// Checks it does not take: admission revoked after strikes, or never
    /// granted (`name` or a `prefix*`).
    pub declines: Vec<String>,
}

/// A command waiting for its turn, as the shell submits it.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Work {
    pub id: Id,
    /// The agent session (or tool) that asked: it owns the command.
    pub agent: String,
    /// What the queue shows; with agent and lane it names a repeat.
    pub label: String,
    pub lane: String,
    /// `swift`, `sim`, `docker`, `cargo`, `light`, `tiny`, `heavy` ...
    pub class: String,
    pub priority: i32,
    /// Lane commands run where they were started.
    pub host: Option<String>,
    /// `lane run --exclusive`: holds the Mac lock in any lane.
    pub exclusive: bool,
    /// Cores it reserves (0: none).
    pub cores: u32,
    /// Memory it reserves (GiB, 0: none).
    pub ram_gib: u64,
    /// A device of this kind for its whole run.
    pub device: Option<String>,
    /// Identical work (`ios-check:<tree>`): later ones join the first run.
    pub combine: Option<String>,
    /// Starts only after these finished successfully.
    pub after: Vec<Id>,
    /// The release (or other whole) it is a step of: cancelling the group
    /// cancels it.
    pub group: Option<String>,
    /// Not before this time (night pipeline, delayed retries).
    pub not_before: Ms,
    /// Its own time limit (0: the lane's).
    pub ttl: Ms,
    /// The Citrus check it serves (admission is per check and machine).
    pub check: String,
    /// Labels the machine must have (`ios`, `web`, `network`, ...).
    pub needs: Vec<String>,
    /// Machines it already ran on once (one attempt per borrowed machine).
    pub tried: Vec<String>,
    /// A local lane command that may run on another machine of the pool
    /// when its own host is busy and another is free (Android, Rust).
    pub offload: bool,
    /// A merge-queue entry: a cheap check (build and clippy of the crates
    /// it touches) runs first, and only an entry that passed it joins a
    /// batch (lead 18.12: one clippy error held six branches 2 h 50 min).
    pub precheck: bool,
}

// Events pass by value once each; boxing `Submit` only adds noise.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// Time passes: limits and aging only.
    Tick,
    Submit(Work),
    /// The command ended (for a batch: its leader).
    Finished {
        id: Id,
        ok: bool,
    },
    /// A batch failed and the run names who broke it (empty: it cannot
    /// tell). The named leave; the rest run again at once, together.
    Failed {
        id: Id,
        blame: Vec<Id>,
    },
    Cancel {
        id: Id,
    },
    /// A release was abandoned or cancelled: all its commands go.
    CancelGroup {
        group: String,
    },
    /// Something outside the kernel holds it back (`waiting for queue …`).
    Block {
        id: Id,
        reason: String,
    },
    Unblock {
        id: Id,
    },
    Priority {
        id: Id,
        priority: i32,
    },
    MachineUp(Machine),
    MachineDown {
        name: String,
    },
    Battery {
        machine: String,
        battery: Battery,
    },
    Disk {
        machine: String,
        free_gib: u64,
    },
    /// The machine's memory sample (agent `pressure_free_percent`, swap trend).
    Memory {
        machine: String,
        free_percent: u8,
        swapping: bool,
    },
    /// A running command is alive (lane heartbeat).
    Beat {
        id: Id,
    },
    /// What a running command really uses.
    Usage {
        id: Id,
        ram_gib: u64,
        cores: u32,
    },
    /// An agent session started or ended (crashed, closed, killed).
    AgentUp {
        name: String,
    },
    AgentGone {
        name: String,
    },
    /// The shell saw a resource on a machine (or its new size or use).
    Resource(Resource),
    /// It no longer exists.
    ResourceGone {
        id: Id,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    /// A shared cache (build cache, derived data): owner optional, LRU.
    Cache,
    /// A worktree or checkout of an agent.
    Worktree,
    /// A held device, slot or lane lease.
    Lease,
    /// A heavy process (Xcode, simulator, emulator, compiler).
    Process,
}

/// Something on a machine that has an owner and a lifetime, like a process's
/// memory in an OS: when its owner ends it goes too.
#[derive(Clone, Debug, PartialEq)]
pub struct Resource {
    pub id: Id,
    pub kind: ResourceKind,
    pub machine: String,
    /// A task id or an agent name; `None`: nobody (a shared cache, or a
    /// process outside every lane).
    pub owner: Option<String>,
    pub disk_gib: u64,
    pub ram_gib: u64,
    pub cores: u32,
    /// Last use (caches are trimmed least recently used first).
    pub used: Ms,
    /// Longest life past `used` (0: lives with its owner).
    pub ttl: Ms,
    /// It holds work saved nowhere else (a worktree with changes neither
    /// committed nor pushed): it is never deleted, whoever owned it.
    pub unsaved: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// Run `id` (and `batch` with it) on `machine`, with `device` if it needs one.
    Start {
        id: Id,
        machine: String,
        device: Option<String>,
        batch: Vec<Id>,
    },
    /// `id` waits for `leader`'s run and takes its result.
    Join { id: Id, leader: Id },
    /// A joined or batched command ended with its leader.
    Finish { id: Id, ok: bool },
    /// Stop the command: past its limit or its machine is gone.
    Stop { id: Id, reason: String },
    /// Back to waiting (its machine went away); keeps its place.
    Requeue { id: Id, reason: String },
    /// Leaves without running.
    Refuse { id: Id, reason: String },
    /// Free space under the norm: trim LRU caches there.
    Trim { machine: String },
    /// Delete, release or kill it (its owner is gone, its life is over, the
    /// disk needs it, or it runs outside a lane).
    Reclaim { id: Id, reason: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Waiting,
    Running {
        machine: String,
        started: Ms,
        device: Option<String>,
    },
    /// Rides with `leader` (a joined build or a batch member).
    Riding {
        leader: Id,
    },
    Done {
        ok: bool,
        outcome: &'static str,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Task {
    pub work: Work,
    pub enqueued: Ms,
    pub phase: Phase,
    /// What holds it back now (empty: nothing it knows of yet).
    pub why: String,
    pub blocked: Option<String>,
    pub retries: u32,
    /// Last heartbeat while running.
    pub beat: Ms,
    /// Memory it really uses (from `Usage`).
    pub ram_used: u64,
    /// Shell sequence: ties on time go by arrival.
    pub seq: u64,
    /// The half of a failed batch it was split into (0: none): it batches
    /// only with its own half.
    pub cohort: u64,
}

impl Task {
    pub fn waiting(&self) -> bool {
        self.phase == Phase::Waiting
    }

    pub fn running_on(&self) -> Option<&str> {
        match &self.phase {
            Phase::Running { machine, .. } => Some(machine),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Kernel {
    pub config: Config,
    pub now: Ms,
    pub machines: BTreeMap<String, Machine>,
    pub tasks: BTreeMap<Id, Task>,
    /// The Mac lane that took the last Mac turn, per machine (was the file
    /// `mac.last-turn`).
    pub mac_last_turn: BTreeMap<String, String>,
    /// Owner builds `heavy` started since its last aged check, per host
    /// (`heavy.builds-since-aged`).
    pub heavy_builds: BTreeMap<String, u32>,
    /// Machines told to trim and not yet back above the norm.
    trimming: BTreeSet<String>,
    pub agents: BTreeSet<String>,
    /// Every machine ever seen, as last seen: work for an away machine
    /// waits a while, work no machine can do is refused at once.
    pub known: BTreeMap<String, Machine>,
    pub resources: BTreeMap<Id, Resource>,
    /// Reclaims decided and not yet confirmed gone.
    pub reclaiming: BTreeSet<Id>,
    seq: u64,
}

impl Kernel {
    pub fn new(config: Config) -> Kernel {
        Kernel {
            config,
            now: 0,
            machines: BTreeMap::new(),
            tasks: BTreeMap::new(),
            mac_last_turn: BTreeMap::new(),
            heavy_builds: BTreeMap::new(),
            trimming: BTreeSet::new(),
            agents: BTreeSet::new(),
            known: BTreeMap::new(),
            resources: BTreeMap::new(),
            reclaiming: BTreeSet::new(),
            seq: 0,
        }
    }

    /// Apply one event at time `at` and decide.
    pub fn step(&mut self, at: Ms, event: Event) -> Vec<Decision> {
        self.now = self.now.max(at);
        let mut out = Vec::new();
        self.apply(event, &mut out);
        self.schedule(&mut out);
        out
    }

    /// Why `id` waits (empty when it runs or nothing is known).
    #[cfg(test)]
    pub fn why(&self, id: &str) -> Option<&str> {
        self.tasks.get(id).map(|task| task.why.as_str())
    }

    fn apply(&mut self, event: Event, out: &mut Vec<Decision>) {
        match event {
            Event::Tick => {}
            Event::Submit(work) => {
                if self.tasks.contains_key(&work.id) {
                    return;
                }
                // The same request again while one is live: it rides with
                // it (an agent that repeats its submit in a loop).
                self.seq += 1;
                let task = Task {
                    beat: self.now,
                    ram_used: 0,
                    enqueued: self.now,
                    phase: Phase::Waiting,
                    why: String::new(),
                    blocked: None,
                    retries: 0,
                    seq: self.seq,
                    cohort: 0,
                    work,
                };
                if task.work.precheck {
                    self.precheck(task, out);
                } else {
                    self.tasks.insert(task.work.id.clone(), task);
                }
            }
            Event::Finished { id, ok } => {
                let running = self
                    .tasks
                    .get(&id)
                    .is_some_and(|task| matches!(task.phase, Phase::Running { .. }));
                if running && ok {
                    self.end(&id, true, "passed", out);
                } else if running {
                    self.fail(&id, &[], "failed", out);
                }
            }
            Event::Failed { id, blame } => {
                let running = self
                    .tasks
                    .get(&id)
                    .is_some_and(|task| matches!(task.phase, Phase::Running { .. }));
                if running {
                    self.fail(&id, &blame, "failed", out);
                }
            }
            Event::Cancel { id } => self.cancel(&id, out),
            Event::CancelGroup { group } => {
                let members: Vec<Id> = self
                    .tasks
                    .values()
                    .filter(|task| task.work.group.as_deref() == Some(group.as_str()))
                    .filter(|task| !matches!(task.phase, Phase::Done { .. }))
                    .map(|task| task.work.id.clone())
                    .collect();
                for id in members {
                    self.cancel(&id, out);
                }
            }
            Event::Block { id, reason } => {
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.blocked = Some(reason);
                }
            }
            Event::Unblock { id } => {
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.blocked = None;
                }
            }
            Event::Priority { id, priority } => {
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.work.priority = priority;
                }
            }
            Event::MachineUp(machine) => {
                self.known.insert(machine.name.clone(), machine.clone());
                self.machines.insert(machine.name.clone(), machine);
            }
            Event::MachineDown { name } => {
                if let Some(machine) = self.machines.remove(&name) {
                    self.known.insert(name.clone(), machine);
                }
                self.trimming.remove(&name);
                let lost: Vec<Id> = self
                    .tasks
                    .values()
                    .filter(|task| task.running_on() == Some(name.as_str()))
                    .map(|task| task.work.id.clone())
                    .collect();
                for id in lost {
                    self.lose(&id, &format!("machine {name} gone"), out);
                }
            }
            Event::Battery { machine, battery } => {
                if let Some(m) = self.machines.get_mut(&machine) {
                    m.battery = Some(battery);
                }
            }
            Event::Disk { machine, free_gib } => {
                if let Some(m) = self.machines.get_mut(&machine) {
                    m.disk_free_gib = free_gib;
                }
            }
            Event::Memory {
                machine,
                free_percent,
                swapping,
            } => {
                if let Some(m) = self.machines.get_mut(&machine) {
                    m.memory_free_percent = Some(free_percent);
                    m.swapping = swapping;
                }
            }
            Event::Beat { id } => {
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.beat = self.now;
                }
            }
            Event::Usage {
                id,
                ram_gib,
                cores: _,
            } => {
                if let Some(task) = self.tasks.get_mut(&id) {
                    task.ram_used = ram_gib;
                    task.beat = self.now;
                }
            }
            Event::AgentUp { name } => {
                self.agents.insert(name);
            }
            Event::AgentGone { name } => {
                self.agents.remove(&name);
                // Nothing outlives its owner: its waiting and running
                // commands end (riders of another agent keep their run).
                let mine: Vec<Id> = self
                    .tasks
                    .values()
                    .filter(|task| {
                        task.work.agent == name && !matches!(task.phase, Phase::Done { .. })
                    })
                    .map(|task| task.work.id.clone())
                    .collect();
                for id in mine {
                    self.cancel(&id, out);
                }
            }
            Event::Resource(resource) => {
                self.resources.insert(resource.id.clone(), resource);
            }
            Event::ResourceGone { id } => {
                self.resources.remove(&id);
                self.reclaiming.remove(&id);
            }
        }
    }

    /// A running command whose machine went: pool work waits again (its
    /// place kept), lane work is lost (its process went with the machine).
    fn lose(&mut self, id: &str, reason: &str, out: &mut Vec<Decision>) {
        let config = &self.config;
        let Some(task) = self.tasks.get_mut(id) else {
            return;
        };
        if config.lane(&task.work.lane).pool && task.retries < config.retries {
            task.retries += 1;
            task.phase = Phase::Waiting;
            task.why = reason.to_owned();
            out.push(Decision::Requeue {
                id: id.to_owned(),
                reason: reason.to_owned(),
            });
            // Riders stay with their leader: it runs again.
        } else {
            out.push(Decision::Stop {
                id: id.to_owned(),
                reason: reason.to_owned(),
            });
            self.end(id, false, "lost", out);
        }
    }

    fn cancel(&mut self, id: &str, out: &mut Vec<Decision>) {
        let Some(task) = self.tasks.get(id) else {
            return;
        };
        match task.phase.clone() {
            Phase::Done { .. } => {}
            Phase::Riding { .. } => {
                self.done(id, false, "cancelled");
            }
            Phase::Waiting | Phase::Running { .. } => {
                // Riders of a cancelled leader do not lose their run: the
                // oldest takes over as leader and waits again.
                let riders = self.riders(id);
                let batched = self.config.lane(&task.work.lane).batches;
                if matches!(task.phase, Phase::Running { .. }) {
                    out.push(Decision::Stop {
                        id: id.to_owned(),
                        reason: "cancelled".into(),
                    });
                }
                self.done(id, false, "cancelled");
                if batched {
                    for rider in riders {
                        if let Some(task) = self.tasks.get_mut(&rider) {
                            task.phase = Phase::Waiting;
                        }
                    }
                } else if let Some((first, rest)) = riders.split_first() {
                    if let Some(task) = self.tasks.get_mut(first) {
                        task.phase = Phase::Waiting;
                    }
                    for rider in rest {
                        if let Some(task) = self.tasks.get_mut(rider) {
                            task.phase = Phase::Riding {
                                leader: first.clone(),
                            };
                        }
                    }
                }
            }
        }
    }

    /// Riders of `leader` in arrival order.
    fn riders(&self, leader: &str) -> Vec<Id> {
        let mut riders: Vec<&Task> = self
            .tasks
            .values()
            .filter(|task| matches!(&task.phase, Phase::Riding { leader: l } if l == leader))
            .collect();
        riders.sort_by_key(|task| task.seq);
        riders
            .into_iter()
            .map(|task| task.work.id.clone())
            .collect()
    }

    /// A merge-queue entry with a precheck: the check goes in first, on any
    /// machine of the pool, and the entry waits for it.
    fn precheck(&mut self, mut task: Task, _out: &mut Vec<Decision>) {
        let check = Work {
            id: format!("{}.precheck", task.work.id),
            agent: task.work.agent.clone(),
            label: format!("precheck {}", task.work.label),
            lane: "pool".into(),
            class: "light".into(),
            priority: task.work.priority,
            group: task.work.group.clone(),
            check: "citrus.precheck".into(),
            cores: 1,
            ..Work::default()
        };
        task.work.after.push(check.id.clone());
        task.work.precheck = false;
        let mut first = task.clone();
        first.work = check;
        self.tasks.insert(first.work.id.clone(), first);
        self.seq += 1;
        task.seq = self.seq;
        self.tasks.insert(task.work.id.clone(), task);
    }

    /// `id` failed. Alone, it simply ends. A batch splits instead: the ones
    /// the run names end failed and the rest run again at once as one
    /// batch; with no one named, it halves, and each half runs on its own
    /// until the culprit is alone. A good entry never fails for another.
    fn fail(&mut self, id: &str, blame: &[Id], outcome: &'static str, out: &mut Vec<Decision>) {
        let batched = self
            .tasks
            .get(id)
            .is_some_and(|task| self.config.lane(&task.work.lane).batches);
        let mut group = vec![id.to_owned()];
        if batched {
            group.extend(
                self.riders(id)
                    .into_iter()
                    .filter(|rider| self.config.lane(&self.tasks[rider].work.lane).batches),
            );
        }
        if group.len() < 2 {
            self.end(id, false, outcome, out);
            return;
        }
        let named: Vec<Id> = group
            .iter()
            .filter(|member| blame.contains(member))
            .cloned()
            .collect();
        let rest: Vec<Id> = group
            .iter()
            .filter(|member| !named.contains(member))
            .cloned()
            .collect();
        let halves: Vec<(Vec<Id>, String)> = if named.is_empty() {
            let mut sorted = group.clone();
            sorted.sort_by_key(|member| self.tasks[member].seq);
            let (a, b) = sorted.split_at(sorted.len() / 2);
            vec![
                (a.to_vec(), format!("{id}'s batch failed: first half again")),
                (
                    b.to_vec(),
                    format!("{id}'s batch failed: second half after"),
                ),
            ]
        } else {
            vec![(rest, format!("{id}'s batch failed on {}", named.join(", ")))]
        };
        // The rest leave the run first, so the culprits' end takes no one along.
        for member in group.iter().filter(|member| !named.contains(member)) {
            if let Some(task) = self.tasks.get_mut(member) {
                task.phase = Phase::Waiting;
            }
        }
        for culprit in &named {
            if culprit != id {
                out.push(Decision::Finish {
                    id: culprit.clone(),
                    ok: false,
                });
            }
            self.end(culprit, false, outcome, out);
        }
        for (half, reason) in halves {
            self.seq += 1;
            let cohort = self.seq;
            for member in half {
                if let Some(task) = self.tasks.get_mut(&member) {
                    task.phase = Phase::Waiting;
                    task.cohort = cohort;
                    task.why = reason.clone();
                }
                out.push(Decision::Requeue {
                    id: member,
                    reason: reason.clone(),
                });
            }
        }
    }

    /// `id` ended: everyone riding with it ends with the same result, and
    /// whoever rides with them (a batch member others joined).
    fn end(&mut self, id: &str, ok: bool, outcome: &'static str, out: &mut Vec<Decision>) {
        self.done(id, ok, outcome);
        for rider in self.riders(id) {
            out.push(Decision::Finish {
                id: rider.clone(),
                ok,
            });
            self.end(&rider, ok, outcome, out);
        }
    }

    fn done(&mut self, id: &str, ok: bool, outcome: &'static str) {
        if let Some(task) = self.tasks.get_mut(id) {
            task.phase = Phase::Done { ok, outcome };
            task.why.clear();
        }
    }

    /// One scheduling pass: limits, then placement in rank order.
    fn schedule(&mut self, out: &mut Vec<Decision>) {
        self.limits(out);
        self.unservable(out);
        self.hung(out);
        self.reclaim(out);
        self.memory(out);
        self.disk_norm(out);
        self.dependencies(out);
        self.combine(out);
        self.place(out);
        // What ended in this pass leaves its resources in this pass too.
        self.reclaim(out);
    }

    /// Time limits of running commands and expiry of forgotten waiters.
    fn limits(&mut self, out: &mut Vec<Decision>) {
        let now = self.now;
        let mut stop = Vec::new();
        let mut expire = Vec::new();
        for task in self.tasks.values() {
            match &task.phase {
                Phase::Running { started, .. } => {
                    let ttl = rules::ttl(&self.config, &task.work);
                    if ttl > 0 && now - started > ttl {
                        stop.push(task.work.id.clone());
                    }
                }
                Phase::Waiting if rules::expired(task, now) => {
                    expire.push(task.work.id.clone());
                }
                _ => {}
            }
        }
        for id in stop {
            out.push(Decision::Stop {
                id: id.clone(),
                reason: "time limit".into(),
            });
            self.end(&id, false, "timeout", out);
        }
        for id in expire {
            out.push(Decision::Refuse {
                id: id.clone(),
                reason: "waited past the lane limit".into(),
            });
            let riders = self.riders(&id);
            self.done(&id, false, "expired");
            for rider in riders {
                if let Some(task) = self.tasks.get_mut(&rider) {
                    task.phase = Phase::Waiting;
                }
            }
        }
    }

    /// Work no machine of the pool can do is refused at once; work only an
    /// away machine can do waits [`rules::AWAY_WAIT`], then is refused (18.12: a
    /// release waited 2 h 26 min for a Docker agent the pool no longer had).
    fn unservable(&mut self, out: &mut Vec<Decision>) {
        let now = self.now;
        let refuse: Vec<(Id, String)> = self
            .tasks
            .values()
            .filter(|task| task.waiting())
            .filter_map(|task| {
                rules::unservable(self, task, now).map(|why| (task.work.id.clone(), why))
            })
            .collect();
        for (id, reason) in refuse {
            out.push(Decision::Refuse {
                id: id.clone(),
                reason,
            });
            let riders = self.riders(&id);
            self.done(&id, false, "unservable");
            for rider in riders {
                self.done(&rider, false, "unservable");
                out.push(Decision::Finish {
                    id: rider,
                    ok: false,
                });
            }
        }
    }

    /// A running command without a heartbeat holds its lease for nothing
    /// (a hung agent): stop it.
    fn hung(&mut self, out: &mut Vec<Decision>) {
        let now = self.now;
        let hung: Vec<Id> = self
            .tasks
            .values()
            .filter(|task| matches!(task.phase, Phase::Running { .. }))
            .filter(|task| now - task.beat > rules::STALE)
            .map(|task| task.work.id.clone())
            .collect();
        for id in hung {
            out.push(Decision::Stop {
                id: id.clone(),
                reason: "no heartbeat".into(),
            });
            self.fail(&id, &[], "hung", out);
        }
    }

    /// A machine short of memory stops whoever is furthest over what it
    /// reserved (processes outside lanes go first, in `reclaim`).
    fn memory(&mut self, out: &mut Vec<Decision>) {
        let mut victims = Vec::new();
        for (name, machine) in &self.machines {
            if machine.ram_gib == 0 {
                continue;
            }
            let over: Vec<(Id, String)> = self
                .tasks
                .values()
                .filter(|task| task.running_on() == Some(name.as_str()))
                .filter_map(|task| {
                    let why = rules::memory_ceiling(
                        task.ram_used * 1024,
                        task.work.ram_gib,
                        machine.ram_gib,
                        machine.memory_free_percent,
                        task.work.priority,
                    )?;
                    Some((task.work.id.clone(), format!("memory: {why}")))
                })
                .collect();
            if !over.is_empty() {
                victims.extend(over);
                continue;
            }
            let mut used: u64 = self
                .resources
                .values()
                .filter(|r| r.machine == *name && !self.reclaiming.contains(&r.id))
                .map(|r| r.ram_gib)
                .sum();
            let mut running: Vec<&Task> = self
                .tasks
                .values()
                .filter(|task| task.running_on() == Some(name.as_str()))
                .collect();
            used += running
                .iter()
                .map(|t| t.ram_used.max(t.work.ram_gib))
                .sum::<u64>();
            if used <= machine.ram_gib {
                continue;
            }
            running.sort_by_key(|t| {
                (
                    std::cmp::Reverse(t.ram_used.saturating_sub(t.work.ram_gib)),
                    t.work.priority,
                    t.seq,
                )
            });
            if let Some(task) = running.first()
                && task.ram_used > task.work.ram_gib
            {
                victims.push((
                    task.work.id.clone(),
                    format!(
                        "memory: uses {} GiB of {} reserved",
                        task.ram_used, task.work.ram_gib
                    ),
                ));
            }
        }
        for (id, reason) in victims {
            out.push(Decision::Stop {
                id: id.clone(),
                reason,
            });
            self.end(&id, false, "memory", out);
        }
    }

    /// Resources whose owner ended, whose life is over or that run outside
    /// every lane go; caches go least recently used first while the disk is
    /// under the norm.
    fn reclaim(&mut self, out: &mut Vec<Decision>) {
        let now = self.now;
        let mut gone: Vec<(Id, String)> = Vec::new();
        for resource in self.resources.values() {
            if self.reclaiming.contains(&resource.id) {
                continue;
            }
            if let Some(reason) = rules::reclaim(self, resource, now) {
                gone.push((resource.id.clone(), reason));
            }
        }
        // Disk under the norm: unowned or idle caches, oldest first, until
        // the projected free space is back.
        for (name, machine) in &self.machines {
            let mut free = machine.disk_free_gib
                + self
                    .resources
                    .values()
                    .filter(|r| r.machine == *name)
                    .filter(|r| {
                        self.reclaiming.contains(&r.id) || gone.iter().any(|(id, _)| *id == r.id)
                    })
                    .map(|r| r.disk_gib)
                    .sum::<u64>();
            if free >= self.config.disk_norm_gib {
                continue;
            }
            let mut caches: Vec<&Resource> = self
                .resources
                .values()
                .filter(|r| r.machine == *name && r.kind == ResourceKind::Cache)
                .filter(|r| {
                    !self.reclaiming.contains(&r.id) && !gone.iter().any(|(id, _)| *id == r.id)
                })
                .filter(|r| {
                    !rules::owner_live(self, r.owner.as_deref()) || now - r.used > rules::CACHE_IDLE
                })
                .collect();
            caches.sort_by_key(|r| (r.used, r.id.clone()));
            for cache in caches {
                if free >= self.config.disk_norm_gib {
                    break;
                }
                free += cache.disk_gib;
                gone.push((
                    cache.id.clone(),
                    format!("disk under {} GiB on {name}", self.config.disk_norm_gib),
                ));
            }
        }
        for (id, reason) in gone {
            self.reclaiming.insert(id.clone());
            out.push(Decision::Reclaim { id, reason });
        }
    }

    fn disk_norm(&mut self, out: &mut Vec<Decision>) {
        for machine in self.machines.values() {
            if machine.disk_free_gib < self.config.disk_norm_gib {
                if self.trimming.insert(machine.name.clone()) {
                    out.push(Decision::Trim {
                        machine: machine.name.clone(),
                    });
                }
            } else {
                self.trimming.remove(&machine.name);
            }
        }
    }

    /// Work after a failed, expired or cancelled one never runs; after one
    /// never submitted, it waits [`rules::AWAY_WAIT`].
    fn dependencies(&mut self, out: &mut Vec<Decision>) {
        // What a waiter needs first inherits its priority: a merge-queue
        // entry a release waits for ranks as the release.
        let mut raise: Vec<(Id, i32)> = Vec::new();
        for task in self.tasks.values() {
            if matches!(task.phase, Phase::Done { .. }) {
                continue;
            }
            for dep in &task.work.after {
                if let Some(d) = self.tasks.get(dep)
                    && !matches!(d.phase, Phase::Done { .. })
                    && d.work.priority < task.work.priority
                {
                    raise.push((dep.clone(), task.work.priority));
                }
            }
        }
        for (id, priority) in raise {
            if let Some(task) = self.tasks.get_mut(&id) {
                task.work.priority = task.work.priority.max(priority);
            }
        }
        let mut refuse = Vec::new();
        for task in self.tasks.values().filter(|task| task.waiting()) {
            for dep in &task.work.after {
                let failed = match self.tasks.get(dep).map(|t| &t.phase) {
                    Some(Phase::Done { ok, .. }) => !ok,
                    Some(_) => false,
                    None => self.now - task.enqueued >= rules::AWAY_WAIT,
                };
                if failed {
                    refuse.push((task.work.id.clone(), dep.clone()));
                    break;
                }
            }
        }
        for (id, dep) in refuse {
            out.push(Decision::Refuse {
                id: id.clone(),
                reason: format!("{dep} did not pass"),
            });
            self.end(&id, false, "refused", out);
        }
    }

    /// A waiter with the key of an earlier live run rides with it.
    fn combine(&mut self, out: &mut Vec<Decision>) {
        let mut leaders: BTreeMap<String, (u64, Id)> = BTreeMap::new();
        for task in self.tasks.values() {
            let live = matches!(task.phase, Phase::Waiting | Phase::Running { .. });
            if let (true, Some(key)) = (live, rules::combine_key(&task.work)) {
                let running = matches!(task.phase, Phase::Running { .. });
                // A running one leads; else the earliest.
                let rank = if running { 0 } else { task.seq };
                let entry = leaders.entry(key).or_insert((rank, task.work.id.clone()));
                if rank < entry.0 {
                    *entry = (rank, task.work.id.clone());
                }
            }
        }
        let joins: Vec<(Id, Id)> = self
            .tasks
            .values()
            .filter(|task| task.waiting())
            .filter_map(|task| {
                let (_, leader) = leaders.get(&rules::combine_key(&task.work)?)?;
                (leader != &task.work.id).then(|| (task.work.id.clone(), leader.clone()))
            })
            .collect();
        for (id, leader) in joins {
            // The leader takes the higher priority of the two.
            let priority = self.tasks[&id].work.priority;
            if let Some(task) = self.tasks.get_mut(&leader) {
                task.work.priority = task.work.priority.max(priority);
            }
            if let Some(task) = self.tasks.get_mut(&id) {
                task.phase = Phase::Riding {
                    leader: leader.clone(),
                };
                task.why = format!("joined {leader}");
            }
            out.push(Decision::Join { id, leader });
        }
    }

    fn place(&mut self, out: &mut Vec<Decision>) {
        let now = self.now;
        let (order, ranks): (Vec<Id>, Vec<i32>) =
            rules::order(&self.config, &self.tasks, &self.heavy_builds, now)
                .into_iter()
                .unzip();
        let mut usage = rules::Usage::of(self);
        // Mac locks reserved by a blocked head: machine -> its rank.
        let mut reserved: BTreeMap<String, i32> = BTreeMap::new();
        // Lanes whose head waits (per machine): no one behind it starts.
        let mut lane_blocked: BTreeSet<(String, String)> = BTreeSet::new();
        // Lanes whose head waits for the Mac lock alone: no one behind it who
        // needs the lock starts.
        let mut lock_blocked: BTreeSet<(String, String)> = BTreeSet::new();
        let mut kept: BTreeSet<(String, String)> = BTreeSet::new();
        let mut skipped: BTreeSet<Id> = BTreeSet::new();
        let mut why: BTreeMap<Id, String> = BTreeMap::new();
        for (id, &rank) in order.iter().zip(&ranks) {
            if skipped.contains(id) {
                continue;
            }
            let task = &self.tasks[id];
            let lane = self.config.lane(&task.work.lane);
            if let Some(reason) = rules::held_back(task, &self.tasks, now) {
                why.insert(id.clone(), reason);
                rules::block_lane(&lane, task, &mut lane_blocked);
                continue;
            }
            // Behind a waiting head of its lane a command keeps its place on
            // its host; one that may move tries the other machines only.
            let mut elsewhere = None;
            let behind = |host: &String| {
                let key = (task.work.lane.clone(), host.clone());
                lane_blocked.contains(&key)
                    || lock_blocked.contains(&key)
                        && rules::needs_mac_lock(&self.config, &task.work)
            };
            if let Some(host) = &task.work.host
                && behind(host)
            {
                if !task.work.offload {
                    why.insert(id.clone(), "behind the lane's head".into());
                    continue;
                }
                let mut away = task.clone();
                away.work.tried.push(host.clone());
                elsewhere = Some(away);
            }
            let fit = rules::fit(
                self,
                &usage,
                &reserved,
                elsewhere.as_ref().unwrap_or(task),
                rank,
            );
            match fit {
                Ok(placement) => {
                    // The fair Mac turn: the other Mac lane's head may take
                    // this lock first (opus-pool2 18.12).
                    let mut chosen = id.clone();
                    let mut placement = placement;
                    if placement.mac_lock
                        && let Some(peer) =
                            rules::mac_turn_peer(self, &order, task, &placement.machine, &skipped)
                        && let Ok(peer_place) =
                            rules::fit(self, &usage, &reserved, &self.tasks[&peer], rank)
                    {
                        why.insert(id.clone(), format!("yields the Mac turn to {peer}"));
                        rules::block_lane(&lane, task, &mut lane_blocked);
                        skipped.insert(peer.clone());
                        chosen = peer;
                        placement = peer_place;
                    }
                    let task = &self.tasks[&chosen];
                    let batch = if self.config.lane(&task.work.lane).batches {
                        rules::batch(&self.config, &order, &self.tasks, task, &skipped, now)
                    } else {
                        Vec::new()
                    };
                    usage.take(&self.config, task, &placement);
                    // Only mac-sim and mac-xcode take turns (`record_mac_turn`):
                    // a `heavy` command between them does not change whose is next.
                    if self.config.lane(&task.work.lane).mac_lock == MacLock::Always {
                        self.mac_last_turn
                            .insert(placement.machine.clone(), task.work.lane.clone());
                    }
                    // A command that left for another machine took no turn here.
                    if task.work.lane == "heavy"
                        && task.work.host.as_ref() == Some(&placement.machine)
                    {
                        let aged = rules::aged_check(task, now);
                        let builds = self
                            .heavy_builds
                            .entry(placement.machine.clone())
                            .or_default();
                        *builds = rules::builds_after(task.work.priority, aged, *builds);
                    }
                    for member in &batch {
                        skipped.insert(member.clone());
                    }
                    self.start(&chosen, &placement, &batch, out);
                }
                Err(blocker) => {
                    if rules::reserves(task, &blocker, now) {
                        for machine in &blocker.machines {
                            let slot = reserved.entry(machine.clone()).or_insert(rank);
                            *slot = (*slot).max(rank);
                        }
                    }
                    if let Some(machine) = &blocker.short_of_room
                        && now - task.enqueued >= rules::ROOM_WAIT
                    {
                        usage.keep_room(machine, task);
                    }
                    if rules::waits_for_mac_lock(&lane, task, &blocker)
                        && let Some(host) = &task.work.host
                    {
                        let key = (task.work.lane.clone(), host.clone());
                        if rules::keeps_place(&lane, task, now) && kept.insert(key.clone()) {
                            usage.keep_place(host, &task.work.lane);
                        }
                        lock_blocked.insert(key);
                    } else {
                        rules::block_lane(&lane, task, &mut lane_blocked);
                    }
                    why.insert(id.clone(), blocker.reason);
                }
            }
        }
        for (id, reason) in why {
            if let Some(task) = self.tasks.get_mut(&id)
                && task.waiting()
            {
                task.why = reason;
            }
        }
    }

    fn start(
        &mut self,
        id: &str,
        placement: &rules::Placement,
        batch: &[Id],
        out: &mut Vec<Decision>,
    ) {
        let now = self.now;
        if let Some(task) = self.tasks.get_mut(id) {
            task.phase = Phase::Running {
                machine: placement.machine.clone(),
                started: now,
                device: placement.device.clone(),
            };
            task.beat = now;
            task.ram_used = 0;
            task.why.clear();
        }
        for member in batch {
            if let Some(task) = self.tasks.get_mut(member) {
                task.phase = Phase::Riding {
                    leader: id.to_owned(),
                };
                task.why = format!("in the batch of {id}");
            }
        }
        out.push(Decision::Start {
            id: id.to_owned(),
            machine: placement.machine.clone(),
            device: placement.device.clone(),
            batch: batch.to_vec(),
        });
    }

    /// Invariants that hold after every step (the simulator checks them).
    pub fn check(&self) -> Result<(), String> {
        let mut mac: BTreeMap<&str, &str> = BTreeMap::new();
        let mut lanes: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        let mut cores: BTreeMap<&str, u32> = BTreeMap::new();
        let mut devices: BTreeSet<(&str, &str)> = BTreeSet::new();
        for task in self.tasks.values() {
            match &task.phase {
                Phase::Running {
                    machine, device, ..
                } => {
                    let Some(m) = self.machines.get(machine) else {
                        return Err(format!("{} runs on gone {machine}", task.work.id));
                    };
                    if rules::needs_mac_lock(&self.config, &task.work)
                        && let Some(other) = mac.insert(machine, &task.work.id)
                    {
                        return Err(format!(
                            "{other} and {} hold the Mac lock of {machine}",
                            task.work.id
                        ));
                    }
                    let count = lanes.entry((machine, &task.work.lane)).or_default();
                    *count += 1;
                    if *count > self.config.lane(&task.work.lane).capacity.max(1) {
                        return Err(format!(
                            "lane {} over capacity on {machine}",
                            task.work.lane
                        ));
                    }
                    let used = cores.entry(machine).or_default();
                    // A lane command on its host may start over the pool's.
                    if rules::counts_cores(&self.config.lane(&task.work.lane), &task.work, machine)
                    {
                        *used += task.work.cores;
                    }
                    if *used > m.cpus.max(1) {
                        return Err(format!("{machine} over its {} cores", m.cpus));
                    }
                    if let Some(device) = device
                        && !devices.insert((machine, device))
                    {
                        return Err(format!("device {device} leased twice"));
                    }
                    for dep in &task.work.after {
                        if !matches!(
                            self.tasks.get(dep).map(|t| &t.phase),
                            Some(Phase::Done { ok: true, .. })
                        ) {
                            return Err(format!("{} runs before {dep} passed", task.work.id));
                        }
                    }
                }
                Phase::Riding { leader } => {
                    // A leader may itself ride in a batch; it must not have ended.
                    let live = self
                        .tasks
                        .get(leader)
                        .is_some_and(|t| !matches!(t.phase, Phase::Done { .. }));
                    if !live {
                        return Err(format!("{} rides with ended {leader}", task.work.id));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
