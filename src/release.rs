//! Releases: named units of steps (version → build → publish → deploy →
//! postcheck) that Citrus runs with recorded state, an environment lock,
//! recovery of interrupted steps and rollback to the previous release.
//!
//! The steps are the project's own commands; Citrus owns the order, the
//! gates, the state and what happens after an interruption.

use std::collections::BTreeMap;
use std::fs::OpenOptions;

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::exec::{Context, agent, read_log, segment};
use crate::manifest::now;
use crate::model::Work;
use crate::report::{self, compact_utc};
use crate::state::{Release, ReleaseStep};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Unit {
    #[serde(default)]
    pub description: String,
    /// One release at a time per environment, across worktrees.
    pub environment: String,
    /// `proven` (default): every check the plan selects must be proven for the
    /// release commit. `none`: no check gate (the steps validate themselves).
    #[serde(default = "proven")]
    pub checks: String,
    #[serde(default)]
    pub version: Option<Version>,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub rollback: Option<Step>,
}

fn proven() -> String {
    "proven".into()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Version {
    /// Version to start from, and the floor of every later one: raising it
    /// starts a new line.
    pub initial: String,
    /// What the version is for (the images it names); default: the unit's name.
    #[serde(default)]
    pub scope: Vec<String>,
}

impl Version {
    pub fn scope(&self, unit: &str) -> Result<Vec<String>> {
        if self.scope.is_empty() {
            crate::versions::scope(&[unit.to_owned()])
        } else {
            crate::versions::scope(&self.scope)
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    #[serde(default)]
    pub name: String,
    /// Commands and built-in steps (`wait.http`, `copy`, …), in order.
    pub run: Vec<Work>,
    /// Changes production: the release needs `--approve`.
    #[serde(default)]
    pub production: bool,
    /// Run instead of repeating this step when its outcome is unknown.
    #[serde(default)]
    pub recover: Vec<Work>,
}

/// Runtime values in every text of `works`.
fn substitute_works(works: &[Work], values: &BTreeMap<&str, String>) -> Vec<Work> {
    works
        .iter()
        .map(|work| {
            work.map_text(|text| {
                values.iter().fold(text.to_owned(), |text, (key, value)| {
                    text.replace(&format!("{{{key}}}"), value)
                })
            })
        })
        .collect()
}

fn describe(works: &[Work]) -> String {
    works
        .iter()
        .map(Work::label)
        .collect::<Vec<_>>()
        .join(" && ")
}

#[derive(Debug, Default)]
pub struct Releases {
    pub releases: BTreeMap<String, Unit>,
}

impl Unit {
    pub fn validate(&self, name: &str) -> Result<()> {
        if self.steps.is_empty() {
            bail!("release {name}: no steps");
        }
        let mut names: Vec<&str> = self.steps.iter().map(|step| step.name.as_str()).collect();
        names.sort_unstable();
        if names.windows(2).any(|pair| pair[0] == pair[1]) {
            bail!("release {name}: step names must be unique");
        }
        if !matches!(self.checks.as_str(), "proven" | "none") {
            bail!("release {name}: checks must be proven or none");
        }
        Ok(())
    }
}

impl Releases {
    /// Release units declared in `citrus.ci`.
    pub fn load(context: &Context) -> Result<Releases> {
        Ok(Releases {
            releases: context
                .project
                .as_ref()
                .map(|project| project.releases.clone())
                .unwrap_or_default(),
        })
    }

    pub fn unit(&self, name: &str) -> Result<&Unit> {
        self.releases.get(name).with_context(|| {
            let known: Vec<&String> = self.releases.keys().collect();
            format!("no release unit {name}; declared: {known:?}")
        })
    }
}

/// Which part of a version a release raises: a fix, a visible feature, a
/// breaking change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Level {
    #[default]
    Patch,
    Minor,
    Major,
}

/// `1.2.3-suffix` → `1.2.4-suffix`.
pub fn bump(version: &str) -> Option<String> {
    bump_at(version, Level::Patch)
}

/// `1.2.3-suffix` → `1.2.4-suffix` / `1.3.0-suffix` / `2.0.0-suffix`.
pub fn bump_at(version: &str, level: Level) -> Option<String> {
    let (core, suffix) = match version.split_once('-') {
        Some((core, suffix)) => (core, format!("-{suffix}")),
        None => (version, String::new()),
    };
    let mut parts: Vec<u64> = core
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    if parts.len() != 3 {
        return None;
    }
    match level {
        Level::Patch => parts[2] += 1,
        Level::Minor => parts = vec![parts[0], parts[1] + 1, 0],
        Level::Major => parts = vec![parts[0] + 1, 0, 0],
    }
    Some(format!("{}.{}.{}{suffix}", parts[0], parts[1], parts[2]))
}

/// The version a release of a unit starts reserving from: the one after
/// `previous`, but never below `initial`, which also opens a new line
/// (`initial = "1.0.0"` moves a unit off an older numbering for good).
pub fn next_version(previous: &str, initial: &str, level: Level) -> Option<String> {
    if previous.is_empty() {
        return Some(initial.to_owned());
    }
    let next = bump_at(previous, level)?;
    Some(match (core(&next), core(initial)) {
        (Some(next_core), Some(floor)) if next_core < floor => initial.to_owned(),
        _ => next,
    })
}

/// `1.2.3-suffix` → `[1, 2, 3]`.
fn core(version: &str) -> Option<Vec<u64>> {
    let core = version.split_once('-').map_or(version, |(core, _)| core);
    core.split('.').map(|part| part.parse().ok()).collect()
}

/// Why `version` cannot be released from `commit`: its tag `<unit>/v<version>` already names
/// another commit (the version was released from other sources; Citrus never moves a tag).
pub fn tag_conflict_message(
    unit: &str,
    version: &str,
    existing: &str,
    commit: &str,
) -> Option<String> {
    if existing.is_empty() || existing == commit {
        return None;
    }
    let short = |sha: &str| sha.chars().take(9).collect::<String>();
    Some(format!(
        "tag {unit}/v{version} already names {}, not {}: version {version} was released from another \
         commit. Number from the highest tag (`git tag -l '{unit}/v*' | sort -V | tail -1`): raise the \
         unit's `#[version(initial = …)]` above it, or run `git fetch --tags` when the tag exists only on \
         origin, then start the release again.",
        short(existing),
        short(commit)
    ))
}

/// The commit `<unit>/v<version>` names, locally or on origin; empty when the tag is free.
fn tag_commit(repo: &crate::repo::Repo, unit: &str, version: &str) -> String {
    let tag = format!("{unit}/v{version}");
    let local = repo
        .git(&["rev-parse", "--verify", "-q", &format!("{tag}^{{commit}}")])
        .unwrap_or_default();
    if !local.is_empty() {
        return local;
    }
    // A tag made elsewhere and not fetched yet: the peeled line names the commit of an annotated tag.
    let listed = repo
        .git(&[
            "ls-remote",
            "--tags",
            "origin",
            &format!("refs/tags/{tag}"),
            &format!("refs/tags/{tag}^{{}}"),
        ])
        .unwrap_or_default();
    let mut found = String::new();
    for line in listed.lines() {
        if let Some((sha, name)) = line.split_once('\t')
            && (name.ends_with("^{}") || found.is_empty())
        {
            found = sha.to_owned();
        }
    }
    found
}

/// A passed release is tagged `<unit>/v<version>` on its commit, and the tag
/// is pushed; a missing remote or a failed push leaves the local tag.
fn tag_release(context: &Context, release: &Release, version: &str) {
    let tag = format!("{}/v{version}", release.unit);
    let existing = context
        .repo
        .git(&["rev-parse", "--verify", "-q", &format!("{tag}^{{commit}}")])
        .unwrap_or_default();
    if existing.is_empty() {
        let message = format!("{} {version}", release.unit);
        if let Err(error) = context
            .repo
            .git(&["tag", "-a", &tag, &release.commit, "-m", &message])
        {
            println!("warning: could not tag {tag}: {error:#}");
            return;
        }
    } else if existing != release.commit {
        println!(
            "warning: tag {tag} already names {existing}, not {}",
            release.commit
        );
        return;
    }
    match context
        .repo
        .git(&["push", "-q", "origin", &format!("refs/tags/{tag}")])
    {
        Ok(_) => println!("tagged {tag}"),
        Err(error) => println!("tagged {tag} locally; push failed: {error:#}"),
    }
}

#[derive(Debug)]
pub struct Start {
    pub unit: String,
    pub approve: bool,
    pub unchecked: bool,
    pub rollback: bool,
    /// Given by hand: no `version` step.
    pub version: Option<String>,
    /// What the reserved version raises (the `version` step).
    pub bump: Level,
    /// Why this source is meant although `source_refusal` objects to it.
    pub allow_source: Option<String>,
}

/// Opens the part of a release's note that says why its source was accepted.
pub const SOURCE_ALLOWED: &str = "source allowed: ";

/// The note a release starts with: the gates it was told to skip.
pub fn start_note(unchecked: Option<&str>, allow_source: Option<&str>) -> String {
    let source = allow_source.map(|reason| format!("{SOURCE_ALLOWED}{reason}"));
    unchecked
        .map(str::to_owned)
        .into_iter()
        .chain(source)
        .collect::<Vec<_>>()
        .join("; ")
}

/// Why HEAD of this checkout must not be shipped as `unit` (a release unit or an
/// environment), or None. 27.12: a release typed in the clone's main checkout took the
/// commit left there, older than what ran, reserved the next version for it and got as
/// far as the apply. A release's own `citrus apply` step is the release's business.
pub fn source_refusal(
    repo: &crate::repo::Repo,
    store: &crate::state::Store,
    unit: &str,
    environment: Option<&str>,
) -> Result<Option<String>> {
    if let Some(parent) = std::env::var("CITRUS_RELEASE_ID")
        .ok()
        .filter(|id| !id.is_empty())
        && store
            .release(&parent)?
            .is_some_and(|release| !release.finished())
    {
        return Ok(None);
    }
    let released = store.last_passed(unit, "release")?;
    let environment = environment
        .or(released
            .as_ref()
            .map(|release| release.environment.as_str()))
        .unwrap_or(unit);
    let applied = store.last_passed(environment, "apply")?;
    let mut problems = Vec::new();
    if repo.is_main_checkout()? {
        problems.push("this is the main checkout of the clone, not a worktree".to_owned());
    }
    let mut seen = Vec::new();
    for shipped in released.iter().chain(applied.iter()) {
        if seen.contains(&&shipped.commit) {
            continue;
        }
        seen.push(&shipped.commit);
        let what = format!(
            "the released {} ({} {}, {})",
            &shipped.commit[..12.min(shipped.commit.len())],
            shipped.unit,
            shipped.version,
            shipped.id
        );
        match repo.contains(&shipped.commit)? {
            Some(true) => {}
            Some(false) => problems.push(format!("HEAD does not contain {what}")),
            None => problems.push(format!(
                "this clone does not have {what}: `git fetch` it first"
            )),
        }
    }
    if problems.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "{unit} does not ship from here: {}. HEAD is {} in {}. Run it in a separate worktree \
         that contains what is released, e.g. `git fetch origin` and `git worktree add --detach \
         <dir> origin/main`; if this source is meant, --allow-source \"<why>\" (recorded)",
        problems.join("; "),
        repo.git(&["rev-parse", "--short=12", "HEAD"])?,
        repo.root.display()
    )))
}

