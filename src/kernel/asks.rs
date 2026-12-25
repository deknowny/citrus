//! The rules after the Mac turn, asked one at a time: pool claims, disk,
//! devices, cleanup, merge-queue batches. The shell calls these beside its own
//! decision (`shadow.rs`), so each rule runs in shadow before it decides.
use std::collections::{BTreeMap, BTreeSet};

use super::rules;
use super::{
    Config, Decision, Event, Id, Kernel, MINUTE, Machine, Ms, Phase, Resource, ResourceKind, Task,
    Work,
};

/// A queued check of the pool, as the database has it.
#[derive(Clone, Debug, PartialEq)]
pub struct QueuedCheck {
    pub run: String,
    pub check: String,
    pub class: String,
    pub priority: i32,
    /// Since its run came.
    pub waited: Ms,
    /// Why this machine may not take it, by facts the kernel is told (labels,
    /// admission, a hold).
    pub blocked: Option<String>,
}

fn waiting(work: Work, enqueued: Ms, seq: usize, blocked: Option<String>) -> Task {
    Task {
        work,
        enqueued,
        phase: Phase::Waiting,
        why: String::new(),
        blocked,
        retries: 0,
        beat: enqueued,
        ram_used: 0,
        seq: seq as u64,
        cohort: 0,
    }
}

/// The run whose check the kernel gives `machine` next.
pub fn claim(machine: &Machine, queued: &[QueuedCheck]) -> Option<String> {
    let config = Config::citrus();
    // Any clock does: only the waits count.
    let now = queued.iter().map(|check| check.waited).max()? + MINUTE;
    let mut runs = BTreeMap::new();
    let mut tasks = BTreeMap::new();
    for (seq, check) in queued.iter().enumerate() {
        let work = Work {
            id: format!("{}\x1f{}", check.run, check.check),
            lane: "pool".into(),
            class: check.class.clone(),
            check: check.check.clone(),
            priority: check.priority,
            ..Work::default()
        };
        runs.insert(work.id.clone(), check.run.clone());
        let enqueued = now - check.waited;
        tasks.insert(
            work.id.clone(),
            waiting(work, enqueued, seq, check.blocked.clone()),
        );
    }
    rules::order(&config, &tasks, &BTreeMap::new(), now)
        .into_iter()
        .map(|(id, _)| id)
        .find(|id| {
            let task = &tasks[id];
            rules::held_back(task, &tasks, now).is_none()
                && rules::machine_refuses(&config, machine, &task.work).is_none()
        })
        .and_then(|id| runs.remove(&id))
}

/// Why the kernel keeps a lane command off a machine with `free_gib` of disk.
pub fn disk(machine: &Machine, lane: &str, class: &str, priority: i32) -> Option<String> {
    let work = Work {
        lane: lane.into(),
        class: class.into(),
        priority,
        ..Work::default()
    };
    // Disk alone: labels, memory and battery are other rules.
    let machine = Machine {
        labels: vec!["macos".into(), "docker".into()],
        memory_free_percent: None,
        swapping: false,
        battery: None,
        ..machine.clone()
    };
    rules::machine_refuses(&Config::citrus(), &machine, &work)
}

/// The device of `kind` the kernel leases when `held` are taken.
pub fn device(kind: &str, devices: &[String], held: &BTreeSet<String>) -> Option<String> {
    let mut kernel = Kernel::new(Config::citrus());
    let mut machine = bare_machine("here");
    machine.devices = devices
        .iter()
        .map(|id| (id.clone(), kind.to_owned()))
        .collect();
    kernel.machines.insert(machine.name.clone(), machine);
    for (seq, id) in held.iter().enumerate() {
        // Leases of other lanes: only the device counts.
        let mut task = waiting(
            Work {
                id: format!("held:{id}"),
                lane: format!("held:{id}"),
                ..Work::default()
            },
            0,
            seq,
            None,
        );
        task.phase = Phase::Running {
            machine: "here".into(),
            started: 0,
            device: Some(id.clone()),
        };
        kernel.tasks.insert(task.work.id.clone(), task);
    }
    let ask = Work {
        id: "ask".into(),
        lane: "device".into(),
        class: "device".into(),
        host: Some("here".into()),
        device: Some(kind.to_owned()),
        ..Work::default()
    };
    kernel
        .step(0, Event::Submit(ask))
        .into_iter()
        .find_map(|decision| match decision {
            Decision::Start { id, device, .. } if id == "ask" => device,
            _ => None,
        })
}

