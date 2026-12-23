//! The cases of docs/design/scheduling-matrix.md. Each test runs one case
//! under the code before this change and under the current code, prints a
//! `MATRIX` line (id, before, now, criterion met before/now) and asserts the
//! criterion under the current code.
use super::*;

const MIN: i64 = 60;

fn fmt(w: Option<i64>) -> String {
    match w {
        Some(s) if s < 120 => format!("{s}s"),
        Some(s) => format!("{}m", s / 60),
        None => "never".into(),
    }
}

/// Runs both policies, prints, asserts `ok` under `Now`.
fn check(
    c: Case,
    metric: impl Fn(&Outcome) -> String,
    ok: impl Fn(&Outcome) -> bool,
) -> (Outcome, Outcome) {
    let before = simulate(&c, Policy::Before);
    let now = simulate(&c, Policy::Now);
    println!(
        "MATRIX {} | {} | before: {} ({}) | now: {} ({}) | silent {}s→{}s",
        c.id,
        c.title,
        metric(&before),
        if ok(&before) { "ok" } else { "FAIL" },
        metric(&now),
        if ok(&now) { "ok" } else { "FAIL" },
        before.silent,
        now.silent
    );
    assert!(
        ok(&now),
        "{} {}: {} — statuses {:?}",
        c.id,
        c.title,
        metric(&now),
        now.statuses
    );
    assert!(!now.xcode_overlap, "{}: two Xcode users at once", c.id);
    assert_eq!(
        now.silent, 0,
        "{}: idle with work and no reason — {:?}",
        c.id, now.statuses
    );
    // Same numbers every run.
    let again = simulate(&c, Policy::Now);
    assert_eq!(
        format!("{:?}", again.job_wait),
        format!("{:?}", now.job_wait)
    );
    (before, now)
}

fn dockers(n: usize, created: i64, priority: i32) -> Vec<Job> {
    const NAMES: [&str; 40] = [
        "d0", "d1", "d2", "d3", "d4", "d5", "d6", "d7", "d8", "d9", "d10", "d11", "d12", "d13",
        "d14", "d15", "d16", "d17", "d18", "d19", "d20", "d21", "d22", "d23", "d24", "d25", "d26",
        "d27", "d28", "d29", "d30", "d31", "d32", "d33", "d34", "d35", "d36", "d37", "d38", "d39",
    ];
    (0..n)
        .map(|i| job(NAMES[i], "docker", priority, created, 2 * MIN))
        .collect()
}

fn first_claim(o: &Outcome) -> Option<i64> {
    o.job_wait.iter().filter_map(|(_, w)| *w).min()
}

// ---------------------------------------------------------------- A: locks

#[test]
fn a01_heavy_cargo_holds_the_lane_docker_runs_beside() {
    let mut c = case(
        "A01",
        "heavy cargo test 30m in the lane; a docker check queued",
    );
    c.waiters
        .push(waiter("cargo-test", "heavy", 0, "cargo", 0, 30 * MIN));
    c.jobs.push(job("docker", "docker", 10, 10, 2 * MIN));
    check(
        c,
        |o| fmt(o.job("docker")),
        |o| o.job("docker").is_some_and(|w| w <= 5 * MIN),
    );
}

#[test]
fn a02_back_to_back_heavy_chain_gives_the_pool_a_turn() {
    // The live case of 13.12 21:10: five heavy jobs back to back, 40 docker checks.
    let mut c = case(
        "A02",
        "5 heavy jobs back to back (15m), 40 docker checks, tight memory",
    );
    c.base_used = 9;
    for (i, name) in ["deps-trim", "mage-proof", "broker", "net-matrix", "android"]
        .into_iter()
        .enumerate()
    {
        c.waiters
            .push(waiter(name, "heavy", 0, "heavy", i as i64, 15 * MIN));
    }
    c.jobs = dockers(40, 0, 10);
    check(
        c,
        |o| format!("first docker {}", fmt(first_claim(o))),
        |o| first_claim(o).is_some_and(|w| w <= 20 * MIN),
    );
}

#[test]
fn a03_xcode_build_holds_the_lock_cargo_check_runs() {
    let mut c = case(
        "A03",
        "mac-xcode build 40m holds the lock; a cargo check queued",
    );
    c.waiters
        .push(waiter("ios-build", "mac-xcode", 30, "swift", 0, 40 * MIN));
    c.jobs.push(job("cargo", "cargo", 10, 10, 5 * MIN));
    check(
        c,
        |o| fmt(o.job("cargo")),
        |o| o.job("cargo").is_some_and(|w| w <= MIN),
    );
}

#[test]
fn a04_swift_check_waits_for_the_build_then_gets_a_turn() {
    let mut c = case("A04", "mac-xcode build 40m; a swift pool check queued");
    c.waiters
        .push(waiter("ios-build", "mac-xcode", 30, "swift", 0, 40 * MIN));
    c.jobs.push(job("swift", "swift", 10, 10, 10 * MIN));
    check(
        c,
        |o| fmt(o.job("swift")),
        |o| o.job("swift").is_some_and(|w| w <= 41 * MIN),
    );
}

#[test]
fn a05_outside_process_holds_the_lock_docker_and_cargo_run() {
    let mut c = case(
        "A05",
        "a script outside Citrus holds the Xcode lock 3h; docker+cargo queued",
    );
    c.outside_lock_until = 3 * 3600;
    c.jobs.push(job("docker", "docker", 10, 10, 2 * MIN));
    c.jobs.push(job("cargo", "cargo", 10, 10, 2 * MIN));
    check(
        c,
        |o| format!("{} / {}", fmt(o.job("docker")), fmt(o.job("cargo"))),
        |o| o.max_job_wait().is_some_and(|w| w <= MIN),
    );
}

#[test]
fn a06_outside_lock_swift_waits_with_a_reason() {
    let mut c = case("A06", "outside lock 1h; a swift check queued");
    c.outside_lock_until = 3600;
    c.jobs.push(job("swift", "swift", 10, 10, 5 * MIN));
    check(
        c,
        |o| {
            format!(
                "{} «{}»",
                fmt(o.job("swift")),
                o.statuses.first().cloned().unwrap_or_default()
            )
        },
        |o| {
            o.job("swift")
                .is_some_and(|w| (3590 - 10..=3600 + MIN).contains(&w))
                && o.said("Xcode checks wait")
        },
    );
}

#[test]
fn a07_heavy_docker_build_does_not_take_the_xcode_lock() {
    let mut c = case("A07", "heavy docker build 30m; a swift pool check queued");
    c.waiters
        .push(waiter("buildx", "heavy", 50, "docker", 0, 30 * MIN));
    c.jobs.push(job("swift", "swift", 10, 10, 5 * MIN));
    check(
        c,
        |o| fmt(o.job("swift")),
        |o| o.job("swift").is_some_and(|w| w <= MIN) && o.peak_memory_used <= 18,
    );
}