/// What `start` would do, without doing it: gates, version and exact commands.
pub fn dry_run(
    context: &mut Context,
    unit_name: &str,
    given: Option<&str>,
    level: Level,
) -> Result<serde_json::Value> {
    let releases = Releases::load(context)?;
    let unit = releases.unit(unit_name)?;
    let repo = &context.repo;
    let clean = repo
        .git(&["status", "--porcelain", "--untracked-files=no"])?
        .is_empty();
    let previous = previous_version(context, unit_name, unit)?;
    let next = match (given, &unit.version) {
        (Some(version), _) => version.to_owned(),
        (None, Some(spec)) => next_version(&previous, &spec.initial, level).unwrap_or_default(),
        (None, None) => String::new(),
    };
    let plan = crate::plan::compute(repo, &context.manifest, None)?;
    let files = repo.files()?;
    let sparse = repo.sparse()?;
    let snapshot = repo.snapshot()?;
    let mut needed = Vec::new();
    for name in &plan.targets {
        if context
            .decide(&files, &sparse, &snapshot, name, false)?
            .result
            != "reused"
        {
            needed.push(name.clone());
        }
    }
    let values = BTreeMap::from([
        (
            "version",
            if next.is_empty() {
                "{version}".to_owned()
            } else {
                next.clone()
            },
        ),
        ("previous", previous.clone()),
        ("commit", repo.git(&["rev-parse", "HEAD"])?),
        ("unit", unit_name.to_owned()),
    ]);
    let mut commands = Vec::new();
    if let (None, Some(spec)) = (given, &unit.version) {
        commands.push(serde_json::json!({"step": "version", "run": format!("reserve {} or the next free version for {}", values["version"], spec.scope(unit_name)?.join(","))}));
    }
    for step in &unit.steps {
        commands.push(serde_json::json!({
            "step": step.name, "production": step.production,
            "run": describe(&substitute_works(&step.run, &values)),
            "recover": if step.recover.is_empty() { None } else { Some(describe(&substitute_works(&step.recover, &values))) },
        }));
    }
    let holder = context.store.environment_holder(&unit.environment)?;
    Ok(serde_json::json!({
        "unit": unit_name, "environment": unit.environment, "environment_holder": holder,
        "clean": clean,
        "source_refused": source_refusal(repo, &context.store, unit_name, Some(&unit.environment))?,
        "checks_gate": unit.checks, "checks_needed": needed,
        "previous": previous, "next_version": next, "steps": commands,
    }))
}

