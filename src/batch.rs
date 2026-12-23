//! Batching advice is best-effort. It never changes queue membership or a run's result.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::exec::{Context, QUICK_SECONDS};
use crate::manifest::{GlobList, now};
use crate::state::{QueueEntry, RunTarget};

const HOUR: i64 = 3600;
const READY_AGE: i64 = 12 * HOUR;
const SINGLE_LIMIT: usize = 3;

type Products = BTreeSet<String>;

struct Scope {
    units: BTreeMap<String, (Vec<String>, Vec<GlobList>)>,
}

impl Scope {
    fn new(context: &Context) -> Result<Self> {
        let mut units = BTreeMap::new();
        if let Some(project) = &context.project {
            for (name, unit) in &project.releases {
                let Some(environment) = project.environments.get(&unit.environment) else {
                    continue;
                };
                let mut paths = vec![environment.manifests.clone()];
                let mut artifacts: BTreeSet<&str> = environment
                    .workloads
                    .values()
                    .map(|workload| workload.artifact.as_str())
                    .collect();
                if let Some(migration) = &environment.migrations {
                    paths.push(migration.job.clone());
                    artifacts.insert(&migration.artifact);
                }
                let inputs = artifacts
                    .into_iter()
                    .filter_map(|name| project.artifacts.get(name))
                    .map(|artifact| GlobList::new(&artifact.inputs))
                    .collect::<Result<_>>()?;
                units.insert(name.clone(), (paths, inputs));
            }
        }
        Ok(Self { units })
    }