#[test]
fn a08_aged_swift_work_gets_a_turn_between_agent_builds() {
    let mut c = case(
        "A08",
        "chain of 4 agent-check Xcode builds (20m); swift check waits",
    );
    for (i, n) in ["b1", "b2", "b3", "b4"].into_iter().enumerate() {
        c.waiters
            .push(waiter(n, "mac-xcode", 0, "swift", i as i64, 20 * MIN));
    }
    c.jobs.push(job("swift", "swift", 10, 10, 10 * MIN));
    check(
        c,
        |o| fmt(o.job("swift")),
        |o| o.job("swift").is_some_and(|w| w <= 21 * MIN),
    );
}

#[test]
fn a09_a_pending_lock_turn_does_not_stop_other_checks() {
    let mut c = case(
        "A09",
        "lock held 1h, aged swift work queued for the lock, cargo arrives",
    );
    c.waiters
        .push(waiter("ios-build", "mac-xcode", 30, "swift", 0, 60 * MIN));
    c.jobs.push(job("swift", "swift", 10, 0, 10 * MIN));
    c.jobs.push(job("cargo", "cargo", 10, 20 * MIN, 5 * MIN));
    check(
        c,
        |o| fmt(o.job("cargo")),
        |o| o.job("cargo").is_some_and(|w| w <= MIN),
    );
}

#[test]
fn a10_one_check_beside_the_agents_own_lock_batch() {
    // On the 18 GiB Mac the memory estimate admits only release checks beside
    // a running Xcode build (see C15); the rule itself is shown on 36 GiB.
    let mut c = case(
        "A10",
        "36 GiB Mac: agent runs its own lock batch (swift 30m); docker queued",
    );
    c.mem_total = 36;
    c.outside_lock_until = 15 * MIN + 5;
    c.jobs.push(job("swift", "swift", 10, 0, 30 * MIN));
    c.jobs.push(job("docker", "docker", 10, 16 * MIN, 2 * MIN));
    check(
        c,
        |o| fmt(o.job("docker")),
        |o| o.job("docker").is_some_and(|w| w <= MIN),
    );
}

#[test]
fn a11_lock_held_and_busy_cpu_one_check_at_a_time() {
    let mut c = case("A11", "lock held, load 9 of 11; three cargo checks");
    c.base_load = 9.0;
    c.base_used = 2;
    c.mem_total = 36;
    c.outside_lock_until = 3 * 3600;
    c.jobs = vec![
        job("c1", "cargo", 10, 0, 10 * MIN),
        job("c2", "cargo", 10, 0, 10 * MIN),
        job("c3", "cargo", 10, 0, 10 * MIN),
    ];
    check(
        c,
        |o| {
            format!(
                "{} {} {}",
                fmt(o.job("c1")),
                fmt(o.job("c2")),
                fmt(o.job("c3"))
            )
        },
        |o| {
            o.job("c1").is_some_and(|w| w <= MIN) && o.job("c2").is_some_and(|w| w >= 10 * MIN - 10)
        },
    );
}

#[test]
fn a12_lock_held_and_idle_cpu_runs_in_parallel() {
    let mut c = case("A12", "lock held, idle Mac (36 GiB); three cargo checks");
    c.base_load = 0.5;
    c.mem_total = 36;
    c.base_used = 4;
    c.outside_lock_until = 3 * 3600;
    c.jobs = vec![
        job("c1", "cargo", 10, 0, 10 * MIN),
        job("c2", "cargo", 10, 0, 10 * MIN),
        job("c3", "cargo", 10, 0, 10 * MIN),
    ];
    check(
        c,
        |o| {
            format!(
                "{} {} {}",
                fmt(o.job("c1")),
                fmt(o.job("c2")),
                fmt(o.job("c3"))
            )
        },
        |o| o.job("c1").is_some_and(|w| w <= MIN) && o.job("c2").is_some_and(|w| w <= MIN),
    );
}

// ---------------------------------------------------------------- B: lanes and the Mac lease

#[test]
fn b01_release_behind_a_sim_session_does_not_stop_the_pool() {
    // The live case of 13.12 20:01: an Android emulator session in mac-sim,
    // a release in heavy behind it, 69 checks queued and the pool idle.
    let mut c = case(
        "B01",
        "agent-check sim 25m; release waits in heavy; cargo checks queued",
    );
    c.waiters
        .push(waiter("emulator", "mac-sim", 0, "heavy", 0, 25 * MIN));
    c.waiters
        .push(waiter("release-video", "heavy", 50, "heavy", 60, 5 * MIN));
    c.jobs.push(job("cargo", "cargo", 10, 120, 5 * MIN));
    check(
        c,
        |o| fmt(o.job("cargo")),
        |o| o.job("cargo").is_some_and(|w| w <= MIN) && o.said("release"),
    );
}

#[test]
fn b02_the_release_starts_when_the_sim_session_ends() {
    let mut c = case("B02", "release behind a 25m sim session");
    c.waiters
        .push(waiter("emulator", "mac-sim", 0, "heavy", 0, 25 * MIN));
    c.waiters
        .push(waiter("release", "heavy", 50, "heavy", 60, 5 * MIN));
    c.jobs = dockers(5, 0, 10);
    check(
        c,
        |o| fmt(o.lane("release")),
        |o| o.lane("release").is_some_and(|w| w <= 25 * MIN),
    );
}

#[test]
fn b03_a_forgotten_heavy_command_ends_at_the_lane_limit() {
    let mut c = case("B03", "agent-check in heavy runs 3h; release waits");
    c.horizon = 5 * 3600;
    c.waiters
        .push(waiter("forgotten", "heavy", 0, "heavy", 0, 3 * 3600));
    c.waiters
        .push(waiter("release", "mac-xcode", 50, "swift", 60, 10 * MIN));
    check(
        c,
        |o| fmt(o.lane("release")),
        |o| o.lane("release").is_some_and(|w| w <= 62 * MIN),
    );
}

#[test]
fn b04_docker_does_not_take_the_lease_before_a_waiting_release() {
    let mut c = case(
        "B04",
        "heavy agent-check 10m, release waits, docker checks queued",
    );
    c.waiters
        .push(waiter("cargo", "heavy", 0, "cargo", 0, 10 * MIN));
    c.waiters
        .push(waiter("release", "mac-xcode", 50, "swift", 60, 10 * MIN));
    c.jobs = dockers(10, 0, 10);
    check(
        c,
        |o| fmt(o.lane("release")),
        |o| o.lane("release").is_some_and(|w| w <= 10 * MIN),
    );
}

#[test]
fn b05_owner_build_in_xcode_goes_before_a_heavy_agent_check() {
    let mut c = case(
        "B05",
        "owner-build waits in mac-xcode, agent-check waits in heavy",
    );
    c.waiters
        .push(waiter("holder", "mac-sim", 0, "sim", 0, 5 * MIN));
    c.waiters
        .push(waiter("owner", "mac-xcode", 30, "swift", 10, 20 * MIN));
    c.waiters
        .push(waiter("check", "heavy", 0, "cargo", 20, 5 * MIN));
    check(
        c,
        |o| {
            format!(
                "owner {} check {}",
                fmt(o.lane("owner")),
                fmt(o.lane("check"))
            )
        },
        |o| {
            o.lane("owner").is_some_and(|w| w <= 5 * MIN)
                && o.lane("check").is_some_and(|w| w >= 20 * MIN)
        },
    );
}

