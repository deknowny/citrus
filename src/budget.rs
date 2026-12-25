//! `citrus budget`: admission control for agent work under weekly usage
//! limits ("packs"). Every tick (launchd, 15 min) reads what is left of each
//! pack, forecasts what will be left at its reset — minus the running tasks'
//! remaining cost and the background use by hour of day, both from history —
//! and decides per pack: take new work, hold, or stop (pause the lowest
//! priority). It then proposes approved tasks from `citrus work` to the lead:
//! by priority, begun work first within its priority; large tasks on the pack
//! that resets last, small ones on the pack that resets first, every task only
//! where it fits before the reset and within the machine limits (only agents
//! that run count: a stopped one holds no slot). The lead accepts or
//! edits a proposal (`citrus budget accept|edit`); the answer is stored and
//! read by the next tick. With `auto` the tick pauses and resumes agents
//! itself (SIGSTOP/SIGCONT: an agent is stopped, never killed).
//!
//! Configuration: a JSON file (`--config`, CITRUS_BUDGET,
//! ~/.config/citrus/budget.json), see docs/budget.md.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write as _};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crate::error::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::state::{BudgetRun, BudgetTick, WorkTask};
use crate::tz::{self, Zone};

pub const PRIORITIES: [&str; 4] = ["owner", "prod", "plan", "later"];

/// owner 0 … later 3; empty counts as plan.
pub fn priority_rank(priority: &str) -> usize {
    match priority {
        "" => 2,
        other => PRIORITIES
            .iter()
            .position(|name| *name == other)
            .unwrap_or(2),
    }
}

pub fn check_priority(priority: &str) -> Result<()> {
    ensure!(
        PRIORITIES.contains(&priority),
        "a priority is one of {}, not {priority}",
        PRIORITIES.join(", ")
    );
    Ok(())
}

// ---------------------------------------------------------------- config

fn d_margin() -> f64 {
    3.0
}
fn d_large() -> f64 {
    8.0
}
fn d_later_margin() -> f64 {
    6.0
}
fn d_hysteresis() -> String {
    "30m".into()
}
fn d_endgame() -> String {
    "2h".into()
}
fn d_repeat() -> String {
    "2h".into()
}
fn d_reject_quiet() -> String {
    "6h".into()
}
fn d_estimate() -> f64 {
    5.0
}
fn d_hours() -> f64 {
    1.5
}
fn d_pct_per_usd() -> f64 {
    0.1
}
fn d_background() -> f64 {
    0.3
}
fn d_max_proposals() -> usize {
    3
}
fn d_history_days() -> i64 {
    14
}
fn d_program() -> String {
    "claude".into()
}
fn d_arg() -> String {
    "-p".into()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub packs: Vec<PackConfig>,
    /// Spare (percent) above the reserve before new work is taken.
    #[serde(default = "d_margin")]
    pub margin: f64,
    /// A task costing at least this much (percent) is large.
    #[serde(default = "d_large")]
    pub large: f64,
    /// `later` work is taken only with this much spare.
    #[serde(default = "d_later_margin")]
    pub later_margin: f64,
    /// A decision changes only after the new one held this long.
    #[serde(default = "d_hysteresis")]
    pub hysteresis: String,
    /// The last hours before a reset: no large tasks, short ones to use it up.
    #[serde(default = "d_endgame")]
    pub endgame: String,
    /// The same proposal is sent again only after this long.
    #[serde(default = "d_repeat")]
    pub repeat: String,
    /// A rejected proposal is not made again for this long.
    #[serde(default = "d_reject_quiet")]
    pub reject_quiet: String,
    /// Cost of a task of an unknown kind, percent of a pack.
    #[serde(default = "d_estimate")]
    pub default_estimate: f64,
    /// Duration of a task of an unknown kind, hours.
    #[serde(default = "d_hours")]
    pub default_hours: f64,
    /// Percent of a pack per USD the agent reports, until history tells.
    #[serde(default = "d_pct_per_usd")]
    pub pct_per_usd: f64,
    #[serde(default = "d_max_proposals")]
    pub max_proposals: usize,
    #[serde(default = "d_history_days")]
    pub history_days: i64,
    /// Machine limits: at most `max` running tasks of these kinds.
    #[serde(default)]
    pub limits: Vec<LimitConfig>,
    /// How a running agent looks in the process list.
    #[serde(default)]
    pub agent: AgentConfig,
    /// A command that gets the proposals on stdin (a hub alert).
    #[serde(default)]
    pub notify: Vec<String>,
    /// Pause and resume agents without asking (off: proposals only).
    #[serde(default)]
    pub auto: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    #[serde(default = "d_program")]
    pub program: String,
    #[serde(default = "d_arg")]
    pub arg: String,
}

impl Default for AgentConfig {
    fn default() -> AgentConfig {
        AgentConfig {
            program: d_program(),
            arg: d_arg(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitConfig {
    pub name: String,
    pub kinds: Vec<String>,
    pub max: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackConfig {
    pub name: String,
    #[serde(default)]
    pub title: String,
    /// A command printing `{"left": <percent>, "reset": <unix seconds>}`
    /// (`reset` optional). Credentials stay inside it.
    pub usage: Vec<String>,
    pub reset: ResetConfig,
    /// Percent kept for work outside the queue (support, the lead).
    #[serde(default)]
    pub reserve: f64,
    /// Background use (percent per hour) until history tells.
    #[serde(default = "d_background")]
    pub background_per_hour: f64,
    /// A running agent is on this pack when its environment has these
    /// values (`~` is the home directory)…
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// …and these variables (only their presence is read)…
    #[serde(default)]
    pub env_present: Vec<String>,
    /// …and not these. A pack with no condition takes the rest.
    #[serde(default)]
    pub env_absent: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResetConfig {
    pub weekday: String,
    pub time: String,
    pub zone: String,
}

/// A pack's reset as numbers.
#[derive(Debug, Clone)]
pub struct Reset {
    pub weekday: u32,
    pub clock: i64,
    pub zone: Zone,
}

impl Reset {
    pub fn read(config: &ResetConfig) -> Result<Reset> {
        Ok(Reset {
            weekday: tz::parse_weekday(&config.weekday)?,
            clock: tz::parse_clock(&config.time)?,
            zone: Zone::named(&config.zone)?,
        })
    }

    pub fn next(&self, utc: i64) -> i64 {
        tz::next_weekly(&self.zone, self.weekday, self.clock, utc)
    }
}

impl Config {
    pub fn load(path: Option<&std::path::Path>) -> Result<(Config, std::path::PathBuf)> {
        let path = match path {
            Some(path) => path.to_owned(),
            None => match std::env::var_os("CITRUS_BUDGET") {
                Some(path) if !path.is_empty() => path.into(),
                _ => std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                    .join(".config/citrus/budget.json"),
            },
        };
        let text = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "the budget configuration {} (docs/budget.md)",
                path.display()
            )
        })?;
        let config: Config = serde_json::from_str(&text)
            .with_context(|| format!("the budget configuration {}", path.display()))?;
        config.validate()?;
        Ok((config, path))
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.packs.is_empty(),
            "the budget configuration names no pack"
        );
        for pack in &self.packs {
            crate::work::check_name("a pack", &pack.name)?;
            ensure!(
                !pack.usage.is_empty(),
                "pack {}: `usage` is a command",
                pack.name
            );
            Reset::read(&pack.reset).with_context(|| format!("pack {}", pack.name))?;
        }
        for duration in [
            &self.hysteresis,
            &self.endgame,
            &self.repeat,
            &self.reject_quiet,
        ] {
            crate::work::parse_duration(duration)?;
        }
        Ok(())
    }

    pub fn seconds(&self, text: &str) -> i64 {
        crate::work::parse_duration(text).unwrap_or(0)
    }
}

impl PackConfig {
    pub fn title(&self) -> &str {
        if self.title.is_empty() {
            &self.name
        } else {
            &self.title
        }
    }

    fn conditional(&self) -> bool {
        !(self.env.is_empty() && self.env_present.is_empty() && self.env_absent.is_empty())
    }

    fn matches(&self, env: &HashMap<String, String>, home: &str) -> bool {
        let expand = |value: &str| match value.strip_prefix('~') {
            Some(rest) => format!("{home}{rest}"),
            None => value.to_owned(),
        };
        let trim = |value: &str| value.trim_end_matches('/').to_owned();
        self.env.iter().all(|(key, want)| {
            env.get(key)
                .is_some_and(|have| trim(have) == trim(&expand(want)))
        }) && self.env_present.iter().all(|key| env.contains_key(key))
            && self.env_absent.iter().all(|key| !env.contains_key(key))
    }

    /// The variables whose values the conditions read.
    fn keys(&self) -> impl Iterator<Item = &String> {
        self.env
            .keys()
            .chain(&self.env_present)
            .chain(&self.env_absent)
    }
}

/// The pack an agent with `env` uses: the first whose conditions hold, else
/// the one without conditions.
pub fn pack_of<'a>(
    config: &'a Config,
    env: &HashMap<String, String>,
    home: &str,
) -> Option<&'a str> {
    config
        .packs
        .iter()
        .find(|pack| pack.conditional() && pack.matches(env, home))
        .or_else(|| config.packs.iter().find(|pack| !pack.conditional()))
        .map(|pack| pack.name.as_str())
}

