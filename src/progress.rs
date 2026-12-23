//! Whether a long command still works: the CPU time its processes use.
//!
//! A lane's time limit frees the lane from a command that hangs. It must not
//! throw away work that is nearly done: 21.12 it stopped a release build at
//! minute 60 twice, 22.12 the final iOS build after two and a half hours with
//! 3136 of 3435 actions finished. Past its limit a command that still uses the
//! CPU goes on, up to [`HARD_FACTOR`] times the limit; an idle one is stopped.

use std::collections::{BTreeMap, VecDeque};

/// A command that works goes on to this many times its lane's limit.
pub const HARD_FACTOR: f64 = 3.0;
/// The time the CPU use is judged over, seconds (shorter for short limits).
const WINDOW: f64 = 600.0;
/// Average use of one core over the window that counts as work. An idle Bazel
/// server or a polling shell loop stays well under it.
const BUSY_CORES: f64 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Within the limit.
    Within,
    /// Past the limit and still working.
    Extended,
    /// Past the limit and idle.
    Idle,
    /// Past the hard limit.
    TooLong,
}

/// CPU seconds of one process.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Cpu {
    pub own: f64,
    /// Of its children that ended, and of theirs.
    pub reaped: f64,
}

pub struct Progress {
    window: f64,
    last: BTreeMap<i64, Cpu>,
    /// CPU seconds used since the first sample, by time.
    used: VecDeque<(f64, f64)>,
    total: f64,
    looked: f64,
}

impl Progress {
    pub fn new(limit: f64) -> Progress {
        Progress {
            window: WINDOW.min(limit / 2.0).max(0.5),
            last: BTreeMap::new(),
            used: VecDeque::new(),
            total: 0.0,
            looked: f64::MIN,
        }
    }

    /// Whether to sample now: only from one window before the limit.
    pub fn due(&mut self, elapsed: f64, limit: f64) -> bool {
        let due = elapsed + self.window >= limit && elapsed - self.looked >= self.window / 20.0;
        if due {
            self.looked = elapsed;
        }
        due
    }

    /// `cpu`: CPU seconds used so far by each process of the command.
    pub fn add(&mut self, elapsed: f64, cpu: BTreeMap<i64, Cpu>) {
        if !self.used.is_empty() {
            // What the children that ended brought to a process seen before.
            let mut reaped = 0.0;
            for (pid, now) in &cpu {
                // A process new since the last sample counts in full, a reused
                // pid from zero.
                let before = self.last.get(pid).copied();
                let own = before.map_or(0.0, |before| before.own);
                self.total += if now.own >= own {
                    now.own - own
                } else {
                    now.own
                };
                if let Some(before) = before {
                    reaped += (now.reaped - before.reaped).max(0.0);
                }
            }
            // A child that ended takes its whole time to its parent: the part
            // seen while it ran is counted already. The rest is work between
            // two samples (23.12: a loop of short commands looked idle).
            let seen: f64 = self
                .last
                .iter()
                .filter(|(pid, _)| !cpu.contains_key(pid))
                .map(|(_, ended)| ended.own + ended.reaped)
                .sum();
            self.total += (reaped - seen).max(0.0);
        }
        self.last = cpu;
        self.used.push_back((elapsed, self.total));
        // Keep one sample at or before the window's start.
        while self.used.len() > 2 && self.used[1].0 <= elapsed - self.window {
            self.used.pop_front();
        }
    }

    /// Without two samples (no process table) the command is taken to work:
    /// the hard limit still ends it.
    fn working(&self) -> bool {
        let (Some(first), Some(last)) = (self.used.front(), self.used.back()) else {
            return true;
        };
        let span = last.0 - first.0;
        span <= 0.0 || (last.1 - first.1) / span >= BUSY_CORES
    }

    pub fn verdict(&self, elapsed: f64, limit: f64) -> Verdict {
        if limit <= 0.0 || elapsed <= limit {
            Verdict::Within
        } else if elapsed > limit * HARD_FACTOR {
            Verdict::TooLong
        } else if self.working() {
            Verdict::Extended
        } else {
            Verdict::Idle
        }
    }
}

