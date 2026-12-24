//! The kernel's rules, each a pure function of its state and the time.
use std::collections::{BTreeMap, BTreeSet};

use super::{
    Config, Id, Kernel, LanePolicy, MINUTE, MacLock, Machine, Ms, Phase, Resource, ResourceKind,
    SECOND, Task, Work,
};

pub const RELEASE: i32 = 50;
pub const MERGE_QUEUE: i32 = 40;
pub const OWNER_BUILD: i32 = 30;
pub const INTEGRATE: i32 = 10;

/// Classes that use Xcode and the simulator.
pub const XCODE_CLASSES: &[&str] = &["swift", "sim"];
/// Classes the borrowed MacBook runs below [`BATTERY_LOW`] (two jobs).
pub const LIGHT_CLASSES: &[&str] = &["tiny", "light"];
/// Classes it never runs below [`BATTERY_FULL`] (Home gives heavy checks
/// only to eight or more jobs).
pub const BATTERY_HEAVY: &[&str] = &["swift", "sim", "docker", "heavy"];
/// Classes that need heavy-lane disk headroom wherever they run.
pub const HEAVY_CLASSES: &[&str] = &["swift", "docker", "heavy"];

/// An agent-check or integrate waiter that waited this long leaves
/// (`sched::LANE_WAIT_LIMIT_SECONDS`).
pub const WAIT_LIMIT: Ms = 4 * 60 * MINUTE;
/// Agent checks in mac-sim hold the lane at most this long (`SIM_AGENT_TTL`).
pub const SIM_AGENT_TTL: Ms = 15 * MINUTE;
/// The other Mac lane's head takes the turn after this wait when this lane
/// had the last turn (opus-pool2, PR #150).
pub const MAC_TURN_WAIT: Ms = 15 * MINUTE;
/// An older head of the other Mac lane takes the turn after this wait.
pub const MAC_OLDER_WAIT: Ms = 20 * MINUTE;
/// Pool work gains one level per this wait (`sched::AGING_SECONDS`).
pub const AGING: Ms = 30 * MINUTE;
/// A `heavy` agent check that waited this long takes turns with the owner
/// builds of its lane (`lanes::AGED_CHECK`, owner's lead 23.12).
pub const AGED_CHECK: Ms = 120 * MINUTE;
/// Owner builds that start between two aged checks (`lanes`).
pub const BUILDS_PER_AGED_CHECK: u32 = 2;
/// From this wait a `heavy` agent check goes for the Mac lock before the agent
/// checks of other lanes, never before an owner build. mac-sim and mac-xcode
/// take turns with each other; without this a swift command of `heavy` stood
/// behind both (replay of 17.12: four hours, and turned away).
pub const HEAVY_LOCK_WAIT: Ms = 30 * MINUTE;
/// From this wait a waiter for the Mac lock keeps a place of its lane.
pub const LOCK_WAIT_KEEPS_PLACE: Ms = 20 * MINUTE;
/// Battery policy of the borrowed MacBook (owner, hub 23309; claude-macbook-
/// battery-levels): the charge sets the budget, adapter or not. At or above
/// `FULL` the full budget; below it one command at a time and no heavy work
/// (six jobs); below `LOW` light work only (two jobs).
pub const BATTERY_FULL: u8 = 50;
pub const BATTERY_LOW: u8 = 30;

/// A running command silent this long is hung (`lanes::STALE`).
pub const STALE: Ms = 120 * SECOND;
/// A worktree outlives its ended owner this long (a session may come back).
pub const WORKTREE_GRACE: Ms = 30 * MINUTE;
/// An owned cache unused this long is trimmed like an unowned one.
pub const CACHE_IDLE: Ms = 60 * MINUTE;

/// The key of identical work: the declared one (`ios-check:<tree>`), else the
/// same agent asking the same lane for the same label again.
pub fn combine_key(work: &Work) -> Option<String> {
    if let Some(key) = &work.combine {
        return Some(format!("key\x1f{key}"));
    }
    (!work.label.is_empty() && !work.agent.is_empty()).then(|| {
        format!(
            "repeat\x1f{}\x1f{}\x1f{}",
            work.agent, work.lane, work.label
        )
    })
}

