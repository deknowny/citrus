//! PRs landed through GitHub, with statuses on the queued head. Waiting PRs of
//! one base are merged together, checked once and merged one after another.

use crate::error::{Context as _, Result, anyhow, bail, ensure};
use serde::Deserialize;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{SavedBatch, check, finish_landed, git_in, log, side::Side, tree_at};
use crate::{exec::Context, state::QueueEntry};

pub(super) const BASE_PREFIX: &str = "github-pr:";
/// The checkout PRs are merged and checked in.
pub(super) const TREE: &str = "queue-pr";
const QUEUE_CONTEXT: &str = "Citrus / merge queue";
const CHECK_CONTEXT: &str = "Citrus / checks";

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize)]
struct Ref {
    #[serde(rename = "ref")]
    name: String,
    sha: String,
    repo: Option<Repository>,
}

#[derive(Deserialize)]
struct Pull {
    #[serde(default)]
    body: Option<String>,
    head: Ref,
    base: Ref,
    state: String,
    draft: bool,
    merged: bool,
    merge_commit_sha: Option<String>,
}

#[derive(Deserialize)]
struct Merge {
    merged: bool,
    sha: String,
}

#[derive(Deserialize)]
struct GitObject {
    sha: String,
}

#[derive(Deserialize)]
struct GitCommit {
    tree: GitObject,
    parents: Vec<GitObject>,
}

/// GitHub did not answer (`sched::github_is_away`): no verdict on a PR follows from it.
#[derive(Debug)]
struct Away(String);

impl std::fmt::Display for Away {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Away {}

fn is_away(error: &crate::error::Error) -> bool {
    error.downcast_ref::<Away>().is_some()
}

/// `git_in` for a command that talks to origin.
fn git_remote(context: &Context, args: &[&str]) -> Result<String> {
    git_in(&context.repo.root, args).map_err(|error| {
        let text = error.to_string();
        if crate::sched::github_is_away(&text) {
            Away(text).into()
        } else {
            error
        }
    })
}

/// While GitHub is away the PRs wait in the queue; releases go on.
#[derive(Default)]
pub(super) struct Hold {
    tries: u32,
    until: Option<Instant>,
    /// So many next entries go one by one: something in their batch is refused again and again.
    alone: usize,
}

#[derive(Debug, PartialEq)]
enum Next {
    Wait(u64),
    Alone,
    Fail,
}

impl Hold {
    /// After about an hour of tries an answering GitHub refuses something of this very batch.
    /// Its entries then go one by one, and one that is refused three times more fails: it
    /// would keep every other PR waiting.
    const TRIES: u32 = 12;

    pub(super) fn may_go(&self, mut queued: Vec<QueueEntry>) -> Vec<QueueEntry> {
        if self.until.is_some_and(|until| Instant::now() < until) {
            queued.retain(|entry| !entry.base.starts_with(BASE_PREFIX));
        }
        queued
    }

    pub(super) fn part(&self, batch: Vec<QueueEntry>) -> Vec<QueueEntry> {
        let most = if self.alone > 0 { 1 } else { batch.len() };
        batch.into_iter().take(most).collect()
    }

    /// An entry or a batch got its verdict.
    fn done(&mut self) {
        self.until = None;
        self.alone = self.alone.saturating_sub(1);
        self.tries = if self.alone > 0 { Self::TRIES - 3 } else { 0 };
    }

    /// `limit`: the seconds until GitHub takes calls again, 0 when it does now, `None` when
    /// it does not answer at all.
    fn next(&mut self, entries: usize, limit: Option<u64>) -> Next {
        if let Some(seconds @ 1..) = limit {
            return Next::Wait(seconds);
        }
        self.tries += 1;
        if limit.is_none() {
            // An outage, however long, leaves three tries after it.
            self.tries = self.tries.min(Self::TRIES - 3);
        } else if self.tries >= Self::TRIES {
            if entries == 1 {
                self.done();
                return Next::Fail;
            }
            self.alone = entries;
            self.tries = Self::TRIES - 3;
            return Next::Alone;
        }
        Next::Wait(match self.tries {
            1 => 15,
            _ if self.alone > 0 => 60,
            tries => 60 * u64::from(tries - 1),
        })
    }