// ---------------------------------------------------------------- model

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    /// Spare above the reserve and margin: new work may start.
    Take,
    /// Between: nothing changes.
    Hold,
    /// Below the reserve: no new work, pause the lowest priority.
    Stop,
}

impl Decision {
    pub fn name(self) -> &'static str {
        match self {
            Decision::Take => "take",
            Decision::Hold => "hold",
            Decision::Stop => "stop",
        }
    }

    pub fn parse(text: &str) -> Option<Decision> {
        match text {
            "take" => Some(Decision::Take),
            "hold" => Some(Decision::Hold),
            "stop" => Some(Decision::Stop),
            _ => None,
        }
    }
}

/// What the numbers say for a forecast.
pub fn decide(forecast: f64, reserve: f64, margin: f64) -> Decision {
    if forecast > reserve + margin {
        Decision::Take
    } else if forecast < reserve {
        Decision::Stop
    } else {
        Decision::Hold
    }
}

/// The decision taken now: the previous one, unless the new one held in
/// every tick for `window` seconds (ticks oldest first: (at, raw, taken)).
pub fn settle(
    history: &[(i64, Decision, Decision)],
    raw: Decision,
    now: i64,
    window: i64,
) -> Decision {
    let Some(&(_, _, previous)) = history.last() else {
        return raw;
    };
    if raw == previous {
        return raw;
    }
    let mut since = now;
    for &(at, seen, _) in history.iter().rev() {
        if seen != raw {
            break;
        }
        since = at;
    }
    if now - since >= window { raw } else { previous }
}

/// Background use by local hour of day (percent per hour), from history.
#[derive(Debug, Clone, Serialize)]
pub struct Background {
    pub by_hour: Vec<Option<f64>>,
    pub overall: Option<f64>,
    pub fallback: f64,
}

impl Background {
    pub fn rate(&self, hour: u32) -> f64 {
        self.by_hour
            .get(hour as usize)
            .copied()
            .flatten()
            .or(self.overall)
            .unwrap_or(self.fallback)
    }

    /// Where the rates come from, for people.
    pub fn source(&self) -> &'static str {
        if self.by_hour.iter().any(Option::is_some) {
            "history by hour"
        } else if self.overall.is_some() {
            "history"
        } else {
            "configured"
        }
    }

    /// Use from `from` to `to` (unix seconds), hour by hour in `zone`.
    pub fn until(&self, zone: &Zone, from: i64, to: i64) -> f64 {
        let mut total = 0.0;
        let mut at = from;
        while at < to {
            let next = ((at.div_euclid(3600)) + 1) * 3600;
            let step = next.min(to) - at;
            total += self.rate(tz::local_hour(zone, at)) * step as f64 / 3600.0;
            at = next;
        }
        total
    }
}

/// Seconds of `[a, b)` inside `[c, d)`.
fn overlap(a: i64, b: i64, c: i64, d: i64) -> i64 {
    (b.min(d) - a.max(c)).max(0)
}

/// Consecutive readings of one pack: `(from, to, used percent)`, for gaps up
/// to an hour without a reset between them.
fn windows(ticks: &[&BudgetTick]) -> Vec<(i64, i64, f64, bool)> {
    ticks
        .windows(2)
        .filter_map(|pair| {
            let (a, b) = (pair[0], pair[1]);
            let gap = b.at - a.at;
            if gap <= 0 || gap > 3600 || (a.reset - b.reset).abs() > 3600 || b.left > a.left + 0.5 {
                return None;
            }
            Some((
                a.at,
                b.at,
                (a.left - b.left).max(0.0),
                a.agents > 0 || b.agents > 0,
            ))
        })
        .collect()
}

/// Background by hour from a pack's quiet windows (no agent of its own ran).
pub fn background(
    ticks: &[&BudgetTick],
    runs: &[&BudgetRun],
    zone: &Zone,
    fallback: f64,
) -> Background {
    let mut samples: Vec<Vec<f64>> = vec![Vec::new(); 24];
    let mut all = Vec::new();
    for (from, to, used, busy) in windows(ticks) {
        let ran = runs
            .iter()
            .any(|run| overlap(from, to, run.started, run.ended.unwrap_or(i64::MAX)) > 0);
        if busy || ran {
            continue;
        }
        let rate = used * 3600.0 / (to - from) as f64;
        samples[tz::local_hour(zone, from) as usize].push(rate);
        all.push(rate);
    }
    let mean = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
    Background {
        by_hour: samples
            .iter()
            .map(|hour| (hour.len() >= 2).then(|| mean(hour)))
            .collect(),
        overall: (all.len() >= 4).then(|| mean(&all)),
        fallback,
    }
}

/// Percent of the pack per USD of agent cost: what the busy windows used
/// beyond the background, over the cost of the runs inside them.
pub fn pct_per_usd(
    ticks: &[&BudgetTick],
    runs: &[&BudgetRun],
    zone: &Zone,
    background: &Background,
    fallback: f64,
) -> (f64, bool) {
    let mut used = 0.0;
    let mut usd = 0.0;
    for (from, to, window_used, _) in windows(ticks) {
        let mut cost = 0.0;
        for run in runs {
            let (Some(ended), Some(run_usd)) = (run.ended, run.usd) else {
                continue;
            };
            let span = (ended - run.started).max(1);
            cost += run_usd * overlap(from, to, run.started, ended) as f64 / span as f64;
        }
        if cost > 0.0 {
            used += (window_used - background.until(zone, from, to)).max(0.0);
            usd += cost;
        }
    }
    if usd >= 1.0 && used > 0.0 {
        (used / usd, true)
    } else {
        (fallback, false)
    }
}

/// What a kind of task costs and how long it takes, from finished runs.
#[derive(Debug, Clone, Default, Serialize)]
pub struct KindHistory {
    /// Median percent of a pack per task.
    pub cost: Option<f64>,
    /// Median hours per task.
    pub hours: Option<f64>,
    pub tasks: usize,
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    })
}

/// Per kind: tasks' summed runs, priced with each pack's ratio.
pub fn kinds(
    runs: &[&BudgetRun],
    ratio: &HashMap<String, f64>,
    fallback: f64,
) -> HashMap<String, KindHistory> {
    let mut tasks: BTreeMap<(String, String), (f64, f64)> = BTreeMap::new();
    for run in runs {
        let (Some(ended), Some(usd)) = (run.ended, run.usd) else {
            continue;
        };
        if run.kind.is_empty() {
            continue;
        }
        let key = (
            run.kind.clone(),
            if run.task.is_empty() {
                run.id.clone()
            } else {
                run.task.clone()
            },
        );
        let entry = tasks.entry(key).or_insert((0.0, 0.0));
        entry.0 += usd * ratio.get(&run.pack).copied().unwrap_or(fallback);
        entry.1 += (ended - run.started).max(0) as f64 / 3600.0;
    }
    let mut by_kind: HashMap<String, (Vec<f64>, Vec<f64>)> = HashMap::new();
    for ((kind, _), (cost, hours)) in tasks {
        let entry = by_kind.entry(kind).or_default();
        entry.0.push(cost);
        entry.1.push(hours);
    }
    by_kind
        .into_iter()
        .map(|(kind, (costs, hours))| {
            let tasks = costs.len();
            (
                kind,
                KindHistory {
                    cost: median(costs),
                    hours: median(hours),
                    tasks,
                },
            )
        })
        .collect()
}

/// A task's expected cost (percent) and hours.
pub fn estimate(
    task: &WorkTask,
    kinds: &HashMap<String, KindHistory>,
    config: &Config,
) -> (f64, f64, &'static str) {
    let history = kinds.get(&task.kind);
    let hours = history
        .and_then(|kind| kind.hours)
        .unwrap_or(config.default_hours);
    if let Some(given) = task.estimate {
        return (given, hours, "given");
    }
    match history.and_then(|kind| kind.cost) {
        Some(cost) => (cost, hours, "history"),
        None => (config.default_estimate, hours, "default"),
    }
}

/// What a running task still costs: the estimate less what its time spent,
/// never under a fifth of it (tasks overrun).
pub fn remaining(estimate: f64, hours: f64, elapsed_hours: f64) -> f64 {
    let done = if hours > 0.0 {
        elapsed_hours / hours
    } else {
        1.0
    };
    estimate * (1.0 - done).max(0.2)
}

/// One pack at a tick.
#[derive(Debug, Clone, Serialize)]
pub struct PackState {
    pub name: String,
    pub title: String,
    pub left: f64,
    pub reset: i64,
    pub reset_local: String,
    pub hours_left: f64,
    pub agents: usize,
    /// Remaining cost of the running tasks.
    pub running: f64,
    /// Background use until the reset.
    pub background: f64,
    pub background_source: String,
    pub reserve: f64,
    /// Left at the reset if nothing new starts.
    pub forecast: f64,
    /// Forecast less the reserve: what new work may use.
    pub spare: f64,
    pub raw: Decision,
    pub decision: Decision,
    pub pct_per_usd: f64,
    pub learned: bool,
}