/// An owner that still exists: a live task or a live agent session.
pub fn owner_live(kernel: &Kernel, owner: Option<&str>) -> bool {
    owner.is_some_and(|owner| {
        kernel
            .tasks
            .get(owner)
            .is_some_and(|task| !matches!(task.phase, Phase::Done { .. }))
            || kernel.agents.contains(owner)
    })
}

/// Why a resource goes now, if it does.
pub fn reclaim(kernel: &Kernel, resource: &Resource, now: Ms) -> Option<String> {
    if resource.unsaved {
        return None;
    }
    if resource.ttl > 0 && now - resource.used > resource.ttl {
        return Some("past its lifetime".into());
    }
    let owner = resource.owner.as_deref();
    match resource.kind {
        ResourceKind::Process => {
            // Heavy processes run only as a running command of a lane on
            // that machine: anything else bypassed the lane.
            let in_lane = owner
                .and_then(|owner| kernel.tasks.get(owner))
                .and_then(|task| task.running_on())
                .is_some_and(|machine| machine == resource.machine);
            (!in_lane).then(|| "heavy process outside a lane".into())
        }
        ResourceKind::Lease => {
            (!owner_live(kernel, owner)).then(|| "lease of an ended owner".into())
        }
        ResourceKind::Worktree => (!owner_live(kernel, owner)
            && now - resource.used > WORKTREE_GRACE)
            .then(|| "worktree of an ended owner".into()),
        ResourceKind::Cache => None,
    }
}

pub fn needs_mac_lock(config: &Config, work: &Work) -> bool {
    match config.lane(&work.lane).mac_lock {
        MacLock::Always => true,
        MacLock::ByClass => work.exclusive || XCODE_CLASSES.contains(&work.class.as_str()),
        MacLock::Never => work.exclusive,
    }
}

/// The command's time limit (0: none).
pub fn ttl(config: &Config, work: &Work) -> Ms {
    let ttl = if work.ttl > 0 {
        work.ttl
    } else {
        config.lane(&work.lane).ttl
    };
    if work.lane == "mac-sim" && work.priority < OWNER_BUILD {
        if ttl == 0 {
            SIM_AGENT_TTL
        } else {
            ttl.min(SIM_AGENT_TTL)
        }
    } else if work.lane == "heavy" && work.priority >= MERGE_QUEUE && ttl > 0 {
        ttl.max(crate::sched::RELEASE_TTL_SECONDS as Ms * SECOND)
    } else {
        ttl
    }
}

pub fn expired(task: &Task, now: Ms) -> bool {
    task.work.priority < OWNER_BUILD && now - task.enqueued >= WAIT_LIMIT
}

/// The rank a waiter competes with: its priority, aged.
pub fn rank(config: &Config, task: &Task, now: Ms) -> i32 {
    let priority = task.work.priority;
    let waited = now - task.enqueued;
    if config.lane(&task.work.lane).pool {
        // `sched::effective_priority`: +10 per half hour below the merge queue.
        let priority = if priority == 20 { RELEASE } else { priority };
        if priority >= MERGE_QUEUE {
            return priority;
        }
        let aged = priority + 10 * (waited.max(0) / AGING) as i32;
        return aged.min((MERGE_QUEUE - 1).max(priority));
    }
    if task.work.lane == "heavy" && priority <= INTEGRATE && waited >= HEAVY_LOCK_WAIT {
        return OWNER_BUILD - 1;
    }
    priority
}

/// Whether `task` is an old agent check that takes turns with owner builds.
pub fn aged_check(task: &Task, now: Ms) -> bool {
    task.work.lane == "heavy"
        && task.work.priority <= INTEGRATE
        && now - task.enqueued >= AGED_CHECK
}

