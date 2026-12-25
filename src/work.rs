//! Tracked work (`citrus work new/claim/report/link/verify/close/show`,
//! `citrus works`): one piece of agent work from an owner-hub card to a
//! verified release.
//!
//! A task holds a step (open → claimed → in-queue → merged → released →
//! verified → closed) and whose turn it is (owner, lead, lead2, agent,
//! citrus). People move it with commands, each under a row lock; Citrus moves
//! it forward on what it already knows — the queue entries (`citrus queue add
//! --task`) and the releases linked to it — only if nobody moved it since it
//! was read. `citrus works --stuck` names the work nobody moves.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};

use crate::error::{Context as _, Result, bail, ensure};
use serde::Serialize;

use crate::exec::Context;
use crate::manifest::now;
use crate::state::{Release, Store, WorkEvent, WorkLink, WorkTask};

pub const STEPS: [&str; 7] = [
    "open", "claimed", "in-queue", "merged", "released", "verified", "closed",
];
pub const TURNS: [&str; 5] = ["owner", "lead", "lead2", "agent", "citrus"];
/// A claim survives this much silence unless `--lease` says otherwise.
pub const DEFAULT_LEASE: i64 = 2 * 3600;

pub fn step_rank(step: &str) -> usize {
    STEPS.iter().position(|name| *name == step).unwrap_or(0)
}

/// `90`, `90s`, `15m`, `2h`, `1d` in seconds.
pub fn parse_duration(text: &str) -> Result<i64> {
    let text = text.trim();
    let wrong = || crate::error::anyhow!("a duration is a number with s, m, h or d: {text}");
    let (number, unit) = match text.find(|c: char| !c.is_ascii_digit()) {
        Some(at) => text.split_at(at),
        None => (text, "s"),
    };
    let value: i64 = number.parse().map_err(|_| wrong())?;
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => bail!(wrong()),
    };
    value.checked_mul(scale).ok_or_else(wrong)
}

pub fn check_turn(turn: &str) -> Result<()> {
    ensure!(
        TURNS.contains(&turn),
        "a turn is one of {}, not {turn}",
        TURNS.join(", ")
    );
    Ok(())
}

/// Whose turn a claim by `who` makes it: a lead or the owner by name, else an agent.
pub fn turn_of(who: &str) -> &str {
    match who {
        "owner" | "lead" | "lead2" => who,
        _ => "agent",
    }
}

/// Whose turn a `work report` without `--turn` leaves: lead2's work stays
/// lead2's (its own notes and the lead's alike: a note hands nothing on —
/// 09.12, 43 of lead2's tasks bounced to the lead in a week and fell out of
/// lead2's nudges); any other turn returns to the lead.
pub fn report_turn(current: &str) -> &'static str {
    match current {
        "lead2" => "lead2",
        _ => "lead",
    }
}

/// A short single-line name: a claimant, a card, a branch.
pub fn check_name(what: &str, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty()
            && value.chars().count() <= 64
            && !value.chars().any(|c| c.is_whitespace() || c.is_control()),
        "{what} is a short name without spaces: {value:?}"
    );
    Ok(())
}

/// A GitHub issue as a task links it: `owner/repo#12`.
pub fn check_issue(value: &str) -> Result<()> {
    let valid = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
    };
    let ok = value.split_once('#').is_some_and(|(repo, number)| {
        repo.split_once('/')
            .is_some_and(|(owner, name)| valid(owner) && valid(name))
            && !number.is_empty()
            && number.len() <= 9
            && number.bytes().all(|c| c.is_ascii_digit())
            && !number.starts_with('0')
    });
    ensure!(ok, "an issue is owner/repo#number: {value:?}");
    Ok(())
}

/// The issues a pull request body closes (`Closes #12`, `fixes owner/repo#3`,
/// `Resolves https://github.com/owner/repo/issues/4`), as `owner/repo#N`;
/// a bare `#N` is on `repo`.
pub fn closing_issues(body: &str, repo: &str) -> Vec<String> {
    const KEYWORDS: [&str; 9] = [
        "close", "closes", "closed", "fix", "fixes", "fixed", "resolve", "resolves", "resolved",
    ];
    let words: Vec<&str> = body.split_whitespace().collect();
    let mut found = Vec::new();
    for pair in words.windows(2) {
        let keyword = pair[0].trim_end_matches(':').to_ascii_lowercase();
        if !KEYWORDS.contains(&keyword.as_str()) {
            continue;
        }
        let target = pair[1].trim_end_matches(['.', ',', ';', ')']);
        let issue = if let Some(number) = target.strip_prefix('#') {
            format!("{repo}#{number}")
        } else if let Some(rest) = target.strip_prefix("https://github.com/") {
            match rest.split('/').collect::<Vec<_>>()[..] {
                [owner, name, "issues", number] => format!("{owner}/{name}#{number}"),
                _ => continue,
            }
        } else {
            target.to_owned()
        };
        if check_issue(&issue).is_ok() && !found.contains(&issue) {
            found.push(issue);
        }
    }
    found
}

/// What outside us a deferred task waits for (OD-496: a deadline is now, a
/// later day only for an outside reason named at once).
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Because {
    /// Apple: a review, a build in processing.
    Apple,
    /// Google: a review, a verification.
    Google,
    /// A bank or a payment provider.
    Bank,
    /// A limit of a platform (Telegram, GitHub, an ad network).
    PlatformLimit,
    /// The owner's answer to a question already asked.
    OwnerAnswer,
    /// A client's answer to a question already asked.
    ClientAnswer,
    /// Something else outside us: name it.
    External,
    /// For the dispatcher: the session holding the task sleeps until then.
    #[value(hide = true)]
    Sleep,
    /// For the board sync: a date someone set on the GitHub board.
    #[value(hide = true)]
    BoardDate,
}

/// The reason a task is put off for as it is kept (`kind: reason`), or why it
/// cannot be. A time later today needs no kind.
pub fn put_off(
    because: Option<Because>,
    reason: &str,
    until: Option<i64>,
    at: i64,
    zone: &crate::tz::Zone,
) -> Result<String> {
    use clap::ValueEnum;
    let reason = reason.trim();
    let day = |time: i64| zone.local(time).div_euclid(86400);
    let Some(because) = because else {
        ensure!(
            until.is_some_and(|until| day(until) == day(at)),
            "a task is put off past today only for a reason outside us: --because apple, google, bank, platform-limit, owner-answer, client-answer or external. Our queue, load or spare time is no reason: do it now, or `citrus work wait <task> --after <other>` for another task"
        );
        return Ok(reason.to_owned());
    };
    let ours = |word: &&str| {
        ["очеред", "нагрузк"]
            .iter()
            .any(|own| word.starts_with(own))
            || ["queue", "load"].contains(word)
    };
    let lower = reason.to_lowercase();
    if because == Because::External
        && let Some(word) = lower.split(|c: char| !c.is_alphanumeric()).find(ours)
    {
        bail!(
            "«{word}» is ours, not an outside reason: do it now, or `citrus work wait <task> --after <other>` for another task"
        );
    }
    ensure!(
        until.is_some() || !matches!(because, Because::Sleep | Because::BoardDate),
        "say until when: --until"
    );
    let kind = because.to_possible_value().context("a kind has a name")?;
    Ok(format!("{}: {reason}", kind.get_name()))
}