/// The forecast: left − running tasks' remaining cost − background until the reset.
pub fn forecast(left: f64, running: f64, background: f64) -> f64 {
    left - running - background
}

/// A running agent on a pack.
#[derive(Debug, Clone, Serialize)]
pub struct Running {
    pub pid: i64,
    pub pack: String,
    pub task: String,
    pub kind: String,
    pub priority: usize,
    pub elapsed: i64,
    pub remaining: f64,
    /// Stopped (SIGSTOP, `ps` state `T`): it holds no machine slot and no
    /// pack use, but its task still has its agent.
    pub stopped: bool,
}

/// A task the queue may start.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub task: String,
    pub title: String,
    pub priority: usize,
    pub kind: String,
    pub estimate: f64,
    pub hours: f64,
    pub source: String,
    /// Begun before (claimed, or paused by the budget): it goes first.
    pub started: bool,
    pub paused: bool,
    /// The pack it must run on.
    pub pack: String,
    pub created: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Proposal {
    /// take, resume or pause.
    pub action: String,
    pub task: String,
    pub pack: String,
    pub estimate: f64,
    pub why: String,
}

/// How many running tasks each limit counts, and its maximum.
fn limit_use<'a>(limits: &'a [LimitConfig], running: &[Running]) -> Vec<(&'a LimitConfig, usize)> {
    limits
        .iter()
        .map(|limit| {
            let used = running
                .iter()
                .filter(|run| !run.stopped && limit.kinds.contains(&run.kind))
                .count();
            (limit, used)
        })
        .collect()
}

/// The proposals for this tick.
pub fn plan(
    config: &Config,
    packs: &[PackState],
    candidates: &[Candidate],
    running: &[Running],
    quiet: &dyn Fn(&str) -> bool,
) -> Vec<Proposal> {
    let mut proposals = Vec::new();
    // Packs that must stop: pause the lowest priority running task there.
    for pack in packs.iter().filter(|pack| pack.decision == Decision::Stop) {
        let victim = running
            .iter()
            .filter(|run| run.pack == pack.name && !run.task.is_empty() && !run.stopped)
            .max_by_key(|run| (run.priority, -run.elapsed));
        if let Some(run) = victim {
            proposals.push(Proposal {
                action: "pause".into(),
                task: run.task.clone(),
                pack: pack.name.clone(),
                estimate: run.remaining,
                why: format!(
                    "pack {} forecast {:.1}% is under its reserve {:.1}%",
                    pack.name, pack.forecast, pack.reserve
                ),
            });
        }
    }
    let endgame = config.seconds(&config.endgame) as f64 / 3600.0;
    let mut spare: HashMap<&str, f64> = packs
        .iter()
        .filter(|pack| pack.decision == Decision::Take)
        .map(|pack| (pack.name.as_str(), pack.spare))
        .collect();
    let mut counts = limit_use(&config.limits, running);
    let mut order: Vec<&Candidate> = candidates
        .iter()
        .filter(|candidate| !quiet(&candidate.task))
        .collect();
    order.sort_by(|a, b| {
        (a.priority, !a.started, a.created, &a.task)
            .cmp(&(b.priority, !b.started, b.created, &b.task))
    });
    // Begun work (claimed, or paused) before new work of its priority or
    // lower: nothing new of that kind starts while begun work waits. More
    // urgent new work does not wait behind it: a paused agent holds no slot,
    // so it holds back neither a machine limit nor an owner task.
    if let Some(begun) = order
        .iter()
        .filter(|candidate| candidate.started)
        .map(|candidate| candidate.priority)
        .min()
    {
        order.retain(|candidate| candidate.started || candidate.priority < begun);
    }
    for candidate in order {
        if proposals
            .iter()
            .filter(|proposal| proposal.action != "pause")
            .count()
            >= config.max_proposals
        {
            break;
        }
        if counts
            .iter()
            .any(|(limit, used)| limit.kinds.contains(&candidate.kind) && *used >= limit.max)
        {
            continue;
        }
        let large = candidate.estimate >= config.large;
        let mut fits: Vec<&PackState> = packs
            .iter()
            .filter(|pack| {
                let room = spare.get(pack.name.as_str()).copied();
                room.is_some_and(|room| {
                    room >= candidate.estimate
                        && (candidate.priority < 3 || room >= config.later_margin)
                }) && pack.hours_left >= candidate.hours
                    && (candidate.pack.is_empty() || candidate.pack == pack.name)
                    && !(large && pack.hours_left <= endgame)
            })
            .collect();
        // Large work where the most time is left; small work where the pack
        // resets first (it is lost otherwise).
        fits.sort_by_key(|pack| if large { -pack.reset } else { pack.reset });
        let Some(pack) = fits.first() else {
            continue;
        };
        if let Some(room) = spare.get_mut(pack.name.as_str()) {
            *room -= candidate.estimate;
        }
        for (limit, used) in &mut counts {
            if limit.kinds.contains(&candidate.kind) {
                *used += 1;
            }
        }
        proposals.push(Proposal {
            action: if candidate.paused { "resume" } else { "take" }.into(),
            task: candidate.task.clone(),
            pack: pack.name.clone(),
            estimate: candidate.estimate,
            why: format!(
                "{} {}~{:.1}% ({}) / {:.1}h; pack {} spare {:.1}% → {:.1}%, reset in {:.0}h",
                PRIORITIES[candidate.priority.min(3)],
                if candidate.kind.is_empty() {
                    String::new()
                } else {
                    format!("{} ", candidate.kind)
                },
                candidate.estimate,
                candidate.source,
                candidate.hours,
                pack.name,
                pack.spare,
                spare.get(pack.name.as_str()).copied().unwrap_or_default(),
                pack.hours_left
            ),
        });
    }
    proposals
}

// ---------------------------------------------------------------- inputs

/// Run a short command; its stdout (stdin optional), killed after `limit`.
pub fn run_command(argv: &[String], input: Option<&str>, limit: Duration) -> Result<String> {
    let (program, args) = argv.split_first().context("an empty command")?;
    let mut command = Command::new(program);
    command.args(args);
    let (status, out, err) = output_within(command, input, limit)?;
    ensure!(
        status.success(),
        "{program} exited with {status}: {}",
        tail(&err)
    );
    Ok(out)
}

/// Give `text` to a command that tells somebody. What it prints is no matter,
/// nor that something it started goes on: its exit status is the answer.
pub fn tell(argv: &[String], text: &str, limit: Duration) -> Result<()> {
    let (program, args) = argv.split_first().context("an empty command")?;
    let mut command = Command::new(program);
    command.args(args);
    let ended = end_within(command, Some(text), limit)?;
    if !ended.status.success() {
        let err = ended.err.recv_timeout(Duration::from_secs(1));
        let err = String::from_utf8_lossy(&err.unwrap_or_default()).into_owned();
        bail!("{program} exited with {}: {}", ended.status, tail(&err));
    }
    Ok(())
}

/// The last 300 characters.
fn tail(text: &str) -> String {
    let text: Vec<char> = text.trim().chars().collect();
    text[text.len().saturating_sub(300)..].iter().collect()
}

/// The exit status, stdout and stderr of a command that has `limit` for them.
pub fn output_within(
    command: Command,
    input: Option<&str>,
    limit: Duration,
) -> Result<(ExitStatus, String, String)> {
    let program = command.get_program().to_string_lossy().into_owned();
    let started = Instant::now();
    let ended = end_within(command, input, limit)?;
    let text = |from: Receiver<Vec<u8>>| -> Result<String> {
        let left = limit
            .saturating_sub(started.elapsed())
            .max(Duration::from_secs(1));
        // A process it left behind may keep the pipe open for hours.
        let bytes = from
            .recv_timeout(left)
            .ok()
            .with_context(|| format!("{program} ended and left its output open"))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    Ok((ended.status, text(ended.out)?, text(ended.err)?))
}

struct Ended {
    status: ExitStatus,
    out: Receiver<Vec<u8>>,
    err: Receiver<Vec<u8>>,
}

/// Its pipes are served while it runs: one that fills a pipe nobody reads, or
/// reads no stdin, would never end.
fn end_within(mut command: Command, input: Option<&str>, limit: Duration) -> Result<Ended> {
    let program = command.get_program().to_string_lossy().into_owned();
    let started = Instant::now();
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {program}"))?;
    let out = read_aside(child.stdout.take().context("no stdout")?);
    let err = read_aside(child.stderr.take().context("no stderr")?);
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        let input = input.to_owned();
        std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
    }
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Ended { status, out, err });
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            // One stuck in the kernel does not even die of that.
            std::thread::spawn(move || child.wait());
            bail!("{program} did not answer within {}s", limit.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Read a pipe to its end on a thread of its own.
fn read_aside(mut pipe: impl Read + Send + 'static) -> Receiver<Vec<u8>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = send.send(bytes);
    });
    receive
}

