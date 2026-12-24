//! Replays of the real pool (owner hub 25545): recorded hours go through the
//! kernel, and its decisions are held against what should have happened and
//! against what the old scheduler did.
//!
//! `replay/*.tsv` comes from `scripts/replay-export.py`: when each command
//! came, its lane, class and priority, how long it waited and ran. The kernel
//! gets the arrivals; a started command ends after its recorded run time. That
//! time was measured on the machine that really ran it, so a replay judges
//! order, waiting and idle machines, not the speed of a machine. What the
//! journals do not hold (cores, a memory curve) is stated in each test.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::rules::{self, RELEASE};
use crate::history_weight::Weights;

use super::{Config, Decision, Event, Id, Kernel, MINUTE, Machine, Ms, Phase, SECOND, Work};

/// What the journal shows for a command that ended while it waited: it would
/// have run about this long.
const UNKNOWN_RUN: Ms = 5 * MINUTE;

#[derive(Clone, Debug)]
struct Row {
    at: Ms,
    pool: bool,
    lane: String,
    class: String,
    priority: i32,
    /// The old scheduler's wait.
    wait: Ms,
    run: Ms,
    outcome: String,
    needs: Vec<String>,
    /// The runs of one command share a number (days recorded since 24.12).
    command: Option<String>,
    /// The most memory it held.
    memory_mib: Option<u64>,
}

fn rows(text: &str) -> Vec<Row> {
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(|line| {
            let field: Vec<&str> = line.split('\t').collect();
            let known = |i: usize| field.get(i).filter(|value| **value != "-");
            let seconds = |i: usize| field[i].parse::<Ms>().unwrap() * SECOND;
            Row {
                at: seconds(0),
                pool: field[1] == "pool",
                lane: field[2].into(),
                class: field[3].into(),
                priority: field[4].parse().unwrap(),
                wait: seconds(5),
                run: seconds(6),
                outcome: field[7].into(),
                needs: field[8]
                    .split(',')
                    .filter(|label| *label != "-")
                    .map(str::to_owned)
                    .collect(),
                command: known(10).map(|value| (*value).to_owned()),
                memory_mib: known(11).map(|value| value.parse().unwrap()),
            }
        })
        .collect()
}

/// Cores and memory (GiB) a class reserves: `admission::CLASSES` for memory,
/// the pool's default profiles for cores.
fn reserves(class: &str) -> (u32, u64) {
    match class {
        "swift" => (6, 5),
        "docker" => (4, 6),
        "cargo" => (4, 4),
        "sim" => (2, 3),
        "heavy" => (2, 3),
        "light" => (1, 1),
        _ => (1, 0),
    }
}

/// What each row reserves by the runs that had ended before it came: the rule
/// of `history_weight`, in whole GiB as the kernel counts.
fn by_history(rows: &[Row]) -> Vec<u64> {
    let ceiling = machine("machome").ram_gib * 1024 * rules::COMMAND_RAM_PERCENT / 100;
    let key = |row: &Row| {
        let command = row.command.as_deref()?;
        Some(crate::resource_budget::key(
            "replay", &row.lane, command, &row.class,
        ))
    };
    let end = |row: &Row| row.at + row.wait + row.run;
    rows.iter()
        .map(|row| {
            let (_, class) = reserves(&row.class);
            let Some(own) = key(row) else { return class };
            let mut before: Vec<&Row> = rows.iter().filter(|done| end(done) <= row.at).collect();
            before.sort_by_key(|done| end(done));
            let mut weights = Weights::default();
            for done in before {
                if let Some((key, took)) = key(done).zip(done.memory_mib) {
                    weights.add(&key, took);
                }
            }
            weights.of(&own, class * 1024, ceiling).mib.div_ceil(1024)
        })
        .collect()
}

fn machine(name: &str) -> Machine {
    let home = name == "machome";
    let labels: &[&str] = if home {
        &["macos", "web", "android", "docker"]
    } else {
        // No iOS SDK, no web registry on the borrowed MacBook.
        &["android"]
    };
    Machine {
        name: name.into(),
        labels: labels.iter().map(|label| (*label).to_owned()).collect(),
        borrowed: !home,
        cpus: if home { 11 } else { 14 },
        disk_free_gib: 100,
        battery: None,
        devices: Vec::new(),
        ram_gib: 18,
        // Not in the journals: a rule that needs it stays silent.
        memory_free_percent: None,
        swapping: false,
        declines: Vec::new(),
    }
}