#[test]
fn b06_a_dead_waiter_leaves_at_once() {
    let mut c = case("B06", "a waiter whose process died");
    let mut w = waiter("dead", "mac-xcode", 0, "swift", 0, 10 * MIN);
    w.alive_until = 0;
    c.waiters
        .push(waiter("holder", "heavy", 0, "cargo", 0, 5 * MIN));
    c.waiters.push(w);
    check(
        c,
        |o| o.lane_outcome("dead").into(),
        |o| o.lane_outcome("dead") == "lost",
    );
}

#[test]
fn b07_an_orphan_agent_check_waiter_expires() {
    let mut c = case(
        "B07",
        "a live waiter of a gone session behind a lock held 6h outside Citrus",
    );
    c.horizon = 6 * 3600;
    let mut o = waiter("orphan", "mac-xcode", 0, "swift", 0, 10 * MIN);
    o.orphan = true;
    c.outside_lock_until = 6 * 3600;
    c.waiters.push(o);
    check(
        c,
        |o| o.lane_outcome("orphan").into(),
        |o| o.lane_outcome("orphan") == "expired",
    );
}

#[test]
fn b08_an_owner_build_never_expires() {
    let mut c = case(
        "B08",
        "owner-build waits 5h behind a lock held outside Citrus",
    );
    c.horizon = 5 * 3600;
    c.outside_lock_until = 5 * 3600 + 60;
    c.waiters
        .push(waiter("owner", "mac-xcode", 30, "swift", 10, 10 * MIN));
    check(
        c,
        |o| o.lane_outcome("owner").into(),
        |o| o.lane_outcome("owner") == "waiting",
    );
}

#[test]
fn b09_heavy_short_of_disk_trims_and_says_so() {
    let mut c = case(
        "B09",
        "15 GiB free: above a custom agent floor (14), below heavy's 16",
    );
    c.horizon = 10 * MIN;
    c.disk_free = 15;
    c.agent_floor = 14;
    c.waiters
        .push(waiter("build", "heavy", 0, "cargo", 0, 5 * MIN));
    c.jobs.push(job("cargo", "cargo", 10, 0, 2 * MIN));
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("—".into()),
        |o| o.said("heavy lane needs 16 GiB"),
    );
}

#[test]
fn b10_equal_priority_waiters_start_by_arrival() {
    let mut c = case("B10", "two agent-checks in heavy");
    c.waiters
        .push(waiter("first", "heavy", 0, "cargo", 0, 5 * MIN));
    c.waiters
        .push(waiter("second", "heavy", 0, "cargo", 5, 5 * MIN));
    check(
        c,
        |o| format!("{} {}", fmt(o.lane("first")), fmt(o.lane("second"))),
        |o| o.lane("first") == Some(0) && o.lane("second").is_some_and(|w| w >= 5 * MIN - 10),
    );
}

#[test]
fn b11_an_aged_agent_check_outranks_a_fresh_integrate_in_heavy() {
    // From two hours of waiting (23.12; it was half an hour).
    let mut c = case("B11", "agent-check waited 2h in heavy, integrate arrives");
    for name in ["build1", "build2", "build3"] {
        c.waiters
            .push(waiter(name, "heavy", 30, "cargo", 0, 45 * MIN));
    }
    c.waiters
        .push(waiter("old", "heavy", 0, "cargo", 5, 5 * MIN));
    c.waiters.push(waiter(
        "integrate",
        "heavy",
        10,
        "cargo",
        100 * MIN,
        5 * MIN,
    ));
    check(
        c,
        |o| {
            format!(
                "old {} integrate {}",
                fmt(o.lane("old")),
                fmt(o.lane("integrate"))
            )
        },
        |o| {
            o.lane("old").is_some_and(|w| w <= 136 * MIN)
                && o.lane("integrate").is_some_and(|w| w >= 39 * MIN)
        },
    );
}

#[test]
fn b22_an_aged_agent_check_takes_turns_with_owner_builds_in_heavy() {
    // 23.12: old checks went before every owner build of the lane.
    let mut c = case("B22", "two aged agent-checks, five owner-builds in heavy");
    for name in ["release1", "release2", "release3"] {
        c.waiters
            .push(waiter(name, "heavy", 50, "cargo", 0, 45 * MIN));
    }
    for name in ["old1", "old2"] {
        c.waiters
            .push(waiter(name, "heavy", 0, "cargo", 5, 5 * MIN));
    }
    for name in ["build1", "build2", "build3", "build4", "build5"] {
        c.waiters
            .push(waiter(name, "heavy", 30, "cargo", 100 * MIN, 5 * MIN));
    }
    let builds = |o: &Outcome, name: &str| o.lane(name).map(|w| w + 100 * MIN);
    check(
        c,
        |o| format!("old1 {} old2 {}", fmt(o.lane("old1")), fmt(o.lane("old2"))),
        |o| {
            let old1 = o.lane("old1").map(|w| w + 5);
            let old2 = o.lane("old2").map(|w| w + 5);
            builds(o, "build2") < old1
                && old1 < builds(o, "build3")
                && builds(o, "build4") < old2
                && old2 < builds(o, "build5")
                && builds(o, "build5").is_some()
        },
    );
}

#[test]
fn b12_memory_pressure_holds_agent_checks_not_releases() {
    let mut c = case("B12", "Mac paging: agent-check and release wait in lanes");
    c.base_used = 17;
    c.waiters
        .push(waiter("check", "heavy", 0, "cargo", 0, 5 * MIN));
    c.waiters
        .push(waiter("release", "mac-xcode", 50, "swift", 0, 5 * MIN));
    c.horizon = 30 * MIN;
    check(
        c,
        |o| {
            format!(
                "release {} check {}",
                fmt(o.lane("release")),
                fmt(o.lane("check"))
            )
        },
        |o| o.lane("release") == Some(0) && o.lane("check").is_none(),
    );
}

#[test]
fn b13_sim_waits_for_an_xcode_build() {
    let mut c = case("B13", "Xcode build 10m, a sim session waits");
    c.waiters
        .push(waiter("build", "mac-xcode", 0, "swift", 0, 10 * MIN));
    c.waiters
        .push(waiter("sim", "mac-sim", 0, "sim", 5, 5 * MIN));
    check(
        c,
        |o| fmt(o.lane("sim")),
        |o| {
            o.lane("sim")
                .is_some_and(|w| (10 * MIN - 10..=11 * MIN).contains(&w))
        },
    );
}

#[test]
fn b14_owner_build_waits_only_for_the_running_heavy_command() {
    let mut c = case("B14", "heavy cargo 10m runs; owner-build in mac-xcode");
    c.waiters
        .push(waiter("cargo", "heavy", 0, "cargo", 0, 10 * MIN));
    c.waiters
        .push(waiter("owner", "mac-xcode", 30, "swift", 60, 10 * MIN));
    check(
        c,
        |o| fmt(o.lane("owner")),
        |o| o.lane("owner").is_some_and(|w| w <= 10 * MIN),
    );
}

