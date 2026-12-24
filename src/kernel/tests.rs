use super::rules::{MERGE_QUEUE, OWNER_BUILD, RELEASE};
use super::sim::{self, Scenario};
use super::*;

fn mac(name: &str) -> Machine {
    Machine {
        name: name.into(),
        labels: vec!["macos".into(), "docker".into()],
        borrowed: false,
        cpus: 12,
        disk_free_gib: 200,
        battery: None,
        devices: vec![("iphone-1".into(), "iphone".into())],
        ram_gib: 0,
        memory_free_percent: None,
        swapping: false,
        declines: Vec::new(),
    }
}

fn kernel() -> Kernel {
    let mut kernel = Kernel::new(Config::citrus());
    kernel.step(0, Event::MachineUp(mac("machome")));
    kernel
}

fn work(id: &str, lane: &str, class: &str, priority: i32) -> Work {
    Work {
        id: id.into(),
        lane: lane.into(),
        class: class.into(),
        priority,
        host: Some("machome".into()),
        ..Work::default()
    }
}

fn started(decisions: &[Decision]) -> Vec<&str> {
    decisions
        .iter()
        .filter_map(|d| match d {
            Decision::Start { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn one_mac_lock_for_xcode_and_simulator() {
    let mut k = kernel();
    let first = k.step(0, Event::Submit(work("build", "mac-xcode", "swift", 0)));
    assert_eq!(started(&first), ["build"]);
    let second = k.step(SECOND, Event::Submit(work("sim", "mac-sim", "sim", 0)));
    assert!(started(&second).is_empty());
    assert_eq!(k.why("sim"), Some("Mac build or simulator active"));
    let after = k.step(
        MINUTE,
        Event::Finished {
            id: "build".into(),
            ok: true,
        },
    );
    assert_eq!(started(&after), ["sim"]);
}

#[test]
fn higher_priority_takes_the_mac_lock_first() {
    let mut k = kernel();
    k.step(0, Event::Submit(work("running", "mac-xcode", "swift", 0)));
    k.step(1, Event::Submit(work("agent", "mac-sim", "sim", 0)));
    k.step(
        2,
        Event::Submit(work("release", "mac-xcode", "swift", RELEASE)),
    );
    let next = k.step(
        MINUTE,
        Event::Finished {
            id: "running".into(),
            ok: true,
        },
    );
    assert_eq!(started(&next), ["release"]);
}

/// opus-pool2 (PR #150): mac_lanes_alternate_when_the_other_waited_fifteen_minutes.
#[test]
fn mac_lanes_alternate_when_the_other_waited_fifteen_minutes() {
    let mut k = kernel();
    k.step(0, Event::Submit(work("xcode-1", "mac-xcode", "swift", 0)));
    // mac-xcode has a stream of waiters older than the simulator test.
    k.step(
        SECOND,
        Event::Submit(work("xcode-2", "mac-xcode", "swift", 0)),
    );
    k.step(
        2 * SECOND,
        Event::Submit(work("xcode-3", "mac-xcode", "swift", 0)),
    );
    k.step(3 * SECOND, Event::Submit(work("sim", "mac-sim", "sim", 0)));
    // Before fifteen minutes the older mac-xcode waiter goes first.
    let early = k.step(
        10 * MINUTE,
        Event::Finished {
            id: "xcode-1".into(),
            ok: true,
        },
    );
    assert_eq!(started(&early), ["xcode-2"]);
    // mac-xcode had the last turn and sim waited past fifteen minutes.
    let late = k.step(
        20 * MINUTE,
        Event::Finished {
            id: "xcode-2".into(),
            ok: true,
        },
    );
    assert_eq!(started(&late), ["sim"]);
    assert_eq!(k.why("xcode-3"), Some("yields the Mac turn to sim"));
    // Then the turn comes back to mac-xcode.
    let back = k.step(
        26 * MINUTE,
        Event::Finished {
            id: "sim".into(),
            ok: true,
        },
    );
    assert_eq!(started(&back), ["xcode-3"]);
}

/// PR #147: two Mac lanes that each yield to the other never leave the lock idle.
#[test]
fn mutual_yield_never_idles_the_lock() {
    let mut k = kernel();
    k.mac_last_turn.insert("machome".into(), "mac-sim".into());
    k.step(
        0,
        Event::Submit(Work {
            host: Some("gone".into()),
            ..work("x0", "mac-xcode", "swift", 0)
        }),
    );
    k.step(0, Event::Submit(work("x", "mac-xcode", "swift", 0)));
    k.step(SECOND, Event::Submit(work("s", "mac-sim", "sim", 0)));
    k.mac_last_turn.insert("machome".into(), "mac-xcode".into());
    let decisions = k.step(40 * MINUTE, Event::Tick);
    assert_eq!(started(&decisions).len(), 1, "{decisions:?}");
}

#[test]
fn release_waits_for_its_check_and_never_overtakes_it() {
    let mut k = kernel();
    let release = Work {
        after: vec!["check".into()],
        ..work("release", "heavy", "cargo", RELEASE)
    };
    k.step(0, Event::Submit(release));
    assert_eq!(k.why("release"), Some("after check"));
    let check = k.step(1, Event::Submit(work("check", "local", "light", 0)));
    assert_eq!(started(&check), ["check"]);
    let next = k.step(
        MINUTE,
        Event::Finished {
            id: "check".into(),
            ok: true,
        },
    );
    assert_eq!(started(&next), ["release"]);

    let mut k = kernel();
    k.step(0, Event::Submit(work("check", "local", "light", 0)));
    k.step(
        1,
        Event::Submit(Work {
            after: vec!["check".into()],
            ..work("release", "heavy", "cargo", RELEASE)
        }),
    );
    let failed = k.step(
        MINUTE,
        Event::Finished {
            id: "check".into(),
            ok: false,
        },
    );
    assert!(
        failed
            .iter()
            .any(|d| matches!(d, Decision::Refuse { id, .. } if id == "release"))
    );
}

/// 18.12: two steps of an abandoned release waited in heavy 3 h 44 min.
#[test]
fn abandoning_a_release_stops_all_its_commands() {
    let mut k = kernel();
    let step = |id: &str| Work {
        group: Some("rel-1".into()),
        ..work(id, "heavy", "docker", RELEASE)
    };
    k.step(0, Event::Submit(step("build-1")));
    k.step(1, Event::Submit(step("build-2")));
    k.step(2, Event::Submit(work("other", "heavy", "cargo", 0)));
    let d = k.step(
        3,
        Event::CancelGroup {
            group: "rel-1".into(),
        },
    );
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::Stop { id, .. } if id == "build-1"))
    );
    assert!(matches!(k.tasks["build-2"].phase, Phase::Done { .. }));
    assert_eq!(started(&d), ["other"]);
}

/// opus-pool2 18.12: the MacBook idled with twelve checks queued. Every
/// waiter says why not on each machine, and local heavy work that may move
/// goes to the free machine.
#[test]
fn why_not_on_the_free_machine_and_offload() {
    let mut k = Kernel::new(Config::citrus());
    let mut home = mac("machome");
    home.cpus = 4;
    let mut book = mac("macbook");
    book.declines = vec!["garvis.rust.*".into()];
    k.step(0, Event::MachineUp(home));
    k.step(0, Event::MachineUp(book));
    let pool = |id: &str, cores| Work {
        host: None,
        cores,
        ..work(id, "pool", "docker", 0)
    };
    k.step(
        0,
        Event::Submit(Work {
            host: Some("machome".into()),
            ..pool("busy", 4)
        }),
    );
    k.step(
        1,
        Event::Submit(Work {
            check: "garvis.rust.fn-param-budget".into(),
            ..pool("struck", 2)
        }),
    );
    let why = k.why("struck").unwrap();
    assert!(
        why.contains("machome: CPU") && why.contains("macbook: no admission"),
        "{why}"
    );
    k.step(
        2,
        Event::Submit(Work {
            tried: vec!["macbook".into()],
            ..pool("once", 2)
        }),
    );
    assert!(k.why("once").unwrap().contains("one attempt"));
    k.step(
        3,
        Event::Submit(Work {
            needs: vec!["web".into()],
            ..pool("web", 2)
        }),
    );
    // No machine has the label at all: refused at once, not left waiting.
    assert!(matches!(
        k.tasks["web"].phase,
        Phase::Done {
            outcome: "unservable",
            ..
        }
    ));

    // A heavy-lane command of Mac Home waits for its lane there, unless it
    // may move: then it runs on the free MacBook.
    k.step(4, Event::Submit(work("ndk-1", "heavy", "cargo", 0)));
    let stays = k.step(5, Event::Submit(work("ndk-2", "heavy", "cargo", 0)));
    assert!(started(&stays).is_empty());
    let moved = k.step(
        6,
        Event::Submit(Work {
            offload: true,
            ..work("ndk-3", "heavy", "cargo", 0)
        }),
    );
    assert!(moved.iter().any(|d| matches!(d, Decision::Start { id, machine, .. } if id == "ndk-3" && machine == "macbook")), "{moved:?}");
}

/// Replay of 17.12: a `heavy` swift command between two turns made the kernel
/// forget that mac-sim had the last one, and the build waited for more of them.
#[test]
fn a_heavy_command_does_not_change_whose_turn_is_next() {
    let mut k = kernel();
    let end = |id: &str| Event::Finished {
        id: id.into(),
        ok: true,
    };
    k.step(0, Event::Submit(work("sim-1", "mac-sim", "sim", 0)));
    k.step(
        1,
        Event::Submit(work("tests", "heavy", "swift", OWNER_BUILD)),
    );
    k.step(2, Event::Submit(work("sim-2", "mac-sim", "sim", 0)));
    k.step(3, Event::Submit(work("build", "mac-xcode", "swift", 0)));
    assert_eq!(started(&k.step(MINUTE, end("sim-1"))), ["tests"]);
    // mac-sim had the last turn and the build waited its fifteen minutes.
    let next = k.step(rules::MAC_TURN_WAIT + MINUTE, end("tests"));
    assert_eq!(started(&next), ["build"]);
}

/// 21.12 01:30: small pool checks held the cores one after another, and the
/// Xcode checks of Mac Home never found six free at once.
#[test]
fn small_pool_checks_do_not_keep_a_lane_command_out() {
    let mut k = Kernel::new(Config::citrus());
    k.step(0, Event::MachineUp(mac("machome")));
    let pool = |id: &str| Work {
        host: None,
        cores: 4,
        ..work(id, "pool", "cargo", 0)
    };
    for id in ["a", "b", "c"] {
        assert_eq!(started(&k.step(0, Event::Submit(pool(id)))), [id]);
    }
    let build = Work {
        cores: 6,
        ..work("ios", "mac-xcode", "swift", 0)
    };
    assert_eq!(started(&k.step(1, Event::Submit(build))), ["ios"]);
    k.check().unwrap();
    // Its cores count: the pool's next check waits until they are free.
    assert!(started(&k.step(2, Event::Submit(pool("d")))).is_empty());
    let end = |id: &str| Event::Finished {
        id: id.into(),
        ok: true,
    };
    assert!(started(&k.step(3, end("a"))).is_empty());
    assert_eq!(started(&k.step(4, end("ios"))), ["d"]);
}

#[test]
fn identical_builds_run_once() {
    let mut k = kernel();
    let build = |id: &str| Work {
        combine: Some("ios-check:abc".into()),
        ..work(id, "mac-xcode", "swift", 0)
    };
    k.step(0, Event::Submit(build("a")));
    let b = k.step(1, Event::Submit(build("b")));
    assert!(b.contains(&Decision::Join {
        id: "b".into(),
        leader: "a".into()
    }));
    let done = k.step(
        MINUTE,
        Event::Finished {
            id: "a".into(),
            ok: true,
        },
    );
    assert!(done.contains(&Decision::Finish {
        id: "b".into(),
        ok: true
    }));
}

#[test]
fn a_repeated_submit_rides_with_the_first() {
    let mut k = kernel();
    let mine = |id: &str| Work {
        agent: "loop".into(),
        label: "cargo test".into(),
        ..work(id, "heavy", "cargo", 0)
    };
    k.step(0, Event::Submit(mine("1")));
    let again = k.step(1, Event::Submit(mine("2")));
    assert!(again.contains(&Decision::Join {
        id: "2".into(),
        leader: "1".into()
    }));
}

#[test]
fn borrowed_battery_policy() {
    let mut k = Kernel::new(Config::citrus());
    let mut book = mac("macbook");
    book.borrowed = true;
    book.battery = Some(Battery {
        percent: 40,
        charging: false,
    });
    k.step(0, Event::MachineUp(book));
    let pool = |id: &str, class: &str| Work {
        host: None,
        ..work(id, "pool", class, 0)
    };
    let battery = |percent, charging| Event::Battery {
        machine: "macbook".into(),
        battery: Battery { percent, charging },
    };
    let finished = |id: &str| Event::Finished {
        id: id.into(),
        ok: true,
    };
    // 30-49 %: no heavy work, one command at a time.
    k.step(0, Event::Submit(pool("build", "docker")));
    let d = k.step(1, Event::Submit(pool("test", "cargo")));
    assert_eq!(started(&d), ["test"]);
    assert!(k.why("build").unwrap().contains("no heavy work"));
    k.step(2, Event::Submit(pool("lint", "light")));
    assert!(k.why("lint").unwrap().contains("one command at a time"));
    // Below 30 %: light work only, adapter or not.
    k.step(3, battery(20, true));
    let d = k.step(4, finished("test"));
    assert_eq!(started(&d), ["lint"]);
    k.step(5, finished("lint"));
    let d = k.step(6, Event::Submit(pool("test2", "cargo")));
    assert!(started(&d).is_empty());
    // Full again: the rest at once.
    let d = k.step(7, battery(80, false));
    assert_eq!(started(&d).len(), 2);
}

#[test]
fn disk_under_the_norm_trims_least_recently_used_caches() {
    let mut k = kernel();
    let cache = |id: &str, used: Ms, gib: u64| Resource {
        id: id.into(),
        kind: ResourceKind::Cache,
        machine: "machome".into(),
        owner: None,
        disk_gib: gib,
        ram_gib: 0,
        cores: 0,
        used,
        ttl: 0,
        unsaved: false,
    };
    k.step(1, Event::Resource(cache("new", 100, 30)));
    k.step(2, Event::Resource(cache("old", 1, 15)));
    let d = k.step(
        3,
        Event::Disk {
            machine: "machome".into(),
            free_gib: 50,
        },
    );
    let reclaimed: Vec<&str> = d
        .iter()
        .filter_map(|d| match d {
            Decision::Reclaim { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reclaimed, ["old", "new"]);
    assert!(d.contains(&Decision::Trim {
        machine: "machome".into()
    }));
}

#[test]
fn heavy_waits_for_disk_headroom() {
    let mut k = kernel();
    k.step(
        0,
        Event::Disk {
            machine: "machome".into(),
            free_gib: 12,
        },
    );
    let d = k.step(
        1,
        Event::Submit(work("build", "heavy", "cargo", OWNER_BUILD)),
    );
    assert!(started(&d).is_empty());
    let d = k.step(
        2,
        Event::Disk {
            machine: "machome".into(),
            free_gib: 80,
        },
    );
    assert_eq!(started(&d), ["build"]);
}

#[test]
fn bypass_processes_and_orphans_are_reclaimed() {
    let mut k = kernel();
    k.step(0, Event::AgentUp { name: "a".into() });
    let res = |id: &str, kind, owner: Option<&str>| Resource {
        id: id.into(),
        kind,
        machine: "machome".into(),
        owner: owner.map(str::to_owned),
        disk_gib: 5,
        ram_gib: 4,
        cores: 4,
        used: 0,
        ttl: 0,
        unsaved: false,
    };
    let d = k.step(
        1,
        Event::Resource(res("sim-outside", ResourceKind::Process, Some("a"))),
    );
    assert!(matches!(&d[..], [Decision::Reclaim { id, .. }] if id == "sim-outside"));
    k.step(
        2,
        Event::Resource(res("wt", ResourceKind::Worktree, Some("a"))),
    );
    k.step(
        3,
        Event::Resource(res("hold", ResourceKind::Lease, Some("a"))),
    );
    let gone = k.step(4, Event::AgentGone { name: "a".into() });
    assert!(
        gone.iter()
            .any(|d| matches!(d, Decision::Reclaim { id, .. } if id == "hold"))
    );
    let later = k.step(rules::WORKTREE_GRACE + MINUTE, Event::Tick);
    assert!(
        later
            .iter()
            .any(|d| matches!(d, Decision::Reclaim { id, .. } if id == "wt"))
    );
}

#[test]
fn a_hung_holder_loses_its_lease() {
    let mut k = kernel();
    k.step(
        0,
        Event::Submit(work("hung", "mac-sim", "sim", OWNER_BUILD)),
    );
    k.step(1, Event::Submit(work("next", "mac-xcode", "swift", 0)));
    let d = k.step(rules::STALE + SECOND, Event::Tick);
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::Stop { id, .. } if id == "hung"))
    );
    assert_eq!(started(&d), ["next"]);
}