/// The start order of the `heavy` lane once `builds` owner builds started after
/// the last aged check (`lanes::order_after`): merge and release work, then
/// owner builds with an aged check after every two, then the other aged checks,
/// then the rest. `waiting` is (who, priority, aged) in order of arrival.
pub fn heavy_turns<T>(waiting: Vec<(T, i32, bool)>, mut builds: u32) -> Vec<T> {
    let (old, mut rest): (Vec<_>, Vec<_>) = waiting.into_iter().partition(|(_, _, aged)| *aged);
    rest.sort_by_key(|(_, priority, _)| -priority);
    let mut old = old.into_iter().map(|(who, ..)| who);
    let mut order = Vec::new();
    let mut fresh = Vec::new();
    for (who, priority, _) in rest {
        if priority < OWNER_BUILD {
            fresh.push(who);
            continue;
        }
        if priority == OWNER_BUILD {
            if builds >= BUILDS_PER_AGED_CHECK {
                order.extend(old.next());
                builds = 0;
            }
            builds += 1;
        }
        order.push(who);
    }
    order.extend(old);
    order.extend(fresh);
    order
}

/// The count of [`heavy_turns`] after a `heavy` command started.
pub fn builds_after(priority: i32, aged: bool, builds: u32) -> u32 {
    if aged {
        0
    } else if priority == OWNER_BUILD {
        builds.saturating_add(1).min(BUILDS_PER_AGED_CHECK)
    } else {
        builds
    }
}

/// Waiters in the order they are offered a place, each with the rank it
/// competes with. The turns of `heavy` change who takes which of the lane's
/// places in this order; the rank stays with the place, so they do not reach
/// the other lanes. `heavy_builds` counts per host ([`heavy_turns`]).
pub fn order(
    config: &Config,
    tasks: &BTreeMap<Id, Task>,
    heavy_builds: &BTreeMap<String, u32>,
    now: Ms,
) -> Vec<(Id, i32)> {
    let mut waiting: Vec<(&Task, i32)> = tasks
        .values()
        .filter(|task| task.waiting())
        .map(|task| (task, rank(config, task, now)))
        .collect();
    waiting.sort_by(|(left, lr), (right, rr)| {
        rr.cmp(lr)
            .then(left.enqueued.cmp(&right.enqueued))
            .then(left.seq.cmp(&right.seq))
    });
    let mut places: BTreeMap<Option<&str>, Vec<usize>> = BTreeMap::new();
    for (place, (task, _)) in waiting.iter().enumerate() {
        if task.work.lane == "heavy" {
            let host = task.work.host.as_deref();
            places.entry(host).or_default().push(place);
        }
    }
    for (host, places) in places {
        let mut lane: Vec<&Task> = places.iter().map(|place| waiting[*place].0).collect();
        lane.sort_by_key(|task| (task.enqueued, task.seq));
        let lane = lane
            .into_iter()
            .map(|task| (task, task.work.priority, aged_check(task, now)))
            .collect();
        let builds = host.and_then(|host| heavy_builds.get(host)).copied();
        for (place, task) in places
            .into_iter()
            .zip(heavy_turns(lane, builds.unwrap_or(0)))
        {
            waiting[place].0 = task;
        }
    }
    waiting
        .into_iter()
        .map(|(task, rank)| (task.work.id.clone(), rank))
        .collect()
}

/// What keeps a waiter back before any machine is looked at.
pub fn held_back(task: &Task, tasks: &BTreeMap<Id, Task>, now: Ms) -> Option<String> {
    if let Some(reason) = &task.blocked {
        return Some(reason.clone());
    }
    if task.work.not_before > now {
        return Some(format!(
            "not before +{} min",
            (task.work.not_before - now) / MINUTE
        ));
    }
    task.work
        .after
        .iter()
        .find(|dep| {
            !matches!(
                tasks.get(*dep).map(|t| &t.phase),
                Some(Phase::Done { ok: true, .. })
            )
        })
        .map(|dep| format!("after {dep}"))
}