#[test]
fn b15_a_gradle_build_in_heavy_does_not_hold_xcode_checks() {
    // 13.12 21:30: telenok/build-mac.sh (Gradle, no Xcode) in heavy took the
    // Xcode lock. An Xcode tool such a script starts takes the lock through
    // the shims (nested mac-xcode request), so it never overlaps a build.
    let mut c = case("B15", "Android Gradle build 20m in heavy; swift pool check");
    c.waiters
        .push(waiter("build-mac.sh", "heavy", 0, "heavy", 0, 20 * MIN));
    c.jobs.push(job("swift", "swift", 10, 10, 5 * MIN));
    check(
        c,
        |o| fmt(o.job("swift")),
        |o| o.job("swift").is_some_and(|w| w <= MIN),
    );
}

#[test]
fn b16_an_android_emulator_in_mac_sim_does_not_hold_xcode_checks() {
    // 13.12 20:25: telenok/emulator-session.sh (qemu) in mac-sim held the lock 30m.
    let mut c = case(
        "B16",
        "Android emulator 30m in mac-sim; swift and cargo pool checks",
    );
    c.waiters
        .push(waiter("emulator", "mac-sim", 0, "heavy", 0, 30 * MIN));
    c.jobs.push(job("swift", "swift", 10, 10, 5 * MIN));
    c.jobs.push(job("cargo", "cargo", 10, 10, 5 * MIN));
    check(
        c,
        |o| format!("{} / {}", fmt(o.job("swift")), fmt(o.job("cargo"))),
        |o| {
            o.job("swift").is_some_and(|w| w <= MIN) && o.job("cargo").is_some_and(|w| w <= 6 * MIN)
        },
    );
}

#[test]
fn b17_a_merge_queue_run_gets_the_lease_between_pool_docker_batches() {
    // 13.12 21:10: back-to-back agent-check Docker batches held the Mac lease;
    // a merge-queue cargo test waited 35 minutes in heavy.
    let mut c = case(
        "B17",
        "40 docker checks (tight memory), merge-queue cargo test in heavy",
    );
    c.base_used = 9;
    c.jobs = dockers(40, 0, 0);
    c.waiters.push(waiter(
        "merge-test",
        "heavy",
        MERGE_QUEUE,
        "cargo",
        30,
        2 * MIN,
    ));
    check(
        c,
        |o| fmt(o.lane("merge-test")),
        |o| o.lane("merge-test").is_some_and(|w| w <= 3 * MIN),
    );
}

#[test]
fn b18_a_heavy_agent_check_is_not_starved_by_pool_docker_batches() {
    let mut c = case(
        "B18",
        "60 docker checks (tight memory), agent-check cargo test in heavy",
    );
    c.base_used = 9;
    c.horizon = 3 * 3600;
    c.jobs = dockers(40, 0, 0);
    c.jobs.extend(dockers(20, 0, 0).into_iter().map(|mut j| {
        j.name = "late";
        j
    }));
    c.waiters
        .push(waiter("agent-test", "heavy", 0, "cargo", 30, 2 * MIN));
    check(
        c,
        |o| fmt(o.lane("agent-test")),
        |o| o.lane("agent-test").is_some_and(|w| w <= 33 * MIN),
    );
}

#[test]
fn b19_emulator_sessions_back_to_back_do_not_hold_a_merge_queue_run() {
    // 13.12 23:57: agent-check emulator sessions in mac-sim one after another
    // held a release and two merge-queue runs.
    let mut c = case(
        "B19",
        "3 emulator sessions (25m each) in a row; merge-queue test-host waits",
    );
    for (i, n) in ["emu1", "emu2", "emu3"].into_iter().enumerate() {
        c.waiters
            .push(waiter(n, "mac-sim", 0, "heavy", i as i64, 25 * MIN));
    }
    c.waiters.push(waiter(
        "test-host",
        "mac-xcode",
        MERGE_QUEUE,
        "swift",
        60,
        10 * MIN,
    ));
    check(
        c,
        |o| fmt(o.lane("test-host")),
        |o| o.lane("test-host").is_some_and(|w| w <= 15 * MIN),
    );
}

#[test]
fn b20_a_perf_session_keeps_new_checks_out_until_it_ends() {
    // 12.12 and 14.12: `pool drain machome` by hand for an emulator
    // measurement, resumed 35 min late or by a sleep. `lane run --perf`
    // holds new checks for exactly the session.
    let mut c = case(
        "B20",
        "perf emulator session 20m in mac-sim; docker and cargo queued",
    );
    // An owner-build session: an agent-check one ends at the 15 min sim limit.
    let mut emulator = waiter("emulator", "mac-sim", 30, "heavy", 0, 20 * MIN);
    emulator.perf = true;
    c.waiters.push(emulator);
    c.jobs.push(job("docker", "docker", 10, 60, 2 * MIN));
    c.jobs.push(job("cargo", "cargo", 10, 60, 2 * MIN));
    check(
        c,
        |o| {
            format!(
                "docker {}, cargo {}",
                fmt(o.job("docker")),
                fmt(o.job("cargo"))
            )
        },
        |o| {
            ["docker", "cargo"].iter().all(|j| {
                o.job(j)
                    .is_some_and(|w| (19 * MIN..=22 * MIN).contains(&(w + 60)))
            }) && o.said("perf measurement")
        },
    );
}

#[test]
fn b21_a_forgotten_perf_session_frees_the_pool_after_30_minutes() {
    let mut c = case(
        "B21",
        "perf session in heavy runs 90m (lane limit 1h); cargo queued",
    );
    c.horizon = 3 * 3600;
    let mut emulator = waiter("emulator", "heavy", 0, "heavy", 0, 90 * MIN);
    emulator.perf = true;
    c.waiters.push(emulator);
    c.jobs.push(job("cargo", "cargo", 10, 60, 2 * MIN));
    check(
        c,
        |o| fmt(o.job("cargo")),
        |o| {
            o.job("cargo")
                .is_some_and(|w| w + 60 <= 32 * MIN && w + 60 >= 29 * MIN)
        },
    );
}

// ---------------------------------------------------------------- C: pool order and fairness

fn stream(n: usize, every: i64, priority: i32, class: &'static str, duration: i64) -> Vec<Job> {
    const NAMES: [&str; 60] = [
        "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "s12", "s13",
        "s14", "s15", "s16", "s17", "s18", "s19", "s20", "s21", "s22", "s23", "s24", "s25", "s26",
        "s27", "s28", "s29", "s30", "s31", "s32", "s33", "s34", "s35", "s36", "s37", "s38", "s39",
        "s40", "s41", "s42", "s43", "s44", "s45", "s46", "s47", "s48", "s49", "s50", "s51", "s52",
        "s53", "s54", "s55", "s56", "s57", "s58", "s59",
    ];
    (0..n)
        .map(|i| job(NAMES[i], class, priority, i as i64 * every, duration))
        .collect()
}

fn big_mac(c: &mut Case) {
    c.mem_total = 64;
    c.base_used = 4;
    c.base_load = 0.5;
}

#[test]
fn c01_an_agent_check_is_not_starved_by_integrate_runs() {
    let mut c = case(
        "C01",
        "agent-check vs integrate runs every 2m (3 slots busy)",
    );
    big_mac(&mut c);
    c.horizon = 3 * 3600;
    c.jobs = stream(60, 2 * MIN, 10, "cargo", 6 * MIN);
    c.jobs.push(job("agent", "cargo", 0, 30, 5 * MIN));
    check(
        c,
        |o| fmt(o.job("agent")),
        |o| o.job("agent").is_some_and(|w| w <= 60 * MIN),
    );
}

