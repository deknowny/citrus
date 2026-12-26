//! What a command will take of the machine's memory, from what it took before.
//!
//! A class weight (`admission::CLASSES`) is one number for a two-second lint
//! and a build of an hour. The lanes' journal knows the most memory each
//! command held (`Finished::memory_mib`), so a command that ran before is
//! weighed by itself, and a new one by its lane. Nothing decides by it yet:
//! `citrus lane weights` holds the rule against the journal, and the kernel's
//! replay runs a recorded day with it.
use std::collections::BTreeMap;

use crate::lanes::Finished;

/// Runs that count: what a command took a month ago says little.
const LAST: usize = 20;
/// Fewer runs than this are no history of a command: one may have been a
/// failure in its first second.
const ENOUGH: usize = 2;
/// A quarter over the most it took.
const MARGIN_PERCENT: u64 = 125;
/// Nobody weighs less: a check that found all its work cached takes next to
/// nothing, and the next one may build.
const FLOOR_MIB: u64 = 1536;
/// Runs of a lane and class that say what a new command there takes, and how
/// many of the last ones are looked at.
const LANE_ENOUGH: usize = 10;
const LANE_LAST: usize = 200;
const LANE_PERCENT: usize = 95;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Its own last runs.
    Own,
    /// A new command in a lane whose commands take more than their class says.
    Lane,
    Class,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Weight {
    pub mib: u64,
    pub source: Source,
}

/// Peaks by command and by lane, oldest first.
#[derive(Default)]
pub struct Weights {
    own: BTreeMap<String, Vec<u64>>,
    lanes: BTreeMap<(String, String), Vec<u64>>,
}

/// Lane and class of a `resource_budget::key`.
fn lane_of(key: &str) -> Option<(String, String)> {
    let mut parts = key.split('\u{1f}');
    let lane = parts.nth(1)?;
    Some((lane.to_owned(), parts.next_back()?.to_owned()))
}

impl Weights {
    pub fn add(&mut self, key: &str, peak_mib: u64) {
        self.own.entry(key.to_owned()).or_default().push(peak_mib);
        if let Some(lane) = lane_of(key) {
            self.lanes.entry(lane).or_default().push(peak_mib);
        }
    }

    /// The memory to keep for the command `key`, whose class reserves
    /// `class_mib`, on a machine where one command may take `ceiling_mib`.
    pub fn of(&self, key: &str, class_mib: u64, ceiling_mib: u64) -> Weight {
        let last =
            |peaks: &[u64], count: usize| peaks[peaks.len().saturating_sub(count)..].to_vec();
        let own = self.own.get(key).filter(|peaks| peaks.len() >= ENOUGH);
        let (mib, source) = if let Some(peaks) = own {
            let most = last(peaks, LAST).into_iter().max().unwrap_or(0);
            ((most * MARGIN_PERCENT / 100).max(FLOOR_MIB), Source::Own)
        } else {
            let usual = lane_of(key)
                .and_then(|lane| self.lanes.get(&lane))
                .filter(|peaks| peaks.len() >= LANE_ENOUGH)
                .map_or(0, |peaks| {
                    let mut peaks = last(peaks, LANE_LAST);
                    peaks.sort_unstable();
                    peaks[(peaks.len() - 1) * LANE_PERCENT / 100]
                });
            // Without a history of its own a command never weighs less than
            // its class: the light ones of a lane say nothing about it.
            if usual > class_mib {
                (usual, Source::Lane)
            } else {
                (class_mib, Source::Class)
            }
        };
        // More than one command may take is no reservation: it would wait for ever.
        Weight {
            mib: mib.min(ceiling_mib.max(class_mib)),
            source,
        }
    }
}

/// How a rule did on the journal.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Score {
    pub runs: usize,
    /// It took more than was kept for it, and by over a GiB.
    pub short: usize,
    pub short_by_gib: usize,
    /// Kept and not used, all runs together.
    pub idle_mib: u64,
    pub kept_mib: u64,
}