    /// `land_all` is over.
    pub(super) fn after(
        &mut self,
        context: &Context,
        batch: &[QueueEntry],
        landed: Result<()>,
    ) -> Result<()> {
        let Err(error) = landed else {
            self.done();
            return Ok(());
        };
        match self.next(batch.len(), limited_for(context, batch)) {
            Next::Wait(seconds) => {
                log(&format!(
                    "GitHub is away ({error:#}); the PRs stay queued, again in {seconds} s"
                ));
                self.until = Some(Instant::now() + Duration::from_secs(seconds));
            }
            Next::Alone => log(&format!(
                "GitHub answers, but not for this batch ({error:#}); one PR at a time"
            )),
            Next::Fail => {
                let note = format!("GitHub answers, but not for this PR: {error:#}");
                for entry in batch {
                    context
                        .store
                        .queue_move(&entry.id, &["queued"], "failed", &note)?;
                    super::publish_pr_status(context, entry);
                }
            }
        }
        Ok(())
    }
}

/// `Hold::next` explains the value. This call answers, and costs nothing, also when the
/// limit is used up. Git goes another way than the API: both have to answer.
fn limited_for(context: &Context, batch: &[QueueEntry]) -> Option<u64> {
    let limits: serde_json::Value = api("rate_limit", &[]).ok()?;
    let base = batch.first()?.base.strip_prefix(BASE_PREFIX)?;
    if base_tip(context, base).is_err_and(|error| is_away(&error)) {
        return None;
    }
    Some(limit_seconds(&limits, crate::manifest::now()))
}

fn limit_seconds(limits: &serde_json::Value, now: u64) -> u64 {
    let core = &limits["resources"]["core"];
    if core["remaining"].as_u64() != Some(0) {
        return 0;
    }
    let reset = core["reset"].as_u64().unwrap_or(now);
    // The clocks differ a little; a wrong one must not stop the queue for a day.
    reset.saturating_sub(now).min(3600) + 5
}

struct GitHub {
    repo: String,
    number: u64,
}

impl GitHub {
    fn new(context: &Context, number: u64) -> Result<Self> {
        ensure!(number > 0, "PR number must be positive");
        let remote = context.repo.git(&["remote", "get-url", "origin"])?;
        let repo = [
            "https://github.com/",
            "git@github.com:",
            "ssh://git@github.com/",
        ]
        .iter()
        .find_map(|prefix| remote.strip_prefix(prefix))
        .context("--pr needs a github.com origin")?;
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        let valid = |part: &str| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        };
        ensure!(
            repo.split_once('/')
                .is_some_and(|(owner, name)| valid(owner) && valid(name)),
            "origin must refer to a GitHub owner/repository"
        );
        Ok(Self {
            repo: repo.into(),
            number,
        })
    }

    fn url(&self) -> String {
        format!("https://github.com/{}/pull/{}", self.repo, self.number)
    }

    fn endpoint(&self) -> String {
        format!("repos/{}/pulls/{}", self.repo, self.number)
    }

    fn pull(&self) -> Result<Pull> {
        let pull: Pull = api(&self.endpoint(), &[])?;
        for reference in [&pull.head, &pull.base] {
            ensure!(
                reference
                    .repo
                    .as_ref()
                    .is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(&self.repo)),
                "queue only accepts pull requests between branches of origin"
            );
            ensure!(
                reference.sha.len() == 40 && reference.sha.bytes().all(|c| c.is_ascii_hexdigit()),
                "GitHub returned an invalid commit SHA"
            );
        }
        Ok(pull)
    }

    fn status(&self, commit: &str, context: &str, state: &str, description: &str) -> Result<()> {
        let endpoint = format!("repos/{}/statuses/{commit}", self.repo);
        let _: serde_json::Value = api(
            &endpoint,
            &[
                "-f",
                &format!("state={state}"),
                "-f",
                &format!("context={context}"),
                "-f",
                &format!("description={description}"),
                "-f",
                &format!("target_url={}", self.url()),
            ],
        )?;
        Ok(())
    }
}

