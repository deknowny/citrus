//! Every worktree of the clone as a task: where it is, what it runs, what it
//! is doing and what blocks it (`citrus task`).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use crate::error::Result;
use serde::Serialize;

use crate::exec::Context;
use crate::manifest::now;

#[derive(Debug, Serialize)]
pub struct Task {
    pub worktree: String,
    pub name: String,
    pub branch: String,
    pub head: String,
    /// Commits on this task that the base does not have, and the reverse.
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    /// Seconds since the last commit.
    pub idle: Option<i64>,
    /// What it is doing and what blocks it, when its owner said so.
    #[serde(flatten)]
    pub info: Option<crate::state::TaskInfo>,
    pub last_run: Option<String>,
    pub last_run_state: Option<String>,
    /// Its latest merge-queue entry: id, state and note.
    pub queue: Option<String>,
    pub running: bool,
    pub missing: bool,
    pub current: bool,
}

/// Commits a head has that the base does not, and the reverse.
type Distance = (Option<u64>, Option<u64>);

/// The distance of every branch from `base`, by commit, in one walk of the
/// history: two Git processes per worktree took minutes on a loaded machine.
/// Empty when Git cannot say (before 2.41): each head is then asked alone.
fn distances(repo: &crate::repo::Repo, base: &str, refs: &[&str]) -> HashMap<String, Distance> {
    // Without a pattern Git would list every reference there is.
    if refs.is_empty() {
        return HashMap::new();
    }
    let format = format!("--format=%(objectname) %(ahead-behind:{base})");
    let mut args = vec!["for-each-ref", &format];
    args.extend(refs);
    repo.git(&args)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let commit = parts.next()?.to_owned();
            let ahead = parts.next()?.parse().ok()?;
            let behind = parts.next()?.parse().ok()?;
            Some((commit, (Some(ahead), Some(behind))))
        })
        .collect()
}

fn distance(repo: &crate::repo::Repo, base: &str, head: &str) -> Distance {
    let range = format!("{head}...{base}");
    let Ok(counts) = repo.git(&["rev-list", "--left-right", "--count", &range]) else {
        return (None, None);
    };
    let mut parts = counts.split_whitespace().map(|part| part.parse().ok());
    (parts.next().flatten(), parts.next().flatten())
}

/// When each commit was made. A commit Git no longer has fails the whole call:
/// the others are then asked one by one.
fn commit_times(repo: &crate::repo::Repo, heads: &BTreeSet<&str>) -> HashMap<String, i64> {
    let ask = |heads: &[&str]| {
        let mut args = vec!["log", "--no-walk", "--format=%H %ct"];
        args.extend(heads);
        args.push("--");
        repo.git(&args)
    };
    let all: Vec<&str> = heads.iter().copied().collect();
    if all.is_empty() {
        return HashMap::new();
    }
    let text = ask(&all).unwrap_or_else(|_| {
        all.iter()
            .filter_map(|head| ask(&[head]).ok())
            .collect::<Vec<_>>()
            .join("\n")
    });
    text.lines()
        .filter_map(|line| {
            let (commit, time) = line.split_once(' ')?;
            Some((commit.to_owned(), time.trim().parse().ok()?))
        })
        .collect()
}

pub fn list(context: &Context, base: &str) -> Result<Vec<Task>> {
    let repo = &context.repo;
    let listing = repo.git(&["worktree", "list", "--porcelain"])?;
    let infos = context.store.task_infos()?;
    let runs = context.store.latest_runs()?;
    let since = now() as i64 - 3 * 86400;
    let entries = context.store.queue_recent(since)?;
    let here = context.worktree();
    let base_commit = repo
        .git(&["rev-parse", "--verify", "--quiet", base])
        .unwrap_or_default();
    let refs: Vec<&str> = listing
        .lines()
        .filter_map(|line| line.strip_prefix("branch "))
        .collect();
    // An unborn branch has no commit: Git names it with zeros.
    let heads: BTreeSet<&str> = listing
        .lines()
        .filter_map(|line| line.strip_prefix("HEAD "))
        .filter(|head| head.bytes().any(|byte| byte != b'0'))
        .collect();
    let times = commit_times(repo, &heads);
    let mut known = if base_commit.is_empty() {
        HashMap::new()
    } else {
        distances(repo, &base_commit, &refs)
    };
    let mut tasks = Vec::new();
    for block in listing.split("\n\n") {
        let mut path = None;
        let mut head = String::new();
        let mut branch = String::from("(detached)");
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("worktree ") {
                path = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("HEAD ") {
                head = value.to_owned();
            } else if let Some(value) = line.strip_prefix("branch ") {
                branch = value.trim_start_matches("refs/heads/").to_owned();
            } else if line == "bare" {
                path = None;
            }
        }
        let Some(path) = path else { continue };
        // Detached heads, and a branch that moved since the listing.
        let (ahead, behind) = if base_commit.is_empty() || !times.contains_key(&head) {
            (None, None)
        } else {
            *known
                .entry(head.clone())
                .or_insert_with(|| distance(repo, &base_commit, &head))
        };
        let idle = times.get(&head).map(|time| now() as i64 - time);
        let info = infos.iter().find(|info| info.worktree == path).cloned();
        let run = runs.iter().find(|run| run.worktree == path);
        tasks.push(Task {
            name: Path::new(&path)
                .file_name()
                .map_or(path.clone(), |name| name.to_string_lossy().into_owned()),
            missing: !Path::new(&path).exists(),
            current: path == here,
            branch,
            head: head.chars().take(10).collect(),
            ahead,
            behind,
            idle,
            info,
            last_run: run.map(|run| run.id.clone()),
            last_run_state: run.map(|run| run.state.clone()),
            queue: entries
                .iter()
                .find(|entry| entry.worktree == path)
                .map(|entry| format!("{} {} {}", entry.id, entry.state, entry.note)),
            running: run.is_some_and(|run| !run.finished()),
            worktree: path,
        });
    }
    // Most relevant first: running, noted, unmerged work, then by recency.
    tasks.sort_by_key(|task| {
        (
            !task.current,
            !task.running,
            task.info.is_none(),
            task.ahead.unwrap_or(0) == 0,
            task.idle.unwrap_or(i64::MAX),
        )
    });
    Ok(tasks)
}

/// Worth showing without `--all`: something is happening or unmerged there.
pub fn active(task: &Task) -> bool {
    task.current
        || task.running
        || task.queue.is_some()
        || task.info.is_some()
        || (task.ahead.unwrap_or(0) > 0 && task.idle.unwrap_or(i64::MAX) < 3 * 86400)
}
