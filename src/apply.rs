//! `citrus apply`: make an environment run what HEAD builds.
//!
//! The plan comes from `diff`; artifacts are built only for input keys not
//! built before; workloads change by digest with Citrus records on them; the
//! steps are recorded like a release, so `release show/log/resume/abandon`
//! work for applies too. Running `apply` again after an interruption observes
//! first, so finished work is not repeated.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::deploy::{self, COMMIT_ANNOTATION, Environment, KEY_ANNOTATION};
use crate::exec::{Context, agent, read_log, segment};
use crate::manifest::now;
use crate::report::{self, compact_utc};
use crate::state::{Release, ReleaseStep};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Build {
    artifact: String,
    key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Roll {
    workload: String,
    kind: String,
    container: String,
    artifact: String,
    key: String,
    fence: Option<String>,
    timeout: u64,
    #[serde(default)]
    version_env: String,
    #[serde(default)]
    manifest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Plan {
    environment: String,
    commit: String,
    release_name: String,
    builds: Vec<Build>,
    migrate: Option<String>,
    quiesce: Vec<String>,
    rolls: Vec<Roll>,
    /// The checks the shipped change needs, running while it builds.
    #[serde(default)]
    gate: Option<crate::release::Gate>,
}

#[derive(Debug)]
pub struct Request {
    pub environment: String,
    pub approve: bool,
    pub unchecked: bool,
    pub plan: Option<String>,
    /// Why this source is meant although `release::source_refusal` objects to it.
    pub allow_source: Option<String>,
}

/// The migrations artifact and its key at HEAD, when they differ from what
/// the running commit built (or nothing records a running commit).
fn migration_change(
    context: &Context,
    environment: &deploy::Environment,
    artifacts: &std::collections::BTreeMap<String, deploy::Artifact>,
    diff: &deploy::Diff,
) -> Result<Option<(String, String)>> {
    let Some(migrations) = &environment.migrations else {
        return Ok(None);
    };
    let artifact = artifacts
        .get(&migrations.artifact)
        .with_context(|| format!("unknown migrations artifact {}", migrations.artifact))?;
    let paths = deploy::command_paths(context, artifact)?;
    let (key, _) = deploy::key_at(
        context,
        &migrations.artifact,
        artifact,
        &diff.head,
        paths.as_deref(),
    )?;
    let running = match &diff.running_commit {
        Some(commit) => Some(
            deploy::key_at(
                context,
                &migrations.artifact,
                artifact,
                commit,
                paths.as_deref(),
            )?
            .0,
        ),
        None => None,
    };
    Ok(if running.as_deref() == Some(key.as_str()) {
        None
    } else {
        Some((migrations.artifact.clone(), key))
    })
}

/// Plan and gates; returns None when the environment already runs HEAD's build.
pub fn start(context: &mut Context, request: &Request) -> Result<Option<Release>> {
    let environments = deploy::environments(context)?;
    let environment = environments
        .get(&request.environment)
        .with_context(|| format!("no environment {}", request.environment))?;
    let repo = &context.repo.clone();
    if !repo
        .git(&["status", "--porcelain", "--untracked-files=no"])?
        .is_empty()
    {
        bail!("commit the source first: apply builds from a commit");
    }
    if environment.approval != "none" && !request.approve {
        bail!(
            "{} changes a protected environment: pass --approve",
            request.environment
        );
    }
    if request.allow_source.is_none()
        && let Some(refusal) = crate::release::source_refusal(
            &context.repo,
            &context.store,
            &request.environment,
            Some(&request.environment),
        )?
    {
        bail!("{refusal}");
    }
    let diff = deploy::diff(context, &request.environment)?;
    if let Some(expected) = &request.plan
        && !diff.plan_hash.starts_with(expected.as_str())
    {
        bail!(
            "the plan changed since it was reviewed ({} now): run citrus diff {} again",
            &diff.plan_hash[..12],
            request.environment
        );
    }
    let artifacts = deploy::artifacts(context)?;
    let migration = migration_change(context, environment, &artifacts, &diff)?;
    // A release of migrations alone changes no workload and still has work.
    if diff.workloads.iter().all(|item| item.change == "unchanged") && migration.is_none() {
        return Ok(None);
    }
    let gate = if environment.checks == "proven" && !request.unchecked {
        crate::release::start_gate(&mut *context, &request.environment)?
    } else {
        None
    };
    let mut builds: Vec<Build> = Vec::new();
    let mut rolls = Vec::new();
    for item in diff
        .workloads
        .iter()
        .filter(|item| item.change != "unchanged")
    {
        let spec = &environment.workloads[&item.workload];
        if !builds.iter().any(|build| build.artifact == spec.artifact) {
            builds.push(Build {
                artifact: spec.artifact.clone(),
                key: item.desired_key.clone(),
            });
        }
        rolls.push(Roll {
            workload: item.workload.clone(),
            kind: spec.kind.clone(),
            container: if spec.container.is_empty() {
                item.workload.clone()
            } else {
                spec.container.clone()
            },
            artifact: spec.artifact.clone(),
            key: item.desired_key.clone(),
            fence: spec.fence.clone(),
            timeout: spec.timeout,
            version_env: spec.version_env.clone(),
            manifest: spec.manifest.clone(),
        });
    }
    let migrate = match migration {
        Some((artifact, key)) => {
            if !builds.iter().any(|build| build.artifact == artifact) {
                builds.push(Build {
                    artifact: artifact.clone(),
                    key,
                });
            }
            Some(artifact)
        }
        None => None,
    };
    let quiesce: Vec<String> = environment
        .workloads
        .iter()
        .filter(|(_, spec)| spec.quiesce)
        .map(|(name, _)| name.clone())
        .collect();
    let short = &diff.head[..12.min(diff.head.len())];
    // Inside a release unit's step: that release's version names it.
    let release_name = match std::env::var("CITRUS_RELEASE_VERSION") {
        Ok(version) if !version.is_empty() => version,
        _ => environment
            .release_name
            .replace("{short}", short)
            .replace("{commit}", &diff.head),
    };
    let plan = Plan {
        environment: request.environment.clone(),
        commit: diff.head.clone(),
        release_name,
        builds,
        migrate,
        quiesce,
        rolls,
        gate,
    };

    let mut steps = Vec::new();
    if !environment.prepare.is_empty() {
        steps.push("prepare".to_owned());
    }
    steps.extend(
        plan.builds
            .iter()
            .map(|build| format!("build:{}", build.artifact)),
    );
    // Nothing changes in the environment before its checks passed.
    if plan.gate.is_some() {
        steps.push("gate".into());
    }
    // The new images are where they run before anything stops: a registry that
    // does not answer fails the apply here, with the environment untouched.
    if environment.prepull.is_some() && !plan.builds.is_empty() {
        steps.push("pull".into());
    }
    if !plan.quiesce.is_empty() {
        steps.push("quiesce".into());
    }
    if plan.migrate.is_some() {
        steps.push("migrate".into());
    }
    steps.extend(
        plan.rolls
            .iter()
            .map(|roll| format!("roll:{}", roll.workload)),
    );
    if !plan.quiesce.is_empty() {
        steps.push("resume".into());
    }
    steps.push("verify".into());

    let started = now();
    let id = format!(
        "apply-{}-{}-{:04x}",
        request.environment,
        compact_utc(started),
        crate::exec::random16()
    );
    crate::repo::private_dir(&repo.log_dir())?;
    let log = repo.log_dir().join(format!("{id}.log"));
    fs::write(
        log.with_extension("plan.json"),
        serde_json::to_string_pretty(&plan)?,
    )?;
    let previous = context
        .store
        .releases_of(&request.environment, 20)?
        .into_iter()
        .find(|item| item.state == "passed")
        .map(|item| item.version)
        .unwrap_or_default();
    let release = Release {
        id: id.clone(),
        unit: request.environment.clone(),
        kind: "apply".into(),
        environment: request.environment.clone(),
        version: plan.release_name.clone(),
        previous,
        commit: plan.commit.clone(),
        worktree: context.worktree(),
        agent: agent(),
        state: "queued".into(),
        note: crate::release::start_note(
            request
                .unchecked
                .then_some("applied without the check gate (--unchecked)"),
            request.allow_source.as_deref(),
        ),
        pid: None,
        started: started as i64,
        ended: None,
        log: log.display().to_string(),
    };
    context.store.insert_release(&release, &steps)?;
    // A release unit's step applies under the lock its release holds.
    let parent = std::env::var("CITRUS_RELEASE_ID").unwrap_or_default();
    if let Some(holder) = context.store.lock_environment(&request.environment, &id)?
        && holder != parent
    {
        context.store.finish_release(
            &id,
            "cancelled",
            &format!("{} is held by {holder}", request.environment),
        )?;
        bail!(
            "{} is held by {holder}: wait for it, or `citrus release resume/abandon {holder}`",
            request.environment
        );
    }
    crate::release::spawn(context, &release)?;
    Ok(Some(
        context.store.release(&id)?.context("apply disappeared")?,
    ))
}

/// Runs in the detached worker; stdout and stderr are the apply log.
pub fn work(context: &Context, id: &str) -> Result<()> {
    let release = context.store.release(id)?.context("unknown apply")?;
    let plan: Plan = serde_json::from_str(&fs::read_to_string(
        std::path::Path::new(&release.log).with_extension("plan.json"),
    )?)?;
    let environments = deploy::environments(context)?;
    let environment = environments
        .get(&plan.environment)
        .context("environment no longer declared")?
        .clone();
    let artifacts = deploy::artifacts(context)?;
    let env_file = std::path::Path::new(&release.log).with_extension("env");
    let quiesced_file = std::path::Path::new(&release.log).with_extension("quiesced");
    // The builds run side by side (one `citrus artifacts --build` each, after
    // `prepare` gave them their environment), except those sharing a Dockerfile's
    // stages (`build_groups`); the other steps one by one.
    let prepared = context.store.release_steps(id)?.iter().all(|step| {
        step.name != "prepare" || matches!(step.state.as_str(), "passed" | "recovered")
    });
    let builds: Vec<ReleaseStep> = context
        .store
        .release_steps(id)?
        .into_iter()
        .filter(|step| step.name.starts_with("build:"))
        .filter(|step| !matches!(step.state.as_str(), "passed" | "recovered"))
        .collect();
    if prepared && builds.len() > 1 {
        let extra_env = read_env(&env_file);
        let names: Vec<String> = builds
            .iter()
            .map(|step| step.name.trim_start_matches("build:").to_owned())
            .collect();
        let groups = build_groups(&names, &artifacts);
        let exe = std::env::current_exe()?;
        let mut steps = builds;
        let mut failed = None;
        // A group's builds go one after another, so the later ones reuse the stages the first
        // built; the groups go side by side. The workers only run the children: the steps are
        // recorded here, as their results arrive.
        std::thread::scope(|scope| -> Result<()> {
            let (sender, receiver) = std::sync::mpsc::channel::<(usize, Option<bool>)>();
            for group in &groups {
                let sender = sender.clone();
                let (exe, names, extra_env, root) = (&exe, &names, &extra_env, &context.repo.root);
                scope.spawn(move || {
                    for &index in group {
                        let _ = sender.send((index, None));
                        let ok = Command::new(exe)
                            .args(["artifacts", "--build", &names[index], "--text"])
                            .envs(extra_env)
                            .current_dir(root)
                            .status()
                            .is_ok_and(|status| status.success());
                        let _ = sender.send((index, Some(ok)));
                        // The rest of the group would rebuild the stage that failed: they stay
                        // for the resume.
                        if !ok {
                            break;
                        }
                    }
                });
            }
            drop(sender);
            let mut started = vec![0; steps.len()];
            for (index, outcome) in receiver {
                let step = &mut steps[index];
                match outcome {
                    None => {
                        println!("CITRUS_STEP target={} status=START", step.name);
                        started[index] = now();
                        step.state = "running".into();
                    }
                    Some(ok) => {
                        step.seconds = Some((now() - started[index]) as i64);
                        step.exit = Some(if ok { 0 } else { 1 });
                        step.state = if ok { "passed" } else { "failed" }.into();
                        println!(
                            "CITRUS_STEP target={} status={} exit={} seconds={}",
                            step.name,
                            if ok { "PASS" } else { "FAIL" },
                            if ok { 0 } else { 1 },
                            step.seconds.unwrap_or_default()
                        );
                        if !ok {
                            step.first_error = Some(format!("the build of {} failed", step.name));
                            failed.get_or_insert(step.name.clone());
                        }
                    }
                }
                context.store.update_step(id, step)?;
            }
            Ok(())
        })?;
        if let Some(name) = failed {
            context
                .store
                .finish_release(id, "failed", &format!("step {name} failed"))?;
            context.store.unlock_environment(&release.environment, id)?;
            return Ok(());
        }
    }
    let mut rolled = false;
    for mut step in context.store.release_steps(id)? {
        if matches!(step.state.as_str(), "passed" | "recovered")
            || (rolled && step.name.starts_with("roll:"))
        {
            continue;
        }
        // The rolls go side by side once everything before them passed: each waits only for its
        // own workload (one after another they added up to a minute, 2026-11-03).
        if step.name.starts_with("roll:") {
            let rolls: Vec<ReleaseStep> = context
                .store
                .release_steps(id)?
                .into_iter()
                .filter(|step| step.name.starts_with("roll:"))
                .filter(|step| !matches!(step.state.as_str(), "passed" | "recovered"))
                .collect();
            if rolls.len() > 1 {
                if let Some(failed) = roll_side_by_side(context, id, rolls)? {
                    if quiesced_file.exists() {
                        let _ = resume_cronjobs(&environment, &quiesced_file, &read_env(&env_file));
                    }
                    context
                        .store
                        .finish_release(id, "failed", &format!("step {failed} failed"))?;
                    context.store.unlock_environment(&release.environment, id)?;
                    return Ok(());
                }
                rolled = true;
                continue;
            }
        }
        println!("CITRUS_STEP target={} status=START", step.name);
        step.state = "running".into();
        context.store.update_step(id, &step)?;
        let started = now();
        let extra_env = read_env(&env_file);
        let outcome = run_step(
            context,
            &environment,
            &artifacts,
            &plan,
            &step.name,
            &extra_env,
            &env_file,
            &quiesced_file,
        );
        step.seconds = Some((now() - started) as i64);
        match outcome {
            Ok(()) => {
                println!(
                    "CITRUS_STEP target={} status=PASS exit=0 seconds={}",
                    step.name,
                    step.seconds.unwrap_or_default()
                );
                step.state = "passed".into();
                step.exit = Some(0);
                context.store.update_step(id, &step)?;
            }
            Err(error) => {
                println!("{error:#}");
                println!(
                    "CITRUS_STEP target={} status=FAIL exit=1 seconds={}",
                    step.name,
                    step.seconds.unwrap_or_default()
                );
                step.state = "failed".into();
                step.exit = Some(1);
                let prefixes = vec!["CITRUS_STEP".to_owned()];
                step.first_error =
                    report::first_error(&segment(&read_log(&release.log), &step.name, &prefixes))
                        .or(Some(format!("{error:#}")));
                context.store.update_step(id, &step)?;
                // Never leave scheduled work suspended because a later step failed.
                if quiesced_file.exists() && step.name != "resume" {
                    let _ = resume_cronjobs(&environment, &quiesced_file, &extra_env);
                }
                context.store.finish_release(
                    id,
                    "failed",
                    &format!("step {} failed", step.name),
                )?;
                context.store.unlock_environment(&release.environment, id)?;
                return Ok(());
            }
        }
    }
    context.store.finish_release(id, "passed", "")?;
    context.store.unlock_environment(&release.environment, id)?;
    Ok(())
}

/// The builds that run side by side, as groups of indices into `names` run one after another.
/// Docker builds that differ in nothing but their target share the Dockerfile's stages: in
/// separate BuildKit sessions running at once each compiled them again (two 310 s Rust builds of
/// one `cargo build`, 2026-11-05), one after another the later ones find them cached. Groups keep
/// the order of their first build, and their builds the plan's order.
fn build_groups(
    names: &[String],
    artifacts: &BTreeMap<String, deploy::Artifact>,
) -> Vec<Vec<usize>> {
    let mut groups: Vec<(Option<String>, Vec<usize>)> = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let shared = artifacts.get(name).and_then(shared_stages);
        match groups
            .iter_mut()
            .find(|(key, _)| shared.is_some() && *key == shared)
        {
            Some((_, group)) => group.push(index),
            None => groups.push((shared, vec![index])),
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}

/// Runs one group's builds `(artifact, key)` in order until one fails: the rest would rebuild
/// the stage that failed. The outcome of each build that ran.
fn build_in_turn(
    group: &[(String, String)],
    mut build: impl FnMut(&str, &str) -> bool,
) -> Vec<(String, bool)> {
    let mut outcomes = Vec::new();
    for (artifact, key) in group {
        let ok = build(artifact, key);
        outcomes.push((artifact.clone(), ok));
        if !ok {
            break;
        }
    }
    outcomes
}

/// What a docker build shares with the builds of other targets of the same Dockerfile: every
/// build setting but the target (builder, dockerfile, context, platform, args, ...).
fn shared_stages(artifact: &deploy::Artifact) -> Option<String> {
    let mut build = artifact.build.clone();
    if build.get("provider").and_then(|value| value.as_str()) != Some("docker") {
        return None;
    }
    build.remove("target");
    serde_json::to_string(&build).ok()
}

/// Runs the environment's `prepare` command: the values it prints as
/// `KEY=value` lines join `extra_env`; other lines go to the log.
fn environment_prepare(
    context: &Context,
    environment: &Environment,
    extra_env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let output = command(&environment.prepare, extra_env, context)?
        .stdout(Stdio::piped())
        .spawn()?
        .wait_with_output()?;
    if !output.status.success() {
        bail!("prepare failed");
    }
    let mut values = extra_env.clone();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some((key, value)) = line.split_once('=')
            && !key.is_empty()
            && key
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        {
            values.insert(key.to_owned(), value.to_owned());
        } else {
            println!("{line}");
        }
    }
    Ok(values)
}

/// What `citrus apply <environment> --prepare` made ready for a release of HEAD.
#[derive(Debug, Serialize)]
pub struct Prepared {
    pub environment: String,
    pub commit: String,
    /// The checks the shipped change needs that were not proven before.
    pub checks: Vec<String>,
    /// Every artifact the release rolls or migrates with: (name, reference).
    pub artifacts: Vec<(String, String)>,
    /// The artifacts built now (the rest were built before from the same inputs).
    pub built: Vec<String>,
    pub seconds: u64,
}

/// `citrus apply <environment> --prepare`: everything an apply of HEAD needs
/// before it changes the environment — the gate's checks proven and every
/// artifact built and published by its input key — so that the apply (or the
/// release whose step runs it) from the same commit reuses both and only
/// migrates, rolls and verifies. Nothing in the environment changes: no
/// approval, no environment lock, no release record. As in an apply, the checks
/// start first and the builds run beside them, side by side (one `citrus
/// artifacts --build` each; those sharing a Dockerfile's stages one after
/// another, `build_groups`): waiting for the checks before building cost a
/// minute per release (2026-11-05). Checks that fail fail the prepare; what was
/// built meanwhile stays in the cache by its key and is simply not used. One
/// prepare runs at a time on the machine (`prepare.lock` in the state
/// directory), across worktrees: they are the heaviest work it does. None when
/// the environment already runs HEAD's build. Without `checks` only the
/// artifacts are built: the queue proves the batch's checks itself and builds
/// beside them (`citrus release prebuild`).
pub fn prepare(context: &mut Context, name: &str, checks: bool) -> Result<Option<Prepared>> {
    let environments = deploy::environments(context)?;
    let environment = environments
        .get(name)
        .with_context(|| format!("no environment {name}"))?
        .clone();
    if !context
        .repo
        .git(&["status", "--porcelain", "--untracked-files=no"])?
        .is_empty()
    {
        bail!("commit the source first: a release builds from a commit");
    }
    let _lock = prepare_lock(&context.repo.state_dir())?;
    let started = now();
    let diff = deploy::diff(context, name)?;
    let artifacts = deploy::artifacts(context)?;
    let migration = migration_change(context, &environment, &artifacts, &diff)?;
    if diff.workloads.iter().all(|item| item.change == "unchanged") && migration.is_none() {
        return Ok(None);
    }
    let mut builds: Vec<Build> = Vec::new();
    for item in diff
        .workloads
        .iter()
        .filter(|item| item.change != "unchanged")
    {
        let artifact = &environment.workloads[&item.workload].artifact;
        if !builds.iter().any(|build| &build.artifact == artifact) {
            builds.push(Build {
                artifact: artifact.clone(),
                key: item.desired_key.clone(),
            });
        }
    }
    if let Some((artifact, key)) = migration
        && !builds.iter().any(|build| build.artifact == artifact)
    {
        builds.push(Build { artifact, key });
    }
    // The checks start first (detached runs) and the builds run while they do.
    let gate = if checks && environment.checks == "proven" {
        crate::release::start_gate(&mut *context, name)?
    } else {
        None
    };
    let extra_env = if environment.prepare.is_empty() {
        BTreeMap::new()
    } else {
        environment_prepare(context, &environment, &BTreeMap::new())?
    };
    let mut prepared = Prepared {
        environment: name.to_owned(),
        commit: diff.head.clone(),
        checks: Vec::new(),
        artifacts: Vec::new(),
        built: Vec::new(),
        seconds: 0,
    };
    // The builds sharing a Dockerfile's stages one after another (`build_groups`), the groups
    // side by side and beside the checks.
    let mut missing = Vec::new();
    for build in &builds {
        if context
            .store
            .artifact_reference(&build.artifact, &build.key)?
            .is_some()
        {
            continue;
        }
        artifacts
            .get(&build.artifact)
            .context("artifact no longer declared")?;
        missing.push(build);
    }
    let names: Vec<String> = missing.iter().map(|build| build.artifact.clone()).collect();
    let exe = std::env::current_exe()?;
    let mut children = Vec::new();
    for group in build_groups(&names, &artifacts) {
        let group: Vec<(String, String)> = group
            .into_iter()
            .map(|index| (missing[index].artifact.clone(), missing[index].key.clone()))
            .collect();
        let (exe, root, extra_env, name) = (
            exe.clone(),
            context.repo.root.clone(),
            extra_env.clone(),
            name.to_owned(),
        );
        children.push(std::thread::spawn(move || {
            build_in_turn(&group, |artifact, key| {
                eprintln!("{name}: building {artifact} ({})", &key[..12]);
                // Its output joins the log on stderr: stdout is the prepare's report.
                Command::new(&exe)
                    .args(["artifacts", "--build", artifact, "--text"])
                    .envs(&extra_env)
                    .current_dir(&root)
                    .stdout(Stdio::from(std::io::stderr()))
                    .status()
                    .is_ok_and(|status| status.success())
            })
        }));
    }
    let checks = match &gate {
        Some(gate) => crate::release::finish_gate(context, gate),
        None => Ok(Vec::new()),
    };
    if let Err(error) = &checks
        && !children.is_empty()
    {
        eprintln!("{name}: {error:#}; waiting for the builds already started");
    }
    let mut failed = Vec::new();
    for child in children {
        let outcomes = child
            .join()
            .map_err(|_| anyhow::anyhow!("a build worker panicked"))?;
        for (artifact, ok) in outcomes {
            if ok {
                prepared.built.push(artifact);
            } else {
                failed.push(artifact);
            }
        }
    }
    prepared.checks = checks?;
    if !failed.is_empty() {
        bail!("the build of {} failed", failed.join(", "));
    }
    for build in builds {
        let reference = context
            .store
            .artifact_reference(&build.artifact, &build.key)?
            .with_context(|| {
                format!(
                    "{} was built under another input key than {}",
                    build.artifact,
                    &build.key[..12]
                )
            })?;
        prepared.artifacts.push((build.artifact, reference));
    }
    prepared.seconds = now().saturating_sub(started);
    Ok(Some(prepared))
}

/// One prepare at a time on this machine: waits for the one that holds it.
fn prepare_lock(dir: &std::path::Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    crate::repo::private_dir(dir)?;
    let path = dir.join("prepare.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        eprintln!(
            "citrus: another prepare holds {}; waiting for it",
            path.display()
        );
        // SAFETY: as above; blocks until the holder exits or unlocks.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("flock {}", path.display()));
        }
    }
    Ok(file)
}