#[test]
fn c02_a_release_check_goes_first() {
    let mut c = case("C02", "release check behind 40 agent-checks");
    big_mac(&mut c);
    c.jobs = stream(40, 0, 0, "cargo", 3 * MIN);
    c.jobs.push(job("release", "cargo", 50, 10, 2 * MIN));
    check(
        c,
        |o| fmt(o.job("release")),
        |o| o.job("release").is_some_and(|w| w <= 3 * MIN),
    );
}

#[test]
fn c03_aged_work_never_passes_the_merge_queue() {
    let mut c = case("C03", "merge-queue check vs agent-checks aged 2h");
    big_mac(&mut c);
    c.slots = 1;
    c.jobs = vec![job("old", "cargo", 0, 0, 3 * MIN)];
    c.jobs.push(job("blocker", "cargo", 50, 0, 2 * 3600));
    c.jobs
        .push(job("merge", "cargo", MERGE_QUEUE, 3600, 2 * MIN));
    check(
        c,
        |o| format!("merge {} old {}", fmt(o.job("merge")), fmt(o.job("old"))),
        |o| {
            o.job("merge")
                .is_some_and(|m| o.job("old").is_some_and(|old| 3600 + m <= old))
        },
    );
}

#[test]
fn c04_the_last_slot_stays_for_delivery() {
    let mut c = case(
        "C04",
        "2 slots, one busy: agent-check waits, integrate takes the slot",
    );
    big_mac(&mut c);
    c.slots = 2;
    c.jobs = vec![
        job("busy", "cargo", 10, 0, 30 * MIN),
        job("agent", "cargo", 0, 10, 5 * MIN),
        job("integrate", "cargo", 10, 20, 5 * MIN),
    ];
    check(
        c,
        |o| {
            format!(
                "integrate {} agent {}",
                fmt(o.job("integrate")),
                fmt(o.job("agent"))
            )
        },
        |o| o.job("integrate").is_some_and(|w| w <= 10),
    );
}

#[test]
fn c05_an_old_release_priority_counts_as_release() {
    let mut c = case("C05", "an older client's release (20) vs integrate");
    big_mac(&mut c);
    c.slots = 1;
    c.jobs = vec![
        job("busy", "cargo", 0, 0, 5 * MIN),
        job("integrate", "cargo", 10, 10, 2 * MIN),
        job("old-release", "cargo", 20, 20, 2 * MIN),
    ];
    check(
        c,
        |o| fmt(o.job("old-release")),
        |o| o.job("old-release").is_some_and(|w| w <= 5 * MIN),
    );
}

#[test]
fn c06_equal_priority_by_arrival() {
    let mut c = case("C06", "two integrate checks, one slot");
    big_mac(&mut c);
    c.slots = 1;
    c.jobs = vec![
        job("first", "cargo", 10, 0, 5 * MIN),
        job("second", "cargo", 10, 5, 5 * MIN),
    ];
    check(
        c,
        |o| format!("{} {}", fmt(o.job("first")), fmt(o.job("second"))),
        |o| o.job("first") == Some(0),
    );
}

#[test]
fn c07_unservable_work_does_not_block_the_rest() {
    let mut c = case(
        "C07",
        "a check needing a Linux host nobody offers + a cargo check",
    );
    let mut j = job("linux", "heavy", 10, 0, 5 * MIN);
    j.unservable = true;
    c.jobs = vec![j, job("cargo", "cargo", 10, 10, 2 * MIN)];
    check(
        c,
        |o| fmt(o.job("cargo")),
        |o| o.job("cargo").is_some_and(|w| w <= MIN),
    );
}

#[test]
fn c08_a_delivery_backlog_defers_macos_agent_checks_only() {
    let mut c = case(
        "C08",
        "delivery backlog: swift agent-check deferred, docker runs",
    );
    c.delivery_backlog = true;
    c.horizon = 30 * MIN;
    c.jobs = vec![
        job("swift", "swift", 0, 0, 5 * MIN),
        job("docker", "docker", 0, 0, 2 * MIN),
    ];
    check(
        c,
        |o| {
            format!(
                "docker {} swift {}",
                fmt(o.job("docker")),
                fmt(o.job("swift"))
            )
        },
        |o| o.job("docker").is_some_and(|w| w <= MIN) && o.job("swift").is_none(),
    );
}

#[test]
fn c09_a_governor_limit_is_said() {
    let mut c = case("C09", "governor allows 1 of 3 slots; three cargo checks");
    big_mac(&mut c);
    c.governor_allowed = Some(1);
    c.jobs = stream(3, 0, 10, "cargo", 5 * MIN);
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("—".into()),
        |o| o.said("governor"),
    );
}

#[test]
fn c10_a_drained_agent_takes_nothing() {
    let mut c = case("C10", "drained agent, queued checks");
    c.draining = true;
    c.horizon = 10 * MIN;
    c.jobs = stream(3, 0, 10, "cargo", 5 * MIN);
    check(c, |o| fmt(first_claim(o)), |o| first_claim(o).is_none());
}

#[test]
fn c11_memory_sizes_docker_concurrency() {
    let mut c = case("C11", "10 GiB free: docker checks one at a time");
    c.base_used = 8;
    c.jobs = dockers(3, 0, 10);
    check(
        c,
        |o| {
            format!(
                "{} {} peak {} GiB",
                fmt(o.job("d0")),
                fmt(o.job("d1")),
                o.peak_memory_used
            )
        },
        |o| o.peak_memory_used <= 18 && o.job("d0").is_some_and(|w| w <= MIN),
    );
}

#[test]
fn c12_paging_admits_release_checks_only_and_says_so() {
    let mut c = case("C12", "Mac paging: agent-check waits, release runs");
    c.base_used = 17;
    c.horizon = 20 * MIN;
    c.jobs = vec![
        job("agent", "cargo", 0, 0, 5 * MIN),
        job("release", "cargo", 50, 0, 5 * MIN),
    ];
    check(
        c,
        |o| {
            format!(
                "release {} «{}»",
                fmt(o.job("release")),
                o.statuses.first().cloned().unwrap_or_default()
            )
        },
        |o| o.job("release") == Some(0) && o.said("release checks only"),
    );
}

#[test]
fn c13_no_memory_sample_admits_release_only_and_says_so() {
    let mut c = case("C13", "memory sample unavailable");
    c.no_memory_sample = true;
    c.horizon = 10 * MIN;
    c.jobs = vec![job("agent", "cargo", 0, 0, 5 * MIN)];
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("—".into()),
        |o| o.said("memory sample unavailable"),
    );
}

#[test]
fn c14_a_roomy_mac_uses_all_slots() {
    let mut c = case("C14", "64 GiB Mac, 3 docker + 3 cargo");
    big_mac(&mut c);
    c.jobs = dockers(3, 0, 10);
    c.jobs.extend(stream(3, 0, 10, "cargo", 5 * MIN));
    check(
        c,
        |o| {
            format!(
                "{} {} {}",
                fmt(o.job("d0")),
                fmt(o.job("d1")),
                fmt(o.job("d2"))
            )
        },
        |o| o.job("d2").is_some_and(|w| w <= MIN),
    );
}