pub fn check_text(value: &str) -> Result<()> {
    ensure!(
        value.chars().count() <= 2000
            && !value
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != '\t'),
        "a task's text holds at most 2000 characters"
    );
    Ok(())
}

/// A title is one line.
pub fn check_title(value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "a task has a title");
    ensure!(
        value.chars().count() <= 200 && !value.chars().any(char::is_control),
        "a task's title is one line of at most 200 characters"
    );
    Ok(())
}

/// A new id: the given slug (`t-` added) or `t-<utc>-<random>`.
pub fn new_id(given: Option<&str>) -> Result<String> {
    let Some(given) = given else {
        return Ok(format!(
            "t-{}-{:04x}",
            crate::report::compact_utc(now()),
            crate::exec::random16()
        ));
    };
    let id = if given.starts_with("t-") {
        given.to_owned()
    } else {
        format!("t-{given}")
    };
    ensure!(
        id.len() <= 64
            && id.len() > 2
            && id
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && !id.ends_with('-'),
        "a task id is a short lowercase slug: {id}"
    );
    Ok(id)
}

pub fn units_of(task: &WorkTask) -> Vec<String> {
    task.units
        .split(',')
        .map(str::trim)
        .filter(|unit| !unit.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn add_units(task: &mut WorkTask, units: impl IntoIterator<Item = String>) {
    let mut all = units_of(task);
    for unit in units {
        if !all.contains(&unit) {
            all.push(unit);
        }
    }
    task.units = all.join(",");
}

/// What Citrus knows of a task from its links: the merges and releases.
#[derive(Debug, Default, Serialize)]
pub struct Progress {
    /// Base commits carrying its queue entries, with the time they landed.
    pub merged: Vec<(String, i64)>,
    /// A linked entry still waits or is checked.
    pub queued: bool,
    /// Linked entries, none landed and none waiting: each failed, conflicted
    /// or was cancelled (`entry state`).
    pub queue_failed: Vec<String>,
    /// A linked entry asked for releases the queue still runs.
    pub releasing: bool,
    /// Units with a passed release of the change.
    pub released: BTreeSet<String>,
    /// Units whose passed release ran a verify or postcheck step.
    pub verified: BTreeSet<String>,
    /// Releases that ended without passing (and no later one passed).
    pub failed: Vec<String>,
    /// A linked release has not ended.
    pub release_running: bool,
    /// When the last release passed.
    pub released_at: Option<i64>,
    /// Units the task must reach: its own and those its entries asked for.
    pub due: Vec<String>,
    /// Its links, read once (with the releases linked while reading).
    #[serde(skip)]
    pub links: Vec<WorkLink>,
}

/// Answers of `git merge-base --is-ancestor` within one command: many tasks
/// ask about the same merges and releases (keyed by schema, merge, commit).
pub type Ancestry = RefCell<HashMap<(String, String, String), bool>>;

/// A queue entry or release of another repository's schema, as a task on
/// this board links it: `q-…@citrus_…`.
pub fn foreign(id: &str, schema: &str) -> String {
    format!("{id}@{schema}")
}

/// The id a link names and the schema it lives in, when not the board's.
pub fn split_link(value: &str) -> (&str, Option<&str>) {
    match value.rsplit_once('@') {
        Some((id, schema)) if schema.starts_with("citrus_") && !id.is_empty() => (id, Some(schema)),
        _ => (value, None),
    }
}

/// `citrus_… <git dir>`: where the merges of a schema's queue can be asked
/// about on this machine.
pub fn repo_link(schema: &str, git_dir: &std::path::Path) -> String {
    format!("{schema} {}", git_dir.display())
}

/// The stores a task's links live in: the board, this repository's own and
/// those of other repositories feeding the board (`#![work_board]`).
struct Stores<'a> {
    board: &'a Store,
    own: &'a Store,
    foreign: HashMap<String, Store>,
    /// Git directories of schemas, from `repo` links.
    repos: HashMap<String, String>,
}

impl Stores<'_> {
    fn of(&self, schema: Option<&str>) -> &Store {
        match schema {
            None => self.board,
            Some(schema) if schema == self.board.schema => self.board,
            Some(schema) if schema == self.own.schema => self.own,
            Some(schema) => self.foreign.get(schema).unwrap_or(self.board),
        }
    }

    /// How the board links an id of `store`.
    fn value(&self, store: &Store, id: &str) -> String {
        if std::ptr::eq(store, self.board) || store.schema == self.board.schema {
            id.to_owned()
        } else {
            foreign(id, &store.schema)
        }
    }
}

/// A release proves its result when one of its steps verifies it, or when it
/// applied a deployed environment (an apply ends with `verify`).
pub fn verifies(store: &Store, release: &Release) -> Result<bool> {
    let steps = store.release_steps(&release.id)?;
    if steps
        .iter()
        .any(|step| step.state == "passed" && verify_step(&step.name))
    {
        return Ok(true);
    }
    if release.kind == "release" && !release.environment.is_empty() {
        return Ok(store
            .passed_apply(&release.environment, &release.commit, release.started)?
            .is_some());
    }
    Ok(false)
}

/// `verify`, `postcheck`, `smoke-postcheck`, `verify:http`…
pub fn verify_step(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.split([':', '-', '_'])
        .any(|part| matches!(part, "verify" | "postcheck"))
}

/// A release that counts for its unit: passed, or still on its way. Its
/// state is read as stored: whether its worker lives is known only on the
/// machine that runs it (`citrus release show` there settles it).
fn covers(release: &Release) -> bool {
    matches!(release.state.as_str(), "passed" | "running" | "queued")
}