fn api<T: serde::de::DeserializeOwned>(endpoint: &str, args: &[&str]) -> Result<T> {
    let output = std::process::Command::new(crate::repo::gh()?)
        .args(["api", "--hostname", "github.com", endpoint])
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .output()
        .context("run the GitHub CLI (gh)")?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        let text = format!("GitHub API {endpoint}: {}", said.trim());
        if crate::sched::github_is_away(&said) {
            return Err(Away(text).into());
        }
        bail!(text);
    }
    serde_json::from_slice(&output.stdout).context("decode GitHub response")
}

/// An open, ready PR as the queue takes it.
pub(super) struct Admitted {
    pub url: String,
    pub base: String,
    pub branch: String,
    pub commit: String,
    /// The issues its body closes, `owner/repo#N`.
    pub closes: Vec<String>,
}

pub(super) fn admission(context: &Context, number: u64) -> Result<Admitted> {
    let github = GitHub::new(context, number)?;
    let pull = github.pull()?;
    ensure!(
        pull.state == "open" && !pull.draft,
        "PR must be open and ready for review"
    );
    Ok(Admitted {
        url: github.url(),
        base: format!("{BASE_PREFIX}{}", pull.base.name),
        branch: pull.head.name,
        commit: pull.head.sha,
        closes: crate::work::closing_issues(pull.body.as_deref().unwrap_or(""), &github.repo),
    })
}

/// The merged commit is local before the queue releases from it.
fn fetch_base(context: &Context, base: &str) {
    let base_ref = format!("refs/heads/{base}");
    if let Err(error) = git_in(
        &context.repo.root,
        &["fetch", "--quiet", "--", "origin", &base_ref],
    ) {
        log(&format!("fetch {base} after the PR merge: {error:#}"));
    }
}

/// The commit the base stands on now. `base.sha` of a pull request is no such
/// thing: GitHub keeps the base as it was when the PR last changed. 23.12: the
/// queue checked merges with that old base, so a PR that waited landed on a
/// base nobody had checked it with, and a conflict showed only after the check.
pub(super) fn base_tip(context: &Context, base: &str) -> Result<String> {
    let base_ref = format!("refs/heads/{base}");
    let listed = git_remote(
        context,
        &["ls-remote", "--exit-code", "--", "origin", &base_ref],
    )?;
    let sha = listed.split_whitespace().next().unwrap_or_default();
    ensure!(
        sha.len() == 40 && sha.bytes().all(|c| c.is_ascii_hexdigit()),
        "origin returned no commit for {base}"
    );
    Ok(sha.to_owned())
}

fn for_entry(context: &Context, entry: &QueueEntry) -> Result<GitHub> {
    let number = entry
        .worktree
        .rsplit('/')
        .next()
        .context("missing PR number")?
        .parse()?;
    let github = GitHub::new(context, number)?;
    ensure!(
        github.url() == entry.worktree,
        "origin no longer matches the queued PR"
    );
    Ok(github)
}

pub(super) fn publish(context: &Context, entry: &QueueEntry) -> Result<()> {
    // Read the latest state under the publication lock so an admission or
    // cancellation cannot overwrite a newer processor status.
    let dir = context.repo.state_dir();
    crate::repo::private_dir(&dir)?;
    let path = dir.join("github-queue-status.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    use std::os::fd::AsRawFd;
    // SAFETY: the file owns a valid descriptor for the lifetime of the lock.
    ensure!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0,
        "lock GitHub status: {}",
        std::io::Error::last_os_error()
    );
    let latest = context
        .store
        .queue_entry(&entry.id)?
        .context("missing queue entry")?;
    let (state, description) = match latest.state.as_str() {
        "queued" => ("pending", "В очереди"),
        "checking" => ("pending", "Проверяется"),
        "merged" => ("success", "Влито"),
        "conflict" => ("failure", "Конфликт с целевой веткой"),
        "cancelled" => ("error", "Снято с очереди"),
        _ => ("failure", "Проверка или слияние не прошли"),
    };
    for_entry(context, &latest)?.status(&latest.commit, QUEUE_CONTEXT, state, description)
}