#[test]
fn forgotten_agent_waiters_expire_owner_builds_do_not() {
    let mut k = kernel();
    k.step(
        0,
        Event::Submit(work("hold", "mac-xcode", "swift", RELEASE)),
    );
    k.step(1, Event::Submit(work("agent", "mac-xcode", "swift", 0)));
    k.step(
        2,
        Event::Submit(work("owner", "mac-sim", "sim", OWNER_BUILD)),
    );
    for minute in 1..=250 {
        k.step(minute * MINUTE, Event::Beat { id: "hold".into() });
    }
    assert!(matches!(
        k.tasks["agent"].phase,
        Phase::Done {
            outcome: "expired",
            ..
        }
    ));
    assert!(k.tasks["owner"].waiting());
}

#[test]
fn pool_work_moves_when_its_machine_goes() {
    let mut k = kernel();
    k.step(0, Event::MachineUp(mac("machome2")));
    let d = k.step(
        1,
        Event::Submit(Work {
            host: None,
            ..work("job", "pool", "docker", 0)
        }),
    );
    let Decision::Start { machine, .. } = &d[0] else {
        panic!("{d:?}")
    };
    let machine = machine.clone();
    let d = k.step(
        2,
        Event::MachineDown {
            name: machine.clone(),
        },
    );
    assert!(d.iter().any(|d| matches!(d, Decision::Requeue { .. })));
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::Start { machine: m, .. } if *m != machine))
    );
}

