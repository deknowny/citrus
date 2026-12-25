//! A light batch beside a heavy one. While the PR queue waits for the checks of a
//! heavy batch, waiting light PRs are merged, checked and landed from a second
//! checkout. The heavy batch then finds its base moved and is checked again on the
//! new one, where every check the light PRs did not touch is already proven.
//!
//! One thread does it all, between two looks at the heavy run (`Side::step`), so
//! two merges never happen at once. Nothing here gives a branch a bad verdict: what
//! did not land goes back to its place and its own turn tells.

use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::error::Result;

use super::github::{self, BASE_PREFIX};
use super::{SavedBatch, clear_batch, dir, git_in, log, read_batch, start_check_at, tree_at};
use crate::{exec::Context, state::QueueEntry};

/// The second checkout: made once, then moved from batch to batch.
pub(super) const TREE: &str = "queue-pr-side";
/// Names a batch checked beside another one: `last_batch` does not take it for a turn.
pub(super) const BATCH_PREFIX: &str = "s-";
/// How often a free side looks for waiting entries.
const LOOK: Duration = Duration::from_secs(10);

struct Running {
    tree: PathBuf,
    batch: SavedBatch,
    entries: Vec<QueueEntry>,
    run: String,
}

pub(super) struct Side<'a> {
    context: &'a Context,
    base: &'a str,
    /// Had their chance beside this batch; the next one is their own turn.
    passed_over: HashSet<String>,
    looked: Option<Instant>,
    running: Option<Running>,
}

/// `CITRUS_QUEUE_SIDE=0` turns it off without another build.
fn enabled() -> bool {
    std::env::var("CITRUS_QUEUE_SIDE").map_or(true, |value| value != "0")
}

/// Its pass can be reused on other sources with the same inputs.
fn reusable(context: &Context, target: &str) -> bool {
    context
        .manifest
        .targets
        .get(target)
        .is_some_and(|entry| entry.cache)
}