/// What the task's links prove; links the releases its merges led to.
/// Entries and releases of other repositories (`#![work_board]`) are read in
/// their own schemas.
pub fn progress(context: &Context, task: &WorkTask, ancestry: &Ancestry) -> Result<Progress> {
    let board = context.board()?;
    let mut progress = Progress {
        due: units_of(task),
        ..Progress::default()
    };
    let mut links = board.work_links(&task.id)?;
    let mut stores = Stores {
        board,
        own: &context.store,
        foreign: HashMap::new(),
        repos: HashMap::new(),
    };
    for link in &links {
        if link.kind == "repo"
            && let Some((schema, dir)) = link.value.split_once(' ')
        {
            stores.repos.insert(schema.to_owned(), dir.to_owned());
        }
        if let (_, Some(schema)) = split_link(&link.value)
            && schema != board.schema
            && schema != context.store.schema
            && !stores.foreign.contains_key(schema)
        {
            let store = Store::open_schema(&crate::state::database_url()?, schema)?;
            stores.foreign.insert(schema.to_owned(), store);
        }
    }
    let stores = stores;
    let link_release = |links: &mut Vec<WorkLink>, value: String| -> Result<()> {
        if !links
            .iter()
            .any(|link| link.kind == "release" && link.value == value)
        {
            board.work_link(&task.id, "release", &value)?;
            links.push(WorkLink {
                kind: "release".into(),
                value,
                added: now() as i64,
            });
        }
        Ok(())
    };
    let queue: Vec<String> = links
        .iter()
        .filter(|link| link.kind == "queue")
        .map(|link| link.value.clone())
        .collect();
    // The schema of each merge and of each due unit an entry asked for.
    let mut merged_in: Vec<String> = Vec::new();
    let mut unit_in: HashMap<String, String> = HashMap::new();
    let mut entries = 0;
    let mut failed_entries = Vec::new();
    for value in &queue {
        let (id, schema) = split_link(value);
        let store = stores.of(schema);
        let Some(entry) = store.queue_entry(id)? else {
            continue;
        };
        entries += 1;
        for (unit, _) in entry.release_units() {
            if !progress.due.contains(&unit) {
                progress.due.push(unit.clone());
            }
            unit_in.entry(unit).or_insert_with(|| store.schema.clone());
        }
        if entry.landed() && !entry.merged.is_empty() {
            progress
                .merged
                .push((entry.merged.clone(), entry.ended.unwrap_or(entry.updated)));
            merged_in.push(store.schema.clone());
            for (_, id) in entry.started() {
                if !id.starts_with("error:") {
                    link_release(&mut links, stores.value(store, &id))?;
                }
            }
        } else if matches!(entry.state.as_str(), "queued" | "checking") {
            progress.queued = true;
        } else {
            failed_entries.push(format!("{} {}", entry.id, entry.state));
        }
        if entry.state == "releasing" {
            progress.releasing = true;
        }
    }
    if entries > 0 && progress.merged.is_empty() && !progress.queued {
        progress.queue_failed = failed_entries;
    }
    // A due unit released later (by hand, from a newer base) still counts:
    // a release whose commit carries every merge of the task in its repository.
    if !progress.merged.is_empty() && !progress.due.is_empty() {
        let linked: Vec<Release> = links
            .iter()
            .filter(|link| link.kind == "release")
            .filter_map(|link| {
                let (id, schema) = split_link(&link.value);
                stores.of(schema).release(id).ok().flatten()
            })
            .collect();
        for unit in &progress.due {
            if linked
                .iter()
                .any(|release| release.unit == *unit && covers(release))
            {
                continue;
            }
            // The repository an entry asked the unit of, else each that merged.
            let mut schemas: Vec<&str> = merged_in.iter().map(String::as_str).collect();
            if let Some(schema) = unit_in.get(unit) {
                schemas.retain(|known| *known == schema.as_str());
            }
            schemas.sort_unstable();
            schemas.dedup();
            'found: for schema in schemas {
                let store = stores.of(Some(schema));
                let merges: Vec<(String, i64)> = progress
                    .merged
                    .iter()
                    .zip(&merged_in)
                    .filter(|(_, merged)| *merged == schema)
                    .map(|(merge, _)| merge.clone())
                    .collect();
                for release in store.releases_of(unit, 20)? {
                    if release.kind == "release"
                        && covers(&release)
                        && carries(context, &stores, schema, ancestry, &release.commit, &merges)
                    {
                        link_release(&mut links, stores.value(store, &release.id))?;
                        break 'found;
                    }
                }
            }
        }
    }
    let mut failed = Vec::new();
    for link in links.iter().filter(|link| link.kind == "release") {
        let (id, schema) = split_link(&link.value);
        let store = stores.of(schema);
        let Some(release) = store.release(id)? else {
            continue;
        };
        if release.state == "passed" {
            let ended = release.ended.unwrap_or(release.started);
            progress.released.insert(release.unit.clone());
            progress.released_at = progress.released_at.max(Some(ended));
            if verifies(store, &release)? {
                progress.verified.insert(release.unit.clone());
            }
        } else if release.finished() {
            failed.push((release.unit.clone(), release.id.clone(), release.state));
        } else {
            progress.release_running = true;
        }
    }
    progress.failed = failed
        .into_iter()
        .filter(|(unit, _, _)| !progress.released.contains(unit))
        .map(|(unit, id, state)| format!("{unit} {id} {state}"))
        .collect();
    progress.links = links;
    Ok(progress)
}

/// The step the links prove, with the turn and the event that go with
/// reaching it.
fn derive(progress: &Progress, verified_by_hand: bool) -> (&'static str, &'static str, String) {
    let names = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join(", ");
    if !progress.merged.is_empty() || !progress.released.is_empty() {
        let targets: Vec<&String> = if progress.due.is_empty() {
            progress.released.iter().collect()
        } else {
            progress.due.iter().collect()
        };
        let all_released =
            !targets.is_empty() && targets.iter().all(|unit| progress.released.contains(*unit));
        let all_verified =
            all_released && targets.iter().all(|unit| progress.verified.contains(*unit));
        if all_verified || (all_released && verified_by_hand) {
            return (
                "verified",
                "lead",
                format!("verified {}", names(&progress.verified)),
            );
        }
        if all_released {
            return (
                "released",
                "lead",
                format!(
                    "released {}; no verify or postcheck step proved it (citrus work verify)",
                    names(&progress.released)
                ),
            );
        }
        if progress.merged.is_empty() {
            return ("open", "lead", String::new());
        }
        if progress.releasing || progress.release_running {
            return (
                "merged",
                "citrus",
                format!("merged; Citrus releases {}", progress.due.join(", ")),
            );
        }
        if progress.due.is_empty() {
            return (
                "merged",
                "lead",
                "merged; no release asked (close it, or link the release)".into(),
            );
        }
        return (
            "merged",
            "lead",
            format!("merged; release {} is due", progress.due.join(", ")),
        );
    }
    if progress.queued {
        return ("in-queue", "citrus", "queued: Citrus lands it".into());
    }
    ("open", "lead", String::new())
}

/// Bring a task up to what its links prove: the step moves forward (never
/// back); from `merged` on the claim is released, the claimant's part being
/// done; a queue that failed every entry gives the turn back. Written only if
/// nobody moved the task since it was read. Returns the task as stored.
pub fn refresh(
    context: &Context,
    task: WorkTask,
    ancestry: &Ancestry,
) -> Result<(WorkTask, Progress)> {
    let progress = progress(context, &task, ancestry)?;
    if task.closed.is_some() {
        return Ok((task, progress));
    }
    let verified_by_hand = progress.links.iter().any(|link| link.kind == "verified");
    let (step, turn, text) = derive(&progress, verified_by_hand);
    let mut next = task.clone();
    let mut text = text;
    if step_rank(step) > step_rank(&task.step) {
        next.step = step.to_owned();
        next.turn = turn.to_owned();
        if step_rank(step) >= step_rank("merged") {
            next.claimed_by.clear();
        }
    } else if task.step == "in-queue" && task.turn == "citrus" && !progress.queue_failed.is_empty()
    {
        next.turn = if task.claimed_by.is_empty() {
            "lead".into()
        } else {
            turn_of(&task.claimed_by).to_owned()
        };
        text = format!(
            "the queue did not land it: {}",
            progress.queue_failed.join(", ")
        );
    }
    if next.step == task.step && next.turn == task.turn && next.claimed_by == task.claimed_by {
        return Ok((task, progress));
    }
    let board = context.board()?;
    if board.work_advance(&task, &next, &text)? {
        let stored = board.work_task(&task.id)?.unwrap_or(next);
        return Ok((stored, progress));
    }
    // Moved meanwhile (or closed): what is stored wins.
    let stored = board.work_task(&task.id)?.unwrap_or(task);
    Ok((stored, progress))
}