#[test]
fn merge_queue_batches_up_to_the_cap() {
    let mut k = kernel();
    k.step(0, Event::Submit(work("blocker", "local", "light", 0)));
    for i in 0..10 {
        k.step(
            1,
            Event::Submit(Work {
                host: None,
                ..work(&format!("m{i}"), "merge-queue", "cargo", MERGE_QUEUE)
            }),
        );
    }
    let first = k
        .tasks
        .values()
        .filter(|t| matches!(t.phase, Phase::Riding { .. }))
        .count();
    assert_eq!(
        first, 0,
        "the first entry started alone before the rest arrived"
    );
    let d = k.step(
        MINUTE,
        Event::Finished {
            id: "m0".into(),
            ok: true,
        },
    );
    let Decision::Start { batch, .. } = d
        .iter()
        .find(|d| matches!(d, Decision::Start { .. }))
        .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(batch.len(), 7);
}

fn entry(id: &str) -> Work {
    Work {
        host: None,
        ..work(id, "merge-queue", "cargo", MERGE_QUEUE)
    }
}

fn start_of(decisions: &[Decision]) -> Option<(Id, Vec<Id>)> {
    decisions.iter().find_map(|d| match d {
        Decision::Start { id, batch, .. } => Some((id.clone(), batch.clone())),
        _ => None,
    })
}