/// Runs the rolls in child processes (`citrus apply-step`), all at once; the name of a
/// failed one, if any.
fn roll_side_by_side(
    context: &Context,
    id: &str,
    rolls: Vec<ReleaseStep>,
) -> Result<Option<String>> {
    let started = now();
    let mut children = Vec::new();
    for mut step in rolls {
        println!("CITRUS_STEP target={} status=START", step.name);
        step.state = "running".into();
        context.store.update_step(id, &step)?;
        let child = Command::new(std::env::current_exe()?)
            .args(["apply-step", id, &step.name])
            .current_dir(&context.repo.root)
            .spawn()?;
        children.push((step, child));
    }
    let mut failed = None;
    for (mut step, mut child) in children {
        let ok = child.wait()?.success();
        step.seconds = Some((now() - started) as i64);
        step.exit = Some(if ok { 0 } else { 1 });
        step.state = if ok { "passed" } else { "failed" }.into();
        println!(
            "CITRUS_STEP target={} status={} exit={} seconds={}",
            step.name,
            if ok { "PASS" } else { "FAIL" },
            if ok { 0 } else { 1 },
            step.seconds.unwrap_or_default()
        );
        if !ok {
            step.first_error = Some(format!("{} failed", step.name));
            failed.get_or_insert(step.name.clone());
        }
        context.store.update_step(id, &step)?;
    }
    Ok(failed)
}