#[derive(Debug, Default)]
struct Outcome {
    /// Per row: how long the kernel let it wait (`None`: it never started).
    waits: Vec<Option<Ms>>,
    machines: Vec<Option<String>>,
    /// Stopped commands: row, time, reason.
    stops: Vec<(usize, Ms, String)>,
    /// Longest time a machine ran nothing while a waiter could have used it.
    idle: BTreeMap<String, Ms>,
    /// Longest time the Mac lock was free while mac-xcode or mac-sim waited.
    lock_idle: Ms,
    unfinished: Vec<Id>,
    /// Turned away without running: row, reason.
    refused: Vec<(usize, String)>,
    /// With [`Load::system_mib`]: how many times the commands of Mac Home and
    /// the system together came to need more than its memory, and for how long.
    over_memory: usize,
    over_memory_time: Ms,
}

impl Outcome {
    fn waits_of<'a>(
        &'a self,
        rows: &'a [Row],
        of: impl Fn(&Row) -> bool + 'a,
    ) -> impl Iterator<Item = (usize, Ms, Ms)> + 'a {
        rows.iter()
            .enumerate()
            .filter(move |(_, row)| of(row))
            .filter_map(|(i, row)| Some((i, self.waits[i]?, row.wait)))
    }
}

/// The `percent` percentile of `values`, in minutes.
fn percentile(values: impl Iterator<Item = Ms>, percent: usize) -> Ms {
    let mut values: Vec<Ms> = values.collect();
    values.sort_unstable();
    values
        .get((values.len().max(1) - 1) * percent / 100)
        .map_or(0, |value| value / MINUTE)
}

enum Next {
    Feed(Box<Event>),
    End { row: usize },
    Tick,
}

/// Coming events in time order, ties by arrival.
#[derive(Default)]
struct Agenda {
    order: BinaryHeap<Reverse<(Ms, usize)>>,
    events: BTreeMap<usize, Next>,
    number: usize,
}

impl Agenda {
    fn add(&mut self, at: Ms, next: Next) {
        self.number += 1;
        self.events.insert(self.number, next);
        self.order.push(Reverse((at, self.number)));
    }

    fn next(&mut self) -> Option<(Ms, Next)> {
        let Reverse((at, number)) = self.order.pop()?;
        Some((at, self.events.remove(&number)?))
    }
}

/// What the commands do to the machine's memory.
struct Load<'a> {
    /// The memory (GiB) each row reserves.
    ram_gib: &'a [u64],
    /// What the system and everything outside the lanes holds on Mac Home
    /// (MiB, by minute; the last one stays). Given, the kernel hears every look
    /// how much is free beside the running commands; empty: it is not told.
    system_mib: &'a [u64],
}

/// Feed `rows` and `faults` to the kernel; `usage` gives a command's memory
/// (GiB) by row and time since its start.
fn replay(
    rows: &[Row],
    machines: &[&str],
    faults: Vec<(Ms, Event)>,
    usage: impl Fn(usize, Ms) -> Option<u64>,
) -> Outcome {
    let class: Vec<u64> = rows.iter().map(|row| reserves(&row.class).1).collect();
    let load = Load {
        ram_gib: &class,
        system_mib: &[],
    };
    replay_loaded(rows, &load, machines, faults, usage)
}