/// Lead 18.12: one branch with a clippy error held a batch of six for
/// 2 h 50 min, a security fix every release needed among them.
#[test]
fn a_broken_branch_stops_at_its_precheck_and_a_release_fix_goes_first() {
    let mut k = kernel();
    k.step(0, Event::Submit(entry("busy")));
    for name in ["a", "b", "bad", "c", "d", "fix"] {
        let d = k.step(
            1,
            Event::Submit(Work {
                precheck: true,
                ..entry(name)
            }),
        );
        assert_eq!(started(&d), [format!("{name}.precheck").as_str()]);
    }
    k.step(
        1,
        Event::Submit(Work {
            after: vec!["fix".into()],
            ..work("release", "heavy", "cargo", RELEASE)
        }),
    );
    for name in ["a", "b", "c", "d", "fix"] {
        k.step(
            MINUTE,
            Event::Finished {
                id: format!("{name}.precheck"),
                ok: true,
            },
        );
    }
    let d = k.step(
        MINUTE,
        Event::Finished {
            id: "bad.precheck".into(),
            ok: false,
        },
    );
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::Refuse { id, .. } if id == "bad")),
        "{d:?}"
    );
    assert_eq!(
        k.tasks["fix"].work.priority, RELEASE,
        "the release lends its priority"
    );
    let d = k.step(
        10 * MINUTE,
        Event::Finished {
            id: "busy".into(),
            ok: true,
        },
    );
    assert_eq!(
        start_of(&d),
        Some(("fix".into(), Vec::new())),
        "the fix runs alone"
    );
    let d = k.step(
        20 * MINUTE,
        Event::Finished {
            id: "fix".into(),
            ok: true,
        },
    );
    assert!(started(&d).contains(&"release"), "{d:?}");
    let (leader, batch) = d
        .iter()
        .find_map(|d| match d {
            Decision::Start { id, batch, .. } if id != "release" => {
                Some((id.clone(), batch.clone()))
            }
            _ => None,
        })
        .expect("the batch starts");
    let mut members = batch.clone();
    members.push(leader);
    members.sort();
    assert_eq!(members, ["a", "b", "c", "d"]);
}

#[test]
fn a_failed_batch_drops_the_named_culprit_and_reruns_the_rest_at_once() {
    let mut k = kernel();
    k.step(0, Event::Submit(entry("busy")));
    for i in 0..6 {
        k.step(1, Event::Submit(entry(&format!("m{i}"))));
    }
    let d = k.step(
        MINUTE,
        Event::Finished {
            id: "busy".into(),
            ok: true,
        },
    );
    assert_eq!(start_of(&d).unwrap().1.len(), 5);
    let d = k.step(
        10 * MINUTE,
        Event::Failed {
            id: "m0".into(),
            blame: vec!["m3".into()],
        },
    );
    assert!(d.contains(&Decision::Finish {
        id: "m3".into(),
        ok: false
    }));
    let (leader, batch) = start_of(&d).expect("the rest start again in the same step");
    assert_eq!(leader, "m0");
    assert_eq!(batch, ["m1", "m2", "m4", "m5"]);
    assert_eq!(
        k.tasks["m3"].phase,
        Phase::Done {
            ok: false,
            outcome: "failed"
        }
    );
}

#[test]
fn a_batch_that_cannot_name_its_culprit_halves_until_it_is_alone() {
    let mut k = kernel();
    k.step(0, Event::Submit(entry("busy")));
    for i in 0..6 {
        k.step(1, Event::Submit(entry(&format!("m{i}"))));
    }
    let mut now = MINUTE;
    let mut d = k.step(
        now,
        Event::Finished {
            id: "busy".into(),
            ok: true,
        },
    );
    let mut runs = 0;
    while let Some((id, batch)) = start_of(&d) {
        runs += 1;
        now += 10 * MINUTE;
        let broken = id == "m4" || batch.iter().any(|m| m == "m4");
        let event = if broken && !batch.is_empty() {
            Event::Failed {
                id,
                blame: Vec::new(),
            }
        } else {
            Event::Finished { id, ok: !broken }
        };
        d = k.step(now, event);
    }
    assert!(runs <= 7, "{runs} runs");
    for i in 0..6 {
        let id = format!("m{i}");
        let Phase::Done { ok, .. } = k.tasks[&id].phase else {
            panic!("{id} never ended");
        };
        assert_eq!(ok, id != "m4", "{id}");
    }
}