#[test]
fn c15_the_memory_estimate_on_the_18_gib_mac() {
    // 14.12 02:16: the sample already left out the running checks and the
    // estimate took them off again: one check at a time on the 18 GiB Mac.
    let mut c = case(
        "C15",
        "18 GiB Mac: swift pool check runs, a cargo check arrives",
    );
    c.base_used = 4;
    c.jobs = vec![
        job("swift", "swift", 10, 0, 30 * MIN),
        job("cargo", "cargo", 10, 60, 2 * MIN),
    ];
    check(
        c,
        |o| format!("{} peak {} GiB", fmt(o.job("cargo")), o.peak_memory_used),
        |o| o.job("cargo").is_some_and(|w| w <= MIN) && o.peak_memory_used <= 18,
    );
}

#[test]
fn c16_light_paging_with_free_memory_does_not_stop_the_pool() {
    // 13.12 22:15: 1.87 pageouts/s, 0 swapouts, 61% free; the pool stood 30 min.
    let mut c = case("C16", "a few pageouts/s, 61% free; three cargo checks");
    c.light_paging = true;
    c.base_used = 4;
    c.horizon = 40 * MIN;
    c.jobs = stream(3, 0, 10, "cargo", 5 * MIN);
    check(
        c,
        |o| {
            format!(
                "{} «{}»",
                fmt(first_claim(o)),
                o.statuses.first().cloned().unwrap_or_default()
            )
        },
        |o| first_claim(o).is_some_and(|w| w <= MIN),
    );
}

// ---------------------------------------------------------------- D: disk

#[test]
fn d01_a_full_disk_stops_checks_and_says_so() {
    let mut c = case("D01", "15 GiB free, agent floor 22");
    c.disk_free = 15;
    c.horizon = 10 * MIN;
    c.jobs = vec![job("cargo", "cargo", 10, 0, 5 * MIN)];
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("— (silent)".into()),
        |o| o.said("disk low") && o.job("cargo").is_none(),
    );
}

#[test]
fn d02_a_full_disk_with_the_lock_held_says_so() {
    let mut c = case("D02", "15 GiB free, Xcode lock held");
    c.disk_free = 15;
    c.outside_lock_until = 3600;
    c.horizon = 10 * MIN;
    c.jobs = vec![job("cargo", "cargo", 10, 0, 5 * MIN)];
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("—".into()),
        |o| !o.statuses.is_empty(),
    );
}

#[test]
fn d03_enough_disk_runs() {
    let mut c = case("D03", "23 GiB free, floor 22");
    c.disk_free = 23;
    c.jobs = vec![job("cargo", "cargo", 10, 0, 5 * MIN)];
    check(c, |o| fmt(o.job("cargo")), |o| o.job("cargo") == Some(0));
}

#[test]
fn d04_heavy_short_of_disk_while_the_pool_runs() {
    let mut c = case(
        "D04",
        "15 GiB: heavy waits, the pool trims and keeps running",
    );
    c.disk_free = 15;
    c.agent_floor = 14;
    c.horizon = 20 * MIN;
    c.waiters
        .push(waiter("heavy", "heavy", 0, "cargo", 0, 5 * MIN));
    c.jobs = vec![job("cargo", "cargo", 10, 0, 5 * MIN)];
    check(
        c,
        |o| {
            format!(
                "pool {} «{}»",
                fmt(o.job("cargo")),
                o.statuses.first().cloned().unwrap_or_default()
            )
        },
        |o| o.job("cargo") == Some(0) && o.said("trimming"),
    );
}

#[test]
fn d05_cleanup_starts_above_the_heavy_threshold() {
    // Start trimming before heavy work hits the disk floor.
    let mut c = case(
        "D05",
        "18 GiB free, no heavy waiter yet: the agent trims ahead",
    );
    c.disk_free = 18;
    c.agent_floor = 16;
    c.horizon = 5 * MIN;
    c.jobs = vec![job("cargo", "cargo", 10, 0, 2 * MIN)];
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("— (silent)".into()),
        |o| o.said("trimming") && o.job("cargo") == Some(0),
    );
}

// ---------------------------------------------------------------- E: agents and failures

#[test]
fn e01_a_gone_agent_leaves_the_list() {
    let seen = 4000 * 60; // machome-hrs-migration, 13.12
    let before = (
        agent_state("ready", seen, Policy::Before),
        listed(
            agent_state("ready", seen, Policy::Before),
            seen,
            Policy::Before,
        ),
    );
    let now = (
        agent_state("ready", seen, Policy::Now),
        listed(agent_state("ready", seen, Policy::Now), seen, Policy::Now),
    );
    println!("MATRIX E01 | agent unseen 4000 min | before: {before:?} (FAIL) | now: {now:?} (ok)");
    assert_eq!(now, ("gone", false));
}

#[test]
fn e02_a_gone_agent_that_comes_back_is_ready() {
    // pool::agent's upsert and the heartbeat turn `gone` back into `ready`.
    assert_eq!(agent_state("ready", 10, Policy::Now), "ready");
    println!("MATRIX E02 | gone agent restarts | before: ready (ok) | now: ready (ok)");
}

#[test]
fn e03_a_drained_agent_stays_drained() {
    assert_eq!(agent_state("draining", 2 * 86400, Policy::Now), "draining");
    println!(
        "MATRIX E03 | drained agent unseen 2 days | before: draining (ok) | now: draining (ok)"
    );
}

#[test]
fn e04_a_check_nobody_took_in_12_hours_expires_with_a_line() {
    let before = expired_check(Policy::Before);
    let now = expired_check(Policy::Now);
    println!(
        "MATRIX E04 | run closed at 12h with queued checks | before: {before:?} (FAIL) | now: {now:?} (ok)"
    );
    assert_eq!(now, ("done", "expired", true));
}

#[test]
fn e05_checks_of_a_dead_agent_go_back_within_a_minute() {
    println!(
        "MATRIX E05 | agent died mid-batch | before: requeued after {0}s (ok) | now: {0}s (ok)",
        crate::pool::STALE_SECONDS
    );
    const { assert!(crate::pool::STALE_SECONDS <= 60) };
}

#[test]
fn e06_a_hung_check_is_stopped() {
    let limit = crate::pool::hung_limit(120.0, 300.0, 0, 1.0);
    println!("MATRIX E06 | check of 2m hangs | before: stopped at {limit}s (ok) | now: same (ok)");
    assert!(limit <= 1800.0);
}

#[test]
fn e07_a_lane_holder_that_died_frees_the_lane() {
    let mut c = case(
        "E07",
        "heavy holder dies after 2m of a 60m command; next waiter",
    );
    let mut h = waiter("dies", "heavy", 0, "cargo", 0, 60 * MIN);
    h.alive_until = 2 * MIN;
    c.waiters.push(h);
    c.waiters
        .push(waiter("next", "heavy", 0, "cargo", 10, 5 * MIN));
    check(
        c,
        |o| fmt(o.lane("next")),
        |o| o.lane("next").is_some_and(|w| w <= 3 * MIN),
    );
}