/// One step of apply `id` in this process (`citrus apply-step`): a roll beside the others.
pub fn one_step(context: &Context, id: &str, name: &str) -> Result<()> {
    let release = context.store.release(id)?.context("unknown apply")?;
    let plan: Plan = serde_json::from_str(&fs::read_to_string(
        std::path::Path::new(&release.log).with_extension("plan.json"),
    )?)?;
    let environments = deploy::environments(context)?;
    let environment = environments
        .get(&plan.environment)
        .context("environment no longer declared")?
        .clone();
    let artifacts = deploy::artifacts(context)?;
    let env_file = std::path::Path::new(&release.log).with_extension("env");
    let quiesced_file = std::path::Path::new(&release.log).with_extension("quiesced");
    let outcome = run_step(
        context,
        &environment,
        &artifacts,
        &plan,
        name,
        &read_env(&env_file),
        &env_file,
        &quiesced_file,
    );
    if let Err(error) = &outcome {
        println!("{name}: {error:#}");
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
fn run_step(
    context: &Context,
    environment: &Environment,
    artifacts: &BTreeMap<String, deploy::Artifact>,
    plan: &Plan,
    step: &str,
    extra_env: &BTreeMap<String, String>,
    env_file: &std::path::Path,
    quiesced_file: &std::path::Path,
) -> Result<()> {
    if step == "prepare" {
        let values = environment_prepare(context, environment, extra_env)?;
        write_private(
            env_file,
            &values
                .iter()
                .map(|(key, value)| format!("{key}={value}\n"))
                .collect::<String>(),
        )?;
        return Ok(());
    }
    if let Some(name) = step.strip_prefix("build:") {
        let build = plan
            .builds
            .iter()
            .find(|build| build.artifact == name)
            .context("build not in plan")?;
        if let Some(reference) = context.store.artifact_reference(name, &build.key)? {
            println!("reusing {reference}: built before from the same inputs");
            return Ok(());
        }
        let artifact = artifacts.get(name).context("artifact no longer declared")?;
        let reference =
            build_artifact(context, name, artifact, &build.key, &plan.commit, extra_env)?;
        println!("built {reference}");
        context
            .store
            .put_artifact_reference(name, &build.key, &reference)?;
        return Ok(());
    }
    if step == "gate" {
        let gate = plan.gate.as_ref().context("no gate in the plan")?;
        crate::release::finish_gate(context, gate)?;
        return Ok(());
    }
    if step == "pull" {
        let prepull = environment
            .prepull
            .as_ref()
            .context("prepull no longer declared")?;
        return pull_images(context, environment, plan, prepull, extra_env);
    }
    if step == "quiesce" {
        let mut suspended = Vec::new();
        for name in &plan.quiesce {
            let state = kubectl(environment, extra_env)
                .args(["get", "cronjob", name, "-o", "jsonpath={.spec.suspend}"])
                .output()?;
            if String::from_utf8_lossy(&state.stdout).trim() == "true" {
                println!("{name} was already suspended; leaving it so");
                continue;
            }
            run(kubectl(environment, extra_env).args([
                "patch",
                "cronjob",
                name,
                "--type",
                "merge",
                "-p",
                r#"{"spec":{"suspend":true}}"#,
            ]))?;
            suspended.push(name.clone());
        }
        write_private(quiesced_file, &suspended.join("\n"))?;
        return Ok(());
    }
    if step == "resume" {
        return resume_cronjobs(environment, quiesced_file, extra_env);
    }
    if step == "migrate" {
        let migrations = environment
            .migrations
            .as_ref()
            .context("migrations no longer declared")?;
        let artifact = plan.migrate.as_deref().context("no migration in plan")?;
        let key = &plan
            .builds
            .iter()
            .find(|build| build.artifact == artifact)
            .context("migration build missing")?
            .key;
        let image = context
            .store
            .artifact_reference(artifact, key)?
            .context("migration image not built")?;
        let name = format!("{}-migrate-{}", plan.environment, &plan.commit[..8])
            .to_lowercase()
            .replace('_', "-");
        let manifest = fs::read_to_string(context.repo.root.join(&migrations.job))?
            .replace("{image}", &image)
            .replace("{name}", &name);
        let mut apply = kubectl(environment, extra_env);
        apply.args(["apply", "-f", "-"]).stdin(Stdio::piped());
        let mut child = apply.spawn()?;
        std::io::Write::write_all(child.stdin.as_mut().context("stdin")?, manifest.as_bytes())?;
        drop(child.stdin.take());
        if !child.wait()?.success() {
            bail!("kubectl apply of the migration job failed");
        }
        run(kubectl(environment, extra_env).args([
            "wait",
            "--for=condition=complete",
            &format!("job/{name}"),
            &format!("--timeout={}s", migrations.timeout),
        ]))?;
        // Nothing rolls: the workloads still record this commit and release
        // (metadata only, no restart), or the next apply migrates again.
        if plan.rolls.is_empty() {
            for (workload, spec) in &environment.workloads {
                let mut annotate = kubectl(environment, extra_env);
                annotate.args([
                    "annotate",
                    "--overwrite",
                    &format!("{}/{workload}", spec.kind),
                    &format!("{COMMIT_ANNOTATION}={}", plan.commit),
                ]);
                if !environment.record.annotation.is_empty() {
                    annotate.arg(format!(
                        "{}={}",
                        environment.record.annotation, plan.release_name
                    ));
                }
                run(&mut annotate)?;
            }
        }
        return Ok(());
    }
    if let Some(name) = step.strip_prefix("roll:") {
        let roll = plan
            .rolls
            .iter()
            .find(|roll| roll.workload == name)
            .context("roll not in plan")?;
        let image = context
            .store
            .artifact_reference(&roll.artifact, &roll.key)?
            .context("image not built")?;
        // Re-running a step whose change already landed must not wait for a
        // takeover that will not happen: nothing restarts for the same image.
        // Other containers of the pod running the same repository (a sidecar built into the
        // same image) take the same build, as a manifest apply gives them.
        let siblings = if roll.manifest.is_empty() && environment.manifests.is_empty() {
            sibling_containers(
                environment,
                extra_env,
                &roll.kind,
                name,
                &roll.container,
                &image,
            )?
        } else {
            Vec::new()
        };
        let already = deploy::observe(environment)?
            .into_iter()
            .find(|item| item.workload == name)
            .and_then(|item| item.image)
            .as_deref()
            == Some(image.as_str())
            && siblings.iter().all(|(_, current)| current == &image);
        let holder_before = match &roll.fence {
            Some(lease) if !already => lease_holder(environment, extra_env, lease)?,
            _ => String::new(),
        };
        let mut annotations = serde_json::Map::new();
        annotations.insert(COMMIT_ANNOTATION.into(), plan.commit.clone().into());
        annotations.insert(KEY_ANNOTATION.into(), roll.key.clone().into());
        if !environment.record.annotation.is_empty() {
            annotations.insert(
                environment.record.annotation.clone(),
                plan.release_name.clone().into(),
            );
        }
        let manifest = if roll.manifest.is_empty() {
            environment.manifests.clone()
        } else {
            roll.manifest.clone()
        };
        if !manifest.is_empty() {
            let mut items = read_objects(context, environment, extra_env, &manifest)?;
            // From the environment's manifests every declared workload is
            // applied: those not rolling keep the image they run, whatever
            // an older pin in the files says.
            let shared = roll.manifest.is_empty();
            for (workload, spec) in environment
                .workloads
                .iter()
                .filter(|(workload, _)| shared || workload.as_str() == name)
            {
                let container = if spec.container.is_empty() {
                    workload.as_str()
                } else {
                    spec.container.as_str()
                };
                let rolling = plan.rolls.iter().find(|roll| &roll.workload == workload);
                let running = match rolling {
                    Some(_) => None,
                    None => Some(
                        deploy::observe(environment)?
                            .into_iter()
                            .find(|item| &item.workload == workload)
                            .with_context(|| format!("{workload} is not running"))?,
                    ),
                };
                let image = match (rolling, &running) {
                    (Some(roll), _) => context
                        .store
                        .artifact_reference(&roll.artifact, &roll.key)?
                        .context("image not built")?,
                    (None, Some(running)) => running
                        .image
                        .clone()
                        .with_context(|| format!("{workload} runs no image"))?,
                    (None, None) => unreachable!(),
                };
                let version = rolling
                    .filter(|_| !spec.version_env.is_empty())
                    .map(|_| (spec.version_env.as_str(), plan.release_name.as_str()));
                let object =
                    set_image(&mut items, &spec.kind, workload, container, &image, version)
                        .with_context(|| format!("{manifest}: {} {workload}", spec.kind))?;
                // Every rolling workload keeps its records: kubectl apply drops
                // the annotations a later apply of the same set leaves out.
                if let Some(roll) = rolling {
                    for (key, value) in &annotations {
                        object["metadata"]["annotations"][key] = value.clone();
                    }
                    object["metadata"]["annotations"][KEY_ANNOTATION] = roll.key.clone().into();
                }
                // One that does not roll keeps the records it has.
                if let Some(running) = &running {
                    for key in [
                        COMMIT_ANNOTATION,
                        KEY_ANNOTATION,
                        environment.record.annotation.as_str(),
                    ] {
                        if let Some(value) =
                            running.annotations.get(key).filter(|_| !key.is_empty())
                        {
                            object["metadata"]["annotations"][key] = value.clone().into();
                        }
                    }
                }
            }
            let text = serde_json::to_string(
                &serde_json::json!({"apiVersion": "v1", "kind": "List", "items": items}),
            )?;
            let mut apply = kubectl(environment, extra_env);
            apply.args(["apply", "-f", "-"]).stdin(Stdio::piped());
            let mut child = apply.spawn()?;
            std::io::Write::write_all(child.stdin.as_mut().context("stdin")?, text.as_bytes())?;
            drop(child.stdin.take());
            if !child.wait()?.success() {
                bail!("kubectl apply of {manifest} failed");
            }
        } else {
            let mut container = serde_json::json!({"name": roll.container, "image": image});
            if !roll.version_env.is_empty() {
                container["env"] =
                    serde_json::json!([{"name": roll.version_env, "value": plan.release_name}]);
            }
            let mut containers = vec![container];
            for (sibling, _) in &siblings {
                containers.push(serde_json::json!({"name": sibling, "image": image}));
            }
            let containers = serde_json::Value::from(containers);
            let patch = if already {
                // Same image: record only. Touching the pod template would restart it for nothing.
                serde_json::json!({"metadata": {"annotations": annotations}})
            } else if roll.kind == "cronjob" {
                serde_json::json!({"metadata": {"annotations": annotations}, "spec": {"jobTemplate": {"spec": {"template": {"spec": {"containers": containers}}}}}})
            } else {
                serde_json::json!({"metadata": {"annotations": annotations}, "spec": {"template": {"metadata": {"annotations": annotations}, "spec": {"containers": containers}}}})
            };
            if already {
                println!(
                    "{name} already runs {image}: recording the release without restarting it"
                );
            }
            run(kubectl(environment, extra_env).args([
                "patch",
                &roll.kind,
                name,
                "--type",
                "strategic",
                "-p",
                &patch.to_string(),
            ]))?;
        }
        if ["deployment", "statefulset", "daemonset"].contains(&roll.kind.as_str()) {
            run(kubectl(environment, extra_env).args([
                "rollout",
                "status",
                &format!("{}/{name}", roll.kind),
                &format!("--timeout={}s", roll.timeout),
            ]))?;
        }
        if let Some(lease) = roll.fence.as_ref().filter(|_| !already) {
            let deadline = now() + roll.timeout;
            loop {
                let holder = lease_holder(environment, extra_env, lease)?;
                if !holder.is_empty() && holder != holder_before {
                    println!("lease {lease} now held by {holder}");
                    break;
                }
                if now() > deadline {
                    bail!(
                        "lease {lease} was not taken over by the new {name} within {}s (holder {holder:?})",
                        roll.timeout
                    );
                }
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        }
        return Ok(());
    }
    if step == "verify" {
        let observed = deploy::observe(environment)?;
        for roll in &plan.rolls {
            let item = observed
                .iter()
                .find(|item| item.workload == roll.workload)
                .context("workload disappeared")?;
            let expected = context
                .store
                .artifact_reference(&roll.artifact, &roll.key)?
                .unwrap_or_default();
            if item.image.as_deref() != Some(expected.as_str()) {
                bail!(
                    "{} runs {:?}, expected {expected}",
                    roll.workload,
                    item.image
                );
            }
            if !item.ready {
                bail!("{} is not ready ({})", roll.workload, item.detail);
            }
        }
        for url in &environment.verify.http {
            // A just-restarted service may need a moment: retried for two minutes.
            let deadline = now() + 120;
            loop {
                let answered = Command::new("curl")
                    .args(["-fsS", "--max-time", "15", "-o", "/dev/null", url])
                    .status()
                    .is_ok_and(|status| status.success());
                if answered {
                    break;
                }
                if now() > deadline {
                    bail!("{url} did not answer 2xx within two minutes");
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
        }
        for check in &environment.verify.commands {
            let status = command(check, extra_env, context)?.status()?;
            if !status.success() {
                bail!("verify command failed: {}", check.join(" "));
            }
        }
        return Ok(());
    }
    bail!("unknown step {step}")
}

/// Build and publish one artifact for HEAD (a committed tree), reusing a
/// build of the same inputs: its reference.
pub fn build_one(context: &Context, name: &str) -> Result<String> {
    if !context
        .repo
        .git(&["status", "--porcelain", "--untracked-files=no"])?
        .is_empty()
    {
        bail!("commit the changes first: an artifact is built from a commit");
    }
    let artifacts = deploy::artifacts(context)?;
    let artifact = artifacts.get(name).with_context(|| {
        format!(
            "no artifact {name}; declared: {:?}",
            artifacts.keys().collect::<Vec<_>>()
        )
    })?;
    let head = context.repo.git(&["rev-parse", "HEAD"])?;
    let paths = deploy::command_paths(context, artifact)?;
    let (key, _) = deploy::key_at(context, name, artifact, &head, paths.as_deref())?;
    if let Some(reference) = context.store.artifact_reference(name, &key)? {
        return Ok(reference);
    }
    let reference = build_artifact(context, name, artifact, &key, &head, &BTreeMap::new())?;
    context
        .store
        .put_artifact_reference(name, &key, &reference)?;
    Ok(reference)
}

/// A detached worktree of one commit, removed when dropped.
struct CleanTree<'a> {
    context: &'a Context,
    dir: std::path::PathBuf,
}

impl<'a> CleanTree<'a> {
    fn checkout(context: &'a Context, commit: &str, label: &str) -> Result<Self> {
        let parent = context.repo.state_dir().join("build-trees");
        crate::repo::private_dir(&parent)?;
        let dir = parent.join(format!("{label}-{}", crate::exec::unique()));
        context.repo.git(&[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            &dir.to_string_lossy(),
            commit,
        ])?;
        Ok(Self { context, dir })
    }
}

impl Drop for CleanTree<'_> {
    fn drop(&mut self) {
        let _ =
            self.context
                .repo
                .git(&["worktree", "remove", "--force", &self.dir.to_string_lossy()]);
    }
}

fn build_artifact(
    context: &Context,
    name: &str,
    artifact: &deploy::Artifact,
    key: &str,
    commit: &str,
    extra_env: &BTreeMap<String, String>,
) -> Result<String> {
    let text = |table: &BTreeMap<String, serde_json::Value>, field: &str| {
        table
            .get(field)
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    };
    let provider = text(&artifact.build, "provider").unwrap_or_else(|| "command".into());
    let tag = &key[..16];
    match provider.as_str() {
        "docker" => {
            let registry = text(&artifact.publish, "registry")
                .context("docker artifacts need publish.registry")?;
            let metadata = context
                .repo
                .log_dir()
                .join(format!("build-{name}-{tag}.json"));
            // A named builder (a remote BuildKit with its caches): created
            // from `endpoint` the first time this machine needs it.
            let mut builder = text(&artifact.build, "builder");
            // A local builder on a nearly full disk takes Docker down with it: build on the
            // endpoint's machine instead (`<builder>-remote`, created from `endpoint`).
            if let Some(local) = &builder
                && let Some(endpoint) = text(&artifact.build, "endpoint")
                && endpoint.starts_with("ssh://")
                && builder_is_local(local)
                && let Some(free) = crate::disk::free_bytes(&context.repo.root)
                && free < build_min_free()
            {
                eprintln!(
                    "! {} GiB free on this disk (below {} GiB): building on {endpoint}",
                    free >> 30,
                    build_min_free() >> 30
                );
                builder = Some(format!("{local}-remote"));
            }
            if let Some(builder) = &builder {
                let known = Command::new("docker")
                    .args(["buildx", "inspect", builder])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success());
                if !known {
                    let endpoint = text(&artifact.build, "endpoint").with_context(|| {
                        format!("builder {builder} is unknown here and has no build.endpoint")
                    })?;
                    let mut create = Command::new("docker");
                    create.args([
                        "buildx",
                        "create",
                        "--name",
                        builder,
                        "--driver",
                        "docker-container",
                    ]);
                    for option in artifact
                        .build
                        .get("driver_opts")
                        .and_then(|value| value.as_array())
                        .into_iter()
                        .flatten()
                        .filter_map(|value| value.as_str())
                    {
                        create.args(["--driver-opt", option]);
                    }
                    if let Some(config) = text(&artifact.build, "config") {
                        create
                            .arg("--buildkitd-config")
                            .arg(context.repo.root.join(config));
                    }
                    create.arg(&endpoint).envs(extra_env);
                    run(&mut create)?;
                }
            }
            // The release worker may run without an interactive shell's PATH shims.
            let mut docker = if cfg!(target_os = "macos") {
                let mut lane = Command::new(std::env::current_exe()?);
                lane.env("CITRUS_NO_PIN", "1").args([
                    "lane",
                    "run",
                    "heavy",
                    "--label",
                    "docker buildx build",
                    "--",
                    "docker",
                ]);
                lane
            } else {
                Command::new("docker")
            };
            docker.arg("buildx");
            if let Some(builder) = &builder {
                docker.args(["--builder", builder]);
            }
            docker
                .args([
                    "build",
                    "--push",
                    "--tag",
                    &format!("{registry}:{tag}"),
                    "--metadata-file",
                ])
                .arg(&metadata);
            if let Some(file) = text(&artifact.build, "dockerfile") {
                docker.args(["--file", &file]);
            }
            if let Some(target) = text(&artifact.build, "target") {
                docker.args(["--target", &target]);
            }
            if let Some(platform) = text(&artifact.build, "platform") {
                docker.args(["--platform", &platform]);
            }
            // Named build contexts (`name=path`, relative to the checkout).
            for named in artifact
                .build
                .get("contexts")
                .and_then(|value| value.as_array())
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str())
            {
                docker.args(["--build-context", named]);
            }
            // Public build arguments (`NAME=value`): part of the key with the
            // rest of the build settings.
            for arg in artifact
                .build
                .get("args")
                .and_then(|value| value.as_array())
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str())
            {
                docker.args(["--build-arg", arg]);
            }
            // From a clean checkout of the commit: whatever the worktree
            // holds besides (edits, untracked files) stays out of the image.
            let tree = CleanTree::checkout(context, commit, &format!("{name}-{tag}"))?;
            docker
                .arg(text(&artifact.build, "context").unwrap_or_else(|| ".".into()))
                .current_dir(&tree.dir)
                .stdout(Stdio::from(std::io::stderr()))
                .envs(extra_env);
            run(&mut docker)?;
            let meta: serde_json::Value = serde_json::from_str(&fs::read_to_string(&metadata)?)?;
            let digest = meta["containerimage.digest"]
                .as_str()
                .context("build metadata has no containerimage.digest")?;
            Ok(format!("{registry}@{digest}"))
        }
        "command" => {
            let template: Vec<String> = artifact
                .build
                .get("run")
                .and_then(|value| value.as_array())
                .context("command artifacts need build.run")?
                .iter()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect();
            let argv: Vec<String> = template
                .iter()
                .map(|part| {
                    part.replace("{key}", key)
                        .replace("{tag}", tag)
                        .replace("{commit}", commit)
                        .replace("{artifact}", name)
                })
                .collect();
            let output = command(&argv, extra_env, context)?
                .stdout(Stdio::piped())
                .spawn()?
                .wait_with_output()?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            // The build's own output is a log, not Citrus's answer.
            eprint!("{stdout}");
            if !output.status.success() {
                bail!("build of {name} failed");
            }
            stdout
                .lines()
                .rev()
                .find_map(|line| line.trim().strip_prefix("IMAGE="))
                .filter(|reference| reference.contains("@sha256:"))
                .map(str::to_owned)
                .context("the build printed no IMAGE=<registry>@sha256:<digest> line")
        }
        other => bail!("unknown build provider {other:?} (docker, command)"),
    }
}