/// Whether `commit` carries every one of `merged`, asked in the repository
/// of `schema`: this one's, or the Git directory a `repo` link names (a
/// repository not on this machine answers no).
fn carries(
    context: &Context,
    stores: &Stores,
    schema: &str,
    ancestry: &Ancestry,
    commit: &str,
    merged: &[(String, i64)],
) -> bool {
    merged.iter().all(|(merge, _)| {
        if merge == commit {
            return true;
        }
        let key = (schema.to_owned(), merge.clone(), commit.to_owned());
        if let Some(known) = ancestry.borrow().get(&key) {
            return *known;
        }
        let args = ["merge-base", "--is-ancestor", merge.as_str(), commit];
        let carried = if schema == context.store.schema {
            context.repo.git(&args).is_ok()
        } else {
            stores.repos.get(schema).is_some_and(|dir| {
                std::path::Path::new(dir).is_dir()
                    && crate::repo::git()
                        .arg("--git-dir")
                        .arg(dir)
                        .args(args)
                        .output()
                        .is_ok_and(|output| output.status.success())
            })
        };
        ancestry.borrow_mut().insert(key, carried);
        carried
    })
}

/// Thresholds of `citrus works --stuck`.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Merged but not released this long.
    pub unreleased: i64,
    /// Released but not verified this long.
    pub unverified: i64,
    /// No event, commit or run on an open task this long.
    pub idle: i64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            unreleased: 15 * 60,
            unverified: 2 * 3600,
            idle: 24 * 3600,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Stuck {
    pub task: String,
    pub card: String,
    /// silent, queue_failed, release_failed, unreleased, unverified or idle.
    pub kind: String,
    /// Who should act.
    pub to: String,
    /// Seconds it has been so.
    pub since: i64,
    pub text: String,
}

/// The last sign of work on a task: its events, commits on its branches, runs
/// in its worktrees.
pub fn last_activity(context: &Context, task: &WorkTask, links: &[WorkLink]) -> i64 {
    let mut last = task.updated;
    for link in links {
        let seen = match link.kind.as_str() {
            "branch" => context
                .repo
                .git(&[
                    "log",
                    "-1",
                    "--format=%ct",
                    &format!("refs/heads/{}", link.value),
                ])
                .ok()
                .and_then(|time| time.trim().parse::<i64>().ok()),
            "worktree" => context
                .store
                .recent(&link.value, 1)
                .ok()
                .and_then(|runs| runs.into_iter().next())
                .map(|run| run.ended.unwrap_or(run.started).max(run.started)),
            _ => None,
        };
        last = last.max(seen.unwrap_or(0));
    }
    last
}

/// Why a task does not move, if it does not.
pub fn stuck(
    context: &Context,
    task: &WorkTask,
    progress: &Progress,
    limits: Limits,
) -> Result<Vec<Stuck>> {
    let mut found = Vec::new();
    if task.closed.is_some() || task.step == "closed" {
        return Ok(found);
    }
    let at = now() as i64;
    // Whoever holds the turn, unless it is Citrus's: then the lead.
    let holder = match task.turn.as_str() {
        "citrus" => "lead".to_owned(),
        turn => turn.to_owned(),
    };
    let mut push = |kind: &str, to: String, since: i64, text: String| {
        found.push(Stuck {
            task: task.id.clone(),
            card: task.card.clone(),
            kind: kind.to_owned(),
            to,
            since,
            text,
        });
    };
    let active = last_activity(context, task, &progress.links);
    if !task.claimed_by.is_empty() && task.turn == turn_of(&task.claimed_by) {
        let silent = at - active;
        if silent > task.lease {
            push(
                "silent",
                "lead".into(),
                silent,
                format!(
                    "{} claimed it and is silent for {} (lease {})",
                    task.claimed_by,
                    crate::report::age(silent),
                    crate::report::age(task.lease)
                ),
            );
        }
    }
    if !progress.queue_failed.is_empty() {
        push(
            "queue_failed",
            holder.clone(),
            0,
            format!(
                "the queue did not land it: {} (fix, then citrus queue add)",
                progress.queue_failed.join(", ")
            ),
        );
    }
    if !progress.failed.is_empty() {
        push(
            "release_failed",
            holder.clone(),
            0,
            format!(
                "release failed: {} (citrus release log/resume)",
                progress.failed.join("; ")
            ),
        );
    }
    let landed = progress.merged.iter().map(|(_, time)| *time).min();
    let missing: Vec<&str> = progress
        .due
        .iter()
        .filter(|unit| !progress.released.contains(*unit))
        .map(String::as_str)
        .collect();
    if let Some(landed) = landed
        && !missing.is_empty()
        && progress.failed.is_empty()
        && !progress.releasing
        && !progress.release_running
        && at - landed > limits.unreleased
    {
        push(
            "unreleased",
            holder.clone(),
            at - landed,
            format!(
                "merged {} ago, {} not released",
                crate::report::age(at - landed),
                missing.join(", ")
            ),
        );
    }
    if task.step == "released"
        && let Some(released) = progress.released_at
        && at - released > limits.unverified
    {
        push(
            "unverified",
            holder.clone(),
            at - released,
            format!(
                "released {} ago and not verified: the unit has no verify or postcheck step (citrus work verify {} \"what was checked\")",
                crate::report::age(at - released),
                task.id
            ),
        );
    }
    let idle = at - active;
    if idle > limits.idle && task.turn != "owner" {
        push(
            "idle",
            "lead".into(),
            idle,
            format!(
                "no movement for {} ({}, turn {})",
                crate::report::age(idle),
                task.step,
                task.turn
            ),
        );
    }
    Ok(found)
}

/// How `work report --done` starts its event.
pub const DONE: &str = "done: ";

/// Whether the claimant reported the task done and nobody moved it since
/// (a claim, a report, a plan): its agent finished, the lead closes it or
/// hands it on. The budget's own answers (`budget …`) do not count as a move.
pub fn reported_done(events: &[WorkEvent]) -> bool {
    events
        .iter()
        .rev()
        .find(|event| !event.text.starts_with("budget "))
        .is_some_and(|event| event.text.starts_with(DONE))
}