    fn products(&self, paths: &[String]) -> Products {
        if self.units.is_empty() {
            return Products::from(["repository".into()]);
        }
        self.units
            .iter()
            .filter(|(_, (manifests, inputs))| {
                paths.iter().any(|path| {
                    manifests
                        .iter()
                        .any(|root| !root.is_empty() && Path::new(path).starts_with(root))
                        || inputs.iter().any(|input| input.matches(path))
                })
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn entry(&self, context: &Context, entry: &QueueEntry) -> Products {
        let explicit: Products = entry
            .release_units()
            .into_iter()
            .map(|(unit, _)| unit)
            .collect();
        if !explicit.is_empty() {
            return explicit;
        }
        self.products(
            &context
                .repo
                .changed_between(&format!("{}...{}", entry.base, entry.commit), "--"),
        )
    }
}

fn ready(
    context: &Context,
    scope: &Scope,
    base: &str,
    products: &Products,
    exclude: &str,
) -> Result<Vec<String>> {
    if products.is_empty() {
        return Ok(Vec::new());
    }
    let repo = &context.repo;
    let queued = context
        .store
        .queue_in(&["queued", "checking", "releasing"])?;
    let queued: BTreeSet<&str> = queued.iter().map(|entry| entry.commit.as_str()).collect();
    let worktrees = repo.git(&["worktree", "list", "--porcelain", "-z"])?;
    let cutoff = now() as i64 - READY_AGE;
    let mut seen = BTreeSet::new();
    let mut branches = Vec::new();
    for block in worktrees.split("\0\0") {
        let mut fields = block.split('\0');
        let Some(path) = fields
            .next()
            .and_then(|field| field.strip_prefix("worktree "))
        else {
            continue;
        };
        let Some(head) = fields.next().and_then(|field| field.strip_prefix("HEAD ")) else {
            continue;
        };
        let Some(branch) = fields
            .next()
            .and_then(|field| field.strip_prefix("branch refs/heads/"))
        else {
            continue;
        };
        if path == exclude || queued.contains(head) || seen.contains(head) {
            continue;
        }
        let Ok(line) = repo.git(&["show", "-s", "--format=%ct", head]) else {
            continue;
        };
        if line.parse::<i64>().unwrap_or_default() < cutoff
            || repo
                .git(&["rev-list", "-1", &format!("{base}..{head}")])
                .is_ok_and(|commits| commits.is_empty())
        {
            continue;
        }
        let paths = repo.changed_between(&format!("{base}...{head}"), "--");
        if paths.is_empty() || scope.products(&paths).is_disjoint(products) {
            continue;
        }
        if !repo
            .git(&["-C", path, "status", "--porcelain", "--untracked-files=no"])
            .is_ok_and(|status| status.is_empty())
        {
            continue;
        }
        seen.insert(head);
        branches.push(branch.to_owned());
        if branches.len() == 6 {
            break;
        }
    }
    Ok(branches)
}

fn hint(branches: &[String]) {
    if !branches.is_empty() {
        eprintln!(
            "citrus: ready branches for the same product: {}. Queue them together with `citrus queue add` for one full check/build of the batch.",
            branches.join(", ")
        );
    }
}

pub fn queue_hint(context: &Context, entry: &QueueEntry) -> Result<()> {
    let scope = Scope::new(context)?;
    hint(&ready(
        context,
        &scope,
        &entry.base,
        &scope.entry(context, entry),
        &entry.worktree,
    )?);
    Ok(())
}

pub fn run_hint(
    context: &Context,
    request: &crate::exec::Request,
    pending: &[&RunTarget],
) -> Result<()> {
    if context.repo.branch() == "HEAD" || pending.is_empty() {
        return Ok(());
    }
    let mut full = false;
    for target in pending {
        let duration = context.store.typical_seconds(&target.target)?;
        if duration.is_some_and(|seconds| seconds >= 300)
            || (request.targets.is_empty()
                && duration.is_none_or(|seconds| seconds > QUICK_SECONDS))
        {
            full = true;
            break;
        }
    }
    if !full {
        return Ok(());
    }
    let repo = &context.repo;
    let base = request.base.as_deref().unwrap_or(&repo.config.plan.base);
    let paths = match &request.paths {
        Some(paths) => paths.clone(),
        None => {
            let fork = repo.git(&["merge-base", base, "HEAD"])?;
            crate::plan::changed_paths(repo, &fork)?
        }
    };
    let scope = Scope::new(context)?;
    hint(&ready(
        context,
        &scope,
        base,
        &scope.products(&paths),
        &context.worktree(),
    )?);
    Ok(())
}

pub fn prepare_hint(context: &Context, environment: &str) -> Result<()> {
    if context.repo.branch() == "HEAD" {
        return Ok(());
    }
    let scope = Scope::new(context)?;
    let products = if scope.units.is_empty() {
        scope.products(&[])
    } else {
        context
            .project
            .iter()
            .flat_map(|project| &project.releases)
            .filter(|(_, unit)| unit.environment == environment)
            .map(|(name, _)| name.clone())
            .collect()
    };
    hint(&ready(
        context,
        &scope,
        &context.repo.config.plan.base,
        &products,
        &context.worktree(),
    )?);
    Ok(())
}

#[derive(Default, Deserialize, Serialize)]
struct Singles {
    /// Queue arrivals by branch, retained for one hour.
    branches: BTreeMap<String, i64>,
    alerted: i64,
}

impl Singles {
    fn record(&mut self, branch: &str, added: i64, at: i64) -> bool {
        self.branches.retain(|_, seen| *seen > at - HOUR);
        if added <= at - HOUR {
            return false;
        }
        let seen = self.branches.entry(branch.to_owned()).or_default();
        *seen = (*seen).max(added);
        self.branches.len() >= SINGLE_LIMIT && self.alerted <= at - HOUR
    }
}

/// Who is told: the command of this clone, `git config citrus.notify '["program", "argument"]'`.
/// Nothing on the machine is looked for, so a clone without the setting tells nobody. 23.12:
/// the relay was found in the home directory and the tests' repositories alerted a real lead.
fn notify_command(context: &Context) -> Result<Option<Vec<String>>> {
    let Ok(value) = context
        .repo
        .git(&["config", "--local", "--get", "citrus.notify"])
    else {
        return Ok(None);
    };
    let command: Vec<String> = serde_json::from_str(value.trim())
        .context("git config citrus.notify is a JSON list: the program and its arguments")?;
    Ok((!command.is_empty()).then_some(command))
}

/// Observe the product makeup of a batch before its first check. The queue
/// processor holds its lock, and retries and bisection reuse the first decision.
pub fn observe(context: &Context, base: &str, entries: &[QueueEntry]) -> Result<()> {
    if entries.iter().any(|entry| !entry.batch.is_empty()) {
        return Ok(());
    }
    let Some(notify) = notify_command(context)? else {
        return Ok(());
    };
    let scope = Scope::new(context)?;
    let mut by_product = BTreeMap::<String, Vec<&QueueEntry>>::new();
    for entry in entries {
        for product in scope.entry(context, entry) {
            by_product.entry(product).or_default().push(entry);
        }
    }
    let at = now() as i64;
    let mut alerts = Vec::new();
    let mut records = Vec::new();
    for (product, entries) in by_product {
        let [entry] = entries.as_slice() else {
            continue;
        };
        let key = format!("batch-singles:{base}:{product}");
        let mut history: Singles = match context.store.fact(&key)? {
            Some((value, _)) => serde_json::from_str(&value)?,
            None => Singles::default(),
        };
        if history.record(&entry.branch, entry.added, at) {
            let repo = crate::queue::dir(context);
            let name = repo
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("repository");
            let name = name.trim_end_matches(".citrus-queue");
            let branches = history.branches.keys().take(6).cloned().collect::<Vec<_>>();
            alerts.push(format!(
                "Citrus {name} ({base}), {product}: {} веток за час пошли поодиночке ({}). Готовые ветки одного продукта ставьте вместе: одна полная проверка/сборка на пачку.",
                history.branches.len(),
                branches.join(", ")
            ));
            records.push((key, history));
        } else {
            context
                .store
                .set_fact(&key, &serde_json::to_string(&history)?)?;
        }
    }
    if alerts.is_empty() {
        return Ok(());
    }
    let sent = crate::budget::run_command(
        &notify,
        Some(&format!("{}\n", alerts.join("\n"))),
        Duration::from_secs(10),
    );
    for (key, mut history) in records {
        if sent.is_ok() {
            history.alerted = at;
        }
        context
            .store
            .set_fact(&key, &serde_json::to_string(&history)?)?;
    }
    sent.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_scope_respects_shared_inputs_exclusions_and_manifest_boundaries() -> Result<()> {
        let scope = Scope {
            units: BTreeMap::from([
                (
                    "alpha".into(),
                    (
                        vec!["deploy/alpha".into()],
                        vec![GlobList::new(&["src/**".into(), "!src/beta/**".into()])?],
                    ),
                ),
                (
                    "beta".into(),
                    (
                        vec!["deploy/beta".into()],
                        vec![GlobList::new(&[
                            "src/beta/**".into(),
                            "src/shared/**".into(),
                        ])?],
                    ),
                ),
            ]),
        };
        assert_eq!(
            scope.products(&["src/beta/lib.rs".into()]),
            Products::from(["beta".into()])
        );
        assert_eq!(
            scope.products(&["src/shared/lib.rs".into()]),
            Products::from(["alpha".into(), "beta".into()])
        );
        assert_eq!(
            scope.products(&["deploy/alpha/app.yaml".into()]),
            Products::from(["alpha".into()])
        );
        assert!(
            scope
                .products(&["deploy/alphabet/app.yaml".into()])
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn singles_are_unique_in_a_rolling_hour_and_alerts_have_a_cooldown() {
        let mut singles = Singles::default();
        let at = 2 * HOUR;
        assert!(!singles.record("old", at - HOUR, at));
        assert!(!singles.record("a", at - 5, at));
        assert!(!singles.record("a", at - 3, at));
        assert!(!singles.record("b", at - 2, at));
        assert!(singles.record("c", at, at));
        singles.alerted = at;
        assert!(!singles.record("d", at + 1, at + 1));
        assert!(!singles.record("e", at + HOUR, at + HOUR));
        assert_eq!(singles.branches.len(), 2);
    }
}