/// A pinned lane keeps its order: no one starts behind a waiting head.
pub fn block_lane(lane: &LanePolicy, task: &Task, blocked: &mut BTreeSet<(String, String)>) {
    if !lane.pool
        && let Some(host) = &task.work.host
    {
        blocked.insert((task.work.lane.clone(), host.clone()));
    }
}

/// Whether everything but the Mac lock lets `task` start on its host
/// (`lanes::waits_for_mac_lock`): it holds back only those of its lane that
/// need the lock too. 22.12: fourteen commands of `heavy` stood behind a
/// `swift test` for over an hour with the lane empty.
pub fn waits_for_mac_lock(lane: &LanePolicy, task: &Task, blocker: &Blocker) -> bool {
    !lane.pool && task.work.host.is_some() && blocker.host_lock
}

/// Whether such a waiter keeps one place of its lane free, so that commands
/// without the lock do not fill the lane each time the lock is free. A lane
/// with one place keeps none (`lanes::Queue::may_start_without_lock`).
pub fn keeps_place(lane: &LanePolicy, task: &Task, now: Ms) -> bool {
    lane.capacity > 1 && now - task.enqueued >= LOCK_WAIT_KEEPS_PLACE
}

/// Whether a blocked waiter keeps the Mac lock from lower work. An old agent
/// check does only when the lock or the machine is what it waits for: behind a
/// full lane it could not use the lock (22.12: a `heavy` check that had waited
/// three hours for a slot left the simulator queue with a free, idle Mac).
pub fn reserves(task: &Task, blocker: &Blocker, now: Ms) -> bool {
    blocker.reserve
        && (task.work.priority >= MERGE_QUEUE
            || !blocker.lane_full && now - task.enqueued >= MAC_OLDER_WAIT)
}

/// A waiter the free cores or memory of a machine do not hold has its room kept
/// there after this long: what comes later starts only beside it. Until then
/// small commands take the room one by one, and a large one could wait forever.
pub const ROOM_WAIT: Ms = 30 * MINUTE;

/// What runs where now.
#[derive(Clone, Debug, Default)]
pub struct Usage {
    mac: BTreeSet<String>,
    lanes: BTreeMap<(String, String), usize>,
    cores: BTreeMap<String, u32>,
    /// GiB of memory reserved, or used when that is more.
    ram: BTreeMap<String, u64>,
    devices: BTreeSet<(String, String)>,
    agent_runs: usize,
    /// Commands running per machine.
    machines: BTreeMap<String, usize>,
}

impl Usage {
    /// Keep the room `task` waits for on `machine` from those after it.
    pub fn keep_room(&mut self, machine: &str, task: &Task) {
        *self.cores.entry(machine.to_owned()).or_default() += task.work.cores;
        *self.ram.entry(machine.to_owned()).or_default() += task.work.ram_gib;
    }

    pub fn of(kernel: &Kernel) -> Usage {
        let mut usage = Usage::default();
        for task in kernel.tasks.values() {
            if let Phase::Running {
                machine, device, ..
            } = &task.phase
            {
                usage.take(
                    &kernel.config,
                    task,
                    &Placement {
                        machine: machine.clone(),
                        mac_lock: needs_mac_lock(&kernel.config, &task.work),
                        device: device.clone(),
                    },
                );
            }
        }
        usage
    }

    /// One place of `lane` on `host` stays free in this look.
    pub fn keep_place(&mut self, host: &str, lane: &str) {
        *self
            .lanes
            .entry((host.to_owned(), lane.to_owned()))
            .or_default() += 1;
    }