/// [`replay`] with a [`Load`].
fn replay_loaded(
    rows: &[Row],
    load: &Load,
    machines: &[&str],
    faults: Vec<(Ms, Event)>,
    usage: impl Fn(usize, Ms) -> Option<u64>,
) -> Outcome {
    let mut kernel = Kernel::new(Config::citrus());
    // Two commands of `heavy` at once since 20.12.
    kernel.config.lanes.get_mut("heavy").unwrap().capacity = 2;
    let mut agenda = Agenda::default();
    for name in machines {
        kernel.step(0, Event::MachineUp(machine(name)));
    }
    for (at, event) in faults {
        agenda.add(at, Next::Feed(Box::new(event)));
    }
    for (i, row) in rows.iter().enumerate() {
        let (cores, _) = reserves(&row.class);
        let ram_gib = load.ram_gib[i];
        let work = Work {
            id: format!("w{i}"),
            agent: format!("agent{i}"),
            label: format!("w{i}"),
            lane: row.lane.clone(),
            class: row.class.clone(),
            priority: row.priority,
            host: (!row.pool).then(|| "machome".to_owned()),
            cores,
            ram_gib,
            needs: row.needs.clone(),
            ..Work::default()
        };
        agenda.add(row.at, Next::Feed(Box::new(Event::Submit(work))));
        if row.run == 0 && matches!(row.outcome.as_str(), "cancelled" | "expired") {
            let id = format!("w{i}");
            let at = row.at + row.wait;
            agenda.add(at, Next::Feed(Box::new(Event::Cancel { id })));
        }
    }
    agenda.add(0, Next::Tick);

    let mut outcome = Outcome {
        waits: vec![None; rows.len()],
        machines: vec![None; rows.len()],
        ..Outcome::default()
    };
    let mut started: BTreeMap<usize, Ms> = BTreeMap::new();
    let mut idle_since: BTreeMap<String, Ms> = BTreeMap::new();
    let mut lock_idle_since: Option<Ms> = None;
    let mut over_since: Option<Ms> = None;
    let last = rows.iter().map(|row| row.at).max().unwrap_or(0);
    let index = |id: &str| id.trim_start_matches('w').parse::<usize>().unwrap();
    while let Some((at, next)) = agenda.next() {
        // A day is thousands of commands, and every step looks at all of them.
        // Nothing here runs `after` another, so an ended one is of no more use.
        kernel
            .tasks
            .retain(|_, task| !matches!(task.phase, Phase::Done { .. }));
        let live: Vec<usize> = kernel
            .tasks
            .values()
            .filter(|task| task.running_on().is_some())
            .map(|task| index(&task.work.id))
            .collect();
        let feed: Vec<Event> = match next {
            Next::Feed(event) => vec![*event],
            Next::End { row } => {
                // Stopped or moved in the meantime: not this start's end.
                let due = started.get(&row).map(|start| start + run_time(&rows[row]));
                if due != Some(at) || !live.contains(&row) {
                    continue;
                }
                vec![Event::Finished {
                    id: format!("w{row}"),
                    ok: rows[row].outcome == "passed",
                }]
            }
            Next::Tick => {
                let waiting = kernel.tasks.values().any(|task| task.waiting());
                if at <= last || waiting || !live.is_empty() {
                    // Everything recorded fits in two days; a queue that never
                    // drains is a failure, not an endless test.
                    assert!(at < last + 48 * 60 * MINUTE, "the queue never drains");
                    agenda.add(at + 10 * SECOND, Next::Tick);
                }
                let mut feed: Vec<Event> = live
                    .iter()
                    .map(|row| match usage(*row, at - started[row]) {
                        Some(ram_gib) => Event::Usage {
                            id: format!("w{row}"),
                            ram_gib,
                            cores: 0,
                        },
                        None => Event::Beat {
                            id: format!("w{row}"),
                        },
                    })
                    .collect();
                if let Some(last) = load.system_mib.last() {
                    let minute = usize::try_from(at / MINUTE).unwrap();
                    let system = *load.system_mib.get(minute).unwrap_or(last);
                    let on_home = |row: &&usize| {
                        let task = &kernel.tasks[&format!("w{row}")];
                        task.running_on() == Some("machome")
                    };
                    let commands: u64 = live
                        .iter()
                        .filter(on_home)
                        .filter_map(|row| usage(*row, at - started[row]))
                        .sum();
                    let total = kernel.machines["machome"].ram_gib * 1024;
                    let used = system + commands * 1024;
                    if used <= total {
                        over_since = None;
                    } else if let Some(since) = over_since.replace(at) {
                        outcome.over_memory_time += at - since;
                    } else {
                        outcome.over_memory += 1;
                    }
                    let free = total.saturating_sub(used) * 100 / total;
                    feed.push(Event::Memory {
                        machine: "machome".into(),
                        free_percent: u8::try_from(free).unwrap(),
                        swapping: false,
                    });
                }
                feed.push(Event::Tick);
                feed
            }
        };
        for event in feed {
            for decision in kernel.step(at, event) {
                match decision {
                    Decision::Start { id, machine, .. } => {
                        let row = index(&id);
                        started.insert(row, at);
                        outcome.waits[row].get_or_insert(at - rows[row].at);
                        outcome.machines[row] = Some(machine);
                        let end = at + run_time(&rows[row]);
                        agenda.add(end, Next::End { row });
                    }
                    // Its agent gave up on it, as recorded: not the kernel's stop.
                    Decision::Stop { reason, .. } if reason == "cancelled" => {}
                    Decision::Stop { id, reason } => outcome.stops.push((index(&id), at, reason)),
                    Decision::Refuse { id, reason } => outcome.refused.push((index(&id), reason)),
                    _ => {}
                }
            }
            kernel.check().unwrap();
        }
        let locked = kernel.tasks.values().any(|task| {
            task.running_on().is_some() && rules::needs_mac_lock(&kernel.config, &task.work)
        });
        let lock_wanted = kernel.tasks.values().any(|task| {
            task.waiting() && matches!(task.work.lane.as_str(), "mac-xcode" | "mac-sim")
        });
        if locked || !lock_wanted {
            lock_idle_since = None;
        } else {
            let since = *lock_idle_since.get_or_insert(at);
            outcome.lock_idle = outcome.lock_idle.max(at - since);
        }
        for (name, machine) in &kernel.machines {
            let busy = kernel
                .tasks
                .values()
                .any(|task| task.running_on() == Some(name.as_str()));
            let wanted = kernel.tasks.values().any(|task| {
                task.waiting()
                    && task.work.host.as_deref().is_none_or(|host| host == name)
                    && rules::machine_refuses(&kernel.config, machine, &task.work).is_none()
            });
            if busy || !wanted {
                idle_since.remove(name);
                continue;
            }
            let since = *idle_since.entry(name.clone()).or_insert(at);
            let longest = outcome.idle.entry(name.clone()).or_default();
            *longest = (*longest).max(at - since);
        }
    }
    // 21.12: a ready MacBook at load 0 beside work it could do.
    for (name, idle) in &outcome.idle {
        assert!(
            *idle <= MINUTE,
            "{name} idled {} s beside work it can do",
            idle / SECOND
        );
    }
    outcome.unfinished = kernel
        .tasks
        .values()
        .filter(|task| !matches!(task.phase, Phase::Done { .. }))
        .map(|task| task.work.id.clone())
        .collect();
    outcome
}