#[test]
fn a_hog_is_stopped_when_memory_runs_out() {
    let mut k = Kernel::new(Config::citrus());
    let mut m = mac("machome");
    m.ram_gib = 16;
    k.step(0, Event::MachineUp(m));
    k.step(
        0,
        Event::Submit(Work {
            ram_gib: 4,
            ..work("hog", "local", "light", 0)
        }),
    );
    k.step(
        0,
        Event::Submit(Work {
            ram_gib: 4,
            ..work("fair", "local", "light", 0)
        }),
    );
    let d = k.step(
        SECOND,
        Event::Usage {
            id: "hog".into(),
            ram_gib: 14,
            cores: 2,
        },
    );
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::Stop { id, .. } if id == "hog"))
    );
    assert!(k.tasks["fair"].running_on().is_some());
}

/// The weight of a command counts before it starts, not only once the Mac runs
/// out: what does not fit beside the running ones waits for them.
#[test]
fn a_command_waits_for_the_memory_it_reserves() {
    let start = |used: u64, ram_gib: u64, priority: i32| {
        let mut k = Kernel::new(Config::citrus());
        let mut m = mac("machome");
        m.ram_gib = 16;
        k.step(0, Event::MachineUp(m));
        if used > 0 {
            k.step(
                0,
                Event::Submit(Work {
                    ram_gib: used,
                    ..work("first", "local", "light", 0)
                }),
            );
        }
        k.step(
            1,
            Event::Submit(Work {
                ram_gib,
                ..work("next", "local", "light", priority)
            }),
        );
        k.tasks["next"].running_on().is_some()
    };
    assert!(start(10, 6, 0));
    assert!(!start(10, 7, 0));
    assert!(
        start(10, 7, crate::lanes::RELEASE),
        "a release does not wait"
    );
    assert!(start(0, 40, 0), "too big for the Mac: it runs alone");
}

/// A large check of the pool among a stream of small ones: each small one fits
/// where the last ended, the large one never would.
#[test]
fn a_large_command_is_not_passed_forever() {
    let mut k = kernel();
    let small = |n: Ms| Work {
        cores: 4,
        ..work(&format!("small{n}"), "pool", "light", 0)
    };
    k.step(0, Event::Submit(small(0)));
    k.step(1, Event::Submit(small(1)));
    k.step(
        2,
        Event::Submit(Work {
            cores: 10,
            ..work("large", "pool", "light", 0)
        }),
    );
    // A new small one every ten minutes, each runs twenty.
    for n in 2..12 {
        let at = (n - 1) * 10 * MINUTE;
        k.step(at, Event::Submit(small(n)));
        k.step(
            at + 1,
            Event::Finished {
                id: format!("small{}", n - 2),
                ok: true,
            },
        );
        for task in k.tasks.values_mut() {
            task.beat = at + 1;
        }
        if k.tasks["large"].running_on().is_some() {
            assert!(at <= rules::ROOM_WAIT + 30 * MINUTE, "started at {at}");
            return;
        }
    }
    panic!("passed by small commands for two hours");
}

/// 21.12 19:00: one PyTorch command of `heavy` (3 GiB reserved) grew to 48 GiB
/// on the 18 GiB Mac beside ordinary builds; 6 minutes later the Mac panicked.
#[test]
fn a_command_stops_at_its_share_of_the_machine_before_the_mac_swaps() {
    let stop = |used: u64, reserved, free, priority| {
        rules::memory_ceiling(used * 1024, reserved, 18, free, priority).is_some()
    };
    assert!(stop(48, 3, Some(5), 0));
    assert!(
        stop(11, 3, Some(60), 0),
        "over 60% of the Mac, memory still free"
    );
    assert!(stop(11, 3, None, 50), "a release has the same ceiling");
    assert!(!stop(10, 3, Some(35), 0));
    // The Mac is nearly out: twice the reservation is enough, for agents only.
    assert!(stop(7, 3, Some(8), 0));
    assert!(!stop(6, 3, Some(8), 0));
    assert!(!stop(7, 3, Some(8), 50));
    assert!(
        rules::memory_ceiling(48 * 1024, 3, 0, Some(5), 0).is_none(),
        "unknown memory"
    );
}

#[test]
fn shadow_matches_the_lanes_rule() {
    let waiter = |lane: &str, id: &str, enqueued: f64| shadow::Waiter {
        lane: lane.into(),
        id: id.into(),
        label: id.into(),
        priority: 0,
        class: "swift".into(),
        enqueued,
        started: false,
        note: String::new(),
    };
    let waiters = [waiter("mac-xcode", "x", 0.0), waiter("mac-sim", "s", 10.0)];
    assert_eq!(
        shadow::mac_turn("h", &waiters, &[], None, 0, None, 100.0).as_deref(),
        Some("x")
    );
    assert_eq!(
        shadow::mac_turn("h", &waiters, &[], Some("mac-xcode"), 0, None, 1000.0).as_deref(),
        Some("s")
    );
    let held = [
        waiter("mac-xcode", "x", 0.0),
        shadow::Waiter {
            note: "waiting for queue".into(),
            ..waiter("mac-sim", "s", 10.0)
        },
    ];
    assert_eq!(
        shadow::mac_turn("h", &held, &[], Some("mac-xcode"), 0, None, 1000.0).as_deref(),
        Some("x")
    );
}

/// 21.12 12:47-19:50: a `heavy` swift command came first but waited for CPU
/// headroom; the lanes rightly gave the Mac to the next lane.
#[test]
fn a_waiter_short_of_cpu_does_not_contend_for_the_mac() {
    let waiter = |lane: &str, id: &str, enqueued: f64, note: &str| shadow::Waiter {
        lane: lane.into(),
        id: id.into(),
        label: id.into(),
        priority: 0,
        class: "swift".into(),
        enqueued,
        started: false,
        note: note.into(),
    };
    let turn = |note: &str| {
        let waiters = [
            waiter("heavy", "h", 0.0, note),
            waiter("mac-xcode", "x", 68.0, ""),
        ];
        shadow::mac_turn("h", &waiters, &[], Some("mac-xcode"), 0, None, 70.0)
    };
    let short = "CPU headroom (needs two idle cores on the Mac)";
    assert_eq!(turn(short).as_deref(), Some("x"));
    assert_eq!(turn("Mac build or simulator active").as_deref(), Some("h"));
}