/// The version the environment runs now when Citrus can see it (releases
/// may also be made by other means), otherwise the last release Citrus passed.
fn previous_version(context: &Context, unit_name: &str, unit: &Unit) -> Result<String> {
    let running = crate::deploy::running_release(context, &unit.environment);
    let passed = context
        .store
        .last_passed_release(unit_name)?
        .map(|release| release.version);
    Ok(higher_version(running, passed).unwrap_or_default())
}

/// The higher of the running and the last passed version. The record workload keeps the
/// version of the last release that rolled it, so a release that leaves it alone (only the
/// web changed) must not make the next one number below itself: Garvis 0.51.0 rolled only
/// the Mini App, the backend still said 0.50.91, and the next fix became 0.50.92.
fn higher_version(running: Option<String>, passed: Option<String>) -> Option<String> {
    match (running, passed) {
        (Some(running), Some(passed)) => {
            if core(&passed) > core(&running) {
                Some(passed)
            } else {
                Some(running)
            }
        }
        (running, passed) => running.or(passed),
    }
}

/// A host may give release tools a private Docker CLI configuration.
pub fn docker_config() -> Option<std::path::PathBuf> {
    if let Some(path) =
        std::env::var_os("CITRUS_RELEASE_DOCKER_CONFIG").filter(|path| !path.is_empty())
    {
        return Some(path.into());
    }
    if std::env::var_os("DOCKER_CONFIG").is_some() {
        return None;
    }
    let path =
        std::path::PathBuf::from(std::env::var_os("HOME")?).join(".config/citrus/release-docker");
    path.join("config.json").is_file().then_some(path)
}