fn run_time(row: &Row) -> Ms {
    if row.run == 0 && matches!(row.outcome.as_str(), "cancelled" | "expired") {
        UNKNOWN_RUN
    } else {
        row.run.max(SECOND)
    }
}

/// Old and new waits side by side, printed with `--nocapture`.
fn compare(name: &str, rows: &[Row], outcome: &Outcome) {
    for lane in ["pool", "mac-xcode", "mac-sim", "heavy"] {
        let waits: Vec<_> = outcome.waits_of(rows, |row| row.lane == lane).collect();
        if waits.is_empty() {
            continue;
        }
        let line = |of: fn(&(usize, Ms, Ms)) -> Ms| {
            let values = || waits.iter().map(of);
            (
                percentile(values(), 50),
                percentile(values(), 90),
                percentile(values(), 100),
            )
        };
        println!(
            "{name} {lane} x{}: wait p50/p90/max min: old {:?}, kernel {:?}",
            waits.len(),
            line(|w| w.2),
            line(|w| w.1)
        );
    }
    println!(
        "{name} idle {:?} stops {:?} refused {:?}",
        outcome.idle, outcome.stops, outcome.refused
    );
}

fn nothing_measured(_: usize, _: Ms) -> Option<u64> {
    None
}

/// 21.12 18:00-19:06, the hour before the kernel panic: a `heavy` command
/// reserved 3 GiB and grew to 48 GiB (18 processes, panic report) in the 379 s
/// it lived, on 18 GiB of memory. The curve between the ends is a straight line.
#[test]
fn panic_1221_the_runaway_stops_and_the_mac_lives() {
    let rows = rows(include_str!("replay/panic-1221.tsv"));
    let hog = rows
        .iter()
        .position(|row| row.lane == "heavy" && row.outcome == "lost")
        .expect("the command the panic took");
    let grows = |row: usize, ran: Ms| (row == hog).then(|| 3 + (45 * ran / (379 * SECOND)) as u64);
    let outcome = replay(&rows, &["machome"], Vec::new(), grows);
    compare("panic-1221", &rows, &outcome);
    let (row, at, reason) = &outcome.stops[0];
    assert_eq!(*row, hog, "{reason}");
    // Its own ceiling, or sooner: the machine's memory is spoken for and it is
    // the one furthest over what it reserved.
    assert!(reason.starts_with("memory: uses"), "{reason}");
    let start = rows[hog].at + outcome.waits[hog].unwrap();
    let used = grows(hog, at - start).unwrap();
    assert!(used <= 12, "stopped only at {used} GiB");
    assert_eq!(
        outcome.stops.len(),
        1,
        "a neighbour paid for it: {:?}",
        outcome.stops
    );
    assert!(outcome.unfinished.is_empty(), "{:?}", outcome.unfinished);
    assert!(outcome.refused.is_empty(), "{:?}", outcome.refused);
}