fn command(
    argv: &[String],
    extra_env: &BTreeMap<String, String>,
    context: &Context,
) -> Result<Command> {
    let (program, args) = argv.split_first().context("empty command")?;
    let mut command = Command::new(program);
    command
        .args(args)
        .envs(extra_env)
        .current_dir(&context.repo.root)
        .stdin(Stdio::null());
    Ok(command)
}

/// The objects a manifest file or kustomization directory holds, as kubectl
/// reads them.
fn read_objects(
    context: &Context,
    environment: &Environment,
    extra_env: &BTreeMap<String, String>,
    manifest: &str,
) -> Result<Vec<serde_json::Value>> {
    let path = context.repo.root.join(manifest);
    let output = kubectl(environment, extra_env)
        .args(["create", "--dry-run=client", "-o", "json"])
        .arg(if path.is_dir() { "-k" } else { "-f" })
        .arg(&path)
        .output()?;
    if !output.status.success() {
        bail!(
            "kubectl cannot read {manifest}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    // One object, a List, or (for several resources) one object after another.
    let mut items = Vec::new();
    for parsed in
        serde_json::Deserializer::from_slice(&output.stdout).into_iter::<serde_json::Value>()
    {
        let parsed = parsed.with_context(|| format!("kubectl's rendering of {manifest}"))?;
        match parsed["kind"].as_str() {
            Some("List") => items.extend(parsed["items"].as_array().cloned().unwrap_or_default()),
            _ => items.push(parsed),
        }
    }
    Ok(items)
}

/// Set the image of `container` in the `kind` object named `name` (and, when
/// given, an environment variable to a value); the object, for annotations.
fn set_image<'a>(
    items: &'a mut [serde_json::Value],
    kind: &str,
    name: &str,
    container: &str,
    image: &str,
    variable: Option<(&str, &str)>,
) -> Result<&'a mut serde_json::Value> {
    let item = items
        .iter_mut()
        .find(|item| {
            item["kind"].as_str().map(str::to_lowercase).as_deref() == Some(kind)
                && item["metadata"]["name"] == name
        })
        .context("not in the manifest")?;
    let spec = if kind == "cronjob" {
        &mut item["spec"]["jobTemplate"]["spec"]["template"]["spec"]
    } else {
        &mut item["spec"]["template"]["spec"]
    };
    let entry = spec["containers"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .find(|entry| entry["name"] == container)
        .with_context(|| format!("no container {container}"))?;
    let previous = entry["image"]
        .as_str()
        .map(|old| repository(old).to_owned());
    entry["image"] = image.into();
    let entry = entry.clone();
    // Other containers of the pod running the same repository (an init
    // container preparing for it) take the same build.
    for list in ["containers", "initContainers"] {
        for other in spec[list].as_array_mut().into_iter().flatten() {
            if other["name"] != container
                && other["image"].as_str().map(repository) == previous.as_deref()
            {
                other["image"] = image.into();
            }
        }
    }
    let entry = spec["containers"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .find(|item| item["name"] == entry["name"])
        .context("container")?;
    if let Some((variable, value)) = variable {
        let mut env: Vec<serde_json::Value> = entry["env"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|item| item["name"] != variable)
            .collect();
        env.push(serde_json::json!({"name": variable, "value": value}));
        entry["env"] = env.into();
    }
    Ok(item)
}

/// `registry/name` of an image reference, without its tag or digest.
fn repository(image: &str) -> &str {
    let image = image.split('@').next().unwrap_or(image);
    match image.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') => name,
        _ => image,
    }
}

fn kubectl(environment: &Environment, extra_env: &BTreeMap<String, String>) -> Command {
    let mut command = deploy::kubectl(environment);
    command.envs(extra_env);
    command
}

/// Containers of a workload's pod, other than `container`, whose image is from the same
/// repository as `image`: `(name, current image)`.
fn sibling_containers(
    environment: &Environment,
    extra_env: &BTreeMap<String, String>,
    kind: &str,
    name: &str,
    container: &str,
    image: &str,
) -> Result<Vec<(String, String)>> {
    let output = kubectl(environment, extra_env)
        .args(["get", kind, name, "-o", "json"])
        .output()?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    let object: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let spec = if kind == "cronjob" {
        &object["spec"]["jobTemplate"]["spec"]["template"]["spec"]
    } else {
        &object["spec"]["template"]["spec"]
    };
    Ok(siblings_of(spec, container, image))
}

fn siblings_of(spec: &serde_json::Value, container: &str, image: &str) -> Vec<(String, String)> {
    let target = repository(image);
    spec["containers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["name"] != container)
        .filter_map(|entry| {
            let current = entry["image"].as_str()?;
            let name = entry["name"].as_str()?;
            (repository(current) == target).then(|| (name.to_owned(), current.to_owned()))
        })
        .collect()
}

fn lease_holder(
    environment: &Environment,
    extra_env: &BTreeMap<String, String>,
    lease: &str,
) -> Result<String> {
    let output = kubectl(environment, extra_env)
        .args([
            "get",
            "lease",
            lease,
            "-o",
            "jsonpath={.spec.holderIdentity}",
        ])
        .output()?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn resume_cronjobs(
    environment: &Environment,
    quiesced_file: &std::path::Path,
    extra_env: &BTreeMap<String, String>,
) -> Result<()> {
    let names = fs::read_to_string(quiesced_file).unwrap_or_default();
    for name in names.lines().filter(|name| !name.is_empty()) {
        run(kubectl(environment, extra_env).args([
            "patch",
            "cronjob",
            name,
            "--type",
            "merge",
            "-p",
            r#"{"spec":{"suspend":false}}"#,
        ]))?;
    }
    let _ = fs::remove_file(quiesced_file);
    Ok(())
}

fn run(command: &mut Command) -> Result<()> {
    let status = command.status()?;
    if !status.success() {
        bail!("{:?} failed ({status})", command.get_program());
    }
    Ok(())
}

/// The step `pull`: every image this apply rolls out (unless its workload runs
/// it already) or migrates with, pulled where it runs.
fn pull_images(
    context: &Context,
    environment: &Environment,
    plan: &Plan,
    prepull: &deploy::Prepull,
    extra_env: &BTreeMap<String, String>,
) -> Result<()> {
    // Unobservable now: pull everything rather than fail on the read.
    let observed = deploy::observe(environment).unwrap_or_default();
    let mut images: Vec<String> = Vec::new();
    for roll in &plan.rolls {
        let image = context
            .store
            .artifact_reference(&roll.artifact, &roll.key)?
            .context("image not built")?;
        if observed.iter().any(|item| {
            item.workload == roll.workload && item.image.as_deref() == Some(image.as_str())
        }) {
            println!("{} already runs {image}: nothing to pull", roll.workload);
            continue;
        }
        if !images.contains(&image) {
            images.push(image);
        }
    }
    if let Some(artifact) = &plan.migrate
        && let Some(build) = plan.builds.iter().find(|build| &build.artifact == artifact)
    {
        let image = context
            .store
            .artifact_reference(artifact, &build.key)?
            .context("migration image not built")?;
        if !images.contains(&image) {
            images.push(image);
        }
    }
    for image in &images {
        pull_image(context, prepull, image, extra_env)?;
    }
    Ok(())
}

/// One image, attempt after attempt: each stopped after `timeout`, `pause` between them.
fn pull_image(
    context: &Context,
    prepull: &deploy::Prepull,
    image: &str,
    extra_env: &BTreeMap<String, String>,
) -> Result<()> {
    let argv: Vec<String> = prepull
        .command
        .iter()
        .map(|part| part.replace("{image}", image))
        .collect();
    let attempts = prepull.attempts.max(1);
    let limit = std::time::Duration::from_secs(prepull.timeout.max(1));
    for attempt in 1..=attempts {
        let started = std::time::Instant::now();
        let mut child = command(&argv, extra_env, context)?
            .process_group(0)
            .spawn()
            .with_context(|| format!("cannot start {}", argv[0]))?;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if started.elapsed() >= limit {
                // The whole group: a shell's or ssh's children go with it.
                unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL) };
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        };
        match status {
            Some(status) if status.success() => {
                println!(
                    "pulled {image} (attempt {attempt}/{attempts}, {}s)",
                    started.elapsed().as_secs()
                );
                return Ok(());
            }
            Some(status) => {
                println!("pull of {image} failed ({status}), attempt {attempt}/{attempts}")
            }
            None => println!(
                "pull of {image} stopped after {}s, attempt {attempt}/{attempts}",
                prepull.timeout
            ),
        }
        if attempt < attempts {
            std::thread::sleep(std::time::Duration::from_secs(prepull.pause));
        }
    }
    bail!("{image} was not pulled in {attempts} attempts: the environment is unchanged")
}

fn read_env(path: &std::path::Path) -> BTreeMap<String, String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| {
            line.split_once('=')
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
        })
        .collect()
}