impl Score {
    fn add(&mut self, kept: u64, took: u64) {
        self.runs += 1;
        self.short += usize::from(took > kept);
        self.short_by_gib += usize::from(took > kept + 1024);
        self.idle_mib += kept.saturating_sub(took);
        self.kept_mib += kept;
    }

    fn json(&self) -> serde_json::Value {
        let mean = |sum: u64| sum / (self.runs as u64).max(1);
        serde_json::json!({
            "runs": self.runs,
            "short": self.short,
            "short_by_over_a_gib": self.short_by_gib,
            "mean_kept_mib": mean(self.kept_mib),
            "mean_idle_mib": mean(self.idle_mib),
        })
    }
}

/// Class weights and history weights on the same runs, each weighed only by
/// the runs that had ended before it began.
#[derive(Default)]
pub struct Comparison {
    pub class: Score,
    pub history: Score,
    /// The same two for commands with a history of their own.
    pub known_class: Score,
    pub known_history: Score,
    pub by_lane: usize,
}

pub fn compare(
    journal: &[Finished],
    class_mib: impl Fn(&str) -> u64,
    ceiling_mib: u64,
) -> Comparison {
    let runs: Vec<(&str, u64, &Finished)> = journal
        .iter()
        // Uninstalling and cache trims are not commands anybody waits a place for.
        .filter(|run| run.lane != "space-reclaim")
        .filter_map(|run| Some((run.resource_key.as_deref()?, run.memory_mib?, run)))
        .collect();
    let mut by_start: Vec<usize> = (0..runs.len()).collect();
    let mut by_end = by_start.clone();
    let start = |i: usize| runs[i].2.ended - runs[i].2.run;
    by_start.sort_by(|a, b| start(*a).total_cmp(&start(*b)));
    by_end.sort_by(|a, b| runs[*a].2.ended.total_cmp(&runs[*b].2.ended));
    let mut ended = by_end.into_iter().peekable();
    let mut weights = Weights::default();
    let mut all = Comparison::default();
    for i in by_start {
        while let Some(done) = ended.next_if(|done| runs[*done].2.ended <= start(i)) {
            weights.add(runs[done].0, runs[done].1);
        }
        let (key, took, _) = runs[i];
        let class = class_mib(key.rsplit('\u{1f}').next().unwrap_or_default());
        let weight = weights.of(key, class, ceiling_mib);
        all.class.add(class, took);
        all.history.add(weight.mib, took);
        match weight.source {
            Source::Own => {
                all.known_class.add(class, took);
                all.known_history.add(weight.mib, took);
            }
            Source::Lane => all.by_lane += 1,
            Source::Class => {}
        }
    }
    all
}