// ------------------------------------------------------------------ held work

/// A task out of the open work: deferred on purpose, or waiting for other
/// tasks. Held work is not in `works` (only `--all`, `--deferred`,
/// `--waiting`), on the board's open list, in the budget's queue or in
/// `works --stuck`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Hold {
    Deferred,
    Waiting,
}

/// The tasks a task waits for, as stored.
pub fn after_of(task: &WorkTask) -> Vec<String> {
    task.after
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Open tasks by id: what `waiting_on` and `hold` read.
pub fn open_map(tasks: &[WorkTask]) -> HashMap<String, &WorkTask> {
    tasks
        .iter()
        .filter(|task| task.closed.is_none())
        .map(|task| (task.id.clone(), task))
        .collect()
}

/// A task waited for is done once merged (or further) or closed; one not
/// among the open tasks is closed.
pub fn finished(open: &HashMap<String, &WorkTask>, id: &str) -> bool {
    open.get(id)
        .is_none_or(|task| task.step == "closed" || step_rank(&task.step) >= step_rank("merged"))
}

/// What a task still waits for.
pub fn waiting_on(task: &WorkTask, open: &HashMap<String, &WorkTask>) -> Vec<String> {
    after_of(task)
        .into_iter()
        .filter(|id| !finished(open, id))
        .collect()
}

/// Deferred and its `--until` has not come.
pub fn deferred_now(task: &WorkTask, at: i64) -> bool {
    task.deferred.is_some() && task.deferred_until.is_none_or(|until| until > at)
}

/// Why an open task is out of the open work, if it is.
pub fn hold(task: &WorkTask, open: &HashMap<String, &WorkTask>, at: i64) -> Option<Hold> {
    if task.closed.is_some() {
        return None;
    }
    if deferred_now(task, at) {
        return Some(Hold::Deferred);
    }
    (!waiting_on(task, open).is_empty()).then_some(Hold::Waiting)
}

/// `--until`: a date (`2027-01-15`, its midnight UTC), a time of day
/// (`11:00`, the next one in this machine's zone), a date and time
/// (`2026-12-09T11:00` local, `…Z` UTC) or a duration from now (`9h`, `14d`);
/// it must be ahead.
pub fn parse_until(text: &str, at: i64) -> Result<i64> {
    parse_until_in(text, at, &crate::tz::Zone::here())
}

const UNTIL_FORMS: &str =
    "a date (2027-01-15), a time (11:00, 2026-12-09T11:00, …Z for UTC) or a duration (9h, 14d)";

/// `parse_until` with the zone local times are read in.
pub fn parse_until_in(text: &str, at: i64, zone: &crate::tz::Zone) -> Result<i64> {
    let text = text.trim();
    let wrong = || crate::error::anyhow!("--until is {UNTIL_FORMS}: {text}");
    let until = if text.contains(':') {
        let (clock, utc) = match text.strip_suffix(['Z', 'z']) {
            Some(clock) => (clock, true),
            None => (text, false),
        };
        let utc_zone = crate::tz::Zone::Fixed(0);
        let zone = if utc { &utc_zone } else { zone };
        match clock.split_once(['T', 't', ' ']) {
            Some((day, clock)) => {
                let days = parse_date(day).map_err(|_| wrong())?;
                let clock = crate::tz::parse_clock(clock).map_err(|_| wrong())?;
                zone.to_utc(days * 86400 + clock)
            }
            None => {
                // The next such time: today's, or tomorrow's once it has passed.
                let clock = crate::tz::parse_clock(clock).map_err(|_| wrong())?;
                let today = zone.local(at).div_euclid(86400);
                let first = zone.to_utc(today * 86400 + clock);
                if first > at {
                    first
                } else {
                    zone.to_utc((today + 1) * 86400 + clock)
                }
            }
        }
    } else if text.contains('-') {
        parse_date(text).map_err(|_| wrong())? * 86400
    } else {
        at + parse_duration(text).map_err(|_| wrong())?
    };
    ensure!(until > at, "--until {text} has passed");
    Ok(until)
}

/// `2027-01-15` as a day number.
fn parse_date(text: &str) -> Result<i64> {
    let wrong = || crate::error::anyhow!("a date is 2027-01-15: {text}");
    let mut parts = text.splitn(3, '-');
    let mut next = || parts.next().ok_or_else(wrong);
    let year: i64 = next()?.parse().map_err(|_| wrong())?;
    let month: u32 = next()?.parse().map_err(|_| wrong())?;
    let day: u32 = next()?.parse().map_err(|_| wrong())?;
    ensure!(
        (1..=12).contains(&month) && (1..=31).contains(&day) && (2000..=9999).contains(&year),
        wrong()
    );
    let days = crate::tz::days_from_civil(year, month, day);
    ensure!(
        crate::tz::civil_from_days(days) == (year, month, day),
        wrong()
    );
    Ok(days)
}

/// `2027-01-15` (UTC), or the minute when not midnight.
pub fn date(at: i64) -> String {
    let (year, month, day) = crate::tz::civil_from_days(at.div_euclid(86400));
    let seconds = at.rem_euclid(86400);
    if seconds == 0 {
        format!("{year:04}-{month:02}-{day:02}")
    } else {
        format!(
            "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
            seconds / 3600,
            seconds % 3600 / 60
        )
    }
}

/// The chain `task` → … → `task` that waiting for `after` would close, if
/// it would (followed through the open tasks' `after`).
pub fn cycle(
    task: &str,
    after: &[String],
    open: &HashMap<String, &WorkTask>,
) -> Option<Vec<String>> {
    fn walk(
        at: &str,
        target: &str,
        open: &HashMap<String, &WorkTask>,
        path: &mut Vec<String>,
        seen: &mut BTreeSet<String>,
    ) -> bool {
        if at == target {
            return true;
        }
        if !seen.insert(at.to_owned()) {
            return false;
        }
        let Some(task) = open.get(at) else {
            return false;
        };
        for next in after_of(task) {
            path.push(next.clone());
            if walk(&next, target, open, path, seen) {
                return true;
            }
            path.pop();
        }
        false
    }
    let mut seen = BTreeSet::new();
    for first in after {
        let mut path = vec![task.to_owned(), first.clone()];
        if walk(first, task, open, &mut path, &mut seen) {
            return Some(path);
        }
    }
    None
}

/// Who acts on a task that comes back: its claimant, else the lead.
pub fn back_to(task: &WorkTask) -> String {
    if task.claimed_by.is_empty() {
        "lead".into()
    } else {
        task.claimed_by.clone()
    }
}

/// Why a task brought up to date is finished, if it is: every unit it must
/// reach released and verified (`verified`), or landed with no release due,
/// none running, and its claimant's last word `work report --done`. Work
/// without a queue entry or a release is never closed here: only a person
/// knows it is done.
pub fn finished_by_facts(
    task: &WorkTask,
    progress: &Progress,
    events: &[WorkEvent],
) -> Option<String> {
    if task.closed.is_some() || task.step == "closed" {
        return None;
    }
    if task.step == "verified" {
        let units = progress.verified.iter().cloned().collect::<Vec<_>>();
        return Some(if units.is_empty() {
            "released and verified".to_owned()
        } else {
            format!("released and verified: {}", units.join(", "))
        });
    }
    if task.step == "merged"
        && progress.due.is_empty()
        && !progress.releasing
        && !progress.release_running
        && progress.released.is_empty()
        && reported_done_since(events)
    {
        return Some("landed, no release due, reported done".to_owned());
    }
    None
}

/// `reported_done` past what Citrus itself wrote since (the queue landing it,
/// its release): the last word of a person or agent is `work report --done`.
fn reported_done_since(events: &[WorkEvent]) -> bool {
    let theirs: Vec<WorkEvent> = events
        .iter()
        .filter(|event| event.agent != "citrus")
        .cloned()
        .collect();
    reported_done(&theirs)
}

/// Every open task that is not held, brought up to what its links prove
/// (`refresh`), and closed when the facts say it is finished
/// (`finished_by_facts`): nobody has to close landed and released work by
/// hand, and work waiting for it wakes on the same pass. Runs on the budget's
/// tick. Returns one line per closed task, for the lead; a task that cannot be
/// read is skipped (`works --stuck` names it).
pub fn sweep(context: &Context) -> Result<Vec<String>> {
    let board = context.board()?;
    let tasks = board.work_tasks(false)?;
    let open = open_map(&tasks);
    let at = now() as i64;
    let ancestry = Ancestry::default();
    let mut lines = Vec::new();
    for task in &tasks {
        if task.step == "open" || hold(task, &open, at).is_some() {
            continue;
        }
        let Ok((task, progress)) = refresh(context, task.clone(), &ancestry) else {
            continue;
        };
        let events = board.work_events(&task.id, 20)?;
        let Some(why) = finished_by_facts(&task, &progress, &events) else {
            continue;
        };
        let closed = board.work_try_modify(&task.id, "citrus", |stored| {
            // Moved meanwhile: the next pass looks again.
            if stored.closed.is_some() || stored.step != task.step {
                return Ok(None);
            }
            stored.step = "closed".into();
            stored.claimed_by.clear();
            stored.closed = Some(now() as i64);
            Ok(Some(format!("closed by Citrus: {why}")))
        })?;
        if closed.is_some() {
            lines.push(format!(
                "закрыта сама: {} — {} ({why})",
                task.id, task.title
            ));
        }
    }
    Ok(lines)
}

/// Bring held work back when its time came: a deferral whose `--until`
/// passed ends, a task whose every awaited task is merged or closed stops
/// waiting. Each is written under its row lock only if still due (another
/// process may have done it), with an event; the turn becomes the
/// claimant's, else the lead's. Returns one line per task that is open
/// again, for the lead: «можно начинать: …», «пора вернуться: …».
pub fn wake(store: &Store) -> Result<Vec<String>> {
    let at = now() as i64;
    let tasks = store.work_tasks(false)?;
    let open = open_map(&tasks);
    let mut due = Vec::new();
    for task in &tasks {
        let expired = task.deferred.is_some() && !deferred_now(task, at);
        let after = after_of(task);
        let ready = !after.is_empty() && waiting_on(task, &open).is_empty();
        if expired || ready {
            due.push((task.id.clone(), after));
        }
    }
    let mut lines = Vec::new();
    for (id, after) in due {
        let mut line = None;
        let woken = store.work_try_modify(&id, "citrus", |task| {
            if task.closed.is_some() {
                return Ok(None);
            }
            let at = now() as i64;
            let mut events = Vec::new();
            let mut back = Vec::new();
            if task.deferred.is_some() && !deferred_now(task, at) {
                let until = task.deferred_until.map(date).unwrap_or_default();
                events.push(format!(
                    "back from deferral: {until} came (deferred: {})",
                    task.deferred_reason
                ));
                back.push(format!(
                    "пора вернуться: {} — {} (отложено до {until}: {})",
                    task.id, task.title, task.deferred_reason
                ));
                task.deferred = None;
                task.deferred_until = None;
                task.deferred_reason.clear();
            }
            if after_of(task) == after && !after.is_empty() && waiting_on(task, &open).is_empty() {
                events.push(format!("can start: {} done", after.join(", ")));
                back.push(format!(
                    "можно начинать: {} — {} (дождалась {})",
                    task.id,
                    task.title,
                    after.join(", ")
                ));
                task.after.clear();
            }
            if events.is_empty() {
                return Ok(None);
            }
            let who = back_to(task);
            task.turn = turn_of(&who).to_owned();
            // Still deferred or waiting: nobody starts it yet.
            if task.deferred.is_none() && waiting_on(task, &open).is_empty() {
                line = Some(
                    back.into_iter()
                        .map(|text| format!("{text} → {who}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
            }
            Ok(Some(events.join("; ")))
        })?;
        if woken.is_some()
            && let Some(line) = line
        {
            lines.push(line);
        }
    }
    Ok(lines)
}

/// One line about a task for people.
pub fn describe(task: &WorkTask) -> String {
    let mut line = format!("{} {:<9} turn {:<6}", task.id, task.step, task.turn);
    if !task.claimed_by.is_empty() {
        line.push_str(&format!(" · {}", task.claimed_by));
    }
    if !task.card.is_empty() {
        line.push_str(&format!(" · {}", task.card));
    }
    let mut queue = Vec::new();
    if task.approved.is_some() {
        queue.push("approved".to_owned());
    }
    if !task.priority.is_empty() {
        queue.push(task.priority.clone());
    }
    if !task.kind.is_empty() {
        queue.push(task.kind.clone());
    }
    if let Some(estimate) = task.estimate {
        queue.push(format!("~{estimate}%"));
    }
    if !task.pack.is_empty() {
        queue.push(format!("pack {}", task.pack));
    }
    if task.paused.is_some() {
        queue.push("paused".into());
    }
    if task.deferred.is_some() {
        queue.push(match task.deferred_until {
            Some(until) => format!("deferred until {}", date(until)),
            None => "deferred".into(),
        });
    }
    if !task.after.is_empty() {
        queue.push(format!("after {}", task.after));
    }
    if !queue.is_empty() {
        line.push_str(&format!(" · [{}]", queue.join(" ")));
    }
    line.push_str(&format!(
        " · “{}” · {} ago",
        task.title,
        crate::report::age(now() as i64 - task.updated)
    ));
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_is_put_off_past_today_only_for_an_outside_reason() {
        // 23.12.2026 22:00 in Madrid.
        let zone = crate::tz::Zone::Fixed(3600);
        let at = parse_date("2026-12-23").unwrap() * 86400 + 21 * 3600;
        let off = |because, reason: &str, hours: Option<i64>| {
            put_off(because, reason, hours.map(|h| at + h * 3600), at, &zone)
                .map_err(|error| error.to_string())
        };
        assert_eq!(off(None, " спит ", Some(1)).unwrap(), "спит");
        for until in [Some(3), None] {
            assert!(off(None, "позже", until).unwrap_err().contains("--because"));
        }
        assert_eq!(
            off(Some(Because::ClientAnswer), "ждём чек", None).unwrap(),
            "client-answer: ждём чек"
        );
        let ours = off(Some(Because::External), "Ждёт очередь пула", Some(9));
        assert!(ours.unwrap_err().contains("«очередь» is ours"));
        let limit = off(Some(Because::PlatformLimit), "очередь Telegram", Some(9));
        assert_eq!(limit.unwrap(), "platform-limit: очередь Telegram");
        assert_eq!(
            off(Some(Because::Sleep), "x спит до 02:09", Some(4)).unwrap(),
            "sleep: x спит до 02:09"
        );
        assert!(off(Some(Because::BoardDate), "дата с доски", None).is_err());
    }

    #[test]
    fn issues_are_owner_repo_number() {
        assert!(check_issue("deknowny/garvis#12").is_ok());
        for bad in [
            "garvis#12",
            "deknowny/garvis",
            "deknowny/garvis#",
            "deknowny/garvis#012",
            "a/b#1x",
            "../x#1",
        ] {
            assert!(check_issue(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn pull_request_bodies_name_the_issues_they_close() {
        let body = "Fix the board.\n\nCloses #12, fixes: deknowny/citrus#3\nResolves https://github.com/deknowny/garvis/issues/4.\nSee #9; closes #12";
        assert_eq!(
            closing_issues(body, "deknowny/garvis"),
            [
                "deknowny/garvis#12",
                "deknowny/citrus#3",
                "deknowny/garvis#4"
            ]
        );
        assert!(closing_issues("Refs #5", "deknowny/garvis").is_empty());
    }

    #[test]
    fn durations_read_units() {
        assert_eq!(parse_duration("90").unwrap(), 90);
        assert_eq!(parse_duration("15m").unwrap(), 900);
        assert_eq!(parse_duration("2h").unwrap(), 7200);
        assert_eq!(parse_duration("1d").unwrap(), 86400);
        assert!(parse_duration("2w").is_err());
        assert!(parse_duration("h").is_err());
        // Too large for seconds: refused, not wrapped.
        assert!(parse_duration("9223372036854775807d").is_err());
    }

    fn task(id: &str, step: &str, after: &str) -> WorkTask {
        WorkTask {
            id: id.into(),
            title: id.into(),
            card: String::new(),
            step: step.into(),
            turn: "lead".into(),
            claimed_by: String::new(),
            lease: DEFAULT_LEASE,
            units: String::new(),
            agent: "test".into(),
            created: 0,
            updated: 0,
            closed: None,
            approved: None,
            priority: String::new(),
            kind: String::new(),
            estimate: None,
            pack: String::new(),
            paused: None,
            deferred: None,
            deferred_reason: String::new(),
            deferred_until: None,
            after: after.into(),
        }
    }

    #[test]
    fn deferred_work_is_held_until_its_date() {
        let mut deferred = task("t-android", "open", "");
        deferred.deferred = Some(10);
        deferred.deferred_reason = "OD-337".into();
        let tasks = vec![deferred.clone()];
        let open = open_map(&tasks);
        assert_eq!(hold(&deferred, &open, 100), Some(Hold::Deferred));
        deferred.deferred_until = Some(200);
        assert_eq!(hold(&deferred, &open, 100), Some(Hold::Deferred));
        // Its date came: open again, even before anyone writes it so.
        assert_eq!(hold(&deferred, &open, 200), None);
        // A closed task holds nothing.
        deferred.closed = Some(1);
        assert_eq!(hold(&deferred, &open, 100), None);
    }

    #[test]
    fn waiting_work_is_held_until_what_it_waits_for_merges_or_closes() {
        let tasks = vec![
            task("t-a", "claimed", ""),
            task("t-b", "in-queue", ""),
            task("t-c", "open", "t-a,t-b"),
        ];
        let open = open_map(&tasks);
        assert_eq!(waiting_on(&tasks[2], &open), ["t-a", "t-b"]);
        assert_eq!(hold(&tasks[2], &open, 0), Some(Hold::Waiting));
        let tasks = vec![
            task("t-a", "merged", ""),
            // t-b closed: not among the open tasks.
            task("t-c", "open", "t-a,t-b"),
        ];
        let open = open_map(&tasks);
        assert!(waiting_on(&tasks[1], &open).is_empty());
        assert_eq!(hold(&tasks[1], &open, 0), None);
    }

    #[test]
    fn a_wait_that_closes_a_cycle_is_found() {
        let tasks = vec![
            task("t-a", "open", "t-b"),
            task("t-b", "open", "t-c"),
            task("t-c", "open", ""),
        ];
        let open = open_map(&tasks);
        assert_eq!(
            cycle("t-c", &["t-a".into()], &open),
            Some(vec!["t-c".into(), "t-a".into(), "t-b".into(), "t-c".into()])
        );
        assert_eq!(cycle("t-c", &["t-x".into()], &open), None);
        assert_eq!(cycle("t-d", &["t-a".into()], &open), None);
    }

    #[test]
    fn until_is_a_date_or_a_duration_ahead() {
        let at = crate::tz::days_from_civil(2026, 12, 6) * 86400;
        assert_eq!(
            parse_until("2027-01-15", at).unwrap(),
            crate::tz::days_from_civil(2027, 1, 15) * 86400
        );
        assert_eq!(parse_until("14d", at).unwrap(), at + 14 * 86400);
        assert!(parse_until("2026-12-01", at).is_err());
        assert!(parse_until("2027-02-30", at).is_err());
        assert!(parse_until("soon", at).is_err());
        assert_eq!(
            date(crate::tz::days_from_civil(2027, 1, 15) * 86400),
            "2027-01-15"
        );
        assert_eq!(date(at + 3600 + 120), "2026-12-06 01:02 UTC");
        // Hours count from now.
        assert_eq!(parse_until("9h", at).unwrap(), at + 9 * 3600);
    }

    #[test]
    fn until_takes_a_time_of_day_in_the_zone() {
        let madrid = crate::tz::Zone::posix("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        let utc = crate::tz::Zone::Fixed(0);
        let day = crate::tz::days_from_civil(2026, 12, 9) * 86400;
        // 09.12 06:00 UTC = 07:00 Madrid: 11:00 today is 10:00 UTC.
        let at = day + 6 * 3600;
        assert_eq!(
            parse_until_in("11:00", at, &madrid).unwrap(),
            day + 10 * 3600
        );
        // 05:00 has passed today: tomorrow's.
        assert_eq!(
            parse_until_in("05:00", at, &madrid).unwrap(),
            day + 86400 + 4 * 3600
        );
        assert_eq!(
            parse_until_in("11:00Z", at, &madrid).unwrap(),
            day + 11 * 3600
        );
        assert_eq!(
            parse_until_in("2026-12-10T08:30", at, &madrid).unwrap(),
            day + 86400 + 7 * 3600 + 1800
        );
        assert_eq!(
            parse_until_in("2026-12-10 08:30Z", at, &madrid).unwrap(),
            day + 86400 + 8 * 3600 + 1800
        );
        assert!(parse_until_in("2026-12-09T05:00", at, &utc).is_err());
        assert!(parse_until_in("25:00", at, &utc).is_err());
        assert!(parse_until_in("2026-13-01T10:00", at, &utc).is_err());
    }

    #[test]
    fn a_report_keeps_lead2_work_with_lead2() {
        assert_eq!(report_turn("lead2"), "lead2");
        for turn in ["lead", "agent", "citrus", "owner"] {
            assert_eq!(report_turn(turn), "lead", "{turn}");
        }
    }

    #[test]
    fn verify_steps_are_named_so() {
        assert!(verify_step("verify"));
        assert!(verify_step("postcheck"));
        assert!(verify_step("smoke-postcheck"));
        assert!(!verify_step("deploy"));
        assert!(!verify_step("verifying"));
    }

    #[test]
    fn ids_and_titles() {
        assert_eq!(new_id(Some("weekly-left")).unwrap(), "t-weekly-left");
        assert_eq!(new_id(Some("t-x1")).unwrap(), "t-x1");
        assert!(new_id(Some("Bad Id")).is_err());
        assert!(new_id(None).unwrap().starts_with("t-"));
        assert_eq!(turn_of("lead2"), "lead2");
        assert_eq!(turn_of("claude-hub"), "agent");
        assert!(check_title("one line").is_ok());
        assert!(check_title("two\nlines").is_err());
        assert!(check_title("  ").is_err());
    }

    #[test]
    fn foreign_links_name_their_schema() {
        let value = foreign("q-20261129-1", "citrus_0123456789abcdef");
        assert_eq!(value, "q-20261129-1@citrus_0123456789abcdef");
        assert_eq!(
            split_link(&value),
            ("q-20261129-1", Some("citrus_0123456789abcdef"))
        );
        // The board's own ids, and an @ that is not a schema, stay whole.
        assert_eq!(split_link("q-1"), ("q-1", None));
        assert_eq!(split_link("someone@host"), ("someone@host", None));
        assert_eq!(split_link("@citrus_x"), ("@citrus_x", None));
    }

    #[test]
    fn releases_cover_only_while_they_may_pass() {
        let release = |state: &str| Release {
            id: "rel-app-1".into(),
            unit: "app".into(),
            kind: "release".into(),
            environment: String::new(),
            version: String::new(),
            previous: String::new(),
            commit: String::new(),
            worktree: String::new(),
            agent: String::new(),
            state: state.into(),
            note: String::new(),
            pid: None,
            started: 0,
            ended: None,
            log: String::new(),
        };
        for state in ["passed", "running", "queued"] {
            assert!(covers(&release(state)), "{state}");
        }
        for state in ["failed", "unknown", "cancelled", "abandoned"] {
            assert!(!covers(&release(state)), "{state}");
        }
    }

    #[test]
    fn a_failed_queue_gives_the_turn_back_and_merges_free_the_claim() {
        let failed = Progress {
            queue_failed: vec!["q-1 failed".into()],
            ..Progress::default()
        };
        assert_eq!(derive(&failed, false).0, "open");
        let merged = Progress {
            merged: vec![("abc".into(), 1)],
            due: vec!["app".into()],
            ..Progress::default()
        };
        assert_eq!(derive(&merged, false).0, "merged");
        assert_eq!(derive(&merged, false).1, "lead");
        let releasing = Progress {
            releasing: true,
            ..merged
        };
        assert_eq!(derive(&releasing, false).1, "citrus");
    }

    /// A schema set up before the newest index (an earlier build) gets it
    /// on the next open (needs CITRUS_TEST_STATE).
    #[test]
    fn a_schema_without_the_newest_index_is_set_up_again() {
        let Ok(url) = std::env::var("CITRUS_TEST_STATE") else {
            return;
        };
        let schema = format!(
            "citrus_unit_index_{}",
            crate::exec::unique().replace('-', "_")
        );
        drop(crate::state::Store::open_schema(&url, &schema).unwrap());
        let mut client = crate::pool::connect(&url).unwrap();
        let exists = |client: &mut crate::pg::Client| -> bool {
            client
                .query_one(
                    "select exists (select 1 from pg_indexes where schemaname = $1 and indexname = 'work_tasks_held')",
                    &[&schema],
                )
                .unwrap()
                .get(0)
        };
        client
            .batch_execute(&format!("drop index {schema}.work_tasks_held"))
            .unwrap();
        assert!(!exists(&mut client));
        drop(crate::state::Store::open_schema(&url, &schema).unwrap());
        assert!(exists(&mut client));
        crate::state::Store::drop_schema(&url, &schema).unwrap();
    }

    /// A refresh that read the task before it was closed does not reopen it
    /// (needs CITRUS_TEST_STATE, as the CLI tests).
    #[test]
    fn a_stale_refresh_does_not_reopen_a_closed_task() {
        let Ok(url) = std::env::var("CITRUS_TEST_STATE") else {
            return;
        };
        let schema = format!(
            "citrus_unit_work_{}",
            crate::exec::unique().replace('-', "_")
        );
        let store = crate::state::Store::open_schema(&url, &schema).unwrap();
        let task = WorkTask {
            id: "t-race".into(),
            title: "race".into(),
            card: String::new(),
            step: "in-queue".into(),
            turn: "citrus".into(),
            claimed_by: "agent-a".into(),
            lease: DEFAULT_LEASE,
            units: String::new(),
            agent: "test".into(),
            created: 1,
            updated: 1,
            closed: None,
            approved: None,
            priority: String::new(),
            kind: String::new(),
            estimate: None,
            pack: String::new(),
            paused: None,
            deferred: None,
            deferred_reason: String::new(),
            deferred_until: None,
            after: String::new(),
        };
        assert!(store.work_insert(&task, "opened").unwrap());
        // A refresh reads it…
        let seen = store.work_task("t-race").unwrap().unwrap();
        // …the lead closes it…
        store
            .work_modify("t-race", "lead", |task| {
                task.step = "closed".into();
                task.closed = Some(2);
                Ok("closed".into())
            })
            .unwrap();
        // …and the refresh writes what it saw the links prove.
        let mut next = seen.clone();
        next.step = "merged".into();
        next.turn = "lead".into();
        assert!(!store.work_advance(&seen, &next, "merged").unwrap());
        let stored = store.work_task("t-race").unwrap().unwrap();
        assert_eq!(stored.step, "closed");
        assert!(stored.closed.is_some());
        // A command on the closed task sees it closed (under the lock).
        let refused = store.work_modify("t-race", "agent-a", |task| {
            ensure!(task.closed.is_none(), "{} is closed", task.id);
            Ok("report".into())
        });
        assert!(refused.is_err());
        crate::state::Store::drop_schema(&url, &schema).unwrap();
    }
}