fn write_private(path: &std::path::Path, text: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    Ok(())
}

/// Free space below which a build leaves this machine (`CITRUS_BUILD_MIN_FREE_GIB`, default 20).
fn build_min_free() -> u64 {
    let gib = std::env::var("CITRUS_BUILD_MIN_FREE_GIB")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(20);
    gib << 30
}

/// The named builder exists here and runs on this machine (not over ssh).
fn builder_is_local(builder: &str) -> bool {
    Command::new("docker")
        .args(["buildx", "inspect", builder])
        .output()
        .is_ok_and(|output| {
            output.status.success() && !String::from_utf8_lossy(&output.stdout).contains("ssh://")
        })
}

#[cfg(test)]
mod build_disk_tests {
    use super::*;

    #[test]
    fn a_build_leaves_the_machine_below_twenty_gib_unless_told_otherwise() {
        // SAFETY: tests of this module are the only ones reading the variable.
        unsafe { std::env::remove_var("CITRUS_BUILD_MIN_FREE_GIB") };
        assert_eq!(build_min_free(), 20 << 30);
        unsafe { std::env::set_var("CITRUS_BUILD_MIN_FREE_GIB", "5") };
        assert_eq!(build_min_free(), 5 << 30);
        unsafe { std::env::remove_var("CITRUS_BUILD_MIN_FREE_GIB") };
    }