/// The CPU time of a process, finer than `ps` tells it (whole seconds on
/// Linux) and with its ended children. None for a process that is gone.
#[cfg(target_os = "macos")]
pub fn process_cpu(pid: i64) -> Option<Cpu> {
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
    }
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    let mut base = [0_u32; 2];
    // SAFETY: the buffers have the types the calls write; zero is valid for them.
    let info = unsafe {
        let pid = i32::try_from(pid).ok()?;
        if libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) != 0
            || mach_timebase_info(&raw mut base) != 0
            || base[1] == 0
        {
            return None;
        }
        info.assume_init()
    };
    // The kernel counts in its own ticks, not in nanoseconds.
    let tick = f64::from(base[0]) / f64::from(base[1]) / 1e9;
    Some(Cpu {
        own: (info.ri_user_time + info.ri_system_time) as f64 * tick,
        reaped: (info.ri_child_user_time + info.ri_child_system_time) as f64 * tick,
    })
}

#[cfg(not(target_os = "macos"))]
pub fn process_cpu(pid: i64) -> Option<Cpu> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // SAFETY: a plain query of a system constant.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    (ticks > 0).then(|| stat_cpu(&stat, ticks as f64)).flatten()
}

/// utime, stime, cutime and cstime of `/proc/<pid>/stat`. The name before them
/// may hold spaces and brackets.
#[cfg(any(test, not(target_os = "macos")))]
fn stat_cpu(stat: &str, ticks: f64) -> Option<Cpu> {
    let (_, rest) = stat.rsplit_once(')')?;
    let mut fields = rest.split_whitespace().skip(11);
    let mut next = || Some(fields.next()?.parse::<f64>().ok()? / ticks);
    Some(Cpu {
        own: next()? + next()?,
        reaped: next()? + next()?,
    })
}

