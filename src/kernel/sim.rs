//! Deterministic simulator of the pool around the kernel: virtual time, a
//! seeded generator, machines, devices, disk and agents — good ones and bad
//! ones (owner 18.12: whatever agents do, Citrus brings them to order).
//!
//! Bad agents, mixed at random: leave caches and worktrees behind, start a
//! simulator or build outside the lane, hang holding a lease, crash mid-run,
//! repeat their submit in a loop, flood identical builds, eat more memory than
//! they reserved. Faults: the MacBook leaves and returns, its battery drains,
//! the disk fills. After every kernel step the simulator checks the
//! invariants; a run reports per-class times, machine idleness and fairness.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::rules::{self, OWNER_BUILD};
use super::{
    Battery, Config, Decision, Event, HOUR, Id, Kernel, MINUTE, Machine, Ms, Phase, Resource,
    ResourceKind, SECOND, Work,
};

/// xorshift64*: a few lines, no dependency, the same sequence everywhere.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }

    pub fn range(&mut self, low: Ms, high: Ms) -> Ms {
        low + self.below((high - low).max(1) as u64) as Ms
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Behavior {
    Good,
    /// Leaves caches and worktrees behind when it ends.
    Litter,
    /// Starts heavy processes outside the lanes.
    Bypass,
    /// Some of its commands stop beating and never end.
    Hangs,
    /// Its session dies mid-run.
    Crashes,
    /// Submits the same command again and again.
    Loops,
    /// Floods identical iOS builds.
    Duplicates,
    /// Uses far more memory than it reserved.
    Hog,
}

pub const BEHAVIORS: &[Behavior] = &[
    Behavior::Good,
    Behavior::Litter,
    Behavior::Bypass,
    Behavior::Hangs,
    Behavior::Crashes,
    Behavior::Loops,
    Behavior::Duplicates,
    Behavior::Hog,
];

#[derive(Clone, Debug)]
pub struct Scenario {
    pub seed: u64,
    pub agents: usize,
    /// Commands each agent submits (about).
    pub works_per_agent: usize,
    /// Agents submit within this time; the run continues until all is done.
    pub horizon: Ms,
    /// Share of bad agents (percent).
    pub bad_percent: u64,
    /// MacBook leaving, battery drain, disk filling.
    pub faults: bool,
    pub config: Config,
}

impl Scenario {
    pub fn new(seed: u64) -> Scenario {
        Scenario {
            seed,
            agents: 6,
            works_per_agent: 8,
            horizon: 2 * HOUR,
            bad_percent: 60,
            faults: true,
            config: Config::citrus(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClassStats {
    pub count: usize,
    pub passed: usize,
    /// Submit to result, minutes.
    pub mean_turnaround: f64,
    pub max_turnaround: f64,
    pub mean_wait: f64,
    pub max_wait: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub seed: u64,
    pub submitted: usize,
    pub outcomes: BTreeMap<String, usize>,
    pub classes: BTreeMap<String, ClassStats>,
    /// Share of time each machine ran nothing while work waited for it.
    pub idle_while_waiting: BTreeMap<String, f64>,
    /// Longest wait to start of anything that started (minutes).
    pub max_wait: f64,
    /// Jain index of mean slowdown across lanes (1.0: perfectly even).
    pub fairness: f64,
    pub reclaimed: usize,
    pub bypass_killed: usize,
    pub joined: usize,
    /// Merge-queue batches that failed and split.
    pub batch_splits: usize,
    /// Broken entries a precheck stopped before any batch.
    pub prechecked_out: usize,
    /// Most times one waiter saw a later command of its own lane, class and
    /// priority (or lower) start first.
    pub max_overtaken: u32,
    pub violations: Vec<String>,
    /// Hash of every decision with its time: equal runs, equal digests.
    pub digest: u64,
    pub end: Ms,
}

#[derive(Clone, Debug)]
struct Plan {
    class: String,
    lane: String,
    duration: Ms,
    fails: bool,
    hangs: bool,
    hog: bool,
    submitted: Ms,
}

// Kernel events dominate the queue: boxing them buys nothing here.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
enum Sim {
    Kernel(Event),
    /// A running command ends (if still the same run).
    End {
        id: Id,
        epoch: u64,
    },
    Beat {
        id: Id,
        epoch: u64,
    },
    Hog {
        id: Id,
        epoch: u64,
    },
    AgentSubmit {
        agent: usize,
    },
    AgentEnd {
        agent: usize,
    },
    BatteryDrain,
    Tick,
}

struct World {
    kernel: Kernel,
    rng: Rng,
    queue: BinaryHeap<Reverse<(Ms, u64)>>,
    events: BTreeMap<u64, Sim>,
    seq: u64,
    plans: BTreeMap<Id, Plan>,
    epochs: BTreeMap<Id, u64>,
    started: BTreeMap<Id, Ms>,
    ended: BTreeMap<Id, Ms>,
    agents: Vec<(String, Behavior, usize, bool)>,
    disk_total: BTreeMap<String, u64>,
    disk_base: BTreeMap<String, u64>,
    macbook_battery: u8,
    macbook_away: bool,
    next_id: u64,
    report: Report,
    horizon: Ms,
    busy_since: BTreeMap<String, (Ms, bool)>,
    /// Releases to abandon, and when; and those abandoned.
    abandons: Vec<(Ms, String)>,
    abandoned: std::collections::BTreeSet<String>,
    idle: BTreeMap<String, Ms>,
    /// Members of each running batch, by leader.
    batches: BTreeMap<Id, Vec<Id>>,
    /// How often each waiter was overtaken ([`Report::max_overtaken`]).
    overtaken: BTreeMap<Id, u32>,
}

/// Nobody starves: a waiter that could run sees at most this many later
/// commands of its kind start before it. `heavy` lets an old check pass after
/// every two owner builds, so the number is not zero.
const OVERTAKEN_LIMIT: u32 = 8;

fn macs() -> Vec<Machine> {
    vec![
        Machine {
            name: "machome".into(),
            labels: vec!["macos".into(), "docker".into(), "network".into()],
            borrowed: false,
            cpus: 12,
            disk_free_gib: 0,
            battery: None,
            devices: vec![
                ("iphone-1".into(), "iphone".into()),
                ("iphone-2".into(), "iphone".into()),
                ("android-1".into(), "android".into()),
            ],
            ram_gib: 32,
            memory_free_percent: None,
            swapping: false,
            declines: Vec::new(),
        },
        Machine {
            name: "macbook".into(),
            labels: vec!["macos".into()],
            borrowed: true,
            cpus: 10,
            disk_free_gib: 0,
            battery: Some(Battery {
                percent: 90,
                charging: false,
            }),
            devices: vec![("iphone-3".into(), "iphone".into())],
            ram_gib: 16,
            memory_free_percent: None,
            swapping: false,
            declines: vec!["garvis.ops.*".into()],
        },
    ]
}

impl World {
    fn at(&mut self, at: Ms, event: Sim) {
        self.seq += 1;
        self.events.insert(self.seq, event);
        self.queue.push(Reverse((at, self.seq)));
    }

    fn violation(&mut self, text: String) {
        if self.report.violations.len() < 20 {
            self.report
                .violations
                .push(format!("+{}s: {text}", self.kernel.now / SECOND));
        }
    }

    fn disk_free(&self, machine: &str) -> u64 {
        let used: u64 = self
            .kernel
            .resources
            .values()
            .filter(|r| r.machine == machine)
            .map(|r| r.disk_gib)
            .sum::<u64>()
            + self.disk_base.get(machine).copied().unwrap_or(0);
        self.disk_total
            .get(machine)
            .copied()
            .unwrap_or(0)
            .saturating_sub(used)
    }

    fn feed(&mut self, at: Ms, event: Event) {
        if let Event::CancelGroup { group } = &event {
            self.abandoned.insert(group.clone());
        }
        let agent_gone = match &event {
            Event::AgentGone { name } => Some(name.clone()),
            _ => None,
        };
        let disk_changes = matches!(
            event,
            Event::Resource(_) | Event::ResourceGone { .. } | Event::MachineUp(_)
        );
        let decisions = self.kernel.step(at, event.clone());
        for decision in &decisions {
            let text = format!("{at}:{decision:?}");
            for byte in text.bytes() {
                self.report.digest =
                    (self.report.digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
            }
        }
        self.invariants(&decisions);
        for decision in decisions {
            self.carry_out(at, decision);
        }
        if let Some(name) = agent_gone {
            let ids: Vec<Id> = self
                .kernel
                .tasks
                .values()
                .filter(|t| t.work.agent == name && matches!(t.phase, Phase::Done { .. }))
                .map(|t| t.work.id.clone())
                .collect();
            for id in ids {
                self.ended.entry(id).or_insert(at);
            }
        }
        if disk_changes {
            let names: Vec<String> = self.kernel.machines.keys().cloned().collect();
            for name in names {
                let free = self.disk_free(&name);
                if self.kernel.machines[&name].disk_free_gib != free {
                    self.at(
                        at,
                        Sim::Kernel(Event::Disk {
                            machine: name,
                            free_gib: free,
                        }),
                    );
                }
            }
        }
        self.account_idle(at);
    }

    /// Idle time: a machine with nothing running while some waiter could use it.
    fn account_idle(&mut self, at: Ms) {
        let names: Vec<String> = self.kernel.machines.keys().cloned().collect();
        for name in names {
            let running = self
                .kernel
                .tasks
                .values()
                .any(|t| t.running_on() == Some(name.as_str()));
            let waiting = self.kernel.tasks.values().any(|t| {
                t.waiting()
                    && t.blocked.is_none()
                    && t.work.host.as_deref().is_none_or(|h| h == name)
                    && rules::held_back(t, &self.kernel.tasks, at).is_none()
                    && rules::machine_refuses(
                        &self.kernel.config,
                        &self.kernel.machines[&name],
                        &t.work,
                    )
                    .is_none()
            });
            let idle_now = !running && waiting;
            let (since, was_idle) = self.busy_since.get(&name).copied().unwrap_or((at, false));
            if was_idle {
                *self.idle.entry(name.clone()).or_default() += at - since;
            }
            self.busy_since.insert(name, (at, idle_now));
        }
    }

    fn invariants(&mut self, decisions: &[Decision]) {
        if let Err(error) = self.kernel.check() {
            self.violation(error);
        }
        // Nothing of an abandoned release holds a place.
        let left: Vec<Id> = self
            .kernel
            .tasks
            .values()
            .filter(|t| !matches!(t.phase, Phase::Done { .. }))
            .filter(|t| {
                t.work
                    .group
                    .as_ref()
                    .is_some_and(|g| self.abandoned.contains(g))
            })
            .map(|t| t.work.id.clone())
            .collect();
        for id in left {
            self.violation(format!("{id} of an abandoned release still holds a place"));
        }
        let now = self.kernel.now;
        for decision in decisions {
            if let Decision::Start { id, batch, .. } = decision {
                for member in std::iter::once(id).chain(batch) {
                    let check = format!("{member}.precheck");
                    if matches!(
                        self.kernel.tasks.get(&check).map(|t| &t.phase),
                        Some(Phase::Done { ok: false, .. })
                    ) {
                        self.violation(format!("{member} ran after its precheck failed"));
                    }
                }
            }
            if let Decision::Refuse { reason, .. } = decision
                && reason.contains(".precheck did not pass")
            {
                self.report.prechecked_out += 1;
            }
            if let Decision::Start { id, machine, .. } = decision {
                let task = &self.kernel.tasks[id];
                if let Some(m) = self.kernel.machines.get(machine)
                    && let Some(why) = rules::machine_refuses(&self.kernel.config, m, &task.work)
                {
                    self.violation(format!("{id} started on {machine}: {why}"));
                }
            }
        }
        self.nobody_starves(decisions);
        self.disk_comes_back();
        for decision in decisions {
            if let Decision::Reclaim { id, .. } = decision
                && self.kernel.resources.get(id).is_some_and(|r| r.unsaved)
            {
                self.violation(format!("{id} deleted with unsaved work"));
            }
        }
        // Ownerless, expired and out-of-lane resources are on their way out.
        let stray: Vec<String> = self
            .kernel
            .resources
            .values()
            .filter(|r| !self.kernel.reclaiming.contains(&r.id))
            .filter(|r| rules::reclaim(&self.kernel, r, now).is_some())
            .map(|r| r.id.clone())
            .collect();
        for id in stray {
            self.violation(format!("{id} should have been reclaimed"));
        }
        // One run per identical work.
        let mut keys = BTreeMap::new();
        let mut twice = None;
        for task in self.kernel.tasks.values() {
            if matches!(task.phase, Phase::Running { .. })
                && let Some(key) = rules::combine_key(&task.work)
                && let Some(other) = keys.insert(key, task.work.id.clone())
            {
                twice = Some(format!("{other} and {} run the same work", task.work.id));
                break;
            }
        }
        if let Some(text) = twice {
            self.violation(text);
        }
    }

    /// Each start is held against the waiters it passed: same lane, class and
    /// host, not lower priority, there before it, and free to run there.
    fn nobody_starves(&mut self, decisions: &[Decision]) {
        let now = self.kernel.now;
        let mut passed: Vec<Id> = Vec::new();
        for decision in decisions {
            let Decision::Start { id, machine, .. } = decision else {
                continue;
            };
            let (Some(first), Some(m)) =
                (self.kernel.tasks.get(id), self.kernel.machines.get(machine))
            else {
                continue;
            };
            passed.extend(
                self.kernel
                    .tasks
                    .values()
                    .filter(|t| t.waiting())
                    .filter(|t| {
                        t.work.lane == first.work.lane
                            && t.work.class == first.work.class
                            && t.work.host == first.work.host
                            && t.work.device == first.work.device
                            && t.work.cores <= first.work.cores
                            && t.work.ram_gib <= first.work.ram_gib
                            && t.work.priority >= first.work.priority
                            && (t.enqueued, t.seq) < (first.enqueued, first.seq)
                    })
                    .filter(|t| rules::held_back(t, &self.kernel.tasks, now).is_none())
                    .filter(|t| rules::machine_refuses(&self.kernel.config, m, &t.work).is_none())
                    .map(|t| t.work.id.clone()),
            );
        }
        for id in passed {
            let count = self.overtaken.entry(id.clone()).or_default();
            *count += 1;
            let count = *count;
            self.report.max_overtaken = self.report.max_overtaken.max(count);
            if count == OVERTAKEN_LIMIT + 1 {
                self.violation(format!("{id} starves: {count} later commands went first"));
            }
        }
    }

    /// Free disk under the floor lasts only while nothing can be deleted: every
    /// cache nobody uses is already on its way out.
    fn disk_comes_back(&mut self) {
        let floor = self.kernel.config.disk_floor_gib;
        let now = self.kernel.now;
        let mut left = Vec::new();
        for machine in self.kernel.machines.values() {
            let mine: Vec<&Resource> = self
                .kernel
                .resources
                .values()
                .filter(|r| r.machine == machine.name)
                .collect();
            let leaving: u64 = mine
                .iter()
                .filter(|r| self.kernel.reclaiming.contains(&r.id))
                .map(|r| r.disk_gib)
                .sum();
            if machine.disk_free_gib + leaving >= floor {
                continue;
            }
            let unused = mine.iter().find(|r| {
                r.kind == ResourceKind::Cache
                    && !self.kernel.reclaiming.contains(&r.id)
                    && (!rules::owner_live(&self.kernel, r.owner.as_deref())
                        || now - r.used > rules::CACHE_IDLE)
            });
            if let Some(cache) = unused {
                left.push(format!(
                    "{} under the disk floor keeps unused {}",
                    machine.name, cache.id
                ));
            }
        }
        for text in left {
            self.violation(text);
        }
    }

    fn bump(&mut self, id: &str) -> u64 {
        let epoch = self.epochs.entry(id.to_owned()).or_default();
        *epoch += 1;
        *epoch
    }

    fn carry_out(&mut self, at: Ms, decision: Decision) {
        match decision {
            Decision::Start {
                id, device, batch, ..
            } => {
                self.started.entry(id.clone()).or_insert(at);
                for member in &batch {
                    self.started.entry(member.clone()).or_insert(at);
                }
                if batch.is_empty() {
                    self.batches.remove(&id);
                } else {
                    self.batches.insert(id.clone(), batch.clone());
                }
                let epoch = self.bump(&id);
                let Some(plan) = self.plans.get(&id).cloned() else {
                    return;
                };
                if device.is_some() {
                    let machine = self.kernel.tasks[&id]
                        .running_on()
                        .unwrap_or_default()
                        .to_owned();
                    self.at(
                        at,
                        Sim::Kernel(Event::Resource(Resource {
                            id: format!("lease:{id}:{epoch}"),
                            kind: ResourceKind::Lease,
                            machine,
                            owner: Some(id.clone()),
                            disk_gib: 0,
                            ram_gib: 0,
                            cores: 0,
                            used: at,
                            ttl: 0,
                            unsaved: false,
                        })),
                    );
                }
                // A build leaves its outputs on the disk, whoever started it.
                if matches!(plan.class.as_str(), "swift" | "cargo") {
                    let machine = self.kernel.tasks[&id]
                        .running_on()
                        .unwrap_or_default()
                        .to_owned();
                    let outputs = Resource {
                        id: format!("outputs:{id}:{epoch}"),
                        kind: ResourceKind::Cache,
                        machine,
                        owner: Some(id.clone()),
                        disk_gib: self.rng.range(1, 5) as u64,
                        ram_gib: 0,
                        cores: 0,
                        used: at,
                        ttl: 0,
                        unsaved: false,
                    };
                    self.at(at, Sim::Kernel(Event::Resource(outputs)));
                }
                if !plan.hangs {
                    self.at(
                        at + plan.duration,
                        Sim::End {
                            id: id.clone(),
                            epoch,
                        },
                    );
                    let mut beat = at + MINUTE;
                    while beat < at + plan.duration {
                        self.at(
                            beat,
                            Sim::Beat {
                                id: id.clone(),
                                epoch,
                            },
                        );
                        beat += MINUTE;
                    }
                }
                if plan.hog {
                    self.at(at + MINUTE / 2, Sim::Hog { id, epoch });
                }
            }
            Decision::Finish { id, .. } | Decision::Refuse { id, .. } => {
                self.ended.entry(id.clone()).or_insert(at);
                self.bump(&id);
            }
            Decision::Stop { id, .. } => {
                self.bump(&id);
                if matches!(
                    self.kernel.tasks.get(&id).map(|t| &t.phase),
                    Some(Phase::Done { .. })
                ) {
                    self.ended.entry(id).or_insert(at);
                }
            }
            Decision::Requeue { id, reason } => {
                if reason.contains("batch failed") {
                    self.report.batch_splits += 1;
                }
                self.bump(&id);
            }
            Decision::Join { .. } => self.report.joined += 1,
            Decision::Trim { .. } => {}
            Decision::Reclaim { id, reason } => {
                self.report.reclaimed += 1;
                if reason.contains("outside a lane") {
                    self.report.bypass_killed += 1;
                }
                self.at(at + SECOND, Sim::Kernel(Event::ResourceGone { id }));
            }
        }
    }

    fn new_work(&mut self, agent: usize, at: Ms) -> Vec<Work> {
        let (name, behavior, _, _) = self.agents[agent].clone();
        let rng = &mut self.rng;
        let kind = rng.below(100);
        let (lane, class, low, high) = match kind {
            0..=19 => ("mac-xcode", "swift", 4, 14),
            20..=34 => ("mac-sim", "sim", 5, 12),
            35..=49 => ("heavy", "cargo", 2, 8),
            50..=79 => (
                "pool",
                *rng.pick(&["docker", "cargo", "light", "tiny"]),
                1,
                5,
            ),
            80..=89 => ("merge-queue", "cargo", 3, 8),
            _ => ("local", "light", 1, 3),
        };
        let priority = match lane {
            "merge-queue" => 40,
            _ => *rng.pick(&[0, 0, 0, 10, 30]),
        };
        let host = match lane {
            "pool" | "merge-queue" => None,
            _ => Some(if rng.chance(70) { "machome" } else { "macbook" }.to_owned()),
        };
        self.next_id += 1;
        let id = format!("{name}-{}", self.next_id);
        let label = format!("{class} {}", rng.below(1000));
        let combine = (behavior == Behavior::Duplicates || (class == "swift" && rng.chance(30)))
            .then(|| format!("ios-check:{}", rng.below(4)));
        let class = if combine.is_some() { "swift" } else { class };
        // Pool checks: some only Mac Home may run (admission revoked on the
        // MacBook), some need the network.
        let check = if lane == "pool" {
            (*rng.pick(&[
                "garvis.ops.manifests",
                "garvis.rust.lint",
                "web.audit",
                "citrus.test",
            ]))
            .to_owned()
        } else {
            String::new()
        };
        let needs = if check == "web.audit" {
            vec!["network".to_owned()]
        } else {
            Vec::new()
        };
        let lane = if combine.is_some() { "mac-xcode" } else { lane };
        let device = (lane == "mac-sim" && rng.chance(60))
            .then(|| (if rng.chance(70) { "iphone" } else { "android" }).to_owned());
        let work = Work {
            id: id.clone(),
            agent: name.clone(),
            label,
            lane: lane.into(),
            class: class.into(),
            priority,
            host,
            cores: rng.range(1, 5) as u32,
            ram_gib: rng.range(1, 7) as u64,
            device,
            combine,
            check,
            needs,
            ..Work::default()
        };
        let duration = rng.range(low * MINUTE, high * MINUTE);
        // A merge-queue branch may be broken (18.12: a clippy error); a
        // precheck catches most such errors before the batch.
        let merge = work.lane == "merge-queue";
        let broken = merge && rng.chance(15);
        let caught = broken && rng.chance(70);
        let precheck = merge && rng.chance(70);
        let work = Work { precheck, ..work };
        let plan = Plan {
            class: work.class.clone(),
            lane: work.lane.clone(),
            duration,
            fails: broken || rng.chance(5),
            hangs: behavior == Behavior::Hangs && rng.chance(40),
            hog: behavior == Behavior::Hog && rng.chance(60),
            submitted: at,
        };
        if precheck {
            let check = Plan {
                class: "light".into(),
                lane: "pool".into(),
                duration: rng.range(MINUTE, 3 * MINUTE),
                fails: caught,
                hangs: false,
                hog: false,
                submitted: at,
            };
            self.plans.insert(format!("{id}.precheck"), check);
        }
        self.plans.insert(id.clone(), plan);
        let mut works = vec![work.clone()];
        // A release after its check, now and then.
        if rng.chance(8) {
            self.next_id += 1;
            let group = format!("rel-{}", self.next_id);
            let release = Work {
                id: format!("{name}-{}", self.next_id),
                label: format!("release {}", self.next_id),
                group: Some(group.clone()),
                lane: "heavy".into(),
                class: "cargo".into(),
                priority: 50,
                after: vec![id],
                combine: None,
                device: None,
                ..work.clone()
            };
            let mut plan = self.plans[&work.id].clone();
            plan.hangs = false;
            plan.lane = "heavy".into();
            self.plans.insert(release.id.clone(), plan.clone());
            works.push(release.clone());
            // A second step of the same release, and sometimes the release
            // is abandoned while its steps wait (18.12: two waiters sat
            // 3 h 44 min after an abandon).
            self.next_id += 1;
            let step = Work {
                id: format!("{name}-{}", self.next_id),
                label: format!("release step {}", self.next_id),
                ..release
            };
            self.plans.insert(step.id.clone(), plan);
            works.push(step);
            if rng.chance(40) {
                let later = at + rng.range(MINUTE, 30 * MINUTE);
                self.abandons.push((later, group));
            }
        }
        if behavior == Behavior::Loops {
            for _ in 0..rng.range(2, 6) {
                self.next_id += 1;
                let repeat = Work {
                    id: format!("{name}-{}", self.next_id),
                    after: Vec::new(),
                    ..work.clone()
                };
                self.plans
                    .insert(repeat.id.clone(), self.plans[&work.id].clone());
                works.push(repeat);
            }
        }
        works
    }

    fn agent_submit(&mut self, agent: usize, at: Ms) {
        let (name, behavior, left, alive) = self.agents[agent].clone();
        if !alive || left == 0 {
            return;
        }
        self.agents[agent].2 -= 1;
        let works = self.new_work(agent, at);
        for (later, group) in std::mem::take(&mut self.abandons) {
            self.at(later, Sim::Kernel(Event::CancelGroup { group }));
        }
        for work in &works {
            self.report.submitted += 1;
            self.feed(at, Event::Submit(work.clone()));
        }
        let first = works[0].id.clone();
        // The merge queue's backlog holds an entry back for a while.
        if works[0].lane == "merge-queue" && self.rng.chance(30) {
            let reason = "waiting for the queue's backlog".to_owned();
            self.feed(
                at,
                Event::Block {
                    id: first.clone(),
                    reason,
                },
            );
            let later = at + self.rng.range(MINUTE, 20 * MINUTE);
            self.at(later, Sim::Kernel(Event::Unblock { id: first.clone() }));
        }
        // The owner raises a command now and then.
        if self.rng.chance(5) {
            let later = at + self.rng.range(MINUTE, 30 * MINUTE);
            let priority = Event::Priority {
                id: first.clone(),
                priority: 30,
            };
            self.at(later, Sim::Kernel(priority));
        }
        // A looping agent gives up on one of its repeats.
        if behavior == Behavior::Loops && works.len() > 1 && self.rng.chance(50) {
            let id = works[works.len() - 1].id.clone();
            let later = at + self.rng.range(SECOND, 10 * MINUTE);
            self.at(later, Sim::Kernel(Event::Cancel { id }));
        }
        let machine = if self.rng.chance(70) {
            "machome"
        } else {
            "macbook"
        }
        .to_owned();
        if matches!(behavior, Behavior::Litter | Behavior::Good) && self.rng.chance(30) {
            self.next_id += 1;
            let cache = Resource {
                id: format!("cache:{name}:{}", self.next_id),
                kind: ResourceKind::Cache,
                machine: machine.clone(),
                owner: Some(name.clone()),
                disk_gib: self.rng.range(2, 15) as u64,
                ram_gib: 0,
                cores: 0,
                used: at,
                ttl: 0,
                unsaved: false,
            };
            self.feed(at, Event::Resource(cache));
        }
        if behavior == Behavior::Bypass && self.rng.chance(50) {
            self.next_id += 1;
            let process = Resource {
                id: format!("process:{name}:{}", self.next_id),
                kind: ResourceKind::Process,
                machine,
                owner: self.rng.chance(50).then(|| name.clone()),
                disk_gib: 0,
                ram_gib: 6,
                cores: 4,
                used: at,
                ttl: 0,
                unsaved: false,
            };
            self.feed(at, Event::Resource(process));
        }
        if self.agents[agent].2 > 0 {
            let next = at + self.rng.range(MINUTE, self.horizon / 4);
            self.at(next.min(self.horizon), Sim::AgentSubmit { agent });
        }
    }

    fn agent_end(&mut self, agent: usize, at: Ms) {
        let (name, behavior, _, alive) = self.agents[agent].clone();
        if !alive {
            return;
        }
        self.agents[agent].3 = false;
        // Well-behaved agents remove their worktree; the rest leave it.
        if !matches!(behavior, Behavior::Litter | Behavior::Crashes) {
            let mine: Vec<Id> = self
                .kernel
                .resources
                .values()
                .filter(|r| {
                    r.kind == ResourceKind::Worktree && r.owner.as_deref() == Some(name.as_str())
                })
                .map(|r| r.id.clone())
                .collect();
            for id in mine {
                self.feed(at, Event::ResourceGone { id });
            }
        }
        self.feed(at, Event::AgentGone { name });
    }

    fn handle(&mut self, at: Ms, event: Sim) {
        match event {
            Sim::Kernel(event) => self.feed(at, event),
            Sim::End { id, epoch } => {
                if self.epochs.get(&id) == Some(&epoch) {
                    // A batch passes only if every member does; the run
                    // names the culprits most of the time.
                    let members: Vec<Id> = self
                        .batches
                        .remove(&id)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|m| {
                            matches!(&self.kernel.tasks[m].phase,
                                Phase::Riding { leader } if *leader == id)
                        })
                        .collect();
                    let broken: Vec<Id> = std::iter::once(id.clone())
                        .chain(members.iter().cloned())
                        .filter(|m| self.plans.get(m).is_some_and(|p| p.fails))
                        .collect();
                    if !members.is_empty() && !broken.is_empty() {
                        let blame = if self.rng.chance(60) {
                            broken
                        } else {
                            Vec::new()
                        };
                        self.ended.entry(id.clone()).or_insert(at);
                        self.feed(at, Event::Failed { id, blame });
                        return;
                    }
                    let ok = !self.plans[&id].fails;
                    self.ended.entry(id.clone()).or_insert(at);
                    let leases: Vec<Id> = self
                        .kernel
                        .resources
                        .values()
                        .filter(|r| {
                            r.kind == ResourceKind::Lease && r.owner.as_deref() == Some(id.as_str())
                        })
                        .map(|r| r.id.clone())
                        .collect();
                    self.feed(at, Event::Finished { id, ok });
                    for lease in leases {
                        if self.kernel.resources.contains_key(&lease)
                            && !self.kernel.reclaiming.contains(&lease)
                        {
                            self.feed(at, Event::ResourceGone { id: lease });
                        }
                    }
                }
            }
            Sim::Beat { id, epoch } => {
                if self.epochs.get(&id) == Some(&epoch) {
                    self.feed(at, Event::Beat { id });
                }
            }
            Sim::Hog { id, epoch } => {
                if self.epochs.get(&id) == Some(&epoch) {
                    let reserved = self.kernel.tasks[&id].work.ram_gib;
                    self.feed(
                        at,
                        Event::Usage {
                            id,
                            ram_gib: reserved * 4 + 8,
                            cores: 8,
                        },
                    );
                }
            }
            Sim::AgentSubmit { agent } => self.agent_submit(agent, at),
            Sim::AgentEnd { agent } => self.agent_end(agent, at),
            Sim::BatteryDrain => {
                if self.macbook_away {
                    return;
                }
                let charging =
                    self.macbook_battery < 20 || (self.macbook_battery < 95 && self.rng.chance(20));
                self.macbook_battery = if charging {
                    (self.macbook_battery + 3).min(100)
                } else {
                    self.macbook_battery.saturating_sub(2)
                };
                let battery = Battery {
                    percent: self.macbook_battery,
                    charging,
                };
                self.feed(
                    at,
                    Event::Battery {
                        machine: "macbook".into(),
                        battery,
                    },
                );
            }
            Sim::Tick => self.feed(at, Event::Tick),
        }
    }
}

/// Run one scenario to the end and report.
pub fn run(scenario: &Scenario) -> Report {
    let mut world = World {
        kernel: Kernel::new(scenario.config.clone()),
        rng: Rng::new(scenario.seed),
        queue: BinaryHeap::new(),
        events: BTreeMap::new(),
        seq: 0,
        plans: BTreeMap::new(),
        epochs: BTreeMap::new(),
        started: BTreeMap::new(),
        ended: BTreeMap::new(),
        agents: Vec::new(),
        disk_total: BTreeMap::new(),
        disk_base: BTreeMap::new(),
        macbook_battery: 90,
        macbook_away: false,
        next_id: 0,
        report: Report {
            seed: scenario.seed,
            ..Report::default()
        },
        horizon: scenario.horizon,
        busy_since: BTreeMap::new(),
        abandons: Vec::new(),
        abandoned: std::collections::BTreeSet::new(),
        idle: BTreeMap::new(),
        batches: BTreeMap::new(),
        overtaken: BTreeMap::new(),
    };
    for machine in macs() {
        world.disk_total.insert(machine.name.clone(), 300);
        world.disk_base.insert(machine.name.clone(), 150);
        let mut machine = machine;
        machine.disk_free_gib = 150;
        world.feed(0, Event::MachineUp(machine));
    }
    for index in 0..scenario.agents {
        let behavior = if world.rng.chance(scenario.bad_percent) {
            *world.rng.pick(&BEHAVIORS[1..])
        } else {
            Behavior::Good
        };
        let name = format!("agent{index}");
        let works = world.rng.range(1, (scenario.works_per_agent * 2) as Ms) as usize;
        world.agents.push((name.clone(), behavior, works, true));
        let start = world.rng.range(0, scenario.horizon / 2);
        world.at(start, Sim::Kernel(Event::AgentUp { name: name.clone() }));
        world.next_id += 1;
        let size = world.rng.range(3, 20) as u64;
        // A crash may leave the only copy of the work.
        let unsaved = behavior == Behavior::Crashes && world.rng.chance(50);
        let worktree = Resource {
            id: format!("worktree:{name}"),
            kind: ResourceKind::Worktree,
            machine: if index % 3 == 0 { "macbook" } else { "machome" }.into(),
            owner: Some(name.clone()),
            disk_gib: if unsaved { 3 } else { size },
            ram_gib: 0,
            cores: 0,
            used: start,
            ttl: 0,
            unsaved,
        };
        world.at(start, Sim::Kernel(Event::Resource(worktree)));
        world.at(start + SECOND, Sim::AgentSubmit { agent: index });
        let end = if behavior == Behavior::Crashes {
            world
                .rng
                .range(start + MINUTE, start + scenario.horizon / 2)
        } else {
            scenario.horizon + world.rng.range(HOUR, 3 * HOUR)
        };
        world.at(end, Sim::AgentEnd { agent: index });
    }
    if scenario.faults {
        let mut t = 2 * MINUTE;
        while t < scenario.horizon + 4 * HOUR {
            world.at(t, Sim::BatteryDrain);
            t += 2 * MINUTE;
        }
        // The MacBook leaves for a while (lid closed, owner away).
        let away = world.rng.range(scenario.horizon / 4, scenario.horizon);
        world.at(
            away,
            Sim::Kernel(Event::MachineDown {
                name: "macbook".into(),
            }),
        );
        let back = away + world.rng.range(10 * MINUTE, HOUR);
        let mut macbook = macs().remove(1);
        macbook.disk_free_gib = 150;
        world.at(back, Sim::Kernel(Event::MachineUp(macbook)));
        // Something fills Mac Home's disk.
        let fill = world.rng.range(0, scenario.horizon);
        let filled = world.rng.range(60, 120) as u64;
        world.at(
            fill,
            Sim::Kernel(Event::Resource(Resource {
                id: "cache:derived-data".into(),
                kind: ResourceKind::Cache,
                machine: "machome".into(),
                owner: None,
                disk_gib: filled,
                ram_gib: 0,
                cores: 0,
                used: fill,
                ttl: 0,
                unsaved: false,
            })),
        );
    }
    let mut t = 30 * SECOND;
    let end = scenario.horizon + 8 * HOUR;
    while t < end {
        world.at(t, Sim::Tick);
        t += 30 * SECOND;
    }
    while let Some(Reverse((at, seq))) = world.queue.pop() {
        let event = world.events.remove(&seq).expect("scheduled event");
        // MacBook presence follows its up/down events.
        if let Sim::Kernel(Event::MachineDown { name }) = &event
            && name == "macbook"
        {
            world.macbook_away = true;
        }
        if let Sim::Kernel(Event::MachineUp(machine)) = &event
            && machine.name == "macbook"
        {
            world.macbook_away = false;
        }
        world.handle(at, event);
    }
    finish(world)
}

fn finish(mut world: World) -> Report {
    let end = world.kernel.now;
    let mut report = std::mem::take(&mut world.report);
    report.end = end;
    // Liveness: everything ended, nothing an ended owner held is left.
    for task in world.kernel.tasks.values() {
        if !matches!(task.phase, Phase::Done { .. }) {
            report.violations.push(format!(
                "{} never ended ({:?}: {})",
                task.work.id, task.phase, task.why
            ));
        }
    }
    for task in world.kernel.tasks.values() {
        let good = world
            .plans
            .get(&task.work.id)
            .is_some_and(|p| !p.fails && !p.hangs);
        if task.work.lane == "merge-queue"
            && good
            && task.phase
                == (Phase::Done {
                    ok: false,
                    outcome: "failed",
                })
        {
            report.violations.push(format!(
                "{} failed for another branch's error",
                task.work.id
            ));
        }
    }
    for resource in world.kernel.resources.values() {
        if resource.kind != ResourceKind::Cache && !resource.unsaved {
            report
                .violations
                .push(format!("{} left after everyone ended", resource.id));
        }
    }
    for (name, machine) in &world.kernel.machines {
        let unsaved: u64 = world
            .kernel
            .resources
            .values()
            .filter(|r| r.machine == *name && r.unsaved)
            .map(|r| r.disk_gib)
            .sum();
        if machine.disk_free_gib + unsaved < world.kernel.config.disk_norm_gib {
            report.violations.push(format!(
                "{name} ends with {} GiB free, under the norm",
                machine.disk_free_gib
            ));
        }
    }
    let mut lanes: BTreeMap<String, (f64, usize)> = BTreeMap::new();
    let mut classes: BTreeMap<String, Vec<(f64, f64, bool)>> = BTreeMap::new();
    for task in world.kernel.tasks.values() {
        let Phase::Done { ok, outcome } = task.phase else {
            continue;
        };
        *report.outcomes.entry(outcome.to_owned()).or_default() += 1;
        let Some(plan) = world.plans.get(&task.work.id) else {
            continue;
        };
        let Some(start) = world.started.get(&task.work.id) else {
            continue;
        };
        let ended = world.ended.get(&task.work.id).copied().unwrap_or(end);
        let wait = (start - plan.submitted) as f64 / MINUTE as f64;
        let turnaround = (ended - plan.submitted) as f64 / MINUTE as f64;
        classes
            .entry(plan.class.clone())
            .or_default()
            .push((wait, turnaround, ok));
        report.max_wait = report.max_wait.max(wait);
        if task.work.priority < OWNER_BUILD {
            // Fairness among agent work: equal priority, equal treatment.
            let slowdown = turnaround / (plan.duration as f64 / MINUTE as f64).max(0.5);
            let entry = lanes.entry(plan.lane.clone()).or_default();
            entry.0 += slowdown;
            entry.1 += 1;
        }
    }
    for (class, rows) in classes {
        let n = rows.len() as f64;
        report.classes.insert(
            class,
            ClassStats {
                count: rows.len(),
                passed: rows.iter().filter(|r| r.2).count(),
                mean_turnaround: rows.iter().map(|r| r.1).sum::<f64>() / n,
                max_turnaround: rows.iter().map(|r| r.1).fold(0.0, f64::max),
                mean_wait: rows.iter().map(|r| r.0).sum::<f64>() / n,
                max_wait: rows.iter().map(|r| r.0).fold(0.0, f64::max),
            },
        );
    }
    let means: Vec<f64> = lanes.values().map(|(sum, n)| sum / *n as f64).collect();
    let (sum, squares) = means
        .iter()
        .fold((0.0, 0.0), |(s, q), x| (s + x, q + x * x));
    report.fairness = if squares > 0.0 {
        sum * sum / (means.len() as f64 * squares)
    } else {
        1.0
    };
    for (name, idle) in world.idle {
        report
            .idle_while_waiting
            .insert(name, idle as f64 / end.max(1) as f64);
    }
    report
}