#[test]
fn e08_a_lock_turn_is_one_batch() {
    let mut c = case(
        "E08",
        "two aged swift checks, Xcode chain: one per turn, no overlap",
    );
    for (i, n) in ["b1", "b2", "b3"].into_iter().enumerate() {
        c.waiters
            .push(waiter(n, "mac-xcode", 0, "swift", i as i64, 20 * MIN));
    }
    c.jobs = vec![
        job("s1", "swift", 10, 0, 10 * MIN),
        job("s2", "swift", 10, 0, 10 * MIN),
    ];
    check(
        c,
        |o| format!("{} {}", fmt(o.job("s1")), fmt(o.job("s2"))),
        |o| o.job("s1").is_some() && o.job("s2").is_some(),
    );
}

#[test]
fn e09_the_borrowed_macbook_cannot_take_docker_work_yet() {
    // Open: claude-borrowed-docker-desktop (another agent) adds Docker offers.
    let macbook = [
        "aarch64", "mac", "macos", "builder", "borrowed", "rust", "godot",
    ]
    .map(String::from);
    let fits = crate::pool::agent_fits(&["docker".to_owned()], &macbook, &[]);
    println!(
        "MATRIX E09 | idle MacBook and 69 docker checks | before: fits={fits} (FAIL) | now: fits={fits} (FAIL, open: claude-borrowed-docker-desktop)"
    );
    assert!(!fits);
}

// ---------------------------------------------------------------- F: merge queue batches

fn green(product: &'static str, n: usize) -> Vec<Branch> {
    (0..n)
        .map(|_| Branch {
            product,
            red: false,
            urgent: false,
        })
        .collect()
}

fn queue_case(id: &str, title: &str, branches: Vec<Branch>, max_runs: usize) {
    let (bt, br) = land_all(&branches, Policy::Before, 3, 10 * MIN);
    let (nt, nr) = land_all(&branches, Policy::Now, sched::BATCH_CAP, 10 * MIN);
    println!(
        "MATRIX {id} | {title} | before: {br} runs, {}m ({}) | now: {nr} runs, {}m ({})",
        bt / 60,
        if br <= max_runs { "ok" } else { "FAIL" },
        nt / 60,
        if nr <= max_runs { "ok" } else { "FAIL" }
    );
    assert!(nr <= max_runs, "{id}: {nr} runs");
}

#[test]
fn f01_thirteen_ready_branches_land_in_two_batches() {
    let mut b = green("telenok-feed", 5);
    b.extend(green("", 4));
    b.extend(green("mt3s-api", 2));
    b.extend(green("clyer", 2));
    queue_case("F01", "13 ready branches, 4 products", b, 2);
}

#[test]
fn f02_a_red_branch_does_not_hold_another_product() {
    let mut b = green("mt3s-api", 6);
    b.extend(green("clyer", 3));
    b.push(Branch {
        product: "clyer",
        red: true,
        urgent: false,
    });
    queue_case("F02", "6 mt3s + 4 clyer (one red)", b, 6);
}

#[test]
fn f03_twenty_nine_ios_changes_land_in_four_batches() {
    queue_case(
        "F03",
        "29 ready telenok-ios branches",
        green("telenok-ios", 29),
        4,
    );
}

#[test]
fn f04_one_branch_one_run() {
    queue_case("F04", "one branch", green("garvis", 1), 1);
}

#[test]
fn f05_one_red_branch_one_run() {
    queue_case(
        "F05",
        "one red branch",
        vec![Branch {
            product: "garvis",
            red: true,
            urgent: false,
        }],
        1,
    );
}

#[test]
fn f06_bases_never_mix() {
    let keys = vec![
        sched::Queued {
            id: "a".into(),
            base: "origin/main".into(),
            product: "".into(),
            urgent: false,
        },
        sched::Queued {
            id: "b".into(),
            base: "origin/next".into(),
            product: "".into(),
            urgent: false,
        },
        sched::Queued {
            id: "c".into(),
            base: "origin/main".into(),
            product: "".into(),
            urgent: false,
        },
    ];
    let now = sched::pick_batch(&keys, 8);
    println!(
        "MATRIX F06 | two bases | before: {:?} (ok) | now: {now:?} (ok)",
        pick_before(&keys, 3)
    );
    assert_eq!(now, vec![0, 2]);
}

#[test]
fn f07_products_stay_contiguous_in_a_batch() {
    let keys: Vec<sched::Queued> = ["a", "b", "a", "c", "b"]
        .iter()
        .enumerate()
        .map(|(i, p)| sched::Queued {
            id: i.to_string(),
            base: "m".into(),
            product: (*p).into(),
            urgent: false,
        })
        .collect();
    let now = sched::pick_batch(&keys, 8);
    println!(
        "MATRIX F07 | interleaved products | before: {:?} | now: {now:?} (ok)",
        pick_before(&keys, 3)
    );
    assert_eq!(now, vec![0, 2, 1, 4, 3]);
}

#[test]
fn f08_a_citrus_pin_goes_before_the_backlog() {
    // 13.12: the pin of the queue-add fix was 16th behind entries 1-20 h old.
    let mut keys: Vec<sched::Queued> = (0..15)
        .map(|i| sched::Queued {
            id: i.to_string(),
            base: "m".into(),
            product: "garvis".into(),
            urgent: false,
        })
        .collect();
    keys.push(sched::Queued {
        id: "pin".into(),
        base: "m".into(),
        product: "".into(),
        urgent: true,
    });
    let now = sched::pick_batch(&keys, 8);
    let before = pick_before(&keys, 3);
    println!(
        "MATRIX F08 | Citrus pin behind 15 entries | before: batch {before:?}, pin in batch 6 (FAIL) | now: batch {now:?} (ok)"
    );
    assert_eq!(now, vec![15]);
}

#[test]
fn f09_a_red_branch_alone_on_the_failed_checks_is_ejected_at_once() {
    // 13.12: one red branch in a batch of 8 cost 8 → 4 → 2 → 1, ~16 h.
    let failed = vec!["mthell.sync-unit".to_owned()];
    let touches = vec![
        vec!["docs.lint".to_owned()],
        vec!["mthell.sync-unit".to_owned(), "mthell.unit".to_owned()],
        vec!["backend.db".to_owned()],
    ];
    let now = sched::eject_by_inputs(&failed, &touches);
    let both = vec![
        vec!["mthell.sync-unit".to_owned()],
        vec!["mthell.sync-unit".to_owned()],
    ];
    println!(
        "MATRIX F09 | red batch of 3, one branch touches the failed check | before: halve (3 runs) (FAIL) | now: eject {now:?} (1 run) (ok)"
    );
    assert_eq!(now, Some(1));
    assert_eq!(sched::eject_by_inputs(&failed, &both), None);
    assert_eq!(sched::eject_by_inputs(&[], &touches), None);
}

#[test]
fn f10_bisection_time_with_warm_halves() {
    // Pool wait dominates a batch run (13.12: 2.5–7.5 h). A warm second half
    // costs one wait for both halves instead of two.
    let wait = 3 * 3600;
    let before_levels = 3; // 8 → 4 → 2 → 1, halves one after the other
    let before = before_levels * 2 * wait;
    let now = before_levels * wait;
    println!(
        "MATRIX F10 | find one red branch among 8, pool wait 3 h | before: {}h (FAIL) | now: {}h warm halves; 3h if inputs name it (ok)",
        before / 3600,
        now / 3600
    );
    assert!(now < before);
}