/// Whether the kernel removes a worktree: its work is done (`ended`), it was
/// last touched `idle` ago, and it holds `unsaved` work or not.
pub fn removes_worktree(ended: bool, unsaved: bool, idle: Ms) -> bool {
    let mut kernel = Kernel::new(Config::citrus());
    if !ended {
        kernel.agents.insert("task".into());
    }
    let resource = Resource {
        id: "worktree".into(),
        kind: ResourceKind::Worktree,
        machine: "here".into(),
        owner: Some("task".into()),
        disk_gib: 0,
        ram_gib: 0,
        cores: 0,
        used: 0,
        ttl: 0,
        unsaved,
    };
    rules::reclaim(&kernel, &resource, idle).is_some()
}

/// The merge-queue entries the kernel starts as one batch, `queued` in order
/// of arrival as (id, priority).
pub fn batch(queued: &[(Id, i32)], cap: usize) -> Vec<Id> {
    let config = Config {
        batch_cap: cap,
        ..Config::citrus()
    };
    let tasks: BTreeMap<Id, Task> = queued
        .iter()
        .enumerate()
        .map(|(seq, (id, priority))| {
            let work = Work {
                id: id.clone(),
                lane: "merge-queue".into(),
                class: "cargo".into(),
                priority: *priority,
                ..Work::default()
            };
            (id.clone(), waiting(work, 0, seq, None))
        })
        .collect();
    let order: Vec<Id> = rules::order(&config, &tasks, &BTreeMap::new(), 0)
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let Some(leader) = order.first() else {
        return Vec::new();
    };
    let mut batch = vec![leader.clone()];
    batch.extend(rules::batch(
        &config,
        &order,
        &tasks,
        &tasks[leader],
        &BTreeSet::new(),
        0,
    ));
    batch
}

/// A machine nothing is known of but its name: nothing it lacks refuses work.
pub fn bare_machine(name: &str) -> Machine {
    Machine {
        name: name.into(),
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(run: &str, priority: i32, minutes: Ms) -> QueuedCheck {
        QueuedCheck {
            run: run.into(),
            check: "unit".into(),
            class: "cargo".into(),
            priority,
            waited: minutes * MINUTE,
            blocked: None,
        }
    }

    #[test]
    fn a_claim_goes_by_aged_priority_then_arrival() {
        let mac = bare_machine("mac");
        let queued = [check("young", 0, 1), check("old", 0, 9)];
        assert_eq!(claim(&mac, &queued).as_deref(), Some("old"));
        let queued = [check("old", 0, 29), check("build", 10, 1)];
        assert_eq!(claim(&mac, &queued).as_deref(), Some("build"));
        // Half an hour is a level: then the older one goes first.
        let queued = [check("old", 0, 31), check("build", 10, 1)];
        assert_eq!(claim(&mac, &queued).as_deref(), Some("old"));
        assert_eq!(claim(&mac, &[]), None);
    }

    #[test]
    fn a_claim_skips_what_the_machine_may_not_take() {
        let mut held = check("held", 50, 60);
        held.blocked = Some("pool hold".into());
        let queued = [held, check("free", 0, 1)];
        assert_eq!(
            claim(&bare_machine("mac"), &queued).as_deref(),
            Some("free")
        );
        let mut full = bare_machine("mac");
        full.disk_free_gib = 9;
        assert_eq!(claim(&full, &queued), None);
    }

    #[test]
    fn disk_keeps_heavy_work_off_first() {
        let mut mac = bare_machine("mac");
        mac.disk_free_gib = 15;
        assert!(disk(&mac, "heavy", "cargo", 0).is_some());
        assert_eq!(disk(&mac, "browser", "light", 0), None);
        mac.disk_free_gib = 16;
        assert_eq!(disk(&mac, "heavy", "cargo", 0), None);
    }

    #[test]
    fn a_device_is_the_first_nobody_holds() {
        let devices = ["phone-1".to_owned(), "phone-2".to_owned()];
        let held = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect();
        assert_eq!(
            device("iphone", &devices, &held(&[])).as_deref(),
            Some("phone-1")
        );
        assert_eq!(
            device("iphone", &devices, &held(&["phone-1"])).as_deref(),
            Some("phone-2")
        );
        assert_eq!(
            device("iphone", &devices, &held(&["phone-1", "phone-2"])),
            None
        );
    }

    #[test]
    fn a_worktree_goes_only_when_done_saved_and_idle() {
        assert!(removes_worktree(true, false, 31 * MINUTE));
        assert!(!removes_worktree(true, false, 29 * MINUTE));
        assert!(!removes_worktree(false, false, 31 * MINUTE));
        assert!(!removes_worktree(true, true, 31 * 24 * 60 * MINUTE));
    }

    #[test]
    fn a_batch_takes_the_oldest_up_to_the_cap() {
        let queued: Vec<(Id, i32)> = ["a", "b", "c"]
            .iter()
            .map(|id| ((*id).to_owned(), 40))
            .collect();
        assert_eq!(batch(&queued, 2), ["a", "b"]);
        assert_eq!(batch(&queued, 8), ["a", "b", "c"]);
        assert!(batch(&[], 8).is_empty());
    }
}