/// Validate the gates, reserve the version and start the release worker.
pub fn start(context: &mut Context, request: &Start) -> Result<Release> {
    let releases = Releases::load(context)?;
    let unit = releases.unit(&request.unit)?;
    let repo = &context.repo.clone();
    if !repo
        .git(&["status", "--porcelain", "--untracked-files=no"])?
        .is_empty()
    {
        bail!("commit the source first: a release is built from a commit");
    }
    let commit = repo.git(&["rev-parse", "HEAD"])?;
    let previous_release = context.store.last_passed_release(&request.unit)?;
    let (kind, steps): (&str, Vec<Step>) = if request.rollback {
        let rollback = unit
            .rollback
            .clone()
            .context("this unit declares no rollback")?;
        if previous_release.is_none() {
            bail!(
                "no passed release of {} recorded to roll back from",
                request.unit
            );
        }
        (
            "rollback",
            vec![Step {
                name: "rollback".into(),
                ..rollback
            }],
        )
    } else {
        ("release", unit.steps.clone())
    };
    let production: Vec<&str> = steps
        .iter()
        .filter(|step| step.production)
        .map(|step| step.name.as_str())
        .collect();
    if !production.is_empty() && !request.approve {
        bail!(
            "steps {} change production: pass --approve",
            production.join(", ")
        );
    }
    if !request.rollback
        && request.allow_source.is_none()
        && let Some(refusal) =
            source_refusal(repo, &context.store, &request.unit, Some(&unit.environment))?
    {
        bail!("{refusal}");
    }
    if kind == "release" && unit.checks == "proven" && !request.unchecked {
        let deployed = !unit.environment.is_empty()
            && crate::deploy::environments(context)?.contains_key(&unit.environment);
        if !deployed {
            let needed = unproven_checks(&mut *context)?;
            if !needed.is_empty() {
                bail!(
                    "checks not proven for this commit: {} — run `citrus run` first (or --unchecked to release anyway)",
                    needed.join(", ")
                );
            }
        }
        // A deployed environment: its `citrus apply` step proves what ships,
        // building while the checks run.
    }
    let started = now();
    let id = format!(
        "rel-{}-{}-{:04x}",
        request.unit,
        compact_utc(started),
        crate::exec::random16()
    );
    let log = repo.log_dir().join(format!("{id}.log"));
    crate::repo::private_dir(&repo.log_dir())?;
    let (version, previous) = if request.rollback {
        // Roll back to the release before the last passed one.
        let history = context.store.releases_of(&request.unit, 50)?;
        let current = previous_release
            .as_ref()
            .map(|release| release.version.clone())
            .unwrap_or_default();
        let target = history
            .iter()
            .filter(|release| {
                release.kind == "release" && release.state == "passed" && release.version != current
            })
            .map(|release| release.version.clone())
            .next()
            .context("no earlier passed release to roll back to")?;
        (target, current)
    } else {
        let previous = previous_version(context, &request.unit, unit)?;
        // A minor or major bump is where the `version` step starts reserving.
        let version = match (&request.version, &unit.version) {
            (Some(given), _) => given.clone(),
            (None, Some(spec)) if request.bump != Level::Patch => {
                next_version(&previous, &spec.initial, request.bump)
                    .with_context(|| format!("cannot bump version {previous}"))?
            }
            _ => String::new(),
        };
        (version, previous)
    };
    if request.version.is_none() && unit.version.is_none() && !request.rollback {
        bail!(
            "release {}: no `version` to reserve one; pass --version",
            request.unit
        );
    }
    let mut names: Vec<String> = Vec::new();
    if !request.rollback && request.version.is_none() && unit.version.is_some() {
        names.push("version".into());
    }
    names.extend(steps.iter().map(|step| step.name.clone()));
    let release = Release {
        id: id.clone(),
        unit: request.unit.clone(),
        kind: kind.into(),
        environment: unit.environment.clone(),
        version,
        previous,
        commit,
        worktree: context.worktree(),
        agent: agent(),
        state: "queued".into(),
        note: start_note(
            request
                .unchecked
                .then_some("released without the check gate (--unchecked)"),
            request.allow_source.as_deref(),
        ),
        pid: None,
        started: started as i64,
        ended: None,
        log: log.display().to_string(),
    };
    context.store.insert_release(&release, &names)?;
    if let Some(holder) = context.store.lock_environment(&unit.environment, &id)? {
        context.store.finish_release(
            &id,
            "cancelled",
            &format!("{} is held by {holder}", unit.environment),
        )?;
        bail!(
            "{} is held by {holder}: wait for it, or `citrus release resume/abandon {holder}`",
            unit.environment
        );
    }
    spawn(context, &release)?;
    context.store.release(&id)?.context("release disappeared")
}

/// `citrus release prebuild <unit>`: the artifacts a release of HEAD would roll, built and
/// published by input key, while nothing else of the release happens. The queue runs it in a
/// checkout of a batch while the batch's checks run, so the release that starts once the batch
/// lands finds every image built and only migrates, rolls and verifies (a Garvis backend image
/// took 289 s after the merge, 2026-11-24). The unit's steps before its first production step
/// run first: they give the builds their credentials (`registry-auth.sh login`). No version, no
/// gate (the batch's own run proves the checks), no environment lock. None when the unit deploys
/// no environment or the environment already runs what HEAD builds.
pub fn prebuild(context: &mut Context, unit_name: &str) -> Result<Option<crate::apply::Prepared>> {
    let releases = Releases::load(context)?;
    let unit = releases.unit(unit_name)?.clone();
    if unit.environment.is_empty()
        || !crate::deploy::environments(context)?.contains_key(&unit.environment)
    {
        return Ok(None);
    }
    let values = BTreeMap::from([
        ("version", String::new()),
        ("previous", String::new()),
        ("commit", context.repo.git(&["rev-parse", "HEAD"])?),
        ("unit", unit_name.to_owned()),
    ]);
    for step in unit.steps.iter().take_while(|step| !step.production) {
        for work in substitute_works(&step.run, &values) {
            let step_label = step.name.clone();
            let step = crate::model::Step {
                span: Default::default(),
                label: work.label(),
                work,
            };
            let code = crate::model::execute_env(&step, &context.repo.root, true, &[])?;
            if code != 0 {
                bail!("step {step_label} of {unit_name} failed (exit {code})");
            }
        }
    }
    crate::apply::prepare(context, &unit.environment, false)
}