    pub fn take(&mut self, _config: &Config, task: &Task, at: &Placement) {
        if at.mac_lock {
            self.mac.insert(at.machine.clone());
        }
        *self
            .lanes
            .entry((at.machine.clone(), task.work.lane.clone()))
            .or_default() += 1;
        *self.cores.entry(at.machine.clone()).or_default() += task.work.cores;
        *self.ram.entry(at.machine.clone()).or_default() += task.ram_used.max(task.work.ram_gib);
        if let Some(device) = &at.device {
            self.devices.insert((at.machine.clone(), device.clone()));
        }
        if task.work.priority < OWNER_BUILD {
            self.agent_runs += 1;
        }
        *self.machines.entry(at.machine.clone()).or_default() += 1;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub machine: String,
    pub mac_lock: bool,
    pub device: Option<String>,
}

const MAC_BUSY: &str = "Mac build or simulator active";
const MAC_RESERVED: &str = "Mac lease reserved for a higher-priority waiter";

#[derive(Clone, Debug, PartialEq)]
pub struct Blocker {
    pub reason: String,
    /// It would run on `machines` but for a busy lock or busy resources.
    pub reserve: bool,
    /// Its lane has no free place on any of them.
    pub lane_full: bool,
    /// On its own host only the Mac lock is in the way.
    pub host_lock: bool,
    /// The machine whose free cores or memory do not hold the command.
    pub short_of_room: Option<String>,
    pub machines: Vec<String>,
}

/// Machines a waiter may use, in preference order: its host, else light work
/// on the borrowed MacBook first (`PREFERRED_MAC`), the rest on owned Macs.
fn candidates<'a>(kernel: &'a Kernel, work: &Work) -> Vec<&'a Machine> {
    if let Some(host) = &work.host {
        let own = kernel.machines.get(host).into_iter();
        if !work.offload {
            return own.collect();
        }
        // Its host first, then any other machine that is free for it.
        return own
            .chain(kernel.machines.values().filter(|m| m.name != *host))
            .collect();
    }
    let light = matches!(work.class.as_str(), "tiny" | "light" | "cargo");
    let mut machines: Vec<&Machine> = kernel.machines.values().collect();
    machines.sort_by_key(|m| (m.borrowed != light, m.name.clone()));
    machines
}

/// Work only an away machine can do waits this long for it.
pub const AWAY_WAIT: Ms = 10 * MINUTE;

/// The machine has what the work needs (Xcode, Docker, the device kind).
pub fn capable(machine: &Machine, work: &Work) -> bool {
    incapable(machine, work).is_none()
}

/// Why `machine` can never run `work` (whatever its load): the answer to
/// "why not on the free machine" (opus-pool2 18.12: the MacBook idled with
/// twelve checks queued, each for one of these reasons).
pub fn incapable(machine: &Machine, work: &Work) -> Option<String> {
    let class = work.class.as_str();
    let has = |label: &str| machine.labels.iter().any(|l| l == label);
    if XCODE_CLASSES.contains(&class) && !has("macos") {
        return Some("no Xcode".into());
    }
    if class == "docker" && !has("docker") {
        return Some("no Docker".into());
    }
    if let Some(label) = work.needs.iter().find(|label| !has(label)) {
        return Some(format!("no {label}"));
    }
    if let Some(kind) = &work.device
        && !machine.devices.iter().any(|(_, k)| k == kind)
    {
        return Some(format!("no {kind} device"));
    }
    if !work.check.is_empty()
        && machine
            .declines
            .iter()
            .any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => work.check.starts_with(prefix),
                None => *pattern == work.check,
            })
    {
        return Some(format!("no admission for {}", work.check));
    }
    if work.tried.contains(&machine.name) {
        return Some("its one attempt here is used".into());
    }
    None
}

/// Why `task` can never start here: no machine of the pool can do it, or
/// only an away one that has not come back in time.
pub fn unservable(kernel: &Kernel, task: &Task, now: Ms) -> Option<String> {
    let work = &task.work;
    if work.host.is_some() {
        // A lane command runs where it was started: its host is there.
        return None;
    }
    if kernel.machines.values().any(|m| capable(m, work)) {
        return None;
    }
    let away = kernel
        .known
        .values()
        .any(|m| !kernel.machines.contains_key(&m.name) && capable(m, work));
    if away && now - task.enqueued < AWAY_WAIT {
        return None;
    }
    Some(if away {
        format!(
            "no {} agent came back in {} min",
            work.class,
            AWAY_WAIT / MINUTE
        )
    } else {
        format!("no agent in the pool can run {} work", work.class)
    })
}

