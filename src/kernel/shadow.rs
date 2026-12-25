//! Shadow mode: the kernel decides beside the running lanes and the
//! difference is written down; nothing it says changes the pool yet. When a
//! Mac lane waiter takes the Mac lock, `lanes` asks [`mac_turn`] whom the
//! kernel would have given it, and logs both (`citrus lane shadow` sums up).
//! The turn between mac-sim and mac-xcode can be the kernel's own decision:
//! `citrus lane kernel-turn on`, and `off` gives it back to the lanes' rule.
use super::{Config, Event, Kernel, Machine, Phase, SECOND, Task, Work};

/// A Mac-lane queue entry as the lanes keep it (`lanes::Entry`).
#[derive(Clone, Debug, PartialEq)]
pub struct Waiter {
    pub lane: String,
    pub id: String,
    pub label: String,
    pub priority: i32,
    pub class: String,
    /// Seconds (the lanes' clock).
    pub enqueued: f64,
    pub started: bool,
    pub note: String,
}

/// Whether a waiter's note names something other than the Mac lock: short CPU,
/// memory or disk, a release, the delivery queue. Such a waiter does not contend
/// for the lock. 20-21.12: seven of eight differences were a `heavy` command
/// waiting for CPU headroom, or behind one, that the kernel took for ready.
fn held_outside(note: &str) -> bool {
    !(note.is_empty()
        || note == "Mac build or simulator active"
        || note == "waits for the legacy lock"
        || note.starts_with("yields to the mac lease head")
        || crate::sched::waits_for_build(note))
}

/// Whom the kernel gives the free Mac lock of `host` among `waiters` (running
/// commands of the Mac lanes included), with `capacities` of the lanes,
/// `last_turn` the lane that had the previous turn (`mac.last-turn`),
/// `heavy_builds` the owner builds since the last aged check of `heavy`, and
/// `memory` of the host: percent free, and whether it swaps.
pub fn mac_turn(
    host: &str,
    waiters: &[Waiter],
    capacities: &[(&str, usize)],
    last_turn: Option<&str>,
    heavy_builds: u32,
    memory: Option<(u8, bool)>,
    now: f64,
) -> Option<String> {
    let mut config = Config::citrus();
    // The lanes' own policy: `heavy` runs two commands since 20.12.
    for (lane, capacity) in capacities {
        if let Some(policy) = config.lanes.get_mut(*lane) {
            policy.capacity = *capacity;
        }
    }
    let mut kernel = Kernel::new(config);
    let at = (now * SECOND as f64) as i64;
    kernel.now = at;
    kernel.machines.insert(
        host.to_owned(),
        Machine {
            name: host.to_owned(),
            labels: vec!["macos".into(), "docker".into()],
            borrowed: false,
            cpus: 64,
            disk_free_gib: u64::MAX / 2,
            battery: None,
            devices: Vec::new(),
            ram_gib: 0,
            memory_free_percent: None,
            swapping: false,
            declines: Vec::new(),
        },
    );
    // The host's memory sample, as the lanes' admission reads it.
    if let Some((free_percent, swapping)) = memory {
        kernel.step(
            at,
            Event::Memory {
                machine: host.to_owned(),
                free_percent,
                swapping,
            },
        );
    }
    if let Some(lane) = last_turn {
        kernel
            .mac_last_turn
            .insert(host.to_owned(), lane.to_owned());
    }
    kernel.heavy_builds.insert(host.to_owned(), heavy_builds);
    let mut ordered: Vec<&Waiter> = waiters.iter().collect();
    ordered.sort_by(|a, b| a.enqueued.total_cmp(&b.enqueued).then(a.id.cmp(&b.id)));
    for (seq, waiter) in ordered.into_iter().enumerate() {
        let enqueued = (waiter.enqueued * SECOND as f64) as i64;
        let task = Task {
            work: Work {
                id: waiter.id.clone(),
                lane: waiter.lane.clone(),
                label: waiter.label.clone(),
                class: waiter.class.clone(),
                priority: waiter.priority,
                host: Some(host.to_owned()),
                ..Work::default()
            },
            enqueued,
            phase: if waiter.started {
                Phase::Running {
                    machine: host.to_owned(),
                    started: at,
                    device: None,
                }
            } else {
                Phase::Waiting
            },
            why: String::new(),
            blocked: held_outside(&waiter.note).then(|| waiter.note.clone()),
            retries: 0,
            beat: at,
            ram_used: 0,
            seq: seq as u64,
            cohort: 0,
        };
        kernel.tasks.insert(waiter.id.clone(), task);
    }
    kernel
        .step(at, Event::Tick)
        .into_iter()
        .find_map(|decision| match decision {
            super::Decision::Start { id, .. }
                if super::rules::needs_mac_lock(&kernel.config, &kernel.tasks[&id].work) =>
            {
                Some(id)
            }
            _ => None,
        })
}