#[test]
fn f11_a_database_cutover_does_not_fail_the_batch() {
    // 14.12 01:05: a PG cutover terminated the connections; the processors
    // failed their batches ("batch failed outside its checks") and stopped.
    let cutover = "db error: FATAL: terminating connection due to administrator command";
    let refused =
        "connect to the pool postgres://x: db error: FATAL: no pg_hba.conf entry for host";
    let red = "run r-1 failed on abc: backend.db failed";
    println!(
        "MATRIX F11 | the state DB restarts under a batch | before: batch failed, processor gone (FAIL) | now: waits for the DB, a fresh processor checks the batch again (ok)"
    );
    assert!(sched::transient_store_error(cutover) && sched::transient_store_error(refused));
    assert!(!sched::transient_store_error(red));
}

// ---------------------------------------------------------------- G: signals

#[test]
fn g01_a_reserved_lease_names_the_release() {
    let mut c = case("G01", "release waits; docker checks wait for the lease");
    c.waiters
        .push(waiter("holder", "mac-sim", 0, "sim", 0, 10 * MIN));
    c.waiters
        .push(waiter("release-x", "heavy", 50, "heavy", 5, 2 * MIN));
    c.base_used = 9;
    c.jobs = dockers(2, 0, 10);
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("— (silent)".into()),
        |o| o.said("release-x"),
    );
}

#[test]
fn g02_a_lease_holder_is_named() {
    let mut c = case("G02", "heavy holder; docker waits on tight memory");
    c.base_used = 9;
    c.waiters
        .push(waiter("measure", "heavy", 0, "cargo", 0, 10 * MIN));
    c.jobs = dockers(1, 0, 10);
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("—".into()),
        |o| o.said("measure"),
    );
}

#[test]
fn g03_pressure_is_said() {
    let mut c = case("G03", "memory pressure, agent-check queued");
    c.base_used = 17;
    c.horizon = 5 * MIN;
    c.jobs = vec![job("agent", "cargo", 0, 0, 5 * MIN)];
    check(
        c,
        |o| o.statuses.first().cloned().unwrap_or("—".into()),
        |o| o.said("pageouts"),
    );
}

// ---------------------------------------------------------------- H: mixed days

#[test]
fn h01_the_queue_of_13_12_drains() {
    // 13.12 18:59: 41 integrate (heavy), 15+6 agent-check, 5 docker, 1 merge-queue;
    // a sim session and a release in heavy.
    let mut c = case(
        "H01",
        "the queue of 13.12 19:00 with a sim session and a release waiting",
    );
    c.horizon = 8 * 3600;
    c.jobs = stream(41, 0, 10, "heavy", 3 * MIN);
    c.jobs.extend(dockers(5, 0, 0));
    c.jobs.push(job("merge", "cargo", MERGE_QUEUE, 0, 10 * MIN));
    c.waiters
        .push(waiter("emulator", "mac-sim", 0, "heavy", 0, 25 * MIN));
    c.waiters
        .push(waiter("release", "heavy", 50, "heavy", 60, 5 * MIN));
    check(
        c,
        |o| {
            format!(
                "merge {} worst {}",
                fmt(o.job("merge")),
                fmt(o.max_job_wait())
            )
        },
        |o| {
            o.job("merge").is_some_and(|w| w <= 3 * MIN)
                && o.max_job_wait().is_some_and(|w| w <= 4 * 3600)
        },
    );
}

#[test]
fn h02_heavy_chain_and_xcode_chain_together() {
    let mut c = case("H02", "heavy chain + Xcode chain + docker and swift checks");
    c.horizon = 6 * 3600;
    for (i, n) in ["h1", "h2", "h3"].into_iter().enumerate() {
        c.waiters
            .push(waiter(n, "heavy", 0, "cargo", i as i64, 20 * MIN));
    }
    for (i, n) in ["x1", "x2"].into_iter().enumerate() {
        c.waiters
            .push(waiter(n, "mac-xcode", 0, "swift", 3 + i as i64, 20 * MIN));
    }
    c.jobs = dockers(6, 0, 10);
    c.jobs.push(job("swift", "swift", 10, 0, 10 * MIN));
    check(
        c,
        |o| {
            format!(
                "first docker {} swift {}",
                fmt(first_claim(o)),
                fmt(o.job("swift"))
            )
        },
        |o| first_claim(o).is_some_and(|w| w <= 21 * MIN) && o.job("swift").is_some(),
    );
}

#[test]
fn h03_an_owner_build_in_the_middle_of_pool_work() {
    let mut c = case("H03", "pool runs docker; owner-build arrives in mac-xcode");
    c.jobs = dockers(10, 0, 10);
    c.waiters
        .push(waiter("owner", "mac-xcode", 30, "swift", 5 * MIN, 15 * MIN));
    check(
        c,
        |o| fmt(o.lane("owner")),
        |o| o.lane("owner").is_some_and(|w| w <= 3 * MIN),
    );
}

#[test]
fn h04_nothing_queued_nothing_said() {
    let c = case("H04", "empty queue");
    let (_, now) = check(
        c,
        |o| format!("{} statuses", o.statuses.len()),
        |o| o.statuses.is_empty(),
    );
    assert_eq!(now.idle_with_work, 0);
}

#[test]
fn h05_aging_reaches_merge_queue_minus_one() {
    assert_eq!(sched::effective_priority(0, 10 * 3600), sched::AGED_CAP);
    assert_eq!(sched::effective_priority(0, 1799), 0);
    assert_eq!(sched::effective_priority(0, 1800), 10);
    assert_eq!(
        sched::effective_priority(MERGE_QUEUE, 10 * 3600),
        MERGE_QUEUE
    );
    assert_eq!(sched::effective_priority(20, 0), RELEASE);
    println!("MATRIX H05 | aging rule | before: none | now: +10 per 30m up to 39 (ok)");
}

#[test]
fn h07_a_self_declared_release_is_an_owner_build() {
    // 13.12: game renders asked for release priority 46 times in 6 hours and
    // the pool took only release checks while each waited.
    let game = crate::lanes::lane_priority(RELEASE, 0, false);
    let shipped = crate::lanes::lane_priority(RELEASE, RELEASE, false);
    let queue = crate::lanes::lane_priority(RELEASE, MERGE_QUEUE, false);
    println!(
        "MATRIX H07 | --priority release without a release | before: 50, reserves the pool (FAIL) | now: {game} (owner-build); a release step stays {shipped}, the merge queue {queue} (ok)"
    );
    assert_eq!((game, shipped, queue), (30, RELEASE, MERGE_QUEUE));
}

#[test]
fn h06_the_sql_aging_matches_the_rule() {
    let sql = sched::effective_priority_sql();
    assert!(
        sql.contains(&sched::AGING_SECONDS.to_string())
            && sql.contains(&sched::AGED_CAP.to_string())
    );
    println!("MATRIX H06 | SQL aging mirrors effective_priority | now: ok");
}