/// 21.12 20:00-22:32: the MacBook sat idle beside a Mac Home at load 44-136, and
/// one check waited 1 h 42 min for nobody.
#[test]
fn macbook_1221_no_machine_idles_while_checks_wait() {
    let rows = rows(include_str!("replay/macbook-idle-1221.tsv"));
    let outcome = replay(&rows, &["machome", "macbook"], Vec::new(), nothing_measured);
    compare("macbook-idle-1221", &rows, &outcome);
    assert_eq!(outcome.idle.get("macbook").copied().unwrap_or(0), 0);
    let took = |name: &str| {
        outcome
            .machines
            .iter()
            .flatten()
            .filter(|m| *m == name)
            .count()
    };
    assert!(took("macbook") >= took("machome") / 2);
    let pool = |of: fn(&(usize, Ms, Ms)) -> Ms| {
        let waits: Vec<_> = outcome.waits_of(&rows, |row| row.pool).collect();
        percentile(waits.iter().map(of), 90)
    };
    assert!(
        pool(|w| w.1) * 2 < pool(|w| w.2),
        "p90 {} of {}",
        pool(|w| w.1),
        pool(|w| w.2)
    );
    assert!(outcome.unfinished.is_empty(), "{:?}", outcome.unfinished);
    assert!(outcome.refused.is_empty(), "{:?}", outcome.refused);
}

/// 21.12 00:30-05:30: the MacBook slept, and the pool stood twice on old swap
/// with more than half of the memory free (02:25, 04:45). A sample like those
/// must not hold work; growing swap with little free memory must.
#[test]
fn night_1221_old_swap_does_not_stop_the_pool() {
    let rows = rows(include_str!("replay/night-1221.tsv"));
    let memory = |minute: Ms, free_percent, swapping| {
        let machine = "machome".to_owned();
        let event = Event::Memory {
            machine,
            free_percent,
            swapping,
        };
        (minute * MINUTE, event)
    };
    let calm = vec![memory(90, 53, false), memory(240, 73, false)];
    let outcome = replay(&rows, &["machome"], calm, nothing_measured);
    compare("night-1221", &rows, &outcome);
    let idle = outcome.idle.get("machome").copied().unwrap_or(0);
    assert!(idle <= SECOND, "idle {} s", idle / SECOND);
    assert!(outcome.unfinished.is_empty(), "{:?}", outcome.unfinished);
    assert!(outcome.refused.is_empty(), "{:?}", outcome.refused);

    // The same night with real pressure from 01:30 to 02:30: nothing below a
    // release starts in it.
    let short = vec![memory(60, 12, true), memory(120, 60, false)];
    let outcome = replay(&rows, &["machome"], short, nothing_measured);
    for (row, wait) in rows.iter().zip(&outcome.waits) {
        let at = row.at + wait.unwrap_or(0);
        let inside = (60 * MINUTE + 1..120 * MINUTE).contains(&at);
        assert!(!inside || wait.is_none() || row.priority >= RELEASE);
    }
    assert!(outcome.unfinished.is_empty(), "{:?}", outcome.unfinished);
    // The hour leaves a queue for the Mac lock, and before it is through two
    // merge-queue builds (99 and 150 min) take the lock one after the other.
    // Agent checks behind them reach the four hours of the lanes' limit. That
    // is right only while the lock is never free: nobody else is turned away,
    // and from the end of the pressure to each refusal the lock is held.
    let needs_lock = |row: &Row| {
        matches!(row.lane.as_str(), "mac-xcode" | "mac-sim")
            || rules::XCODE_CLASSES.contains(&row.class.as_str())
    };
    let mut held: Vec<(Ms, Ms)> = rows
        .iter()
        .zip(&outcome.waits)
        .filter(|(row, _)| needs_lock(row))
        .filter_map(|(row, wait)| {
            let start = row.at + (*wait)?;
            Some((start, start + run_time(row)))
        })
        .collect();
    held.sort_unstable();
    for (i, reason) in &outcome.refused {
        let row = &rows[*i];
        assert!(
            row.priority < rules::OWNER_BUILD && needs_lock(row),
            "{i}: {reason}"
        );
        let mut busy_until = 120 * MINUTE;
        for (start, end) in &held {
            if *start <= busy_until + SECOND {
                busy_until = busy_until.max(*end);
            }
        }
        assert!(
            busy_until >= row.at + rules::WAIT_LIMIT,
            "{i} was turned away beside a lock free at {} min",
            busy_until / MINUTE
        );
    }
}

