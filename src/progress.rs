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

pub struct Progress {
    window: f64,
    last: BTreeMap<i64, f64>,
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
    pub fn add(&mut self, elapsed: f64, cpu: BTreeMap<i64, f64>) {
        if !self.used.is_empty() {
            for (pid, seconds) in &cpu {
                // A process new since the last sample counts in full, a reused
                // pid from zero.
                let before = self.last.get(pid).copied().unwrap_or(0.0);
                self.total += if *seconds >= before {
                    seconds - before
                } else {
                    *seconds
                };
            }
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

    fn run(limit: f64, cores: impl Fn(f64) -> f64) -> (f64, Verdict) {
        let mut progress = Progress::new(limit);
        let (mut at, mut used) = (0.0, 0.0);
        loop {
            at += 10.0;
            used += cores(at) * 10.0;
            if progress.due(at, limit) {
                progress.add(at, BTreeMap::from([(7, used)]));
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
                BTreeMap::from([(i64::from(step), 5.0)]),
            );
        }
        assert_eq!(progress.verdict(1201.0, 1200.0), Verdict::Extended);
    }

    #[test]
    fn ps_times() {
        assert_eq!(cpu_seconds("0:01.50"), Some(1.5));
        assert_eq!(cpu_seconds("123:45.67"), Some(7425.67));
        assert_eq!(cpu_seconds("1-02:03:04"), Some(93784.0));
        assert_eq!(cpu_seconds("TIME"), None);
    }
}