/// Whether GitHub has merged the entry's commit.
pub(super) fn merged(context: &Context, entry: &QueueEntry) -> Result<bool> {
    let pull = for_entry(context, entry)?.pull()?;
    Ok(pull.merged && pull.head.sha == entry.commit)
}

/// The check of an entry that left the queue ends without a verdict.
pub(super) fn check_stopped(context: &Context, entry: &QueueEntry) -> Result<()> {
    for_entry(context, entry)?.status(
        &entry.commit,
        CHECK_CONTEXT,
        "error",
        "Citrus не завершил проверку",
    )
}

fn still_matches(pull: &Pull, entry: &QueueEntry, base: &str) -> Result<()> {
    ensure!(
        pull.state == "open" && !pull.draft,
        "PR is no longer open and ready"
    );
    ensure!(
        pull.head.sha == entry.commit,
        "PR head changed; queue the new commit"
    );
    ensure!(pull.base.name == base, "PR was retargeted; queue it again");
    Ok(())
}

/// Land PRs of one base: together, or by halves when their check is red. An error means that
/// GitHub is away: what did not land is queued again.
pub(super) fn land_all(context: &Context, entries: &[QueueEntry]) -> Result<()> {
    if entries.len() > 1 {
        match land_together(context, entries) {
            Ok(Together::Done) => return Ok(()),
            Ok(Together::Split) => {}
            Err(error) if is_away(&error) => {
                put_back(context, entries, &error);
                return Err(error);
            }
            Err(error) => log(&format!("PR batch: {error:#}; taking it apart")),
        }
        // What the batch did not land goes back to the queue's order.
        for entry in entries {
            if let Err(error) = context.store.queue_move(
                &entry.id,
                &["checking"],
                "queued",
                "its batch did not land; checking in a smaller one",
            ) {
                log(&format!("{}: {error:#}", entry.id));
            }
        }
        let still = |half: &[QueueEntry]| -> Vec<QueueEntry> {
            half.iter()
                .filter(|entry| {
                    matches!(context.store.queue_entry(&entry.id), Ok(Some(now)) if now.state == "queued")
                })
                .cloned()
                .collect()
        };
        let (left, right) = entries.split_at(entries.len().div_ceil(2));
        for half in [left, right] {
            land_all(context, &still(half))?;
        }
        return Ok(());
    }
    let Some(entry) = entries.first() else {
        return Ok(());
    };
    if let Err(error) = land(context, entry) {
        if is_away(&error) {
            put_back(context, entries, &error);
            return Err(error);
        }
        log(&format!("{} PR queue: {error:#}", entry.id));
        if let Err(error) = context.store.queue_move(
            &entry.id,
            &["queued", "checking"],
            "failed",
            &format!("{error:#}"),
        ) {
            log(&format!("{}: {error:#}", entry.id));
        }
    }
    super::publish_pr_status(context, entry);
    Ok(())
}

/// The next try follows the check these entries already have (`saved_check`).
fn put_back(context: &Context, entries: &[QueueEntry], error: &crate::error::Error) {
    // `citrus queue` shows it: a rejected token waits for a person.
    let note = format!("GitHub is away; tried again when it answers: {error:#}");
    for entry in entries {
        if let Err(error) =
            context
                .store
                .queue_move(&entry.id, &["queued", "checking"], "queued", &note)
        {
            log(&format!("{}: {error:#}", entry.id));
        }
    }
}

enum Together {
    /// Every entry landed or left the batch with its own verdict.
    Done,
    /// The combined check is red, or part of the batch could not be merged.
    Split,
}

