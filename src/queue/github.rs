//! Single-PR batches landed through GitHub, with statuses on the queued head.

use crate::error::{Context as _, Result, bail, ensure};
use serde::Deserialize;

use super::{check, finish_landed, git_in, log, tree_at};
use crate::{exec::Context, state::QueueEntry};

pub(super) const BASE_PREFIX: &str = "github-pr:";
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
    let output = std::process::Command::new("gh")
        .args(["api", "--hostname", "github.com", endpoint])
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .output()
        .context("run the GitHub CLI (gh)")?;
    ensure!(
        output.status.success(),
        "GitHub API {endpoint}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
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

pub(super) fn land(context: &Context, entry: &QueueEntry) -> Result<()> {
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

    for _ in 0..super::PUSH_ATTEMPTS {
        let pull = github.pull()?;
        still_matches(&pull, entry, base)?;
        let tip = &pull.base.sha;
        let root = &context.repo.root;
        let base_ref = format!("refs/heads/{base}");
        let pr_ref = format!("refs/pull/{}/head", github.number);
        git_in(
            root,
            &["fetch", "--quiet", "--", "origin", &base_ref, &pr_ref],
        )?;

        let tree = tree_at(context, "queue", tip)?;
        if git_in(&tree, &["merge", "--no-edit", "--quiet", &entry.commit]).is_err() {
            let _ = git_in(&tree, &["merge", "--abort"]);
            context.store.queue_move(
                &entry.id,
                &["checking"],
                "conflict",
                "cannot merge PR into its base",
            )?;
            return Ok(());
        }
        let head = git_in(&tree, &["rev-parse", "HEAD"])?;
        github.status(
            &entry.commit,
            CHECK_CONTEXT,
            "pending",
            "Citrus проверяет результат слияния",
        )?;
        let outcome = match check(
            context,
            &tree,
            tip,
            &head,
            &[],
            std::slice::from_ref(entry),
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
            github.status(
                &entry.commit,
                CHECK_CONTEXT,
                "failure",
                "Проверки Citrus не прошли",
            )?;
            bail!("Citrus run {} {}", outcome.run, outcome.state);
        }
        let latest = github.pull()?;
        still_matches(&latest, entry, base)?;
        if latest.base.sha != *tip {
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
        // A lost response can follow a successful merge. Reconcile from GitHub.
        let sha = match merged {
            Ok(merged) if merged.merged => merged.sha,
            result => {
                let latest = github.pull()?;
                ensure!(
                    latest.merged && latest.head.sha == entry.commit && latest.base.name == base,
                    "GitHub merge failed: {}",
                    result
                        .err()
                        .map_or_else(|| "PR still open".into(), |e| e.to_string())
                );
                latest
                    .merge_commit_sha
                    .context("merged PR has no merge commit")?
            }
        };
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