/// Checks the plan selects for HEAD that are not proven yet.
/// The checks of a plan that are not proven for the working tree.
fn unproven_in(context: &Context, plan: &crate::plan::Plan) -> Result<Vec<String>> {
    let files = context.repo.files()?;
    let sparse = context.repo.sparse()?;
    let snapshot = context.repo.snapshot()?;
    Ok(plan
        .targets
        .iter()
        .map(|name| context.decide(&files, &sparse, &snapshot, name, false))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|decision| decision.result != "reused")
        .map(|decision| decision.target)
        .collect())
}

/// The checks a release's shipped change needs, and the pool runs proving
/// those not proven yet (started, not awaited), one per gated profile.
#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
pub struct Gate {
    /// (profile, run) — the profile empty for the current one.
    pub runs: Vec<(String, String)>,
    pub base: String,
    pub paths: Vec<String>,
    pub needed: Vec<String>,
    /// The environment the gate proves.
    #[serde(default)]
    pub environment: String,
    /// Profiles still to prove once the started run is over: one gate run at a
    /// time, since runs of one checkout share its build directory and its test
    /// stack (two at once took 38 minutes for a 3-minute check, 2026-11-03).
    #[serde(default)]
    pub pending: Vec<String>,
}

/// The plan of `paths` since `base` in `profile` (empty: the current one).
fn gate_plan(
    context: &Context,
    profile: &str,
    paths: &[String],
    base: &str,
    environment: &str,
) -> Result<crate::plan::Plan> {
    let mut repo = context.repo.clone();
    if !profile.is_empty() {
        repo.config.plan.profile = Some(profile.to_owned());
    }
    // The gate proves one environment: conditions may ask `env("CITRUS_GATE_ENVIRONMENT=…")`.
    crate::plan::for_paths_with_env(
        &repo,
        &context.manifest,
        paths,
        base,
        &[(GATE_ENVIRONMENT.to_owned(), environment.to_owned())],
    )
}

/// What a release gate puts in the environment of the plan and of the checks it starts.
pub const GATE_ENVIRONMENT: &str = "CITRUS_GATE_ENVIRONMENT";

/// Prove what a release ships: the checks selected by the files that change
/// between the commit `environment` runs and HEAD and that its changing
/// artifacts are built from (another product's change needs nothing), in
/// each profile the environment gates on. Those not proven yet start now in
/// the pool (warm caches, ahead of other runs) and are awaited by
/// `finish_gate`, so builds go on meanwhile. Without a recorded running
/// commit, the plan against the base branch must already be proven.
pub fn start_gate(context: &mut Context, environment: &str) -> Result<Option<Gate>> {
    let diff = crate::deploy::diff(context, environment)?;
    let Some(running) = diff.running_commit.clone() else {
        let needed = unproven_checks(&mut *context)?;
        if !needed.is_empty() {
            bail!(
                "checks not proven for this commit: {} — run `citrus run` first (or --unchecked)",
                needed.join(", ")
            );
        }
        return Ok(None);
    };
    let mut paths: Vec<String> = diff
        .workloads
        .iter()
        .filter(|item| item.change != "unchanged")
        .flat_map(|item| item.changed_inputs.iter())
        .map(|path| path.trim_end_matches(" (removed)").to_owned())
        .collect();
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        return Ok(None);
    }
    let mut profiles = crate::deploy::environments(context)?
        .get(environment)
        .map(|environment| environment.gate_profiles.clone())
        .unwrap_or_default();
    if profiles.is_empty() {
        profiles.push(String::new());
    }
    let list = context
        .repo
        .log_dir()
        .join(format!("shipped-{environment}-{}.paths", &diff.head[..12]));
    crate::repo::private_dir(&context.repo.log_dir())?;
    std::fs::write(&list, paths.join("\n") + "\n")?;
    let mut gate = Gate {
        base: running.clone(),
        paths: paths.clone(),
        environment: environment.to_owned(),
        ..Gate::default()
    };
    let mut profiles = profiles.into_iter();
    for profile in profiles.by_ref() {
        if let Some((needed, id)) = start_profile_run(context, &gate, &profile, &list, true)? {
            gate.runs.push((profile, id));
            gate.needed.extend(needed);
            break;
        }
    }
    // The other profiles run after this one (`finish_gate`), reusing what it proved.
    gate.pending = profiles.collect();
    Ok((!gate.runs.is_empty() || !gate.pending.is_empty()).then_some(gate))
}