/// New work waits on a machine with less memory free than this (percent).
pub const MEMORY_FREE_FLOOR: u8 = 30;

/// One command, with everything it started, uses at most this share of the
/// machine's memory (percent). 21.12: a PyTorch command admitted as 3 GiB grew
/// to 48 GiB in 18 processes on an 18 GiB Mac, and the kernel panicked.
pub const COMMAND_RAM_PERCENT: u64 = 60;
/// Below this much free memory (percent) a command over twice its reservation
/// stops too; releases and above only answer to [`COMMAND_RAM_PERCENT`].
pub const MEMORY_CRITICAL: u8 = 10;

/// Why a running command must stop for the memory it uses, if it must.
pub fn memory_ceiling(
    used_mib: u64,
    reserved_gib: u64,
    total_gib: u64,
    free_percent: Option<u8>,
    priority: i32,
) -> Option<String> {
    if total_gib == 0 {
        return None;
    }
    let ceiling = total_gib * 1024 * COMMAND_RAM_PERCENT / 100;
    if used_mib > ceiling {
        return Some(format!(
            "uses {used_mib} MiB, over the {ceiling} MiB one command may take ({COMMAND_RAM_PERCENT}% of {total_gib} GiB)"
        ));
    }
    free_percent
        .filter(|free| *free < MEMORY_CRITICAL)
        .filter(|_| priority < crate::lanes::RELEASE)
        .filter(|_| reserved_gib > 0 && used_mib > 2 * reserved_gib * 1024)
        .map(|free| {
            format!(
                "uses {used_mib} MiB of {reserved_gib} GiB reserved with {free}% of memory free"
            )
        })
}

/// The charge of a borrowed machine below [`BATTERY_FULL`].
pub fn battery_short(machine: &Machine) -> Option<u8> {
    machine
        .battery
        .filter(|battery| machine.borrowed && battery.percent < BATTERY_FULL)
        .map(|battery| battery.percent)
}

/// Why `machine` cannot take `work` by its own state (battery, disk, labels).
pub fn machine_refuses(config: &Config, machine: &Machine, work: &Work) -> Option<String> {
    let class = work.class.as_str();
    if let Some(why) = incapable(machine, work) {
        return Some(why);
    }
    if let Some(percent) = battery_short(machine) {
        if percent < BATTERY_LOW && !LIGHT_CLASSES.contains(&class) {
            return Some(format!(
                "{} battery {percent}%: light work only",
                machine.name
            ));
        }
        if BATTERY_HEAVY.contains(&class) {
            return Some(format!(
                "{} battery {percent}%: no heavy work",
                machine.name
            ));
        }
    }
    // Owner 20.12 (hub 24836): new work fits in RAM. Releases and above are
    // exempt, as in the lanes' memory admission.
    if work.priority < crate::lanes::RELEASE {
        if let Some(free) = machine.memory_free_percent
            && free < MEMORY_FREE_FLOOR
        {
            return Some(format!(
                "{} memory {free}% free (floor {MEMORY_FREE_FLOOR}%)",
                machine.name
            ));
        }
        if machine.swapping {
            return Some(format!(
                "{} swap growing over 256 MiB in 5 minutes",
                machine.name
            ));
        }
    }
    if machine.disk_free_gib < config.disk_floor_gib {
        return Some(format!(
            "{} disk {} GiB free (floor {})",
            machine.name, machine.disk_free_gib, config.disk_floor_gib
        ));
    }
    let heavy = work.lane == "heavy" || HEAVY_CLASSES.contains(&class);
    if heavy && machine.disk_free_gib < config.heavy_disk_gib {
        return Some(format!(
            "disk headroom (needs {} GiB free on {})",
            config.heavy_disk_gib, machine.name
        ));
    }
    None
}