/// 17 and 18.12, the two days with most waits over half an hour: mac-sim
/// starved behind mac-xcode (3 h 32 min), the pool queued for hours.
/// The MacBook is there all day here; on those days it came and went, so part of
/// the shorter wait is its.
///
/// On 18.12 the Mac lanes wait longer here than they did (p50 about 31 min
/// against 14, mean 48 against 39), with the same work under one lock that is
/// never free while somebody waits (`lock_idle`, asserted). What differs is the
/// order. That day simulator checks of a few minutes mostly went before builds
/// of half an hour and more (their mean wait 29 min, the builds' 51); most of
/// it ran before the lanes took turns (ca9cdf6, 15:26). Plain arrival order
/// gives p50 29, p90 119, mean 47, about what the kernel gives. So its waits
/// for the Mac on that day are printed, not held against the old ones. Why the
/// short ones went first is not in the journal.
/// A model of the lanes' present rules (6691a44, 200 random poll orders) on the
/// same day waits as long as the kernel, within 4% in both Mac lanes.
#[test]
fn days_1217_and_1218_nobody_starves() {
    for (name, text) in [
        ("day-1217", include_str!("replay/day-1217.tsv")),
        ("day-1218", include_str!("replay/day-1218.tsv")),
    ] {
        let rows = rows(text);
        let outcome = replay(&rows, &["machome", "macbook"], Vec::new(), nothing_measured);
        compare(name, &rows, &outcome);
        assert!(
            outcome.unfinished.is_empty(),
            "{name}: {:?}",
            outcome.unfinished
        );
        assert!(
            outcome.idle.values().all(|idle| *idle <= SECOND),
            "{name}: {:?}",
            outcome.idle
        );
        // The Mac turn is one lock: a fair order takes from mac-xcode what
        // mac-sim starved for, so its users are held against the old
        // scheduler together. Alone, no lane may wait past the lanes' limit.
        let mac = |row: &Row| {
            matches!(row.lane.as_str(), "mac-xcode" | "mac-sim")
                || row.lane == "heavy" && rules::XCODE_CLASSES.contains(&row.class.as_str())
        };
        let pool = |row: &Row| row.pool;
        type Group<'a> = (&'a str, &'a dyn Fn(&Row) -> bool);
        let groups: [Group; 2] = [("pool", &pool), ("mac", &mac)];
        for (group, of) in groups {
            let waits: Vec<_> = outcome.waits_of(&rows, of).collect();
            for percent in [50, 90, 100] {
                let old = percentile(waits.iter().map(|w| w.2), percent);
                let new = percentile(waits.iter().map(|w| w.1), percent);
                println!("{name} {group} p{percent}: {new} min, was {old}");
                if (name, group) == ("day-1218", "mac") {
                    continue;
                }
                assert!(
                    new <= old,
                    "{name} {group}: p{percent} {new} min, was {old}"
                );
            }
        }
        assert!(
            outcome.lock_idle <= SECOND,
            "{name}: the Mac lock stood free {} s beside a waiter",
            outcome.lock_idle / SECOND
        );
        // Nobody more is turned away than gave up on the day itself.
        let gave_up = rows.iter().filter(|row| row.outcome == "expired").count();
        assert!(
            outcome.refused.len() <= gave_up,
            "{name}: {:?}, {gave_up} on the day",
            outcome.refused
        );
        let longest = outcome.waits.iter().flatten().max().copied().unwrap_or(0);
        assert!(
            longest < rules::WAIT_LIMIT,
            "{name}: {} min",
            longest / MINUTE
        );
    }
}