/// 22.12 16:54: `heavy` was full, and its swift command had waited three and a
/// half hours for a place there. The kernel kept the Mac lock for it, so nobody
/// ran; the lanes rightly started the simulator.
#[test]
fn a_waiter_behind_a_full_lane_does_not_keep_the_mac() {
    let waiter =
        |lane: &str, id: &str, class: &str, priority, enqueued: f64, started| shadow::Waiter {
            lane: lane.into(),
            id: id.into(),
            label: id.into(),
            priority,
            class: class.into(),
            enqueued,
            started,
            note: String::new(),
        };
    let now = 13_000.0;
    let mut waiters = vec![
        waiter("heavy", "rate", "swift", 0, 0.0, false),
        waiter("heavy", "image", "docker", 40, 12_500.0, false),
        waiter("mac-sim", "calls", "sim", 0, 12_700.0, false),
    ];
    let turn = |waiters: &[shadow::Waiter], capacity| {
        shadow::mac_turn(
            "h",
            waiters,
            &[("heavy", capacity)],
            Some("mac-sim"),
            0,
            None,
            now,
        )
    };
    assert_eq!(turn(&waiters, 1).as_deref(), Some("calls"));
    // With a place left in its lane the oldest one goes.
    assert_eq!(turn(&waiters, 2).as_deref(), Some("rate"));
    // A command that already runs takes a place too.
    waiters.push(waiter("heavy", "apk", "heavy", 40, 100.0, true));
    assert_eq!(turn(&waiters, 2).as_deref(), Some("calls"));
}

/// 22.12: a `swift test` of `heavy` waited for the Xcode build, and fourteen
/// commands stood behind it with both places of the lane empty.
#[test]
fn a_waiter_for_the_mac_lock_holds_back_only_those_who_need_it() {
    let mut k = kernel();
    k.config.lanes.get_mut("heavy").unwrap().capacity = 2;
    let submit = |id: &str, lane: &str, class: &str| Event::Submit(work(id, lane, class, 0));
    let ends = |id: &str| Event::Finished {
        id: id.into(),
        ok: true,
    };
    k.step(0, submit("xcode", "mac-xcode", "swift"));
    assert!(started(&k.step(1, submit("swift-test", "heavy", "swift"))).is_empty());
    assert!(started(&k.step(2, submit("swiftc", "heavy", "swift"))).is_empty());
    assert_eq!(
        started(&k.step(3, submit("cargo-1", "heavy", "cargo"))),
        ["cargo-1"]
    );
    assert_eq!(
        started(&k.step(4, submit("cargo-2", "heavy", "cargo"))),
        ["cargo-2"]
    );
    for minute in 1..=20 {
        for id in ["xcode", "cargo-1", "cargo-2"] {
            k.step(minute * MINUTE, Event::Beat { id: id.into() });
        }
    }
    // After twenty minutes one place stays free for it.
    let at = rules::LOCK_WAIT_KEEPS_PLACE + MINUTE;
    assert!(started(&k.step(at, submit("cargo-3", "heavy", "cargo"))).is_empty());
    assert!(started(&k.step(at, ends("cargo-1"))).is_empty());
    // The lock frees, and the place is there.
    assert_eq!(started(&k.step(at, ends("xcode"))), ["swift-test"]);
    // `swiftc` waits for the lock now and keeps no second place in a full lane.
    assert_eq!(started(&k.step(at, ends("swift-test"))), ["swiftc"]);
    assert_eq!(started(&k.step(at, ends("cargo-2"))), ["cargo-3"]);
}

/// 23.12: every check older than half an hour went before every owner build of
/// `heavy`. From two hours one of them goes for every two builds.
#[test]
fn an_aged_heavy_check_goes_for_every_two_owner_builds() {
    let mut k = kernel();
    k.config.lanes.get_mut("heavy").unwrap().capacity = 1;
    let lane = |id: &str, priority| Event::Submit(work(id, "heavy", "cargo", priority));
    let holder = Work {
        ttl: 4 * 60 * MINUTE,
        ..work("holder", "heavy", "cargo", RELEASE)
    };
    k.step(1, Event::Submit(holder));
    k.step(2, lane("old-1", 0));
    k.step(3, lane("old-2", rules::INTEGRATE));
    let beat = Event::Beat {
        id: "holder".into(),
    };
    k.step(100 * MINUTE, beat);
    for id in ["b1", "b2", "b3", "b4", "b5"] {
        k.step(100 * MINUTE, lane(id, OWNER_BUILD));
    }
    k.step(101 * MINUTE, lane("fresh", rules::INTEGRATE));
    let mut running = "holder".to_owned();
    let mut line = Vec::new();
    let mut now = rules::AGED_CHECK + MINUTE;
    while line.len() < 8 {
        let ended = Event::Finished {
            id: running.clone(),
            ok: true,
        };
        let decisions = k.step(now, ended);
        let next = started(&decisions);
        assert_eq!(next.len(), 1, "{next:?} after {line:?}");
        running = next[0].to_string();
        line.push(running.clone());
        now += MINUTE;
    }
    assert_eq!(
        line,
        ["b1", "b2", "old-1", "b3", "b4", "old-2", "b5", "fresh"]
    );
}

/// The turns stay inside `heavy`: for the Mac lock its old check goes before
/// other lanes' agent checks, and after an owner build that came later.
#[test]
fn an_aged_heavy_check_does_not_take_the_mac_from_an_owner_build() {
    let waiter = |lane: &str, id: &str, priority, enqueued: f64| shadow::Waiter {
        lane: lane.into(),
        id: id.into(),
        label: id.into(),
        priority,
        class: "swift".into(),
        enqueued,
        started: false,
        note: String::new(),
    };
    let turn = |peer: i32| {
        let waiters = [
            waiter("mac-xcode", "peer", peer, 0.0),
            waiter("heavy", "old", 0, 10.0),
        ];
        shadow::mac_turn("h", &waiters, &[], None, 2, None, 8000.0)
    };
    assert_eq!(turn(OWNER_BUILD).as_deref(), Some("peer"));
    assert_eq!(turn(0).as_deref(), Some("old"));
}