fn repeat_seconds() -> i64 {
    std::env::var("CITRUS_QUEUE_REPEAT_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(crate::sched::REPEAT_SECONDS)
}

/// What a stopped processor left beside its batch: the run ends, the entries wait again.
pub(super) fn recover(context: &Context) -> Result<()> {
    let tree = dir(context).join(TREE);
    let Some(batch) = read_batch(context, &tree)? else {
        return Ok(());
    };
    if let Some(run) = context.store.run_by_key(&batch.run_key())? {
        let run = context.reconcile(run)?;
        if !run.finished() {
            log(&format!("{}: cancelling its run {}", batch.id, run.id));
            context.cancel(&run)?;
        }
    }
    for id in &batch.entries {
        if let Some(entry) = context.store.queue_entry(id)?
            && entry.batch == batch.id
        {
            requeue(context, &entry, "its check beside another batch stopped")?;
        }
    }
    clear_batch(context, &tree)
}

fn requeue(context: &Context, entry: &QueueEntry, note: &str) -> Result<()> {
    if context
        .store
        .queue_move(&entry.id, &["checking"], "queued", note)?
    {
        super::publish_pr_status(context, entry);
    }
    Ok(())
}

impl<'a> Side<'a> {
    /// Beside the check of `entries`, in the given round of their landing. A light batch
    /// moves the base, so only the first rounds have one: the last ones are for landing.
    pub(super) fn beside(
        context: &'a Context,
        base: &'a str,
        entries: &[QueueEntry],
        round: usize,
    ) -> super::Meanwhile<'a> {
        if !enabled() || round >= super::SIDE_ROUNDS || entries.iter().any(|entry| entry.solo) {
            return super::Meanwhile::Nothing;
        }
        super::Meanwhile::Light(Box::new(Self {
            context,
            base,
            passed_over: HashSet::new(),
            looked: None,
            running: None,
        }))
    }

    /// One look: start a light batch, or land the one whose checks ended. `beside`: the
    /// run of the heavy batch.
    pub(super) fn step(&mut self, beside: &str) {
        let done = if self.running.is_some() {
            self.follow()
        } else if self.looked.is_none_or(|at| at.elapsed() >= LOOK) {
            self.looked = Some(Instant::now());
            self.start(beside)
        } else {
            Ok(())
        };
        if let Err(error) = done {
            log(&format!("beside the batch: {error:#}"));
            self.stop("its check beside another batch broke");
        }
    }

    fn start(&mut self, beside: &str) -> Result<()> {
        let (context, store) = (self.context, &self.context.store);
        if super::paused(context).is_some() {
            return Ok(());
        }
        let heavy: Vec<String> = store
            .targets(beside)?
            .into_iter()
            .map(|target| target.target)
            .collect();
        let mut is_heavy = false;
        for target in &heavy {
            is_heavy |= store
                .typical_seconds(target)?
                .is_none_or(|seconds| seconds > super::light_seconds());
        }
        if !is_heavy {
            return Ok(());
        }
        // A pass of these holds for the very same sources only: the moved base repeats them all.
        let mut always = Vec::new();
        for target in heavy.iter().filter(|target| !reusable(context, target)) {
            always.push(store.usual_seconds(target)?);
        }
        if !crate::sched::may_go_beside(&always, repeat_seconds()) {
            return Ok(());
        }
        let queued = store.queue_in(&["queued"])?;
        // An entry that must land alone is next: the base stays still for it.
        if queued.iter().any(|entry| entry.solo) {
            return Ok(());
        }
        let mut picked = Vec::new();
        for entry in queued {
            if entry.base.strip_prefix(BASE_PREFIX) != Some(self.base)
                || self.passed_over.contains(&entry.id)
            {
                continue;
            }
            let Some(needs) = super::light_checks(context, &entry) else {
                continue;
            };
            let mut repeated = always.clone();
            for target in needs
                .iter()
                .filter(|target| heavy.contains(target) && reusable(context, target))
            {
                repeated.push(store.usual_seconds(target)?);
            }
            if crate::sched::may_go_beside(&repeated, repeat_seconds())
                && !super::changes_ci_config(context, &entry)
            {
                picked.push(entry);
            }
            if picked.len() == super::batch_size() {
                break;
            }
        }
        if picked.is_empty() {
            return Ok(());
        }

        let tip = github::base_tip(context, self.base)?;
        github::fetch_heads(context, self.base, &picked)?;
        let tree = tree_at(context, TREE, &tip)?;
        clear_batch(context, &tree)?;
        let mut entries = Vec::new();
        for entry in picked {
            // One chance beside this batch, whatever comes of it.
            self.passed_over.insert(entry.id.clone());
            if git_in(&tree, &["merge", "--no-edit", "--quiet", &entry.commit]).is_ok() {
                entries.push(entry);
            } else {
                let _ = git_in(&tree, &["merge", "--abort"]);
            }
        }
        if entries.is_empty() {
            return Ok(());
        }
        let mut batch = SavedBatch::new(&tip, git_in(&tree, &["rev-parse", "HEAD"])?, &entries);
        batch.id = batch.id.replacen("b-", BATCH_PREFIX, 1);
        // Saved before the first move: whoever comes after a stop finds them all.
        store.set_fact(&super::batch_key(&tree), &serde_json::to_string(&batch)?)?;
        self.running = Some(Running {
            tree,
            batch,
            entries,
            run: String::new(),
        });
        let running = self.running.as_mut().expect("just set");
        let mut taken = 0;
        for entry in &running.entries {
            store.queue_set(&entry.id, "batch", &running.batch.id)?;
            if store.queue_move(
                &entry.id,
                &["queued"],
                "checking",
                "checking beside a heavy batch",
            )? {
                taken += 1;
                super::publish_pr_status(context, entry);
            }
        }
        if taken < running.entries.len() {
            // One was withdrawn meanwhile: the merged tree is not what may land.
            self.stop("another entry of its batch was withdrawn");
            return Ok(());
        }
        let priority = super::run_priority().max(crate::lanes::MERGE_QUEUE_SIDE);
        running.run = start_check_at(context, &running.tree, &running.batch, priority)?;
        for entry in &running.entries {
            store.queue_set(&entry.id, "run", &running.run)?;
        }
        log(&format!(
            "{}: {} beside run {beside} in run {}",
            running.batch.id,
            running
                .entries
                .iter()
                .map(|entry| entry.branch.as_str())
                .collect::<Vec<_>>()
                .join(", "),
            running.run
        ));
        Ok(())
    }

    fn follow(&mut self) -> Result<()> {
        let Some(running) = &self.running else {
            return Ok(());
        };
        let Some(run) = self.context.store.run(&running.run)? else {
            self.stop("its run beside another batch disappeared");
            return Ok(());
        };
        let run = self.context.reconcile(run)?;
        if !run.finished() {
            return Ok(());
        }
        log(&format!(
            "{}: run {} {}",
            running.batch.id, run.id, run.state
        ));
        if run.state != "passed" {
            self.stop(&format!(
                "run {} beside another batch {}; checking on its own turn",
                run.id, run.state
            ));
            return Ok(());
        }
        let landed = github::land_checked(
            self.context,
            self.base,
            &running.tree,
            &running.batch,
            &running.entries,
        )?;
        self.stop(if landed {
            ""
        } else {
            "the base moved; checking on its own turn"
        });
        Ok(())
    }

    /// The heavy batch is about to land, or this one is over: nothing keeps running.
    fn stop(&mut self, note: &str) {
        let Some(running) = self.running.take() else {
            return;
        };
        let stop = || -> Result<()> {
            let store = &self.context.store;
            if let Some(run) = store.run_by_key(&running.batch.run_key())? {
                let run = self.context.reconcile(run)?;
                if !run.finished() {
                    self.context.cancel(&run)?;
                }
            }
            for entry in &running.entries {
                requeue(self.context, entry, note)?;
            }
            clear_batch(self.context, &running.tree)
        };
        if let Err(error) = stop() {
            // The saved batch is still there: the next processor clears it.
            log(&format!("{}: {error:#}", running.batch.id));
        }
    }
}

impl Drop for Side<'_> {
    fn drop(&mut self) {
        self.stop("the batch beside it is landing; its own turn is next");
    }
}