/// Merge the PRs on the tip of their base, check the result once, then merge
/// each through GitHub. Main ends at exactly the checked tree.
fn land_together(context: &Context, entries: &[QueueEntry]) -> Result<Together> {
    let base = entries[0]
        .base
        .strip_prefix(BASE_PREFIX)
        .context("missing PR base")?;
    let mut batch: Vec<(GitHub, &QueueEntry)> = Vec::new();
    for entry in entries {
        let github = for_entry(context, entry)?;
        let pull = github.pull()?;
        if pull.merged || still_matches(&pull, entry, base).is_err() {
            // Alone it gets its own verdict: landed already, or refused.
            land_all(context, std::slice::from_ref(entry))?;
        } else if context.store.queue_move(
            &entry.id,
            &["queued"],
            "checking",
            "checking with other PRs",
        )? {
            super::publish_pr_status(context, entry);
            batch.push((github, entry));
        }
    }

    for round in 0..super::PUSH_ATTEMPTS {
        if batch.len() < 2 {
            return Ok(if batch.is_empty() {
                Together::Done
            } else {
                Together::Split
            });
        }
        let tip = base_tip(context, base)?;
        let mut refs = vec![format!("refs/heads/{base}")];
        refs.extend(
            batch
                .iter()
                .map(|(github, _)| format!("refs/pull/{}/head", github.number)),
        );
        let mut fetch = vec!["fetch", "--quiet", "--", "origin"];
        fetch.extend(refs.iter().map(String::as_str));
        git_remote(context, &fetch)?;

        let own: Vec<QueueEntry> = batch.iter().map(|(_, entry)| (*entry).clone()).collect();
        let saved = saved_check(context, &tip, &own)?;
        let tree = match &saved {
            Some((tree, _)) => tree.clone(),
            None => tree_at(context, TREE, &tip)?,
        };
        let mut merged = Vec::new();
        for (github, entry) in batch {
            if saved.is_some() {
                merged.push((github, entry));
                continue;
            }
            if git_in(&tree, &["merge", "--no-edit", "--quiet", &entry.commit]).is_ok() {
                merged.push((github, entry));
                continue;
            }
            let _ = git_in(&tree, &["merge", "--abort"]);
            let (state, note) = if merged.is_empty() {
                ("conflict", "cannot merge PR into its base")
            } else {
                // With the PRs before it landed, its own turn tells.
                (
                    "queued",
                    "conflicts with a PR ahead of it; checked after that one",
                )
            };
            context
                .store
                .queue_move(&entry.id, &["checking"], state, note)?;
            super::publish_pr_status(context, entry);
        }
        batch = merged;
        if batch.len() < 2 {
            continue;
        }

        let own: Vec<QueueEntry> = batch.iter().map(|(_, entry)| (*entry).clone()).collect();
        log(&format!(
            "checking {} PRs together: {}",
            own.len(),
            own.iter()
                .map(|entry| entry.branch.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        let saved = match saved {
            Some((_, saved)) => saved,
            None => save_check(context, &tree, &tip, &own)?,
        };
        for (github, entry) in &batch {
            context.store.queue_set(&entry.id, "batch", &saved.id)?;
            github.status(
                &entry.commit,
                CHECK_CONTEXT,
                "pending",
                "Citrus проверяет результат слияния",
            )?;
        }
        let meanwhile = Side::beside(context, base, &own, round);
        let outcome = check(context, meanwhile, &tree, &saved, &[], &own, None)?;
        if outcome.state != "passed" {
            if super::red::stops(context, base, &tip, &own, &outcome.failed)? {
                return Ok(Together::Done);
            }
            log(&format!(
                "PR batch run {} {}: halving",
                outcome.run, outcome.state
            ));
            return Ok(Together::Split);
        }
        // The check took a while: only the checked commits on the checked base land.
        let (mut moved, mut kept) = (base_tip(context, base)? != tip, Vec::new());
        for (github, entry) in batch {
            let latest = github.pull()?;
            if let Err(error) = still_matches(&latest, entry, base) {
                moved = true;
                context
                    .store
                    .queue_move(&entry.id, &["checking"], "failed", &error.to_string())?;
                super::publish_pr_status(context, entry);
            } else {
                kept.push((github, entry));
            }
        }
        batch = kept;
        if moved {
            log("GitHub PR base or heads moved; checking the batch again");
            continue;
        }

        let pairs: Vec<(&GitHub, &QueueEntry)> = batch
            .iter()
            .map(|(github, entry)| (github, *entry))
            .collect();
        merge_checked(context, base, &tree, &tip, &pairs)?;
        return Ok(Together::Done);
    }
    bail!("GitHub PR base kept moving under the batch")
}

/// Merge the PRs of a checked tree one after another; the last merge must be that tree.
fn merge_checked(
    context: &Context,
    base: &str,
    tree: &Path,
    tip: &str,
    batch: &[(&GitHub, &QueueEntry)],
) -> Result<()> {
    let expected_tree = git_in(tree, &["rev-parse", "HEAD^{tree}"])?;
    let mut parent = tip.to_owned();
    let mut chained = true;
    let mut landed: Vec<&QueueEntry> = Vec::new();
    let mut failure = None;
    for (github, entry) in batch {
        // No early return: the PRs merged before this one are finished below.
        if let Err(error) = github.status(
            &entry.commit,
            CHECK_CONTEXT,
            "success",
            "Проверки Citrus прошли",
        ) {
            log(&format!("GitHub status: {error:#}"));
        }
        match merge_pull(github, entry, base) {
            Ok(sha) => {
                let commit =
                    api::<GitCommit>(&format!("repos/{}/git/commits/{sha}", github.repo), &[]);
                chained &= commit.is_ok_and(|commit| {
                    commit.parents.first().is_some_and(|p| p.sha == parent)
                        && (landed.len() + 1 < batch.len() || commit.tree.sha == expected_tree)
                });
                parent = sha;
                landed.push(entry);
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }
    fetch_base(context, base);
    let note = if chained && failure.is_none() {
        format!("merged through GitHub with {} PRs", landed.len())
    } else {
        "GitHub merged the PR; the landed base and tree could not be verified".to_owned()
    };
    for entry in &landed {
        // The last merge carries the whole batch: one release takes it all.
        finish_landed(context, entry, &parent, &note)?;
        super::publish_pr_status(context, entry);
    }
    failure.map_or(Ok(()), Err)
}

/// Land a batch checked beside another one. `false`: its base or a head moved, nothing landed.
pub(super) fn land_checked(
    context: &Context,
    base: &str,
    tree: &Path,
    batch: &SavedBatch,
    entries: &[QueueEntry],
) -> Result<bool> {
    let mut pulls = Vec::new();
    for entry in entries {
        let github = for_entry(context, entry)?;
        if still_matches(&github.pull()?, entry, base).is_err() {
            return Ok(false);
        }
        pulls.push((github, entry));
    }
    if git_in(tree, &["rev-parse", "HEAD"])? != batch.head || base_tip(context, base)? != batch.tip
    {
        return Ok(false);
    }
    let pairs: Vec<(&GitHub, &QueueEntry)> = pulls
        .iter()
        .map(|(github, entry)| (github, *entry))
        .collect();
    merge_checked(context, base, tree, &batch.tip, &pairs)?;
    Ok(true)
}

/// The base and the heads of the entries' PRs, local before they are merged.
pub(super) fn fetch_heads(context: &Context, base: &str, entries: &[QueueEntry]) -> Result<()> {
    let mut refs = vec![format!("refs/heads/{base}")];
    for entry in entries {
        refs.push(format!(
            "refs/pull/{}/head",
            for_entry(context, entry)?.number
        ));
    }
    let mut fetch = vec!["fetch", "--quiet", "--", "origin"];
    fetch.extend(refs.iter().map(String::as_str));
    git_remote(context, &fetch).map(|_| ())
}

/// The check a stopped processor left for exactly these entries on this base: followed, not
/// started anew. A check of anything else nobody waits for any more: cancelled (23.12: such
/// a run held the pool for an hour beside the one that replaced it).
fn saved_check(
    context: &Context,
    tip: &str,
    entries: &[QueueEntry],
) -> Result<Option<(PathBuf, SavedBatch)>> {
    let tree = super::dir(context).join(TREE);
    let Some(batch) = super::read_batch(context, &tree)? else {
        return Ok(None);
    };
    let Some(run) = context.store.run_by_key(&batch.run_key())? else {
        return Ok(None);
    };
    let run = context.reconcile(run)?;
    let same = batch.tip == tip
        && batch
            .entries
            .iter()
            .eq(entries.iter().map(|entry| &entry.id))
        && git_in(&tree, &["rev-parse", "HEAD"]).is_ok_and(|head| head == batch.head);
    if same && (!run.finished() || run.state == "passed") {
        log(&format!("{}: following run {}", batch.id, run.id));
        return Ok(Some((tree, batch)));
    }
    if !run.finished() {
        log(&format!("{}: cancelling its run {}", batch.id, run.id));
        context.cancel(&run)?;
    }
    Ok(None)
}

/// The merged tree is saved with its entries before its check starts.
fn save_check(
    context: &Context,
    tree: &Path,
    tip: &str,
    entries: &[QueueEntry],
) -> Result<SavedBatch> {
    let batch = SavedBatch::new(tip, git_in(tree, &["rev-parse", "HEAD"])?, entries);
    context
        .store
        .set_fact(&super::batch_key(tree), &serde_json::to_string(&batch)?)?;
    Ok(batch)
}

/// Merge a checked PR through GitHub: the merge commit.
fn merge_pull(github: &GitHub, entry: &QueueEntry, base: &str) -> Result<String> {
    let mut last = None;
    // Right after the previous merge GitHub may still compute this PR's
    // mergeability against the new base and refuse (405).
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_secs(3));
        }
        let merged = api::<Merge>(
            &format!("{}/merge", github.endpoint()),
            &[
                "-X",
                "PUT",
                "-f",
                &format!("sha={}", entry.commit),
                "-f",
                "merge_method=merge",
            ],
        );
        match merged {
            Ok(merged) if merged.merged => return Ok(merged.sha),
            result => last = result.err(),
        }
        // A lost response can follow a successful merge. Reconcile from GitHub.
        let latest = github.pull()?;
        if latest.merged && latest.head.sha == entry.commit && latest.base.name == base {
            return latest
                .merge_commit_sha
                .context("merged PR has no merge commit");
        }
        still_matches(&latest, entry, base)?;
    }
    Err(last
        .unwrap_or_else(|| anyhow!("PR still open"))
        .context("GitHub merge failed"))
}

fn land(context: &Context, entry: &QueueEntry) -> Result<()> {
    let github = for_entry(context, entry)?;
    let base = entry
        .base
        .strip_prefix(BASE_PREFIX)
        .context("missing PR base")?;
    let pull = github.pull()?;
    if pull.merged && pull.head.sha == entry.commit && pull.base.name == base {
        let sha = pull
            .merge_commit_sha
            .context("merged PR has no merge commit")?;
        fetch_base(context, base);
        return finish_landed(context, entry, &sha, "GitHub reports the PR merged");
    }
    still_matches(&pull, entry, base)?;
    if !context
        .store
        .queue_move(&entry.id, &["queued"], "checking", "checking GitHub PR")?
    {
        return Ok(());
    }
    publish(context, entry)?;

    for round in 0..super::PUSH_ATTEMPTS {
        let pull = github.pull()?;
        still_matches(&pull, entry, base)?;
        let tip = &base_tip(context, base)?;
        let base_ref = format!("refs/heads/{base}");
        let pr_ref = format!("refs/pull/{}/head", github.number);
        git_remote(
            context,
            &["fetch", "--quiet", "--", "origin", &base_ref, &pr_ref],
        )?;

        let entries = std::slice::from_ref(entry);
        let saved = saved_check(context, tip, entries)?;
        let tree = match &saved {
            Some((tree, _)) => tree.clone(),
            None => tree_at(context, TREE, tip)?,
        };
        if saved.is_none()
            && git_in(&tree, &["merge", "--no-edit", "--quiet", &entry.commit]).is_err()
        {
            let _ = git_in(&tree, &["merge", "--abort"]);
            context.store.queue_move(
                &entry.id,
                &["checking"],
                "conflict",
                "cannot merge PR into its base",
            )?;
            return Ok(());
        }
        let batch = match saved {
            Some((_, saved)) => saved,
            None => save_check(context, &tree, tip, entries)?,
        };
        context.store.queue_set(&entry.id, "batch", &batch.id)?;
        github.status(
            &entry.commit,
            CHECK_CONTEXT,
            "pending",
            "Citrus проверяет результат слияния",
        )?;
        let outcome = match check(
            context,
            Side::beside(context, base, entries, round),
            &tree,
            &batch,
            &[],
            entries,
            None,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                let _ = github.status(
                    &entry.commit,
                    CHECK_CONTEXT,
                    "error",
                    "Citrus не завершил проверку",
                );
                return Err(error);
            }
        };
        context.store.queue_set(&entry.id, "run", &outcome.run)?;
        if outcome.state != "passed" {
            if super::red::stops(context, base, tip, entries, &outcome.failed)? {
                return Ok(());
            }
            // The verdict stands also when GitHub cannot be told.
            if let Err(error) = github.status(
                &entry.commit,
                CHECK_CONTEXT,
                "failure",
                "Проверки Citrus не прошли",
            ) {
                log(&format!("GitHub status: {error:#}"));
            }
            bail!("Citrus run {} {}", outcome.run, outcome.state);
        }
        let latest = github.pull()?;
        still_matches(&latest, entry, base)?;
        if base_tip(context, base)? != *tip {
            log("GitHub PR base moved; checking again");
            continue;
        }

        let expected_tree = git_in(&tree, &["rev-parse", "HEAD^{tree}"])?;
        github.status(
            &entry.commit,
            CHECK_CONTEXT,
            "success",
            "Проверки Citrus прошли",
        )?;
        let sha = merge_pull(&github, entry, base)?;
        let landed = api::<GitCommit>(&format!("repos/{}/git/commits/{sha}", github.repo), &[]);
        let verified = landed.is_ok_and(|commit| {
            commit.tree.sha == expected_tree
                && commit
                    .parents
                    .first()
                    .is_some_and(|parent| parent.sha == *tip)
        });
        let note = if verified {
            format!("merged through {}", github.url())
        } else {
            let note = "GitHub merged the PR; the landed base and tree could not be verified";
            log(note);
            if let Err(error) = github.status(
                &entry.commit,
                CHECK_CONTEXT,
                "error",
                "Результат слияния требует проверки",
            ) {
                log(&format!("GitHub status: {error:#}"));
            }
            note.to_owned()
        };
        fetch_base(context, base);
        return finish_landed(context, entry, &sha, &note);
    }
    bail!("GitHub PR base kept moving; retry the queue entry")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_used_up_limit_is_waited_for_and_blames_nobody() {
        let limits = |remaining: u64, reset: u64| serde_json::json!({"resources": {"core": {"remaining": remaining, "reset": reset}}});
        assert_eq!(limit_seconds(&limits(0, 4400), 1000), 3405);
        assert_eq!(limit_seconds(&limits(0, 900), 1000), 5);
        assert_eq!(limit_seconds(&limits(0, 999_999), 1000), 3605);
        assert_eq!(limit_seconds(&limits(7, 4400), 1000), 0);
        assert_eq!(limit_seconds(&serde_json::json!({}), 1000), 0);
        let mut hold = Hold::default();
        for _ in 0..100 {
            assert_eq!(hold.next(1, Some(3405)), Next::Wait(3405));
        }
        assert_eq!(hold.tries, 0);
    }

    #[test]
    fn only_the_pull_request_github_refuses_again_and_again_fails() {
        let mut hold = Hold::default();
        // Away altogether: never a verdict.
        for _ in 0..100 {
            assert!(matches!(hold.next(1, None), Next::Wait(15..=480)));
        }
        assert!(matches!(hold.next(1, Some(0)), Next::Wait(_)));
        let mut hold = Hold::default();
        let waited: u64 = (1..Hold::TRIES)
            .map(|_| match hold.next(3, Some(0)) {
                Next::Wait(seconds) => seconds,
                other => panic!("{other:?}"),
            })
            .sum();
        assert_eq!(waited, 15 + 55 * 60);
        assert_eq!(hold.next(3, Some(0)), Next::Alone);
        // The first of the three lands, the second is refused, the third lands.
        hold.done();
        assert_eq!(hold.alone, 2);
        assert_eq!(hold.next(1, Some(0)), Next::Wait(60));
        assert_eq!(hold.next(1, Some(0)), Next::Wait(60));
        assert_eq!(hold.next(1, Some(0)), Next::Fail);
        assert_eq!(hold.alone, 1);
        hold.done();
        assert_eq!((hold.alone, hold.tries), (0, 0));
    }
}