/// Whether `work` waits for unreserved cores of `machine`. A lane command on
/// its own host does not: the lanes look at the measured load there (it comes
/// in as `Block`), while its cores count against the pool's work. Replay of
/// 21.12 01:30: small pool checks kept taking the cores one by one, and eight
/// Xcode checks that really started within ten minutes waited four hours.
pub fn counts_cores(lane: &LanePolicy, work: &Work, machine: &str) -> bool {
    work.cores > 0 && (lane.pool || work.host.as_deref() != Some(machine))
}

/// Where `task` can start now, or what stops it.
pub fn fit(
    kernel: &Kernel,
    usage: &Usage,
    reserved: &BTreeMap<String, i32>,
    task: &Task,
    rank: i32,
) -> Result<Placement, Blocker> {
    let config = &kernel.config;
    let work = &task.work;
    if config.max_agent_runs > 0
        && work.priority < OWNER_BUILD
        && usage.agent_runs >= config.max_agent_runs
    {
        return Err(Blocker {
            reason: format!("{} agent runs at once", config.max_agent_runs),
            reserve: false,
            lane_full: false,
            host_lock: false,
            short_of_room: None,
            machines: Vec::new(),
        });
    }
    let lane = config.lane(&work.lane);
    let mac_lock = needs_mac_lock(config, work);
    let machines = candidates(kernel, work);
    if machines.is_empty() {
        return Err(Blocker {
            reason: match &work.host {
                Some(host) => format!("{host} is not in the pool"),
                None => "no machine in the pool".into(),
            },
            reserve: false,
            lane_full: false,
            host_lock: false,
            short_of_room: None,
            machines: Vec::new(),
        });
    }
    // Each machine's reason, so a waiter says why not on every one.
    let mut reasons: Vec<(String, String)> = Vec::new();
    let mut busy = Vec::new();
    let mut lane_full = true;
    let mut short_of_room = None;
    for machine in machines {
        let name = &machine.name;
        let refuse = machine_refuses(config, machine, work).map(|why| (why, false));
        let refuse = refuse.or_else(|| {
            let running = usage
                .lanes
                .get(&(name.clone(), work.lane.clone()))
                .copied()
                .unwrap_or(0);
            if let Some(percent) = battery_short(machine)
                && usage.machines.get(name).copied().unwrap_or(0) > 0
            {
                return Some((
                    format!("{name} battery {percent}%: one command at a time"),
                    true,
                ));
            }
            if running >= lane.capacity.max(1) {
                return Some((format!("{} full on {name}", work.lane), true));
            }
            lane_full = false;
            let cores = usage.cores.get(name).copied().unwrap_or(0);
            if counts_cores(&lane, work, name) && cores + work.cores > machine.cpus.max(1) {
                short_of_room.get_or_insert_with(|| name.clone());
                return Some((
                    format!("CPU: {} of {} cores taken on {name}", cores, machine.cpus),
                    true,
                ));
            }
            // What runs keeps the memory it reserved: the rest must hold the
            // new command. One too big for any machine still runs, alone.
            let ram = usage.ram.get(name).copied().unwrap_or(0);
            if machine.ram_gib > 0
                && work.ram_gib > 0
                && work.priority < crate::lanes::RELEASE
                && ram > 0
                && ram + work.ram_gib > machine.ram_gib
            {
                short_of_room.get_or_insert_with(|| name.clone());
                return Some((
                    format!(
                        "memory: {ram} of {} GiB reserved on {name}, needs {}",
                        machine.ram_gib, work.ram_gib
                    ),
                    true,
                ));
            }
            if mac_lock && usage.mac.contains(name) {
                return Some((MAC_BUSY.into(), true));
            }
            if mac_lock && reserved.get(name).is_some_and(|r| *r > rank) {
                return Some((MAC_RESERVED.into(), false));
            }
            None
        });
        let device = match (&refuse, &work.device) {
            (None, Some(kind)) => {
                let free = machine.devices.iter().find(|(id, k)| {
                    k == kind && !usage.devices.contains(&(name.clone(), id.clone()))
                });
                match free {
                    Some((id, _)) => Some(id.clone()),
                    None => {
                        reasons.push((name.clone(), format!("no free {kind}")));
                        busy.push(name.clone());
                        continue;
                    }
                }
            }
            _ => None,
        };
        match refuse {
            None => {
                return Ok(Placement {
                    machine: name.clone(),
                    mac_lock,
                    device,
                });
            }
            Some((why, resource)) => {
                if resource {
                    busy.push(name.clone());
                }
                reasons.push((name.clone(), why));
            }
        }
    }
    let host_lock = reasons.iter().any(|(name, why)| {
        Some(name) == work.host.as_ref() && (why == MAC_BUSY || why == MAC_RESERVED)
    });
    let reason = match &reasons[..] {
        [(_, why)] => why.clone(),
        _ => reasons
            .iter()
            .map(|(name, why)| format!("{name}: {why}"))
            .collect::<Vec<_>>()
            .join("; "),
    };
    Err(Blocker {
        reason,
        reserve: mac_lock && !busy.is_empty(),
        lane_full,
        host_lock,
        short_of_room,
        machines: busy,
    })
}