/// The TIME column of `ps`: `[[dd-]hh:]mm:ss[.cc]`.
pub fn cpu_seconds(text: &str) -> Option<f64> {
    let (days, rest) = match text.split_once('-') {
        Some((days, rest)) => (days.parse::<f64>().ok()?, rest),
        None => (0.0, text),
    };
    let mut seconds = 0.0;
    for part in rest.split(':') {
        seconds = seconds * 60.0 + part.parse::<f64>().ok()?;
    }
    Some(days * 86400.0 + seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own(own: f64) -> Cpu {
        Cpu { own, reaped: 0.0 }
    }

    fn run(limit: f64, cores: impl Fn(f64) -> f64) -> (f64, Verdict) {
        let mut progress = Progress::new(limit);
        let (mut at, mut used) = (0.0, 0.0);
        loop {
            at += 10.0;
            used += cores(at) * 10.0;
            if progress.due(at, limit) {
                progress.add(at, BTreeMap::from([(7, own(used))]));
            }
            match progress.verdict(at, limit) {
                Verdict::Within | Verdict::Extended => {}
                end => return (at, end),
            }
        }
    }

    #[test]
    fn a_working_command_outlives_its_limit_and_an_idle_one_does_not() {
        // Hung from the start, and hung one hour into a two-hour limit.
        assert_eq!(run(3600.0, |_| 0.0), (3610.0, Verdict::Idle));
        assert_eq!(
            run(7200.0, |at| if at < 3600.0 { 8.0 } else { 0.01 }),
            (7210.0, Verdict::Idle)
        );
        // It works past the limit and hangs later: stopped a window after.
        let (at, end) = run(3600.0, |at| if at < 5000.0 { 4.0 } else { 0.0 });
        assert_eq!(end, Verdict::Idle);
        assert!((5000.0..5700.0).contains(&at), "{at}");
        // Work without an end meets the hard limit.
        assert_eq!(run(3600.0, |_| 2.0), (10810.0, Verdict::TooLong));
        // No samples at all: not killed at the limit.
        assert_eq!(
            Progress::new(3600.0).verdict(3700.0, 3600.0),
            Verdict::Extended
        );
        assert_eq!(Progress::new(0.0).verdict(1e9, 0.0), Verdict::Within);
    }

    #[test]
    fn short_lived_compilers_count_as_work() {
        let mut progress = Progress::new(1200.0);
        for step in 0..=20 {
            // Every sample sees another compiler process.
            progress.add(
                600.0 + f64::from(step) * 30.0,
                BTreeMap::from([(i64::from(step), own(5.0))]),
            );
        }
        assert_eq!(progress.verdict(1201.0, 1200.0), Verdict::Extended);
    }

    #[test]
    fn commands_that_end_between_two_looks_count_as_work() {
        // A sleeping parent whose children no sample meets.
        let reaped = |step: f64, each: f64| {
            let parent = Cpu {
                own: 0.1,
                reaped: step * each,
            };
            BTreeMap::from([(1, parent)])
        };
        let mut busy = Progress::new(1200.0);
        let mut idle = Progress::new(1200.0);
        for step in 0..=20 {
            let step = f64::from(step);
            busy.add(600.0 + step * 30.0, reaped(step, 3.0));
            idle.add(600.0 + step * 30.0, reaped(step, 0.1));
        }
        assert_eq!(busy.verdict(1201.0, 1200.0), Verdict::Extended);
        assert_eq!(idle.verdict(1201.0, 1200.0), Verdict::Idle);
    }

    #[test]
    fn a_child_that_ends_is_not_counted_twice() {
        let mut progress = Progress::new(1200.0);
        let parent = |reaped: f64| Cpu { own: 1.0, reaped };
        progress.add(600.0, BTreeMap::from([(1, parent(0.0)), (2, own(500.0))]));
        // The child used one second more and ended: its parent took over 501.
        progress.add(630.0, BTreeMap::from([(1, parent(501.0))]));
        assert!((progress.total - 1.0).abs() < 1e-6, "{}", progress.total);
        // A server seen for the first time brings no history of its children.
        progress.add(
            660.0,
            BTreeMap::from([(1, parent(501.0)), (3, parent(9000.0))]),
        );
        assert!((progress.total - 2.0).abs() < 1e-6, "{}", progress.total);
    }

    #[test]
    fn the_times_of_a_process_match_what_the_system_tells_it() {
        let usage = |who| {
            // SAFETY: getrusage fills the zeroed struct it is given.
            let usage = unsafe {
                let mut usage: libc::rusage = std::mem::zeroed();
                assert_eq!(libc::getrusage(who, &raw mut usage), 0);
                usage
            };
            let seconds = |time: libc::timeval| time.tv_sec as f64 + time.tv_usec as f64 / 1e6;
            seconds(usage.ru_utime) + seconds(usage.ru_stime)
        };
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done"])
            .status()
            .unwrap();
        assert!(status.success());
        let before = (usage(libc::RUSAGE_SELF), usage(libc::RUSAGE_CHILDREN));
        let cpu = process_cpu(i64::from(std::process::id())).unwrap();
        let after = (usage(libc::RUSAGE_SELF), usage(libc::RUSAGE_CHILDREN));
        assert!(before.1 > 0.0);
        let near = |value: f64, low: f64, high: f64| {
            value >= low * 0.95 - 0.05 && value <= high * 1.05 + 0.05
        };
        assert!(
            near(cpu.own, before.0, after.0),
            "{before:?} {cpu:?} {after:?}"
        );
        assert!(
            near(cpu.reaped, before.1, after.1),
            "{before:?} {cpu:?} {after:?}"
        );
    }

    #[test]
    fn linux_process_times() {
        let stat = "42 (a (b) c) S 1 42 42 0 -1 4194560 10 20 0 0 150 50 700 100 20 0 1 0 99";
        assert_eq!(
            stat_cpu(stat, 100.0),
            Some(Cpu {
                own: 2.0,
                reaped: 8.0
            })
        );
        assert_eq!(stat_cpu("42 (gone", 100.0), None);
    }

    #[test]
    fn ps_times() {
        assert_eq!(cpu_seconds("0:01.50"), Some(1.5));
        assert_eq!(cpu_seconds("123:45.67"), Some(7425.67));
        assert_eq!(cpu_seconds("1-02:03:04"), Some(93784.0));
        assert_eq!(cpu_seconds("TIME"), None);
    }
}