/// A usage command's answer.
#[derive(Debug, Clone, Deserialize)]
pub struct Usage {
    pub left: f64,
    #[serde(default)]
    pub reset: Option<i64>,
}

pub fn read_usage(pack: &PackConfig) -> Result<Usage> {
    let out = run_command(&pack.usage, None, Duration::from_secs(40))?;
    let usage: Usage = serde_json::from_str(out.trim()).with_context(|| {
        format!(
            "pack {}: the usage command prints {{\"left\": …, \"reset\": …}}",
            pack.name
        )
    })?;
    ensure!(
        (0.0..=100.0).contains(&usage.left),
        "pack {}: left {} is not a percent",
        pack.name,
        usage.left
    );
    Ok(usage)
}

/// `[[dd-]hh:]mm:ss` (ps etime) in seconds.
pub fn parse_etime(text: &str) -> Option<i64> {
    let (days, rest) = match text.split_once('-') {
        Some((days, rest)) => (days.parse::<i64>().ok()?, rest),
        None => (0, text),
    };
    let parts: Vec<i64> = rest
        .split(':')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    let seconds = match parts.as_slice() {
        [m, s] => m * 60 + s,
        [h, m, s] => h * 3600 + m * 60 + s,
        _ => return None,
    };
    Some(days * 86400 + seconds)
}

/// An agent process: `<program> … <arg> …` (the program by its file name,
/// also as the script a runtime runs).
pub fn is_agent(command: &str, agent: &AgentConfig) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    let base = |word: &str| word.rsplit('/').next().unwrap_or(word).to_owned();
    let position = match words.as_slice() {
        [first, ..] if base(first) == agent.program => 0,
        [runtime, second, ..]
            if matches!(base(runtime).as_str(), "node" | "bun" | "deno")
                && base(second) == agent.program =>
        {
            1
        }
        _ => return false,
    };
    words[position + 1..].contains(&agent.arg.as_str())
}

/// Variables `keys` of a process's environment (values of other variables
/// are never kept). macOS: `ps -E`; Linux: /proc/<pid>/environ.
fn process_env(pid: i64, keys: &[&String]) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let mut take = |pair: &str| {
        if let Some((key, value)) = pair.split_once('=')
            && keys.iter().any(|wanted| wanted.as_str() == key)
        {
            found.insert(key.to_owned(), value.to_owned());
        }
    };
    if let Ok(bytes) = std::fs::read(format!("/proc/{pid}/environ")) {
        for pair in bytes.split(|b| *b == 0) {
            take(&String::from_utf8_lossy(pair));
        }
        return found;
    }
    if let Ok(output) = Command::new("ps")
        .args(["-E", "-ww", "-o", "command=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
    {
        for word in String::from_utf8_lossy(&output.stdout).split_whitespace() {
            take(word);
        }
    }
    found
}

/// Agents running on this machine: pid, seconds running, pack, stopped.
pub fn agents(config: &Config) -> Result<Vec<(i64, i64, String, bool)>> {
    let output = Command::new("ps")
        .args(["-axww", "-o", "pid=,etime=,state=,command="])
        .output()
        .context("ps")?;
    let keys: Vec<&String> = config.packs.iter().flat_map(PackConfig::keys).collect();
    let home = std::env::var("HOME").unwrap_or_default();
    let mut found = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut words = line.split_whitespace();
        let (Some(pid), Some(etime), Some(state)) = (words.next(), words.next(), words.next())
        else {
            continue;
        };
        let command = words.collect::<Vec<_>>().join(" ");
        if !is_agent(&command, &config.agent) {
            continue;
        }
        let (Ok(pid), Some(elapsed)) = (pid.parse::<i64>(), parse_etime(etime)) else {
            continue;
        };
        let env = process_env(pid, &keys);
        let Some(pack) = pack_of(config, &env, &home) else {
            continue;
        };
        found.push((pid, elapsed, pack.to_owned(), is_stopped(state)));
    }
    Ok(found)
}

/// Whether a `ps -o state` value is a stopped process: `T` (SIGSTOP, on macOS
/// and Linux) or Linux's `t` (stopped by a tracer). It does not run, so it
/// holds no slot; `ps` adds flags after the letter (`T+`, `Ts`).
pub fn is_stopped(state: &str) -> bool {
    state.starts_with(['T', 't'])
}

/// Ask a process to end; one that is gone has ended.
pub fn terminate(pid: i64) -> Result<()> {
    // SAFETY: kill with a pid and a signal number; no memory is shared.
    let result = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    let error = std::io::Error::last_os_error();
    ensure!(
        result == 0 || error.raw_os_error() == Some(libc::ESRCH),
        "signal {pid}: {error}"
    );
    Ok(())
}