/// Starts the checks of `profile` the gate's shipped change needs and that are not
/// proven yet (detached); None when every one is proven.
fn start_profile_run(
    context: &Context,
    gate: &Gate,
    profile: &str,
    list: &std::path::Path,
    beside_builds: bool,
) -> Result<Option<(Vec<String>, String)>> {
    let environment = gate.environment.as_str();
    let plan = gate_plan(context, profile, &gate.paths, &gate.base, environment)?;
    let needed = unproven_in(context, &plan)?;
    if needed.is_empty() {
        return Ok(None);
    }
    eprintln!(
        "{environment}: the shipped change needs {}{}",
        needed.join(", "),
        if beside_builds {
            "; running them in the pool while the release builds"
        } else {
            ""
        }
    );
    // In the pool when it can take the work: its caches are warm. A pool that is unreachable
    // or has no agent would only fail the gate, so the checks then run on this machine.
    let mut run = std::process::Command::new(std::env::current_exe()?);
    run.arg("run").env("CITRUS_PREFER_POOL", "1");
    if !profile.is_empty() {
        run.args(["--profile", profile]);
    }
    let output = run
        .args(["--detach", "--json", "--base", &gate.base, "--paths-file"])
        .arg(list)
        .env(
            "CITRUS_RUN_PRIORITY",
            crate::lanes::RELEASE_GATE.to_string(),
        )
        .env(GATE_ENVIRONMENT, environment)
        .stderr(std::process::Stdio::inherit())
        .output()?;
    let started: serde_json::Value = serde_json::from_slice(&output.stdout).with_context(|| {
        format!(
            "starting the checks: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })?;
    let id = started["run"]["id"]
        .as_str()
        .with_context(|| format!("no run started: {started}"))?
        .to_owned();
    Ok(Some((needed, id)))
}

/// Wait for a gate's runs, starting each pending profile after the one before;
/// an error unless every needed check is proven. Returns the checks it proved.
pub fn finish_gate(context: &Context, gate: &Gate) -> Result<Vec<String>> {
    let mut gate = gate.clone();
    let mut rows = Vec::new();
    let mut waited = 0;
    loop {
        for (_, run) in &gate.runs[waited..] {
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(["wait", run, "--text"])
                .stdout(std::process::Stdio::from(std::io::stderr()))
                .status()?;
            if !status.success() {
                bail!(
                    "the checks this release needs failed ({run}): {}",
                    gate.needed.join(", ")
                );
            }
            rows.extend(context.store.targets(run)?);
        }
        waited = gate.runs.len();
        // The next profile, after the one before it: what that one proved is reused.
        let Some(profile) = (!gate.pending.is_empty()).then(|| gate.pending.remove(0)) else {
            break;
        };
        let list = context
            .repo
            .log_dir()
            .join(format!("shipped-{}-gate.paths", gate.environment));
        std::fs::write(&list, gate.paths.join("\n") + "\n")?;
        if let Some((needed, id)) = start_profile_run(context, &gate, &profile, &list, false)? {
            gate.runs.push((profile, id));
            gate.needed.extend(needed);
        }
    }
    let gate = &gate;
    // The gate's runs checked the release's own snapshot: what they passed is
    // proven, whatever the worktree holds now (someone may be editing it while
    // the release runs).
    let missing: Vec<String> = gate
        .needed
        .iter()
        .filter(|name| {
            !rows.iter().any(|row| {
                &row.target == *name && matches!(row.result.as_str(), "passed" | "reused")
            })
        })
        .cloned()
        .collect();
    if !missing.is_empty() {
        let runs: Vec<&str> = gate.runs.iter().map(|(_, run)| run.as_str()).collect();
        bail!(
            "checks still not proven after {}: {}",
            runs.join(", "),
            missing.join(", ")
        );
    }
    Ok(gate.needed.clone())
}

pub fn unproven_checks(context: &mut Context) -> Result<Vec<String>> {
    let repo = &context.repo;
    let plan = crate::plan::compute(repo, &context.manifest, None)?;
    let files = repo.files()?;
    let sparse = repo.sparse()?;
    let snapshot = repo.snapshot()?;
    Ok(plan
        .targets
        .iter()
        .map(|name| context.decide(&files, &sparse, &snapshot, name, false))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|decision| decision.result != "reused")
        .map(|decision| decision.target)
        .collect())
}

pub fn spawn(context: &Context, release: &Release) -> Result<()> {
    let output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&release.log)?;
    let worker = if release.kind == "apply" {
        "apply-worker"
    } else {
        "release-worker"
    };
    let pid = context.spawn_detached(&[worker, &release.id], output)?;
    context.store.set_release_pid(&release.id, pid)?;
    context
        .store
        .set_release(&release.id, "running", &release.note)
}

/// Continue a failed or unknown release from its first unfinished step.
pub fn resume(context: &Context, release: &Release, approve: bool) -> Result<Release> {
    let release = reconcile(context, release.clone())?;
    if !matches!(release.state.as_str(), "failed" | "unknown") {
        bail!(
            "{} is {}; only failed or unknown releases resume",
            release.id,
            release.state
        );
    }
    let needs_approval = if release.kind == "apply" {
        crate::deploy::environments(context)?
            .get(&release.unit)
            .is_none_or(|environment| environment.approval != "none")
    } else {
        Releases::load(context)?
            .unit(&release.unit)?
            .steps
            .iter()
            .any(|step| step.production)
    };
    if needs_approval && !approve {
        bail!("this release changes production: pass --approve");
    }
    if context.repo.git(&["rev-parse", "HEAD"])? != release.commit {
        bail!(
            "HEAD moved since {} started from {}; resume from that commit",
            release.id,
            &release.commit[..12]
        );
    }
    if let Some(holder) = context
        .store
        .lock_environment(&release.environment, &release.id)?
    {
        bail!("{} is held by {holder}", release.environment);
    }
    spawn(context, &release)?;
    context
        .store
        .release(&release.id)?
        .context("release disappeared")
}

/// Give up an unfinished release (after checking the environment by hand) and free its environment.
pub fn abandon(context: &Context, release: &Release, reason: &str) -> Result<()> {
    if matches!(release.state.as_str(), "passed" | "abandoned" | "cancelled") {
        bail!("{} is already {}", release.id, release.state);
    }
    if let Some(pid) = release.pid.filter(|pid| crate::exec::alive(*pid)) {
        bail!(
            "{} is still running (pid {pid}); wait or cancel it first",
            release.id
        );
    }
    context
        .store
        .finish_release(&release.id, "abandoned", reason)?;
    let stopped = crate::lanes::stop_release(&release.id);
    if stopped > 0 {
        eprintln!(
            "citrus release: stopped {stopped} lane command(s) of {}",
            release.id
        );
    }
    context
        .store
        .unlock_environment(&release.environment, &release.id)
}

/// A running release whose worker vanished becomes `unknown`; its environment stays locked.
pub fn reconcile(context: &Context, release: Release) -> Result<Release> {
    if release.state != "running" && release.state != "queued" {
        return Ok(release);
    }
    let lost = match release.pid {
        Some(pid) => !crate::exec::alive(pid),
        None => now() as i64 - release.started > 60,
    };
    if !lost {
        return Ok(release);
    }
    for mut step in context.store.release_steps(&release.id)? {
        if step.state == "running" {
            step.state = "unknown".into();
            context.store.update_step(&release.id, &step)?;
        }
    }
    context.store.finish_release(&release.id, "unknown", "worker disappeared mid-step; resume runs the step's recovery, or abandon after checking by hand")?;
    context
        .store
        .release(&release.id)?
        .context("release disappeared")
}

/// Runs in the detached worker; stdout and stderr are the release log.
pub fn work(context: &Context, id: &str) -> Result<()> {
    let release = context.store.release(id)?.context("unknown release")?;
    let units = Releases::load(context)?;
    let unit = units.unit(&release.unit)?;
    let mut version = release.version.clone();
    let executable = std::env::current_exe()?
        .into_os_string()
        .into_string()
        .map_err(|path| anyhow::anyhow!("Citrus executable path is not UTF-8: {path:?}"))?;
    let steps: Vec<Step> = if release.kind == "rollback" {
        vec![Step {
            name: "rollback".into(),
            ..unit.rollback.clone().context("no rollback declared")?
        }]
    } else {
        unit.steps.clone()
    };
    for mut state in context.store.release_steps(id)? {
        if matches!(state.state.as_str(), "passed" | "recovered") {
            continue;
        }
        let values = |version: &str| -> BTreeMap<&str, String> {
            BTreeMap::from([
                ("version", version.to_owned()),
                ("previous", release.previous.clone()),
                ("commit", release.commit.clone()),
                ("unit", release.unit.clone()),
            ])
        };
        let (works, recovering) = if state.name == "version" {
            (Vec::new(), false)
        } else {
            let step = steps
                .iter()
                .find(|step| step.name == state.name)
                .context("step no longer declared")?;
            if state.state == "unknown" && !step.recover.is_empty() {
                (substitute_works(&step.recover, &values(&version)), true)
            } else {
                (substitute_works(&step.run, &values(&version)), false)
            }
        };
        println!(
            "CITRUS_STEP target={} status=START{}",
            state.name,
            if recovering { " recover=1" } else { "" }
        );
        state.state = "running".into();
        context.store.update_step(id, &state)?;
        let started = now();
        let mut code = 0;
        if state.name == "version" {
            let spec = unit
                .version
                .as_ref()
                .context("version step without `version`")?;
            let start = if release.version.is_empty() {
                next_version(&release.previous, &spec.initial, Level::Patch)
                    .with_context(|| format!("cannot bump version {}", release.previous))?
            } else {
                release.version.clone()
            };
            let free_version = context
                .project
                .as_ref()
                .map(|project| project.free_version.clone())
                .unwrap_or_default();
            match crate::versions::reserve(
                &context.store,
                &context.repo.root,
                &free_version,
                &start,
                &spec.scope(&release.unit)?,
                &crate::versions::Holder {
                    owner: &release.worktree,
                    source: &release.commit,
                    agent: &release.agent,
                },
                &|candidate| {
                    tag_conflict_message(
                        &release.unit,
                        candidate,
                        &tag_commit(&context.repo, &release.unit, candidate),
                        &release.commit,
                    )
                },
            ) {
                Ok(reserved) => {
                    println!("reserved {reserved}");
                    version = reserved;
                    context.store.set_release_version(id, &version)?;
                }
                Err(error) => {
                    println!("error: {error:#}");
                    code = 1;
                }
            }
        } else {
            for work in works {
                let mut step = crate::model::Step {
                    span: Default::default(),
                    label: work.label(),
                    work,
                };
                // A release step resolves Citrus in the same build that
                // loaded its environments, even if PATH has an older launcher.
                if let crate::model::Work::Process { argv, .. } = &mut step.work
                    && argv.first().is_some_and(|program| program == "citrus")
                {
                    argv[0] = executable.clone();
                }
                // A step may run `citrus apply`: it releases under this
                // release's lock and records this version.
                code = i64::from(crate::model::execute_env(
                    &step,
                    &context.repo.root,
                    false,
                    &[
                        ("CITRUS_RELEASE_ID".to_owned(), release.id.clone()),
                        ("CITRUS_RELEASE_VERSION".to_owned(), version.clone()),
                        ("CITRUS_RELEASE_COMMIT".to_owned(), release.commit.clone()),
                        ("CITRUS_BIN".to_owned(), executable.clone()),
                    ],
                )?);
                if code != 0 {
                    break;
                }
            }
        }
        state.seconds = Some((now() - started) as i64);
        state.exit = Some(code);
        let passed = code == 0 && (state.name != "version" || !version.is_empty());
        println!(
            "CITRUS_STEP target={} status={} exit={code} seconds={}",
            state.name,
            if passed { "PASS" } else { "FAIL" },
            state.seconds.unwrap_or_default()
        );
        if passed {
            state.state = if recovering {
                "recovered".into()
            } else {
                "passed".into()
            };
            state.first_error = None;
            context.store.update_step(id, &state)?;
            continue;
        }
        state.state = "failed".into();
        let prefixes = vec!["CITRUS_STEP".to_owned()];
        state.first_error =
            report::first_error(&segment(&read_log(&release.log), &state.name, &prefixes));
        context.store.update_step(id, &state)?;
        context
            .store
            .finish_release(id, "failed", &format!("step {} failed", state.name))?;
        context.store.unlock_environment(&release.environment, id)?;
        return Ok(());
    }
    context.store.finish_release(id, "passed", "")?;
    context.store.unlock_environment(&release.environment, id)?;
    if release.kind == "release" && !version.is_empty() {
        tag_release(context, &release, &version);
    }
    Ok(())
}

pub fn steps_of(context: &Context, id: &str) -> Result<Vec<ReleaseStep>> {
    context.store.release_steps(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_version_counts_from_the_higher_of_running_and_released() {
        let higher = |running: Option<&str>, passed: Option<&str>| {
            higher_version(running.map(str::to_owned), passed.map(str::to_owned))
        };
        assert_eq!(
            higher(Some("0.50.91"), Some("0.51.0")).as_deref(),
            Some("0.51.0")
        );
        assert_eq!(
            higher(Some("0.51.2"), Some("0.51.1")).as_deref(),
            Some("0.51.2")
        );
        assert_eq!(higher(None, Some("0.50.9")).as_deref(), Some("0.50.9"));
        assert_eq!(higher(Some("1.0.0"), None).as_deref(), Some("1.0.0"));
        assert_eq!(
            higher(Some("0.50.100"), Some("0.50.99")).as_deref(),
            Some("0.50.100")
        );
        assert_eq!(
            next_version("0.51.0", "0.50.5", Level::Patch).as_deref(),
            Some("0.51.1")
        );
    }

    #[test]
    fn a_tag_on_another_commit_refuses_the_version_with_a_hint() {
        let existing = "9db065fa0aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let commit = "090e3ff24bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let message = tag_conflict_message("kycok", "1.0.0", existing, commit).expect("conflict");
        assert!(message.contains("tag kycok/v1.0.0 already names 9db065fa0, not 090e3ff24"));
        assert!(message.contains("initial") && message.contains("git fetch --tags"));
        // The same commit (a retry of the same release) and a free tag are fine.
        assert_eq!(tag_conflict_message("kycok", "1.0.0", commit, commit), None);
        assert_eq!(tag_conflict_message("kycok", "1.0.1", "", commit), None);
    }

    #[test]
    fn initial_is_the_floor_of_the_next_version() {
        assert_eq!(
            next_version("", "1.0.0", Level::Patch).as_deref(),
            Some("1.0.0")
        );
        assert_eq!(
            next_version("0.49.302", "1.0.0", Level::Patch).as_deref(),
            Some("1.0.0")
        );
        assert_eq!(
            next_version("0.49.258-clyer", "1.0.0", Level::Patch).as_deref(),
            Some("1.0.0")
        );
        assert_eq!(
            next_version("1.0.0", "1.0.0", Level::Patch).as_deref(),
            Some("1.0.1")
        );
        assert_eq!(
            next_version("1.2.9", "1.0.0", Level::Patch).as_deref(),
            Some("1.2.10")
        );
        assert_eq!(
            next_version("0.49.258-clyer", "0.49.265-clyer", Level::Patch).as_deref(),
            Some("0.49.265-clyer")
        );
    }

    #[test]
    fn bumps_minor_and_major() {
        assert_eq!(bump_at("1.0.5", Level::Minor).as_deref(), Some("1.1.0"));
        assert_eq!(
            bump_at("1.4.5-clyer", Level::Major).as_deref(),
            Some("2.0.0-clyer")
        );
        assert_eq!(
            next_version("1.0.5", "1.0.0", Level::Minor).as_deref(),
            Some("1.1.0")
        );
    }

    #[test]
    fn bumps_patch_and_keeps_suffix() {
        assert_eq!(bump("0.49.258-clyer").as_deref(), Some("0.49.259-clyer"));
        assert_eq!(bump("1.2.9").as_deref(), Some("1.2.10"));
        assert_eq!(bump("v1"), None);
    }
}