/// 21.12 01:18: two commands of `heavy` started together, as its policy allows;
/// the kernel knew one place and gave the Mac to the next lane.
#[test]
fn the_shadow_uses_the_lanes_own_capacity() {
    let waiter = |lane: &str, id: &str, class: &str, enqueued: f64| shadow::Waiter {
        lane: lane.into(),
        id: id.into(),
        label: id.into(),
        priority: 0,
        class: class.into(),
        enqueued,
        started: false,
        note: String::new(),
    };
    let waiters = [
        waiter("heavy", "cargo", "cargo", 0.0),
        waiter("heavy", "swiftc", "swift", 66.0),
        waiter("mac-xcode", "check", "swift", 264.0),
    ];
    let turn = |capacities: &[(&str, usize)]| {
        shadow::mac_turn("h", &waiters, capacities, Some("mac-xcode"), 0, None, 432.0)
    };
    assert_eq!(turn(&[("heavy", 2)]).as_deref(), Some("swiftc"));
    assert_eq!(turn(&[("heavy", 1)]).as_deref(), Some("check"));
}

/// 21.12: a release build was stopped at minute 60, almost done.
#[test]
fn a_release_and_the_merge_queue_build_for_two_hours() {
    let config = Config::citrus();
    let limit = |lane: &str, priority| {
        let work = Work {
            ttl: 60 * MINUTE,
            ..work("build", lane, "cargo", priority)
        };
        rules::ttl(&config, &work)
    };
    assert_eq!(limit("heavy", RELEASE), 120 * MINUTE);
    assert_eq!(limit("heavy", MERGE_QUEUE), 120 * MINUTE);
    assert_eq!(limit("heavy", OWNER_BUILD), 60 * MINUTE);
    assert_eq!(limit("mac-xcode", RELEASE), 60 * MINUTE);
}

/// 18.12: a release waited 2 h 26 min for a Docker agent the pool no longer had.
#[test]
fn work_no_agent_can_do_is_refused_at_once() {
    let mut k = Kernel::new(Config::citrus());
    let mut home = mac("machome");
    home.labels = vec!["macos".into()];
    k.step(0, Event::MachineUp(home));
    let release = Work {
        host: None,
        ..work("release", "pool", "docker", RELEASE)
    };
    let d = k.step(1, Event::Submit(release));
    assert!(d.iter().any(|d| matches!(d, Decision::Refuse { id, reason } if id == "release" && reason.contains("no agent"))));

    // Only the away MacBook can: wait for it a while, then refuse.
    let mut k = kernel();
    let mut book = mac("macbook");
    book.devices = vec![("ipad-1".into(), "ipad".into())];
    k.step(0, Event::MachineUp(book));
    k.step(
        1,
        Event::MachineDown {
            name: "macbook".into(),
        },
    );
    let ipad = Work {
        host: None,
        device: Some("ipad".into()),
        ..work("ui", "pool", "sim", 0)
    };
    let d = k.step(2, Event::Submit(ipad));
    assert!(d.is_empty(), "{d:?}");
    let d = k.step(rules::AWAY_WAIT + MINUTE, Event::Tick);
    assert!(
        d.iter()
            .any(|d| matches!(d, Decision::Refuse { id, .. } if id == "ui"))
    );
}

/// 18.12: mac-sim starved 3 h 32 min behind a chain of mac-xcode builds.
#[test]
fn mac_sim_never_starves_behind_a_stream_of_builds() {
    let mut k = kernel();
    let mut now = 0;
    let mut sims_started = Vec::new();
    let mut next = 0;
    let mut running: Option<(String, Ms)> = None;
    for step in 0..400 {
        now += MINUTE;
        let mut decisions = Vec::new();
        // A new mac-xcode build every two minutes (more than the Mac can
        // build), a simulator test every twenty.
        if step % 2 == 0 {
            next += 1;
            decisions.extend(k.step(
                now,
                Event::Submit(work(&format!("x{next}"), "mac-xcode", "swift", 0)),
            ));
        }
        if step % 20 == 0 {
            next += 1;
            decisions.extend(k.step(
                now,
                Event::Submit(work(&format!("s{next}"), "mac-sim", "sim", 0)),
            ));
        }
        if let Some((id, end)) = running.clone()
            && end <= now
        {
            running = None;
            decisions.extend(k.step(now, Event::Finished { id, ok: true }));
        }
        decisions.extend(k.step(now, Event::Tick));
        for id in started(&decisions) {
            assert!(running.is_none(), "two holders of the Mac lock");
            running = Some((id.to_owned(), now + 6 * MINUTE));
            if id.starts_with('s') {
                sims_started.push(now - k.tasks[id].enqueued);
            }
        }
        let running_ids: Vec<Id> = k
            .tasks
            .values()
            .filter(|t| matches!(t.phase, Phase::Running { .. }))
            .map(|t| t.work.id.clone())
            .collect();
        for id in running_ids {
            k.step(now, Event::Beat { id });
        }
    }
    assert!(!sims_started.is_empty());
    let worst = sims_started.iter().max().copied().unwrap_or(0);
    // The fifteen-minute turn plus one build in progress, with slack.
    assert!(
        worst <= 15 * MINUTE + 6 * MINUTE + 2 * MINUTE,
        "mac-sim waited {} min",
        worst / MINUTE
    );
}

#[test]
fn simulation_is_deterministic() {
    let a = sim::run(&Scenario::new(7));
    let b = sim::run(&Scenario::new(7));
    assert_eq!(a.digest, b.digest);
    assert_eq!(a, b);
    assert_ne!(a.digest, sim::run(&Scenario::new(8)).digest);
}