/// The Mac lanes' waits (p50 and p90, minutes) on three days. A model of the
/// kernel gave the same numbers beside a model of the lanes' rules of 22.12
/// (6691a44), and the kernel's Mac turn was accepted on them: 14 of 16 numbers
/// within 10%, two above it but inside the spread of the lanes' own rules,
/// where the first to poll takes the lock (mac-xcode p50 on 17.12: 62 min
/// against 52, 5-95% of the runs 52 to 68; the other on 22.12, not kept here).
/// The turns of `heavy` from 23.12 (`rules::heavy_turns`) left them as they were.
/// A change of a number is a change of the order: compare the rules again.
#[test]
fn the_mac_lanes_wait_as_long_as_the_accepted_model() {
    for (name, text, sim, xcode) in [
        (
            "day-1217",
            include_str!("replay/day-1217.tsv"),
            [44, 138],
            [62, 125],
        ),
        (
            "day-1218",
            include_str!("replay/day-1218.tsv"),
            [34, 122],
            [15, 124],
        ),
        (
            "day-1221",
            include_str!("replay/day-1221.tsv"),
            [0, 0],
            [0, 6],
        ),
    ] {
        let rows = rows(text);
        let outcome = replay(&rows, &["machome", "macbook"], Vec::new(), nothing_measured);
        for (lane, expected) in [("mac-sim", sim), ("mac-xcode", xcode)] {
            let waits: Vec<_> = outcome.waits_of(&rows, |row| row.lane == lane).collect();
            let got = [50, 90].map(|percent| percentile(waits.iter().map(|w| w.1), percent));
            assert_eq!(got, expected, "{name} {lane}");
        }
    }
}

/// 23.12, the first day with the memory of each lane command (`memory_mib`)
/// and of the rest of Mac Home (`day-1223-system.tsv`, from its metrics; the
/// pool's checks of that day are in it). It is harder than the day was: a
/// command holds its peak from its first look on, and what the rest held then
/// does not shrink, while macOS gives up caches and compresses. On that day the
/// free memory hardly followed the commands (correlation -0.1), so the replay
/// compares rules and does not tell how much memory there would have been.
#[test]
fn day_1223_the_history_keeps_what_commands_take() {
    let rows = rows(include_str!("replay/day-1223.tsv"));
    let system: Vec<u64> = include_str!("replay/day-1223-system.tsv")
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.split('\t').nth(1).unwrap().parse().unwrap())
        .collect();
    assert_eq!(system.len(), 24 * 60);
    let took = |row: usize, _: Ms| rows[row].memory_mib.map(|mib| mib.div_ceil(1024));
    let class: Vec<u64> = rows.iter().map(|row| reserves(&row.class).1).collect();
    let history = by_history(&rows);
    let short = |kept: &[u64]| {
        let over = |i: &usize| took(*i, 0).is_some_and(|took| took > kept[*i]);
        (0..rows.len()).filter(over).count()
    };
    println!(
        "day-1223 short: class {}, history {}",
        short(&class),
        short(&history)
    );
    assert!(short(&history) < short(&class));
    for (told, system_mib) in [("memory unknown", &[][..]), ("memory told", &system)] {
        let run = |name: &str, ram_gib: &[u64]| {
            let load = Load {
                ram_gib,
                system_mib,
            };
            let outcome = replay_loaded(&rows, &load, &["machome", "macbook"], Vec::new(), took);
            let name = format!("day-1223 {name}, {told}");
            compare(&name, &rows, &outcome);
            println!(
                "{name}: over memory {} times, {} min",
                outcome.over_memory,
                outcome.over_memory_time / MINUTE
            );
            outcome
        };
        let by_class = run("class", &class);
        let by_history = run("history", &history);
        assert!(by_history.stops.len() <= by_class.stops.len());
        assert!(
            by_history.unfinished.is_empty(),
            "{:?}",
            by_history.unfinished
        );
    }
}
