//! The base itself is red. A check that fails on the merged PRs may already fail on their
//! base; halving would then throw out branches that broke nothing. So a red check is first
//! run on the base alone. Red there too: the entries go back unblamed, no batch starts on
//! this base, and the machine's keeper is told once. An urgent entry (`queue add --solo`) is
//! still checked: the one that mends the base lands first, the base moves, the queue goes on.
//! A check only a signal selects judges a change against the base; the base alone is no
//! change, so its red is always the entries' own.

use std::process::Stdio;
use std::time::Duration;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::github::{self, BASE_PREFIX};
use super::{Meanwhile, Outcome, SavedBatch, check, citrus_in, git_in, log, run_priority, tree_at};
use crate::{exec::Context, manifest::now, state::QueueEntry};

const TREE: &str = "queue-base";
/// A stopped base is checked again this often: a failure that was not the code ends by itself.
const AGAIN_SECONDS: u64 = 15 * 60;
/// How often a stopped queue looks for an urgent entry or a base that moved.
const LOOK: Duration = Duration::from_secs(5);

#[derive(Clone, Serialize, Deserialize)]
struct Stop {
    tip: String,
    /// The checks that fail on `tip`.
    checks: Vec<String>,
    /// When `tip` was last checked, and how many times.
    checked: u64,
    times: u32,
    /// Commits of urgent entries that did not mend it.
    tried: Vec<String>,
}

fn key(base: &str) -> String {
    format!("queue-base-red:{base}")
}

fn read(context: &Context, base: &str) -> Result<Option<Stop>> {
    let stop: Option<Stop> = context
        .store
        .fact(&key(base))?
        .filter(|(value, _)| !value.is_empty())
        .map(|(value, _)| serde_json::from_str(&value))
        .transpose()?;
    // An older build may have stopped the queue on a check of changes.
    Ok(stop.and_then(|mut stop| {
        stop.checks.retain(|check| !of_changes(context, check));
        (!stop.checks.is_empty()).then_some(stop)
    }))
}

/// Only a signal of the planner selects it.
fn of_changes(context: &Context, check: &str) -> bool {
    context
        .manifest
        .targets
        .get(check)
        .and_then(|target| target.when.as_ref())
        .is_some_and(crate::model::Cond::needs_signal)
}

fn save(context: &Context, base: &str, stop: Option<&Stop>) -> Result<()> {
    let text = stop
        .map(serde_json::to_string)
        .transpose()?
        .unwrap_or_default();
    context.store.set_fact(&key(base), &text)
}