/// Thousands of random pools with misbehaving agents keep every invariant
/// (CITRUS_FUZZ_CASES raises the count; failures print the seed).
#[test]
fn fuzz_misbehaving_agents() {
    let cases: u64 = std::env::var("CITRUS_FUZZ_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300);
    let mut failures = Vec::new();
    for seed in 0..cases {
        let mut scenario = Scenario::new(seed);
        scenario.agents = 3 + (seed % 8) as usize;
        scenario.bad_percent = 20 + (seed % 5) * 20;
        let report = sim::run(&scenario);
        if !report.violations.is_empty() {
            failures.push(format!(
                "seed {seed}: {:?}",
                &report.violations[..report.violations.len().min(3)]
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {cases} failed:\n{}",
        failures.len(),
        failures[..failures.len().min(10)].join("\n")
    );
}

/// An agent that crashed may leave the only copy of its work: neither its end,
/// nor a full disk, nor a lifetime takes it.
#[test]
fn unsaved_work_is_never_reclaimed() {
    let mut k = kernel();
    k.step(0, Event::AgentUp { name: "a".into() });
    let worktree = |id: &str, unsaved| Resource {
        id: id.into(),
        kind: ResourceKind::Worktree,
        machine: "machome".into(),
        owner: Some("a".into()),
        disk_gib: 5,
        ram_gib: 0,
        cores: 0,
        used: 0,
        ttl: HOUR,
        unsaved,
    };
    k.step(1, Event::Resource(worktree("saved", false)));
    k.step(1, Event::Resource(worktree("unsaved", true)));
    k.step(2, Event::AgentGone { name: "a".into() });
    k.step(
        3,
        Event::Disk {
            machine: "machome".into(),
            free_gib: 1,
        },
    );
    let d = k.step(2 * HOUR, Event::Tick);
    let gone: Vec<&str> = d
        .iter()
        .filter_map(|d| match d {
            Decision::Reclaim { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(gone, ["saved"]);
}

/// Owner 20.12 (hub 24836): work fits in RAM. A Mac in swap or under memory
/// pressure takes no new work; pool work goes to another machine, a lane
/// command started there waits, a release still runs.
#[test]
fn swap_or_memory_pressure_holds_new_work() {
    let mut k = kernel();
    k.step(0, Event::MachineUp(mac("macbook")));
    k.step(
        0,
        Event::Memory {
            machine: "machome".into(),
            free_percent: 55,
            swapping: true,
        },
    );
    let on = |d: &[Decision]| -> Vec<(String, String)> {
        d.iter()
            .filter_map(|d| match d {
                Decision::Start { id, machine, .. } => Some((id.clone(), machine.clone())),
                _ => None,
            })
            .collect()
    };
    let mut pool = work("check", "pool", "cargo", 10);
    pool.host = None;
    let d = k.step(1, Event::Submit(pool));
    assert_eq!(on(&d), [("check".to_owned(), "macbook".to_owned())]);
    let d = k.step(2, Event::Submit(work("local", "heavy", "cargo", 10)));
    assert!(
        started(&d).is_empty(),
        "a lane command on the swapping Mac waits"
    );
    let d = k.step(3, Event::Submit(work("ship", "heavy", "cargo", RELEASE)));
    assert_eq!(started(&d), ["ship"]);
    k.step(
        4,
        Event::Finished {
            id: "ship".into(),
            ok: true,
        },
    );
    let d = k.step(
        5,
        Event::Memory {
            machine: "machome".into(),
            free_percent: 22,
            swapping: false,
        },
    );
    assert!(started(&d).is_empty(), "22% free is under the floor");
    let d = k.step(
        6,
        Event::Memory {
            machine: "machome".into(),
            free_percent: 60,
            swapping: false,
        },
    );
    assert_eq!(started(&d), ["local"]);
}

/// Owner 20.12 (hub 24834): Safari is shared. Two windows at once; the third
/// waits for a release; a Mac in swap opens no new window.
#[test]
fn browser_windows_two_at_once_and_none_in_swap() {
    let mut k = kernel();
    let d = k.step(0, Event::Submit(work("w1", "browser", "browser", 10)));
    assert_eq!(started(&d), ["w1"]);
    let d = k.step(1, Event::Submit(work("w2", "browser", "browser", 10)));
    assert_eq!(started(&d), ["w2"]);
    let d = k.step(2, Event::Submit(work("w3", "browser", "browser", 10)));
    assert!(started(&d).is_empty(), "a third window waits");
    k.step(
        3,
        Event::Memory {
            machine: "machome".into(),
            free_percent: 50,
            swapping: true,
        },
    );
    let d = k.step(
        4,
        Event::Finished {
            id: "w1".into(),
            ok: true,
        },
    );
    assert!(started(&d).is_empty(), "no new window while the Mac swaps");
    let d = k.step(
        5,
        Event::Memory {
            machine: "machome".into(),
            free_percent: 50,
            swapping: false,
        },
    );
    assert_eq!(started(&d), ["w3"]);
}

/// 21.12 23:27: an urgent build waited 20 minutes in Home's `heavy` lane behind a
/// release while the MacBook stood ready at load 0. Work of a lane that another
/// machine can do starts there at once; a free machine beside it for a minute
/// is an error (the replays check the same for every recorded hour).
#[test]
fn a_free_machine_takes_the_urgent_lane_work_of_a_busy_one() {
    let mut k = kernel();
    k.step(
        0,
        Event::MachineUp(Machine {
            borrowed: true,
            labels: vec!["rust".into()],
            ..mac("macbook")
        }),
    );
    k.step(1, Event::Submit(work("release", "heavy", "cargo", RELEASE)));
    assert_eq!(k.tasks["release"].running_on(), Some("machome"));
    let urgent = |id: &str, offload| Work {
        offload,
        ..work(id, "heavy", "cargo", 10)
    };
    // Bound to Home, it can only wait: this is what happened.
    let d = k.step(2, Event::Submit(urgent("bound", false)));
    assert!(started(&d).is_empty());
    let d = k.step(3, Event::Submit(urgent("urgent", true)));
    assert_eq!(started(&d), ["urgent"]);
    assert_eq!(k.tasks["urgent"].running_on(), Some("macbook"));
}