/// The fair Mac turn between mac-xcode and mac-sim on `machine`: the head of
/// the other lane that takes the lock before `task` (`lanes::yields_mac_lease`
/// with PR #150).
pub fn mac_turn_peer(
    kernel: &Kernel,
    order: &[Id],
    task: &Task,
    machine: &str,
    skipped: &BTreeSet<Id>,
) -> Option<Id> {
    let config = &kernel.config;
    if config.lane(&task.work.lane).mac_lock != MacLock::Always {
        return None;
    }
    let now = kernel.now;
    let peer = order
        .iter()
        .filter(|id| !skipped.contains(*id) && **id != task.work.id)
        .map(|id| &kernel.tasks[id])
        .find(|peer| {
            peer.work.lane != task.work.lane
                && config.lane(&peer.work.lane).mac_lock == MacLock::Always
                && peer.work.host.as_deref().is_none_or(|host| host == machine)
        })?;
    // A head that waits for something outside (the queue's backlog) does not
    // contend for the lock.
    if held_back(peer, &kernel.tasks, now).is_some() {
        return None;
    }
    let (mine, theirs) = (rank(config, task, now), rank(config, peer, now));
    let waited = now - peer.enqueued;
    let had_last_turn = kernel
        .mac_last_turn
        .get(machine)
        .is_some_and(|lane| *lane == task.work.lane);
    let yields = theirs > mine
        || (theirs == mine && had_last_turn && waited >= MAC_TURN_WAIT)
        || (theirs == mine
            && waited >= MAC_OLDER_WAIT
            && (peer.enqueued, peer.seq) < (task.enqueued, task.seq));
    yields.then(|| peer.work.id.clone())
}

/// Merge-queue entries that start with `leader` as one batch.
pub fn batch(
    config: &Config,
    order: &[Id],
    tasks: &BTreeMap<Id, Task>,
    leader: &Task,
    skipped: &BTreeSet<Id>,
    now: Ms,
) -> Vec<Id> {
    // Work a release waits for runs alone: no one else's mistake holds it.
    if leader.work.priority >= RELEASE {
        return Vec::new();
    }
    order
        .iter()
        .filter(|id| **id != leader.work.id && !skipped.contains(*id))
        .map(|id| &tasks[id])
        .filter(|task| task.work.lane == leader.work.lane && task.cohort == leader.cohort)
        .filter(|task| task.work.priority < RELEASE)
        .filter(|task| held_back(task, tasks, now).is_none())
        .take(config.batch_cap.saturating_sub(1))
        .map(|task| task.work.id.clone())
        .collect()
}