/// Stop (`pause`) or continue an agent.
pub fn signal(pid: i64, pause: bool) -> Result<()> {
    let signal = if pause { libc::SIGSTOP } else { libc::SIGCONT };
    // SAFETY: kill with a pid and a signal number; no memory is shared.
    let result = unsafe { libc::kill(pid as libc::pid_t, signal) };
    ensure!(
        result == 0,
        "signal {pid}: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

/// What a `claude -p --output-format json` result says about cost.
pub fn result_usage(text: &str) -> Result<(Option<f64>, Option<i64>)> {
    // stream-json: the last `result` line; json: the whole document.
    let value: serde_json::Value = match serde_json::from_str(text.trim()) {
        Ok(value) => value,
        Err(_) => text
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value.get("type").and_then(|kind| kind.as_str()) == Some("result"))
            .context("no result in the agent's output")?,
    };
    let usd = value
        .get("total_cost_usd")
        .and_then(serde_json::Value::as_f64);
    let tokens = value.get("usage").map(|usage| {
        [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .filter_map(|key| usage.get(*key).and_then(serde_json::Value::as_i64))
        .sum::<i64>()
    });
    Ok((usd, tokens))
}

// ---------------------------------------------------------------- commands

/// Everything a tick sees and decides.
#[derive(Debug, Serialize)]
pub struct Evaluation {
    pub at: i64,
    pub packs: Vec<PackState>,
    /// Packs whose usage could not be read: no decision for them.
    pub errors: Vec<String>,
    pub running: Vec<Running>,
    pub candidates: Vec<Candidate>,
    pub proposals: Vec<Proposal>,
    pub kinds: HashMap<String, KindHistory>,
    /// Machine limits: name, running, maximum.
    pub limits: Vec<(String, usize, usize)>,
    pub auto: bool,
}

/// Tasks the budget may start: approved, open, not yet in the queue.
fn queued(task: &WorkTask) -> bool {
    task.approved.is_some()
        && task.closed.is_none()
        && matches!(task.step.as_str(), "open" | "claimed")
}

/// Whether the budget may propose `task` (take or resume): queued, not
/// reported done by its claimant, and no agent of its own — a running one
/// works on it, a stopped one is resumed by whoever stopped it. Only an
/// agent the budget paused (`paused`) is the budget's to resume.
pub fn proposable(task: &WorkTask, done: bool, running: &[Running]) -> bool {
    queued(task)
        && !done
        && !running
            .iter()
            .any(|run| run.task == task.id && (!run.stopped || task.paused.is_none()))
}

/// Why an open proposal no longer holds, if it does not: its task closed,
/// left the queue or got an agent (take, resume), or its agent stopped
/// (pause).
pub fn stale(
    proposal: &crate::state::BudgetProposal,
    evaluation: &Evaluation,
) -> Option<&'static str> {
    match proposal.action.as_str() {
        "pause" => (!evaluation
            .running
            .iter()
            .any(|run| run.task == proposal.task && !run.stopped))
        .then_some("its agent is not running"),
        _ => (!evaluation
            .candidates
            .iter()
            .any(|candidate| candidate.task == proposal.task))
        .then_some("its task is closed, done, out of the queue or has its agent"),
    }
}

pub fn evaluate(
    store: &crate::state::Store,
    config: &Config,
    now: i64,
) -> Result<(Evaluation, Vec<BudgetTick>)> {
    let since = now - config.history_days * 86400;
    let ticks = store.budget_ticks(since)?;
    let runs = store.budget_runs(since)?;
    let found = agents(config)?;
    let tasks: HashMap<String, WorkTask> = store
        .work_tasks(false)?
        .into_iter()
        .map(|task| (task.id.clone(), task))
        .collect();
    let mut packs = Vec::new();
    let mut errors = Vec::new();
    let mut ratios = HashMap::new();
    let mut readings = Vec::new();
    for pack in &config.packs {
        let reset_rule = Reset::read(&pack.reset)?;
        let pack_ticks: Vec<&BudgetTick> =
            ticks.iter().filter(|tick| tick.pack == pack.name).collect();
        let pack_runs: Vec<&BudgetRun> = runs.iter().filter(|run| run.pack == pack.name).collect();
        let bg = background(
            &pack_ticks,
            &pack_runs,
            &reset_rule.zone,
            pack.background_per_hour,
        );
        let (ratio, learned) = pct_per_usd(
            &pack_ticks,
            &pack_runs,
            &reset_rule.zone,
            &bg,
            config.pct_per_usd,
        );
        ratios.insert(pack.name.clone(), ratio);
        match read_usage(pack) {
            Ok(usage) => readings.push((pack, reset_rule, usage, bg, ratio, learned)),
            Err(error) => errors.push(format!("{}: {error:#}", pack.name)),
        }
    }
    let kinds = kinds(
        &runs.iter().collect::<Vec<_>>(),
        &ratios,
        config.pct_per_usd,
    );
    // Running agents with the task their run was recorded for.
    let mut running = Vec::new();
    for (pid, elapsed, pack, stopped) in &found {
        let run = runs
            .iter()
            .rev()
            .find(|run| run.ended.is_none() && run.pid == Some(*pid));
        let task = run.and_then(|run| tasks.get(&run.task));
        let kind = run
            .map(|run| run.kind.clone())
            .filter(|kind| !kind.is_empty())
            .or_else(|| task.map(|task| task.kind.clone()))
            .unwrap_or_default();
        let (cost, hours) = match task {
            Some(task) => {
                let (cost, hours, _) = estimate(task, &kinds, config);
                (cost, hours)
            }
            None => {
                let history = kinds.get(&kind);
                (
                    history
                        .and_then(|kind| kind.cost)
                        .unwrap_or(config.default_estimate),
                    history
                        .and_then(|kind| kind.hours)
                        .unwrap_or(config.default_hours),
                )
            }
        };
        running.push(Running {
            pid: *pid,
            pack: run
                .map(|run| run.pack.clone())
                .filter(|pack| !pack.is_empty())
                .unwrap_or_else(|| pack.clone()),
            task: run.map(|run| run.task.clone()).unwrap_or_default(),
            kind,
            priority: priority_rank(task.map(|task| task.priority.as_str()).unwrap_or("")),
            elapsed: *elapsed,
            remaining: remaining(cost, hours, *elapsed as f64 / 3600.0),
            stopped: *stopped,
        });
    }
    let window = config.seconds(&config.hysteresis);
    let mut new_ticks = Vec::new();
    for (pack, reset_rule, usage, bg, ratio, learned) in readings {
        let computed = reset_rule.next(now);
        let reset = usage.reset.filter(|reset| *reset > now).unwrap_or(computed);
        let active: Vec<&Running> = running
            .iter()
            .filter(|run| run.pack == pack.name && !run.stopped)
            .collect();
        // An empty f64 sum is -0.0, printed as "-0.0%".
        let running_cost: f64 = active.iter().map(|run| run.remaining).sum::<f64>() + 0.0;
        let background_cost = bg.until(&reset_rule.zone, now, reset);
        let forecast = forecast(usage.left, running_cost, background_cost);
        let raw = decide(forecast, pack.reserve, config.margin);
        let history: Vec<(i64, Decision, Decision)> = ticks
            .iter()
            .filter(|tick| {
                tick.pack == pack.name && tick.at >= now - 4 * window.max(900) && tick.at < now
            })
            .filter_map(|tick| {
                Some((
                    tick.at,
                    Decision::parse(&tick.raw)?,
                    Decision::parse(&tick.decision)?,
                ))
            })
            .collect();
        let decision = settle(&history, raw, now, window);
        new_ticks.push(BudgetTick {
            pack: pack.name.clone(),
            at: now,
            left: usage.left,
            reset,
            agents: active.len() as i64,
            forecast,
            raw: raw.name().into(),
            decision: decision.name().into(),
        });
        packs.push(PackState {
            name: pack.name.clone(),
            title: pack.title().to_owned(),
            left: usage.left,
            reset,
            reset_local: tz::describe(&reset_rule.zone, reset),
            hours_left: (reset - now) as f64 / 3600.0,
            agents: active.len(),
            running: running_cost,
            background: background_cost,
            background_source: bg.source().into(),
            reserve: pack.reserve,
            forecast,
            spare: forecast - pack.reserve,
            raw,
            decision,
            pct_per_usd: ratio,
            learned,
        });
    }
    let mut proposable_tasks = Vec::new();
    // Deferred and waiting work is not the budget's to start.
    let open: HashMap<String, &WorkTask> =
        tasks.iter().map(|(id, task)| (id.clone(), task)).collect();
    for task in tasks
        .values()
        .filter(|task| queued(task) && crate::work::hold(task, &open, now).is_none())
    {
        let done = crate::work::reported_done(&store.work_events(&task.id, 20)?);
        if proposable(task, done, &running) {
            proposable_tasks.push(task);
        }
    }
    let mut candidates: Vec<Candidate> = proposable_tasks
        .into_iter()
        .map(|task| {
            let (cost, hours, source) = estimate(task, &kinds, config);
            Candidate {
                task: task.id.clone(),
                title: task.title.clone(),
                priority: priority_rank(&task.priority),
                kind: task.kind.clone(),
                estimate: cost,
                hours,
                source: source.into(),
                started: task.step == "claimed" || task.paused.is_some(),
                paused: task.paused.is_some(),
                pack: task.pack.clone(),
                created: task.created,
            }
        })
        .collect();
    candidates.sort_by_key(|a| (a.priority, !a.started, a.created));
    // Recent answers of the lead: a rejected task stays quiet a while, an
    // accepted one is not proposed again while its agent starts.
    let recent = store.budget_proposals(
        now - config
            .seconds(&config.reject_quiet)
            .max(config.seconds(&config.repeat)),
    )?;
    let quiet = |task: &str| {
        recent.iter().any(|proposal| {
            proposal.task == task
                && proposal.action != "pause"
                && match proposal.state.as_str() {
                    "rejected" => true,
                    "accepted" | "auto" => {
                        proposal.decided_at.unwrap_or(proposal.at)
                            >= now - config.seconds(&config.repeat)
                    }
                    _ => false,
                }
        })
    };
    let proposals = plan(config, &packs, &candidates, &running, &quiet);
    let limits = limit_use(&config.limits, &running)
        .into_iter()
        .map(|(limit, used)| (limit.name.clone(), used, limit.max))
        .collect();
    Ok((
        Evaluation {
            at: now,
            packs,
            errors,
            running,
            candidates,
            proposals,
            kinds,
            limits,
            auto: config.auto,
        },
        new_ticks,
    ))
}

/// A short id for a proposal the lead types back.
fn proposal_id() -> String {
    format!("bp-{:04x}", crate::exec::random16())
}

/// The lead's message: the numbers and what to do.
pub fn message(evaluation: &Evaluation, ids: &[(String, Proposal)]) -> String {
    let mut lines = vec!["citrus budget".to_owned()];
    for pack in &evaluation.packs {
        lines.push(pack_line(pack));
    }
    for error in &evaluation.errors {
        lines.push(format!("! {error}"));
    }
    for (id, proposal) in ids {
        lines.push(format!(
            "{id}: {} {} on {} — {} (citrus budget accept {id} [--as lead2] | edit {id} …)",
            proposal.action, proposal.task, proposal.pack, proposal.why
        ));
    }
    lines.join("\n") + "\n"
}

/// `9h50m` under a day, `68h` above: a reset is read in hours.
fn in_hours(hours: f64) -> String {
    if hours >= 24.0 {
        format!("{hours:.0}h")
    } else {
        crate::report::age((hours * 3600.0) as i64)
    }
}

pub fn pack_line(pack: &PackState) -> String {
    format!(
        "pack {} ({}): left {:.1}%, reset {} (in {}), running {} (~{:.1}%), background ~{:.1}% ({}), forecast {:.1}%, reserve {:.1}% → {}{}",
        pack.name,
        pack.title,
        pack.left,
        pack.reset_local,
        in_hours(pack.hours_left),
        pack.agents,
        pack.running,
        pack.background,
        pack.background_source,
        pack.forecast,
        pack.reserve,
        pack.decision.name(),
        if pack.raw == pack.decision {
            String::new()
        } else {
            format!(
                " (numbers say {}, waiting out the hysteresis)",
                pack.raw.name()
            )
        }
    )
}

/// Stop or continue the agents running `task`'s recorded runs.
pub fn signal_task(
    store: &crate::state::Store,
    task: &str,
    pause: bool,
    now: i64,
) -> Result<usize> {
    let mut count = 0;
    for run in store.budget_runs(now - 30 * 86400)? {
        if run.task == task
            && run.ended.is_none()
            && let Some(pid) = run.pid
            && crate::exec::alive(pid)
        {
            signal(pid, pause)?;
            count += 1;
        }
    }
    Ok(count)
}

/// Carry out a proposal on its task: whose turn, which pack, paused or not.
pub fn apply(
    store: &crate::state::Store,
    proposal: &crate::state::BudgetProposal,
    turn: &str,
    agent: &str,
    how: &str,
) -> Result<WorkTask> {
    let now = crate::manifest::now() as i64;
    let signalled = match proposal.action.as_str() {
        "pause" => signal_task(store, &proposal.task, true, now)?,
        "resume" => signal_task(store, &proposal.task, false, now)?,
        _ => 0,
    };
    store.work_modify(&proposal.task, agent, |task| {
        ensure!(task.closed.is_none(), "{} is closed", task.id);
        match proposal.action.as_str() {
            "pause" => {
                task.paused = Some(now);
                task.turn = "lead".into();
            }
            "resume" => {
                task.paused = None;
                task.turn = turn.into();
                task.pack = proposal.pack.clone();
            }
            _ => {
                task.turn = turn.into();
                task.pack = proposal.pack.clone();
            }
        }
        Ok(format!(
            "budget {} {}: {} on pack {} (~{:.1}%){}; {}",
            proposal.id,
            how,
            proposal.action,
            proposal.pack,
            proposal.estimate,
            if signalled > 0 {
                format!(", {signalled} agent(s) signalled")
            } else {
                String::new()
            },
            proposal.text
        ))
    })
}

/// A tick's evaluation, the proposals it made (with their ids) and the
/// message sent.
pub type Ticked = (Evaluation, Vec<(String, Proposal)>, Option<String>);

/// One tick: record the readings, close runs whose agent is gone, store and
/// send the new proposals; with `auto` carry out pauses and resumes.
pub fn tick(store: &crate::state::Store, config: &Config, dry_run: bool) -> Result<Ticked> {
    let now = crate::manifest::now() as i64;
    let (evaluation, ticks) = evaluate(store, config, now)?;
    let mut fresh = Vec::new();
    if dry_run {
        for proposal in &evaluation.proposals {
            fresh.push(("bp-dry".to_owned(), proposal.clone()));
        }
        let text = (!fresh.is_empty() || !evaluation.errors.is_empty())
            .then(|| message(&evaluation, &fresh));
        return Ok((evaluation, fresh, text));
    }
    for tick in &ticks {
        store.budget_tick_insert(tick)?;
    }
    // Runs whose agent is gone without an end: ended now, cost unknown.
    for run in store.budget_runs(now - config.history_days * 86400)? {
        if run.ended.is_none() && run.pid.is_some_and(|pid| !crate::exec::alive(pid)) {
            store.budget_run_upsert(&BudgetRun {
                ended: Some(now),
                ..run
            })?;
        }
    }
    // Open proposals that no longer hold (their task closed, was reported
    // done, got its agent): withdrawn, the lead is not asked about them.
    for old in store.budget_proposals(now - 86400)? {
        if old.state == "proposed"
            && let Some(why) = stale(&old, &evaluation)
        {
            store.budget_decide(&old.id, "withdrawn", "citrus", why)?;
        }
    }
    let recent = store.budget_proposals(now - config.seconds(&config.repeat))?;
    for proposal in &evaluation.proposals {
        let open = recent.iter().any(|old| {
            old.task == proposal.task
                && old.action == proposal.action
                && old.pack == proposal.pack
                && old.state == "proposed"
        });
        if open {
            continue;
        }
        let mut stored = crate::state::BudgetProposal {
            id: proposal_id(),
            at: now,
            action: proposal.action.clone(),
            task: proposal.task.clone(),
            pack: proposal.pack.clone(),
            estimate: proposal.estimate,
            text: proposal.why.clone(),
            state: "proposed".into(),
            decided_by: String::new(),
            decided_at: None,
            note: String::new(),
        };
        while !store.budget_proposal_insert(&stored)? {
            stored.id = proposal_id();
        }
        if config.auto && matches!(proposal.action.as_str(), "pause" | "resume") {
            apply(store, &stored, "lead", "citrus", "auto")?;
            store.budget_decide(&stored.id, "auto", "citrus", "")?;
        }
        fresh.push((stored.id.clone(), proposal.clone()));
    }
    // Proposals nobody answered for a day expire.
    for old in store.budget_proposals(now - 7 * 86400)? {
        if old.state == "proposed" && old.at < now - 86400 {
            store.budget_decide(&old.id, "expired", "citrus", "")?;
        }
    }
    let text = (!fresh.is_empty()).then(|| message(&evaluation, &fresh));
    if let Some(text) = &text
        && !config.notify.is_empty()
    {
        tell(&config.notify, text, Duration::from_secs(60)).context("notify")?;
    }
    Ok((evaluation, fresh, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3600;

    #[test]
    fn a_short_command_may_say_much_and_must_not_hang() {
        let shell = |text: &str| ["sh", "-c", text].map(str::to_owned);
        let run =
            |text: &str, seconds| run_command(&shell(text), None, Duration::from_secs(seconds));
        // More than a pipe holds.
        let much = "head -c 300000 /dev/zero | tr '\\0' x";
        assert_eq!(run(much, 30).unwrap().len(), 300_000);
        let error = run("echo why >&2; exit 3", 30).unwrap_err().to_string();
        assert!(error.contains("why"), "{error}");
        let started = Instant::now();
        assert!(run("sleep 60", 1).is_err());
        // It ended, but what it started keeps the output open.
        assert!(run("sleep 8 & echo started", 2).is_err());
        // Somebody was told all the same; one that reads no stdin is no failure.
        let long = "x".repeat(300_000);
        tell(&shell("sleep 8 & exit 0"), &long, Duration::from_secs(20)).unwrap();
        assert!(
            tell(
                &shell("cat > /dev/null; exit 1"),
                &long,
                Duration::from_secs(20)
            )
            .is_err()
        );
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    fn config() -> Config {
        serde_json::from_str(
            r#"{
              "packs": [
                {"name": "b", "usage": ["true"], "reserve": 3,
                 "reset": {"weekday": "sun", "time": "07:00", "zone": "CET-1CEST,M3.5.0,M10.5.0/3"},
                 "env": {"CLAUDE_CONFIG_DIR": "~/.claude-b"}},
                {"name": "a", "usage": ["true"], "reserve": 1,
                 "reset": {"weekday": "tue", "time": "17:00", "zone": "CET-1CEST,M3.5.0,M10.5.0/3"}}
              ],
              "limits": [{"name": "mac-heavy", "kinds": ["ios-build", "android-build"], "max": 3},
                         {"name": "build-slots", "kinds": ["server"], "max": 2}]
            }"#,
        )
        .unwrap()
    }

    fn pack(name: &str, spare: f64, hours_left: f64, decision: Decision) -> PackState {
        PackState {
            name: name.into(),
            title: name.into(),
            left: 50.0,
            reset: (hours_left * 3600.0) as i64,
            reset_local: String::new(),
            hours_left,
            agents: 0,
            running: 0.0,
            background: 0.0,
            background_source: String::new(),
            reserve: 1.0,
            forecast: spare + 1.0,
            spare,
            raw: decision,
            decision,
            pct_per_usd: 0.1,
            learned: false,
        }
    }

    fn candidate(task: &str, priority: &str, kind: &str, estimate: f64, hours: f64) -> Candidate {
        Candidate {
            task: task.into(),
            title: task.into(),
            priority: priority_rank(priority),
            kind: kind.into(),
            estimate,
            hours,
            source: "given".into(),
            started: false,
            paused: false,
            pack: String::new(),
            created: 0,
        }
    }

    fn running(task: &str, pack: &str, kind: &str, priority: &str) -> Running {
        Running {
            pid: 1,
            pack: pack.into(),
            task: task.into(),
            kind: kind.into(),
            priority: priority_rank(priority),
            elapsed: 600,
            remaining: 2.0,
            stopped: false,
        }
    }

    fn tick(pack: &str, at: i64, left: f64, agents: i64) -> BudgetTick {
        BudgetTick {
            pack: pack.into(),
            at,
            left,
            reset: 100 * HOUR,
            agents,
            forecast: 0.0,
            raw: "hold".into(),
            decision: "hold".into(),
        }
    }

    #[test]
    fn decisions_follow_the_reserve_and_margin() {
        assert_eq!(decide(10.0, 3.0, 3.0), Decision::Take);
        assert_eq!(decide(6.0, 3.0, 3.0), Decision::Hold);
        assert_eq!(decide(3.0, 3.0, 3.0), Decision::Hold);
        assert_eq!(decide(2.9, 3.0, 3.0), Decision::Stop);
        assert_eq!(decide(-1.0, 0.0, 3.0), Decision::Stop);
        assert_eq!(forecast(40.0, 6.0, 9.0), 25.0);
    }

    #[test]
    fn a_decision_changes_after_it_held_for_the_window() {
        let window = 30 * 60;
        let (take, hold, stop) = (Decision::Take, Decision::Hold, Decision::Stop);
        // No history: the numbers decide.
        assert_eq!(settle(&[], stop, 0, window), stop);
        // Same as before: kept.
        assert_eq!(settle(&[(0, take, take)], take, 900, window), take);
        // A new reading once: the old decision stays.
        assert_eq!(settle(&[(0, take, take)], stop, 900, window), take);
        // It held 15 minutes: not yet.
        let history = [(0, take, take), (900, stop, take)];
        assert_eq!(settle(&history, stop, 1800, window), take);
        // It held 30 minutes: now.
        let history = [(0, take, take), (900, stop, take), (1800, stop, take)];
        assert_eq!(settle(&history, stop, 2700, window), stop);
        // A flap in between restarts the clock.
        let history = [(0, stop, take), (900, hold, take), (1800, stop, take)];
        assert_eq!(settle(&history, stop, 2700, window), take);
    }

    #[test]
    fn background_by_hour_from_quiet_windows_only() {
        let zone = Zone::Fixed(0);
        // Two days, quiet: 0.5%/h at 03:00, 2%/h at 10:00.
        let mut ticks = Vec::new();
        for day in 0..2 {
            let base = day * 24 * HOUR;
            ticks.push(tick("b", base + 3 * HOUR, 80.0, 0));
            ticks.push(tick("b", base + 4 * HOUR, 79.5, 0));
            ticks.push(tick("b", base + 10 * HOUR, 70.0, 0));
            ticks.push(tick("b", base + 11 * HOUR, 68.0, 0));
        }
        // A busy window (an agent ran) is left out.
        ticks.push(tick("b", 60 * HOUR, 60.0, 1));
        ticks.push(tick("b", 61 * HOUR, 40.0, 1));
        let refs: Vec<&BudgetTick> = ticks.iter().collect();
        let bg = background(&refs, &[], &zone, 0.3);
        assert_eq!(bg.rate(3), 0.5);
        assert_eq!(bg.rate(10), 2.0);
        // An hour without samples: the overall mean.
        assert!((bg.rate(20) - 1.25).abs() < 1e-9);
        assert_eq!(bg.source(), "history by hour");
        // From 02:30 to 04:30: half an hour at 02 (overall), an hour at 03, half at 04 (overall).
        let until = bg.until(&zone, 2 * HOUR + 1800, 4 * HOUR + 1800);
        assert!((until - (0.625 + 0.5 + 0.625)).abs() < 1e-9, "{until}");
        // No history: the configured rate.
        let none = background(&[], &[], &zone, 0.3);
        assert_eq!(none.rate(5), 0.3);
        assert_eq!(none.source(), "configured");
    }

    #[test]
    fn the_cost_ratio_comes_from_busy_windows_beyond_background() {
        let zone = Zone::Fixed(0);
        let ticks = [tick("a", 0, 50.0, 1), tick("a", HOUR, 45.0, 1)];
        let refs: Vec<&BudgetTick> = ticks.iter().collect();
        let run = BudgetRun {
            id: "r1".into(),
            task: "t-x".into(),
            pack: "a".into(),
            kind: "server".into(),
            pid: None,
            started: 0,
            ended: Some(HOUR),
            usd: Some(20.0),
            tokens: None,
            exit: Some(0),
        };
        let bg = Background {
            by_hour: vec![None; 24],
            overall: None,
            fallback: 1.0,
        };
        // 5% used, 1% background: 4% for 20 USD.
        let (ratio, learned) = pct_per_usd(&refs, &[&run], &zone, &bg, 0.1);
        assert!(learned);
        assert!((ratio - 0.2).abs() < 1e-9);
        let history = kinds(&[&run], &HashMap::from([("a".to_owned(), ratio)]), 0.1);
        let server = &history["server"];
        assert!((server.cost.unwrap() - 4.0).abs() < 1e-9);
        assert_eq!(server.hours, Some(1.0));
        // A task's estimate: given first, then history, then the default.
        let mut task = work_task("t-y");
        task.kind = "server".into();
        let config = config();
        assert_eq!(estimate(&task, &history, &config).2, "history");
        task.estimate = Some(2.5);
        assert_eq!(estimate(&task, &history, &config).0, 2.5);
        task.kind = "text".into();
        task.estimate = None;
        assert_eq!(estimate(&task, &history, &config), (5.0, 1.5, "default"));
    }

    #[test]
    fn resets_read_in_hours() {
        assert_eq!(in_hours(68.4), "68h");
        assert_eq!(in_hours(9.5), "9h30m");
    }

    #[test]
    fn running_tasks_keep_a_fifth_of_their_cost() {
        assert_eq!(remaining(10.0, 2.0, 0.0), 10.0);
        assert_eq!(remaining(10.0, 2.0, 1.0), 5.0);
        assert_eq!(remaining(10.0, 2.0, 5.0), 2.0);
    }

    fn work_task(id: &str) -> WorkTask {
        WorkTask {
            id: id.into(),
            title: id.into(),
            card: String::new(),
            step: "open".into(),
            turn: "lead".into(),
            claimed_by: String::new(),
            lease: 7200,
            units: String::new(),
            agent: "test".into(),
            created: 0,
            updated: 0,
            closed: None,
            approved: Some(0),
            priority: String::new(),
            kind: String::new(),
            estimate: None,
            pack: String::new(),
            paused: None,
            deferred: None,
            deferred_reason: String::new(),
            deferred_until: None,
            after: String::new(),
        }
    }

    #[test]
    fn held_done_closed_and_landed_work_is_not_proposed() {
        let open = work_task("t-open");
        assert!(proposable(&open, false, &[]));
        // Reported done by its claimant: the lead closes it.
        assert!(!proposable(&open, true, &[]));
        let mut closed = work_task("t-closed");
        closed.step = "closed".into();
        closed.closed = Some(1);
        assert!(!proposable(&closed, false, &[]));
        for step in ["in-queue", "merged", "released", "verified"] {
            let mut landed = work_task("t-landed");
            landed.step = step.into();
            assert!(!proposable(&landed, false, &[]), "{step}");
        }
        let mut unapproved = work_task("t-idea");
        unapproved.approved = None;
        assert!(!proposable(&unapproved, false, &[]));
        // Its agent runs, or someone stopped it: no second agent.
        let mut claimed = work_task("t-held");
        claimed.step = "claimed".into();
        let mut agent = running("t-held", "a", "text", "owner");
        assert!(!proposable(&claimed, false, std::slice::from_ref(&agent)));
        agent.stopped = true;
        assert!(!proposable(&claimed, false, std::slice::from_ref(&agent)));
        // The budget paused it: resuming it is the budget's to propose.
        claimed.paused = Some(1);
        assert!(proposable(&claimed, false, std::slice::from_ref(&agent)));
        agent.stopped = false;
        assert!(!proposable(&claimed, false, &[agent]));
    }

    #[test]
    fn a_done_report_stands_until_someone_moves_the_task() {
        let event = |text: &str| crate::state::WorkEvent {
            at: 0,
            agent: "test".into(),
            step: "open".into(),
            turn: "lead".into(),
            text: text.into(),
        };
        let done = vec![event("opened: x"), event("done: summary written")];
        assert!(crate::work::reported_done(&done));
        let mut answered = done.clone();
        answered.push(event("budget bp-1a2b rejected by lead"));
        assert!(crate::work::reported_done(&answered));
        let mut claimed = done;
        claimed.push(event("claimed by lead2 (lease 2h00m)"));
        assert!(!crate::work::reported_done(&claimed));
        assert!(!crate::work::reported_done(&[]));
    }

    #[test]
    fn started_work_goes_first_then_priority() {
        let config = config();
        let packs = [pack("a", 40.0, 60.0, Decision::Take)];
        let mut started = candidate("t-started", "plan", "text", 2.0, 1.0);
        started.started = true;
        let candidates = [
            candidate("t-plan", "plan", "text", 2.0, 1.0),
            started,
            candidate("t-owner", "owner", "text", 2.0, 1.0),
            candidate("t-later", "later", "text", 2.0, 1.0),
        ];
        let proposals = plan(&config, &packs, &candidates, &[], &|_| false);
        let order: Vec<&str> = proposals.iter().map(|p| p.task.as_str()).collect();
        // Nothing new of its priority or lower while begun work waits; more
        // urgent new work goes ahead of it.
        assert_eq!(order, ["t-owner", "t-started"]);
        let fresh = &candidates[..1]
            .iter()
            .chain(&candidates[2..3])
            .cloned()
            .collect::<Vec<_>>();
        let proposals = plan(&config, &packs, fresh, &[], &|_| false);
        let order: Vec<&str> = proposals.iter().map(|p| p.task.as_str()).collect();
        assert_eq!(order, ["t-owner", "t-plan"]);
        // A rejected one stays quiet.
        let proposals = plan(&config, &packs, fresh, &[], &|task| task == "t-owner");
        assert_eq!(proposals.len(), 1);
    }

    #[test]
    fn later_needs_room_and_tasks_must_fit() {
        let config = config();
        let packs = [pack("a", 5.0, 60.0, Decision::Take)];
        let candidates = [
            candidate("t-later", "later", "text", 1.0, 1.0),
            candidate("t-big", "plan", "text", 6.0, 1.0),
            candidate("t-long", "plan", "text", 1.0, 80.0),
        ];
        assert!(plan(&config, &packs, &candidates, &[], &|_| false).is_empty());
        // Room for later work.
        let packs = [pack("a", 20.0, 60.0, Decision::Take)];
        let tasks: Vec<String> = plan(&config, &packs, &candidates, &[], &|_| false)
            .into_iter()
            .map(|p| p.task)
            .collect();
        assert_eq!(tasks, ["t-big", "t-later"]);
        // Hold and stop take nothing.
        for decision in [Decision::Hold, Decision::Stop] {
            let packs = [pack("a", 20.0, 60.0, decision)];
            assert!(
                plan(&config, &packs, &candidates[..2], &[], &|_| false)
                    .iter()
                    .all(|p| p.action == "pause")
            );
        }
    }

    #[test]
    fn small_work_burns_the_pack_resetting_first_large_work_the_other() {
        let config = config();
        // b resets in 10 h, a in 70 h.
        let packs = [
            pack("b", 30.0, 10.0, Decision::Take),
            pack("a", 30.0, 70.0, Decision::Take),
        ];
        let small = candidate("t-small", "plan", "text", 2.0, 2.0);
        let large = candidate("t-large", "plan", "server", 10.0, 3.0);
        let proposals = plan(
            &config,
            &packs,
            &[small.clone(), large.clone()],
            &[],
            &|_| false,
        );
        let on = |task: &str| {
            proposals
                .iter()
                .find(|p| p.task == task)
                .map(|p| p.pack.clone())
        };
        assert_eq!(on("t-small").as_deref(), Some("b"));
        assert_eq!(on("t-large").as_deref(), Some("a"));
        // The last two hours of b: short small work only, no large.
        let packs = [
            pack("b", 30.0, 1.5, Decision::Take),
            pack("a", 0.0, 70.0, Decision::Hold),
        ];
        let short = candidate("t-short", "plan", "text", 2.0, 1.0);
        let proposals = plan(&config, &packs, &[large, small, short], &[], &|_| false);
        let tasks: Vec<&str> = proposals.iter().map(|p| p.task.as_str()).collect();
        assert_eq!(tasks, ["t-short"]);
        // A task pinned to a pack goes nowhere else.
        let mut pinned = candidate("t-pinned", "plan", "text", 2.0, 1.0);
        pinned.pack = "a".into();
        let packs = [
            pack("b", 30.0, 10.0, Decision::Take),
            pack("a", 30.0, 70.0, Decision::Take),
        ];
        assert_eq!(
            plan(&config, &packs, &[pinned], &[], &|_| false)[0].pack,
            "a"
        );
    }

    #[test]
    fn machine_limits_count_running_and_proposed_work() {
        let config = config();
        let packs = [pack("a", 90.0, 60.0, Decision::Take)];
        let busy = [
            running("t-1", "a", "ios-build", "plan"),
            running("t-2", "a", "android-build", "plan"),
            running("t-3", "a", "server", "plan"),
        ];
        let candidates = [
            candidate("t-ios", "owner", "ios-build", 2.0, 1.0),
            candidate("t-ios2", "owner", "ios-build", 2.0, 1.0),
            candidate("t-srv", "plan", "server", 2.0, 1.0),
            candidate("t-srv2", "plan", "server", 2.0, 1.0),
            candidate("t-txt", "later", "text", 2.0, 1.0),
        ];
        let tasks: Vec<String> = plan(&config, &packs, &candidates, &busy, &|_| false)
            .into_iter()
            .map(|p| p.task)
            .collect();
        // One more heavy (2 of 3 run), one more build slot (1 of 2 runs).
        assert_eq!(tasks, ["t-ios", "t-srv", "t-txt"]);
        // A stopped agent does not hold a slot.
        let mut stopped = busy.clone();
        stopped[0].stopped = true;
        let tasks: Vec<String> = plan(&config, &packs, &candidates, &stopped, &|_| false)
            .into_iter()
            .map(|p| p.task)
            .collect();
        assert_eq!(tasks, ["t-ios", "t-ios2", "t-srv"]);
    }

    #[test]
    fn a_stopped_pack_pauses_its_lowest_priority_task() {
        let config = config();
        let packs = [pack("b", -2.0, 10.0, Decision::Stop)];
        let busy = [
            running("t-owner", "b", "text", "owner"),
            running("t-later", "b", "text", "later"),
            running("t-other", "a", "text", "later"),
        ];
        let proposals = plan(&config, &packs, &[], &busy, &|_| false);
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0].action, "pause");
        assert_eq!(proposals[0].task, "t-later");
        // A paused task comes back as resume, before new work of its
        // priority; new owner work does not wait behind it.
        let mut paused = candidate("t-later", "later", "text", 2.0, 1.0);
        paused.started = true;
        paused.paused = true;
        let packs = [pack("b", 30.0, 10.0, Decision::Take)];
        let proposals = plan(
            &config,
            &packs,
            &[
                candidate("t-new", "owner", "text", 1.0, 1.0),
                candidate("t-new-later", "later", "text", 1.0, 1.0),
                paused,
            ],
            &[],
            &|_| false,
        );
        let actions: Vec<(&str, &str)> = proposals
            .iter()
            .map(|p| (p.action.as_str(), p.task.as_str()))
            .collect();
        assert_eq!(actions, [("take", "t-new"), ("resume", "t-later")]);
    }

    #[test]
    fn a_paused_agent_holds_no_slot_and_no_owner_task() {
        // 01.12: two agents paused for hours kept an owner task from starting.
        let config = config();
        let packs = [pack("a", 90.0, 60.0, Decision::Take)];
        let mut busy = [
            running("t-paused", "a", "server", "plan"),
            running("t-run", "a", "server", "plan"),
        ];
        busy[0].stopped = true;
        let mut paused = candidate("t-paused", "plan", "server", 2.0, 1.0);
        paused.started = true;
        paused.paused = true;
        let candidates = [paused, candidate("t-owner", "owner", "server", 2.0, 1.0)];
        let used = |running: &[Running]| -> Vec<usize> {
            limit_use(&config.limits, running)
                .into_iter()
                .map(|(_, used)| used)
                .collect()
        };
        // Stopped: build-slots counts only the running agent, and the owner
        // task takes the free slot ahead of the paused one's resume.
        assert_eq!(used(&busy), [0, 1]);
        let proposals = plan(&config, &packs, &candidates, &busy, &|_| false);
        let tasks: Vec<&str> = proposals.iter().map(|p| p.task.as_str()).collect();
        assert_eq!(tasks, ["t-owner"]);
        // Continued: it holds its slot again, and nothing more fits.
        busy[0].stopped = false;
        assert_eq!(used(&busy), [0, 2]);
        assert!(plan(&config, &packs, &candidates[1..], &busy, &|_| false).is_empty());
    }

    #[test]
    fn stopped_processes_by_their_ps_state() {
        // macOS and Linux `ps -o state`: T stopped (+ flags), t traced.
        for state in ["T", "T+", "Ts", "TN", "t"] {
            assert!(is_stopped(state), "{state}");
        }
        for state in ["R", "R+", "S", "Ss+", "U", "D", "I", "Z", ""] {
            assert!(!is_stopped(state), "{state}");
        }
    }

    #[test]
    fn agents_and_their_packs() {
        let config = config();
        let agent = AgentConfig::default();
        assert!(is_agent("claude -p --model opus", &agent));
        assert!(is_agent("/usr/local/bin/node /opt/bin/claude -p", &agent));
        assert!(!is_agent("claude --resume x", &agent));
        assert!(!is_agent("grep claude -p", &agent));
        assert_eq!(parse_etime("05:07"), Some(307));
        assert_eq!(parse_etime("1-02:00:00"), Some(93600));
        assert_eq!(parse_etime("x"), None);
        let b = HashMap::from([(
            "CLAUDE_CONFIG_DIR".to_owned(),
            "/home/u/.claude-b/".to_owned(),
        )]);
        assert_eq!(pack_of(&config, &b, "/home/u"), Some("b"));
        let other = HashMap::from([(
            "CLAUDE_CONFIG_DIR".to_owned(),
            "/home/u/.claude-c".to_owned(),
        )]);
        assert_eq!(pack_of(&config, &other, "/home/u"), Some("a"));
        assert_eq!(pack_of(&config, &HashMap::new(), "/home/u"), Some("a"));
    }

    #[test]
    fn agent_results_give_their_cost() {
        let json = r#"{"type":"result","total_cost_usd":1.25,"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100}}"#;
        assert_eq!(result_usage(json).unwrap(), (Some(1.25), Some(115)));
        let stream = format!("{{\"type\":\"system\"}}\n{json}\n");
        assert_eq!(result_usage(&stream).unwrap(), (Some(1.25), Some(115)));
        assert!(result_usage("plain text").is_err());
    }

    #[test]
    fn the_configuration_reads() {
        let config = config();
        config.validate().unwrap();
        assert_eq!(config.margin, 3.0);
        assert_eq!(config.packs[0].reserve, 3.0);
        assert!(serde_json::from_str::<Config>(r#"{"packs": [], "typo": 1}"#).is_err());
        assert_eq!(priority_rank(""), 2);
        assert_eq!(priority_rank("owner"), 0);
        assert!(check_priority("urgent").is_err());
    }
}