/// `citrus lane weights`: the rule on this Mac's journal.
pub fn summary(seconds: f64) -> serde_json::Value {
    let journal = crate::lanes::history(crate::lanes::now() - seconds);
    let ceiling =
        crate::admission::total_gib() * 1024 * crate::kernel::rules::COMMAND_RAM_PERCENT / 100;
    let all = compare(
        &journal,
        |class| crate::admission::reserved_gib(class) * 1024,
        ceiling,
    );
    serde_json::json!({
        "decided_by": "class",
        "all": { "class": all.class.json(), "history": all.history.json() },
        "with_own_history": {
            "class": all.known_class.json(),
            "history": all.known_history.json(),
        },
        "weighed_by_their_lane": all.by_lane,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024;
    const CEILING: u64 = 11 * GIB;

    fn key(lane: &str, name: &str, class: &str) -> String {
        crate::resource_budget::key("repo", lane, name, class)
    }

    fn weights(runs: &[(&str, u64)]) -> Weights {
        let mut weights = Weights::default();
        for (name, peak) in runs {
            weights.add(&key("heavy", name, "heavy"), *peak);
        }
        weights
    }

    fn own(weights: &Weights, name: &str) -> Weight {
        weights.of(&key("heavy", name, "heavy"), 3 * GIB, CEILING)
    }

    #[test]
    fn a_command_weighs_a_quarter_over_the_most_it_took() {
        let known = weights(&[
            ("lint", 100),
            ("lint", 200),
            ("build", 4000),
            ("build", 2000),
        ]);
        let light = own(&known, "lint");
        assert_eq!((light.mib, light.source), (FLOOR_MIB, Source::Own));
        assert_eq!(own(&known, "build").mib, 5000);
        // Another command, another class or another lane is no history of it.
        assert_eq!(own(&known, "other").source, Source::Class);
        let elsewhere = known.of(&key("mac-xcode", "build", "swift"), 5 * GIB, CEILING);
        assert_eq!((elsewhere.mib, elsewhere.source), (5 * GIB, Source::Class));
    }

    #[test]
    fn one_run_is_no_history_and_old_ones_are_forgotten() {
        let once = weights(&[("build", 9000)]);
        let weight = own(&once, "build");
        assert_eq!((weight.mib, weight.source), (3 * GIB, Source::Class));
        let mut runs = vec![("build", 9000)];
        runs.extend(vec![("build", 2000); LAST]);
        assert_eq!(own(&weights(&runs), "build").mib, 2500);
        runs.pop();
        assert_eq!(own(&weights(&runs), "build").mib, CEILING.min(11250));
    }

    /// 24.12: every new label on the emulator lane took about 6.2 GiB, and its
    /// class kept less for it.
    #[test]
    fn a_new_command_weighs_what_its_lane_takes_but_never_less_than_its_class() {
        let mut known = Weights::default();
        for i in 0..LANE_ENOUGH - 1 {
            known.add(&key("android-emu", &format!("calls {i}"), "sim"), 6300);
        }
        let new = |known: &Weights| known.of(&key("android-emu", "new", "sim"), 5 * GIB, CEILING);
        assert_eq!(new(&known).source, Source::Class, "too few to say");
        known.add(&key("android-emu", "calls last", "sim"), 6300);
        let weight = new(&known);
        assert_eq!((weight.mib, weight.source), (6300, Source::Lane));
        let light: Vec<(String, u64)> = (0..40).map(|i| (format!("lint {i}"), 50)).collect();
        let light: Vec<(&str, u64)> = light.iter().map(|(name, mib)| (&**name, *mib)).collect();
        let weight = own(&weights(&light), "new");
        assert_eq!((weight.mib, weight.source), (3 * GIB, Source::Class));
    }

    #[test]
    fn nobody_weighs_more_than_one_command_may_take() {
        let known = weights(&[("hog", 40 * GIB), ("hog", 48 * GIB)]);
        assert_eq!(own(&known, "hog").mib, CEILING);
        // Unknown memory of the machine: at least the class.
        let unknown = known.of(&key("heavy", "hog", "heavy"), 3 * GIB, 0);
        assert_eq!(unknown.mib, 3 * GIB);
    }

    /// Several heavy commands at once: a run counts for those that begin after
    /// it ended, not for its neighbours.
    #[test]
    fn a_run_is_weighed_only_by_what_had_ended_before_it() {
        let run = |started: f64, ended: f64, memory_mib| Finished {
            lane: "heavy".into(),
            priority: 0,
            label: "build".into(),
            wait: 0.0,
            run: ended - started,
            exit: Some(0),
            outcome: "passed".into(),
            ended,
            resource_key: Some(key("heavy", "build", "heavy")),
            peak: None,
            short_place: false,
            memory_mib,
            cpu_seconds: None,
            device_held: Default::default(),
        };
        let took = Some(4000);
        let mut journal = vec![
            run(0.0, 100.0, took),
            run(10.0, 90.0, took),
            // Began while the first still ran: one ended run is too few.
            run(95.0, 200.0, took),
            run(100.0, 200.0, took),
            // Never measured: neither judged nor remembered.
            run(210.0, 211.0, None),
        ];
        let all = compare(&journal, |_| 3 * GIB, CEILING);
        assert_eq!((all.class.runs, all.class.short), (4, 4));
        assert_eq!((all.known_history.runs, all.known_history.short), (1, 0));
        assert_eq!(all.known_history.kept_mib, 5000);
        assert_eq!(all.history.short, 3);
        journal[3].lane = "space-reclaim".into();
        assert_eq!(compare(&journal, |_| 3 * GIB, CEILING).class.runs, 3);
    }
}