    #[test]
    fn an_unknown_builder_is_not_local() {
        assert!(!builder_is_local("citrus-no-such-builder-for-tests"));
    }
}

#[cfg(test)]
mod sibling_tests {
    use super::*;

    #[test]
    fn sidecars_of_the_same_repository_take_the_build() {
        let spec = serde_json::json!({"containers": [
            {"name": "userbot", "image": "registry.example/app@sha256:aaa"},
            {"name": "mtproxy", "image": "registry.example/app@sha256:old"},
            {"name": "metrics", "image": "registry.example/exporter:1"},
        ]});
        assert_eq!(
            siblings_of(&spec, "userbot", "registry.example/app@sha256:new"),
            vec![(
                "mtproxy".to_owned(),
                "registry.example/app@sha256:old".to_owned()
            )]
        );
        assert!(siblings_of(&spec, "metrics", "registry.example/exporter:2").is_empty());
    }
}

#[cfg(test)]
mod build_group_tests {
    use super::*;

    fn artifact(build: serde_json::Value) -> deploy::Artifact {
        serde_json::from_value(serde_json::json!({ "build": build })).unwrap()
    }

    #[test]
    fn targets_of_one_dockerfile_build_one_after_another_and_the_rest_side_by_side() {
        let rust = |target: &str| {
            artifact(serde_json::json!({
                "provider": "docker", "builder": "b", "dockerfile": "Dockerfile",
                "platform": "linux/amd64", "target": target,
            }))
        };
        let artifacts: BTreeMap<String, deploy::Artifact> = [
            ("backend".to_owned(), rust("backend_prod")),
            ("userbot".to_owned(), rust("userbot_prod")),
            (
                "webapp".to_owned(),
                artifact(serde_json::json!({
                    "provider": "docker", "builder": "b", "dockerfile": "Dockerfile",
                    "platform": "linux/amd64", "target": "webapp_final", "args": ["A=1"],
                })),
            ),
            (
                "backuper".to_owned(),
                artifact(serde_json::json!({
                    "provider": "docker", "builder": "b", "dockerfile": "backuper/Dockerfile",
                    "platform": "linux/amd64",
                })),
            ),
            (
                "script".to_owned(),
                artifact(serde_json::json!({"provider": "command", "run": ["x"]})),
            ),
            (
                "script2".to_owned(),
                artifact(serde_json::json!({"run": ["x"]})),
            ),
        ]
        .into_iter()
        .collect();
        let names: Vec<String> = [
            "webapp", "userbot", "script", "backuper", "backend", "script2",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            build_groups(&names, &artifacts),
            vec![vec![0], vec![1, 4], vec![2], vec![3], vec![5]]
        );
    }

    #[test]
    fn a_group_builds_in_order_and_stops_at_its_first_failure() {
        let group: Vec<(String, String)> = ["a", "b", "c"]
            .map(|name| (name.to_owned(), format!("{name}-key")))
            .to_vec();
        let mut ran = Vec::new();
        let outcomes = build_in_turn(&group, |artifact, key| {
            ran.push(key.to_owned());
            artifact != "b"
        });
        assert_eq!(ran, vec!["a-key", "b-key"]);
        assert_eq!(
            outcomes,
            vec![("a".to_owned(), true), ("b".to_owned(), false)]
        );
    }

    #[test]
    fn an_undeclared_artifact_builds_alone() {
        let names = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(
            build_groups(&names, &BTreeMap::new()),
            vec![vec![0], vec![1]]
        );
    }
}