fn again_seconds() -> u64 {
    std::env::var("CITRUS_QUEUE_RED_BASE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(AGAIN_SECONDS)
}

/// The checks of `checks` that fail on `tip` itself. The `times`-th look has its own run, a
/// restarted processor follows the one that was started.
fn failing(context: &Context, tip: &str, checks: &[String], times: u32) -> Result<Outcome> {
    let tree = tree_at(context, TREE, tip)?;
    let mut sorted = checks.to_vec();
    sorted.sort();
    let batch = SavedBatch {
        id: format!("base-{tip}-{times}-{}", sorted.join("+")),
        tip: tip.to_owned(),
        head: tip.to_owned(),
        entries: Vec::new(),
    };
    let key = batch.run_key();
    if context.store.run_by_key(&key)?.is_none() {
        let started = citrus_in(&tree)?
            .arg("run")
            .args(&sorted)
            .args(["--base", tip, "--key", &key, "--detach", "--json"])
            .env("CITRUS_PREFER_POOL", "1")
            .env("CITRUS_WAIT_DRAINED", "1")
            .env("CITRUS_RUN_PRIORITY", run_priority().to_string())
            .stderr(Stdio::inherit())
            .output()?;
        let value: Value = serde_json::from_slice(&started.stdout).unwrap_or(Value::Null);
        ensure!(
            value["run"]["id"].is_string(),
            "start the checks of the base: {}",
            String::from_utf8_lossy(&started.stdout)
        );
    }
    check(context, Meanwhile::Nothing, &tree, &batch, &[], &[], None)
}

/// The checks that fail on `tip`, and their first errors. One the base does not have (the PR
/// adds it) cannot run there: it is not the base's failure and must not hide the others.
fn red_there(context: &Context, tip: &str, checks: &[String]) -> (Vec<String>, String) {
    match failing(context, tip, checks, 0) {
        Ok(outcome) => (outcome.failed, outcome.error),
        Err(error) if checks.len() == 1 => {
            log(&format!("{} on {tip}: {error:#}", checks[0]));
            (Vec::new(), String::new())
        }
        Err(_) => {
            let (mut red, mut errors) = (Vec::new(), Vec::new());
            for check in checks {
                let (failed, error) = red_there(context, tip, std::slice::from_ref(check));
                if !failed.is_empty() {
                    red.extend(failed);
                    errors.push(error);
                }
            }
            (red, errors.join("; "))
        }
    }
}

/// `entries` were red on `checks`. When the base fails there too, they wait again and the
/// queue of this base stops: `true`. An entry that is alone and also failed a check the base
/// passes has broken that one itself: `false`, its own verdict stands.
pub(super) fn stops(
    context: &Context,
    base: &str,
    tip: &str,
    entries: &[QueueEntry],
    checks: &[String],
) -> Result<bool> {
    let (own, checks): (Vec<String>, Vec<String>) = checks
        .iter()
        .cloned()
        .partition(|check| of_changes(context, check));
    if checks.is_empty() {
        return Ok(false);
    }
    let known = read(context, base)?.filter(|stop| stop.tip == tip);
    let unknown: Vec<String> = checks
        .iter()
        .filter(|check| {
            known
                .as_ref()
                .is_none_or(|stop| !stop.checks.contains(check))
        })
        .cloned()
        .collect();
    let mut first_error = String::new();
    let mut red: Vec<String> = Vec::new();
    if !unknown.is_empty() {
        log(&format!(
            "{} red; checking {tip} itself",
            unknown.join(", ")
        ));
        (red, first_error) = red_there(context, tip, &unknown);
    }
    let on_base = |check: &String| {
        red.contains(check)
            || known
                .as_ref()
                .is_some_and(|stop| stop.checks.contains(check))
    };
    if !checks.iter().any(on_base) {
        return Ok(false);
    }
    let own_fault = entries.len() == 1 && !(own.is_empty() && checks.iter().all(on_base));
    let first = known.is_none();
    let mut stop = known.unwrap_or_else(|| Stop {
        tip: tip.to_owned(),
        checks: Vec::new(),
        checked: now(),
        times: 0,
        tried: Vec::new(),
    });
    stop.checks.extend(red);
    stop.tried.extend(
        entries
            .iter()
            .filter(|entry| entry.solo)
            .map(|entry| entry.commit.clone()),
    );
    save(context, base, Some(&stop))?;
    if first {
        tell(context, base, &stop, &first_error);
    }
    if own_fault {
        return Ok(false);
    }
    let note = format!(
        "{} is red without it: {}; it waits until the base is mended",
        base,
        stop.checks.join(", ")
    );
    for entry in entries {
        context
            .store
            .queue_move(&entry.id, &["queued", "checking"], "queued", &note)?;
        super::publish_pr_status(context, entry);
    }
    Ok(true)
}

/// Without the program the queue's log has the text alone.
fn tell(context: &Context, base: &str, stop: &Stop, error: &str) {
    let subject = git_in(
        &context.repo.root,
        &["log", "-1", "--format=%h %s", &stop.tip],
    )
    .unwrap_or_else(|_| stop.tip.clone());
    let text = format!(
        "{base} is red at {}: {}. The merge queue stopped, no branch was thrown out. Queue the \
         fix with `citrus queue add --pr <PR> --solo`: it is checked first, then the queue goes on. {error}",
        subject.trim(),
        stop.checks.join(", ")
    );
    log(&text);
    crate::pool::tell_keeper("on-red-base", &text);
}

/// The entries that may be taken now: on a stopped base only urgent ones not tried yet.
pub(super) fn may_go(context: &Context, queued: &[QueueEntry]) -> Result<Vec<QueueEntry>> {
    let mut bases: Vec<&str> = queued.iter().map(|entry| entry.base.as_str()).collect();
    bases.sort_unstable();
    bases.dedup();
    let mut go = queued.to_vec();
    for full in bases {
        let Some(base) = full.strip_prefix(BASE_PREFIX) else {
            continue;
        };
        let Some(stop) = read(context, base)? else {
            continue;
        };
        match github::base_tip(context, base) {
            Ok(tip) if tip != stop.tip => {
                log(&format!("{base} moved; the queue goes on"));
                save(context, base, None)?;
                continue;
            }
            Ok(_) => {}
            // GitHub did not answer: still stopped, asked again at the next look.
            Err(error) => log(&format!("{base}: {error:#}")),
        }
        go.retain(|entry| entry.base != full || entry.solo && !stop.tried.contains(&entry.commit));
        if go.iter().any(|entry| entry.base == full)
            || now().saturating_sub(stop.checked) < again_seconds()
        {
            continue;
        }
        let times = stop.times + 1;
        let green = match failing(context, &stop.tip, &stop.checks, times) {
            Ok(outcome) => outcome.state == "passed",
            Err(error) => {
                log(&format!("{base}: {error:#}"));
                false
            }
        };
        if green {
            log(&format!("{base} is green again; the queue goes on"));
            save(context, base, None)?;
            go.extend(queued.iter().filter(|entry| entry.base == full).cloned());
        } else {
            let stop = Stop {
                checked: now(),
                times,
                ..stop
            };
            save(context, base, Some(&stop))?;
        }
    }
    Ok(go)
}

pub(super) fn wait() {
    std::thread::sleep(LOOK);
}
