//! Execute configured iOS compile actions in a staged execroot.
//!
//! The exporter supplies a compiler and arguments for each action. Source
//! files and the inputs that the previous migration stage still produces are
//! staged before execution. Declared outputs are owned by this invocation.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

use crate::error::{Context as _, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::swiftbuild::{FileStamp, Store, field};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    /// An Xcode/SDK identifier supplied by the exporter.
    toolchain: String,
    actions: Vec<Action>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WrittenFile {
    content: String,
    #[serde(default)]
    executable: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Action {
    label: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    write: Option<WrittenFile>,
    #[serde(default)]
    link: Option<PathBuf>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    inputs: Vec<PathBuf>,
    outputs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    execute_bits: BTreeMap<PathBuf, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    output_modes: BTreeMap<PathBuf, u32>,
}

#[derive(Serialize)]
pub struct ActionReport {
    pub label: String,
    pub primary_output: PathBuf,
    pub hit: bool,
    pub seconds: f64,
    pub key_seconds: f64,
    pub kept_outputs: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_transfer_seconds: Option<f64>,
}

#[derive(Serialize)]
pub struct Report {
    pub jobs: usize,
    pub built: usize,
    pub reused: usize,
    pub seconds: f64,
    pub cache_bytes: u64,
    pub evicted: usize,
    pub actions: Vec<ActionReport>,
}

fn relative(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

const STAGE_STATE: &str = ".citrus-ios-state";

fn compile_waves(plan: &Plan) -> Result<Vec<Vec<usize>>> {
    ensure!(
        !plan.toolchain.is_empty(),
        "the plan needs a toolchain identity"
    );
    let mut producers = HashMap::new();
    for (index, action) in plan.actions.iter().enumerate() {
        if action.write.is_some() || action.link.is_some() {
            ensure!(
                !(action.write.is_some() && action.link.is_some())
                    && action.argv.is_empty()
                    && action.env.is_empty()
                    && action.outputs.len() == 1,
                "{}: a filesystem action needs one operation, one output and no process invocation",
                action.label
            );
            if let Some(target) = &action.link {
                ensure!(
                    relative(target) && action.inputs.contains(target),
                    "{}: a symlink target must be a declared, relative input",
                    action.label
                );
            }
        } else {
            ensure!(
                !action.argv.is_empty(),
                "{}: empty tool command",
                action.label
            );
            ensure!(
                Path::new(&action.argv[0]).is_absolute(),
                "{}: tool path must be absolute",
                action.label
            );
        }
        ensure!(!action.outputs.is_empty(), "{}: no outputs", action.label);
        for (modes, mask) in [(&action.execute_bits, 0o111), (&action.output_modes, 0o777)] {
            for (output, &bits) in modes {
                ensure!(
                    relative(output)
                        && action
                            .outputs
                            .iter()
                            .any(|declared| output.starts_with(declared))
                        && bits & !mask == 0,
                    "{}: invalid output permissions for {}",
                    action.label,
                    output.display()
                );
            }
        }
        for output in &action.outputs {
            ensure!(
                relative(output) && !output.starts_with(STAGE_STATE),
                "{}: invalid output {}",
                action.label,
                output.display()
            );
            ensure!(
                producers.insert(output.as_path(), index).is_none(),
                "{}: multiple producers",
                output.display()
            );
        }
    }
    for output in producers.keys() {
        ensure!(
            !output
                .ancestors()
                .skip(1)
                .any(|parent| producers.contains_key(parent)),
            "{}: output has another output as an ancestor",
            output.display()
        );
    }

    let mut waits = vec![0; plan.actions.len()];
    let mut dependents = vec![Vec::new(); plan.actions.len()];
    for (index, action) in plan.actions.iter().enumerate() {
        let mut dependencies = HashSet::new();
        for input in &action.inputs {
            ensure!(
                relative(input) && !input.starts_with(STAGE_STATE),
                "{}: invalid input {}",
                action.label,
                input.display()
            );
            if let Some(&producer) = input.ancestors().find_map(|path| producers.get(path)) {
                dependencies.insert(producer);
            }
        }
        waits[index] = dependencies.len();
        for producer in dependencies {
            dependents[producer].push(index);
        }
    }

    let mut ready: Vec<_> = (0..waits.len()).filter(|&i| waits[i] == 0).collect();
    let mut waves = Vec::new();
    let mut finished = 0;
    while !ready.is_empty() {
        let mut next = Vec::new();
        for &index in &ready {
            for &dependent in &dependents[index] {
                waits[dependent] -= 1;
                if waits[dependent] == 0 {
                    next.push(dependent);
                }
            }
        }
        finished += ready.len();
        waves.push(std::mem::replace(&mut ready, next));
    }
    ensure!(
        finished == plan.actions.len(),
        "a compile action depends on itself or another action in a cycle"
    );
    Ok(waves)
}

type ArtifactDigest = [u8; 32];

#[derive(Deserialize, Serialize)]
struct FileDigest {
    stamp: FileStamp,
    digest: ArtifactDigest,
}

#[derive(Default, Deserialize, Serialize)]
struct StageState {
    files: HashMap<PathBuf, FileDigest>,
    outputs: HashMap<String, Vec<ArtifactDigest>>,
}

struct Receipts {
    previous: StageState,
    current: Mutex<StageState>,
}

impl Receipts {
    fn hash_file(
        &self,
        path: PathBuf,
        stamp: FileStamp,
        mut hasher: Sha256,
    ) -> Result<ArtifactDigest> {
        if let Some(current) = self
            .current
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .files
            .get(&path)
            && stamp.matches(&current.stamp)
        {
            return Ok(current.digest);
        }
        let digest = match self.previous.files.get(&path) {
            Some(previous) if stamp.matches(&previous.stamp) => previous.digest,
            _ => {
                let mut reader = BufReader::new(File::open(&path)?);
                loop {
                    let buffer = reader.fill_buf()?;
                    if buffer.is_empty() {
                        break;
                    }
                    hasher.update(buffer);
                    let len = buffer.len();
                    reader.consume(len);
                }
                hasher.finalize().into()
            }
        };
        self.current
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .files
            .insert(path, FileDigest { stamp, digest });
        Ok(digest)
    }

    fn output_digests(&self, outputs: &[PathBuf]) -> Result<Vec<ArtifactDigest>> {
        outputs
            .iter()
            .map(|path| hash_artifact(path, &mut HashSet::new(), self))
            .collect()
    }

    fn remember_outputs(&self, key: String, outputs: Vec<ArtifactDigest>) {
        self.current
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .outputs
            .insert(key, outputs);
    }
}

fn hash_artifact(
    path: &Path,
    visiting: &mut HashSet<PathBuf>,
    receipts: &Receipts,
) -> Result<ArtifactDigest> {
    let mut hasher = Sha256::new();
    let metadata = path
        .symlink_metadata()
        .with_context(|| format!("reading {}", path.display()))?;
    if metadata.is_symlink() {
        // A bundler can preserve a link, so its target spelling is an input
        // in addition to the file or directory the link resolves to.
        let parent = path
            .parent()
            .context("missing symlink parent")?
            .canonicalize()?;
        let link = parent.join(path.file_name().context("missing symlink name")?);
        ensure!(
            visiting.insert(link.clone()),
            "input symlink cycle: {}",
            link.display()
        );
        let target = link.read_link()?;
        field(&mut hasher, b"symlink");
        field(&mut hasher, target.as_os_str().as_encoded_bytes());
        field(
            &mut hasher,
            &hash_artifact(&parent.join(target), visiting, receipts)?,
        );
        visiting.remove(&link);
        return Ok(hasher.finalize().into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        field(&mut hasher, &metadata.permissions().mode().to_le_bytes());
    }
    if metadata.is_dir() {
        let path = path
            .canonicalize()
            .with_context(|| format!("reading {}", path.display()))?;
        ensure!(
            visiting.insert(path.clone()),
            "directory input contains a symlink cycle: {}",
            path.display()
        );
        field(&mut hasher, b"directory");
        let mut entries: Vec<_> = std::fs::read_dir(&path)?.collect::<Result<_, _>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            field(&mut hasher, entry.file_name().as_encoded_bytes());
            field(
                &mut hasher,
                &hash_artifact(&entry.path(), visiting, receipts)?,
            );
        }
        visiting.remove(&path);
    } else {
        ensure!(
            metadata.is_file(),
            "not a regular input file: {}",
            path.display()
        );
        field(&mut hasher, b"file");
        return receipts.hash_file(
            path.to_owned(),
            FileStamp::from_metadata(&metadata)?,
            hasher,
        );
    }
    Ok(hasher.finalize().into())
}

fn copy_artifact(from: &Path, to: &Path) -> Result<()> {
    let metadata = from.symlink_metadata()?;
    if metadata.is_file() {
        std::fs::copy(from, to)?;
    } else if metadata.is_dir() {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_artifact(&entry.path(), &to.join(entry.file_name()))?;
        }
        std::fs::set_permissions(to, metadata.permissions())?;
    } else if metadata.is_symlink() {
        #[cfg(unix)]
        std::os::unix::fs::symlink(from.read_link()?, to)?;
        #[cfg(not(unix))]
        bail!("cannot materialize a symlink on this host");
    } else {
        bail!("unsupported artifact type: {}", from.display());
    }
    Ok(())
}

fn write_artifact(output: &Path, file: &WrittenFile) -> Result<()> {
    std::fs::write(output, &file.content)?;
    if file.executable {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(output, std::fs::Permissions::from_mode(0o755))?;
        }
        #[cfg(not(unix))]
        bail!("cannot set executable permission on this host");
    }
    Ok(())
}

#[cfg(unix)]
fn link_artifact(output: &Path, relative_output: &Path, target: &Path) -> Result<()> {
    let parent = relative_output
        .parent()
        .expect("relative root has a parent");
    let relative_target: PathBuf = parent.components().map(|_| "..").collect();
    std::os::unix::fs::symlink(relative_target.join(target), output)?;
    Ok(())
}

#[cfg(unix)]
fn set_output_permissions(path: &Path, bits: u32, mask: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_file(),
        "not a regular output: {}",
        path.display()
    );
    let mode = (metadata.permissions().mode() & !mask) | bits;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn link_artifact(_: &Path, _: &Path, _: &Path) -> Result<()> {
    bail!("cannot materialize a symlink on this host");
}

#[cfg(not(unix))]
fn set_output_permissions(_: &Path, _: u32, _: u32) -> Result<()> {
    bail!("cannot set output permissions on this host");
}

struct Build<'a> {
    root: &'a Path,
    plan: &'a Plan,
    cache: &'a Store,
    receipts: &'a Receipts,
    hashes: Mutex<HashMap<PathBuf, [u8; 32]>>,
    stored_outputs: AtomicBool,
}

impl Build<'_> {
    fn remember_outputs(&self, key: String, paths: &[PathBuf], digests: Vec<ArtifactDigest>) {
        // A consumer can use the digest its producer already verified.
        self.hashes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend(paths.iter().cloned().zip(digests.iter().copied()));
        self.receipts.remember_outputs(key, digests);
    }

    fn hash_input(&self, path: &Path) -> Result<[u8; 32]> {
        let previous = self
            .hashes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(path)
            .copied();
        if let Some(hash) = previous {
            return Ok(hash);
        }
        let hash = hash_artifact(path, &mut HashSet::new(), self.receipts)?;
        self.hashes
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(path.into(), hash);
        Ok(hash)
    }

    fn key(&self, action: &Action) -> Result<String> {
        let mut key = Sha256::new();
        field(&mut key, b"citrus/ios-action/2");
        // Compiler and linker outputs can contain absolute execroot paths.
        // The filesystem operations produce only bytes or relative links.
        if !action.argv.is_empty() {
            field(&mut key, self.root.as_os_str().as_encoded_bytes());
        }
        field(&mut key, self.plan.toolchain.as_bytes());
        field(&mut key, &serde_json::to_vec(action)?);
        if let Some(program) = action.argv.first() {
            field(&mut key, &self.hash_input(Path::new(program))?);
            for input in &action.inputs {
                field(&mut key, &self.hash_input(&self.root.join(input))?);
            }
        } else {
            // Typed writes and relative links derive their bytes from their
            // recipe. Their dependencies are only needed for ordering.
            for input in &action.inputs {
                let path = self.root.join(input);
                path.metadata()
                    .with_context(|| format!("reading {}", path.display()))?;
            }
        }
        Ok(crate::hex::encode(key.finalize()))
    }

    fn output_path(&self, output: &Path) -> Result<PathBuf> {
        let path = self.root.join(output);
        let parent = path.parent().expect("a relative output has a parent");
        // Resolve existing ancestors before creating directories. Staged
        // source symlinks may read from outside, but cannot host outputs.
        let mut current = self.root.to_owned();
        for part in output
            .parent()
            .expect("relative paths have a parent")
            .components()
        {
            current.push(part);
            match current.symlink_metadata() {
                Ok(metadata) => ensure!(
                    metadata.is_dir() && !metadata.is_symlink(),
                    "output parent is not an owned directory: {}",
                    current.display()
                ),
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    match std::fs::create_dir(&current) {
                        Ok(()) => {}
                        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                            ensure!(
                                current.symlink_metadata()?.is_dir(),
                                "invalid output parent"
                            );
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        debug_assert!(parent.is_dir());
        Ok(path)
    }

    fn run(&self, index: usize) -> Result<ActionReport> {
        let started = Instant::now();
        let action = &self.plan.actions[index];
        let key = self.key(action)?;
        let key_seconds = started.elapsed().as_secs_f64();
        let outputs = action
            .outputs
            .iter()
            .map(|path| self.output_path(path))
            .collect::<Result<Vec<_>>>()?;
        let cached = self.cache.has(&key);
        if let Some(previous) = self.receipts.previous.outputs.get(&key)
            && let Ok(current) = self.receipts.output_digests(&outputs)
            && previous == &current
        {
            if cached {
                self.cache.touch(&key)?;
            }
            self.remember_outputs(key, &outputs, current);
            return Ok(ActionReport {
                label: action.label.clone(),
                primary_output: action.outputs[0].clone(),
                hit: true,
                seconds: started.elapsed().as_secs_f64(),
                key_seconds,
                kept_outputs: true,
                execution_seconds: None,
                artifact_transfer_seconds: None,
            });
        }
        for path in &outputs {
            match path.symlink_metadata() {
                Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(path)?,
                Ok(_) => std::fs::remove_file(path)?,
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let (execution_seconds, artifact_transfer_seconds) = if cached {
            let transfer = Instant::now();
            let entry = self.cache.entry(&key);
            for (i, path) in outputs.iter().enumerate() {
                copy_artifact(&entry.join(i.to_string()), path)?;
            }
            self.cache.touch(&key)?;
            (None, transfer.elapsed().as_secs_f64())
        } else {
            let execution = Instant::now();
            if let Some(file) = &action.write {
                write_artifact(&outputs[0], file)?;
            } else if let Some(target) = &action.link {
                link_artifact(&outputs[0], &action.outputs[0], target)?;
            } else {
                let output = Command::new(&action.argv[0])
                    .args(&action.argv[1..])
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                    .envs(&action.env)
                    .current_dir(self.root)
                    .output()
                    .with_context(|| format!("starting {}", action.argv[0]))?;
                if !output.status.success() {
                    bail!(
                        "tool exited {}\n{}",
                        output.status,
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
            }
            for (modes, mask) in [(&action.execute_bits, 0o111), (&action.output_modes, 0o777)] {
                for (relative, &bits) in modes {
                    set_output_permissions(&self.output_path(relative)?, bits, mask)?;
                }
            }
            let execution = execution.elapsed().as_secs_f64();
            let transfer = Instant::now();
            let scratch = self.cache.scratch(&key)?;
            for (i, path) in outputs.iter().enumerate() {
                copy_artifact(path, &scratch.join(i.to_string()))
                    .with_context(|| format!("saving tool output {}", path.display()))?;
            }
            self.cache.commit(&key, &scratch)?;
            self.stored_outputs.store(true, Ordering::Relaxed);
            (Some(execution), transfer.elapsed().as_secs_f64())
        };
        if let Ok(digests) = self.receipts.output_digests(&outputs) {
            self.remember_outputs(key, &outputs, digests);
        }
        Ok(ActionReport {
            label: action.label.clone(),
            primary_output: action.outputs[0].clone(),
            hit: cached,
            seconds: started.elapsed().as_secs_f64(),
            key_seconds,
            kept_outputs: false,
            execution_seconds,
            artifact_transfer_seconds: Some(artifact_transfer_seconds),
        })
    }

    fn run_wave(&self, wave: &[usize], jobs: usize) -> Result<Vec<ActionReport>> {
        let cursor = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..jobs.min(wave.len()))
                .map(|_| {
                    scope.spawn(|| {
                        let mut results = Vec::new();
                        while let Some(&index) = wave.get(cursor.fetch_add(1, Ordering::Relaxed)) {
                            let result = self
                                .run(index)
                                .with_context(|| self.plan.actions[index].label.clone());
                            let failed = result.is_err();
                            results.push((index, result));
                            if failed {
                                cursor.store(wave.len(), Ordering::Relaxed);
                                break;
                            }
                        }
                        results
                    })
                })
                .collect();
            let mut reports = Vec::new();
            for worker in workers {
                reports.extend(
                    worker
                        .join()
                        .map_err(|_| anyhow!("compile worker panicked"))?,
                );
            }
            reports.sort_unstable_by_key(|(index, _)| *index);
            reports.into_iter().map(|(_, result)| result).collect()
        })
    }
}

/// Budget one GiB for the host and two GiB per optimized action. Allow a
/// single action to make progress under pressure or without a memory sample.
fn exclusive_jobs(cpus: usize, available_gib: u64, under_pressure: bool) -> usize {
    if under_pressure {
        return 1;
    }
    cpus.min((available_gib.saturating_sub(1) / 2) as usize)
        .max(1)
}

pub fn default_jobs() -> usize {
    if let Some(jobs) = crate::resource_budget::inherited_ios_jobs() {
        return jobs;
    }
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    if !crate::lanes::exclusive_held() {
        return cpus.saturating_sub(2).max(1);
    }
    let sample = crate::admission::sample();
    let (available, pressured) = sample.as_ref().map_or_else(
        || {
            (
                crate::pool::available_memory_gib().unwrap_or_default(),
                false,
            )
        },
        |sample| {
            (
                crate::sched::Memory::of(sample).effective_gib(),
                sample.blocked().is_some(),
            )
        },
    );
    exclusive_jobs(cpus, available, pressured)
}

/// Compile within a staged execroot. The caller creates its marker once
/// after populating the inputs. An ordinary checkout is never a stage.
pub fn compile(
    plan: &Path,
    root: &Path,
    cache: &Path,
    jobs: usize,
    cache_limit: u64,
) -> Result<Report> {
    let started = Instant::now();
    let plan: Plan = serde_json::from_slice(&std::fs::read(plan)?)?;
    let waves = compile_waves(&plan)?;
    let root = root.canonicalize()?;
    ensure!(
        root.join(".citrus-ios-stage")
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_file()),
        "expected a staged iOS execroot at {}",
        root.display()
    );
    let state_dir = root.join(STAGE_STATE);
    std::fs::create_dir_all(&state_dir)?;
    ensure!(
        state_dir.symlink_metadata()?.is_dir(),
        "invalid iOS stage state directory"
    );
    let stage_lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir.join("lock"))?;
    stage_lock.lock().context("locking the iOS stage")?;
    let state_path = state_dir.join("receipts-v2.json");
    let receipts = Receipts {
        previous: std::fs::read(&state_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default(),
        current: Mutex::new(StageState::default()),
    };
    let cache = Store {
        dir: std::path::absolute(cache)?,
    };
    let _lease = cache.lock()?;
    cache.clear_scratch()?;
    let (mut cache_bytes, mut evicted) = cache.prune(cache_limit)?;
    let build = Build {
        root: &root,
        plan: &plan,
        cache: &cache,
        receipts: &receipts,
        hashes: Mutex::new(HashMap::new()),
        stored_outputs: AtomicBool::new(false),
    };
    let result = waves.iter().try_fold(Vec::new(), |mut reports, wave| {
        reports.extend(build.run_wave(wave, jobs.max(1))?);
        Ok::<_, crate::error::Error>(reports)
    });
    cache.clear_scratch()?;
    if build.stored_outputs.load(Ordering::Relaxed) {
        let (bytes, removed) = cache.prune(cache_limit)?;
        cache_bytes = bytes;
        evicted += removed;
    }
    let actions = result?;
    let state = receipts
        .current
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    if let Ok(bytes) = serde_json::to_vec(&state) {
        let temporary = state_path.with_extension("tmp");
        match std::fs::remove_file(&temporary) {
            Ok(()) => (),
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?
            .write_all(&bytes)?;
        std::fs::rename(temporary, state_path)?;
    }
    let reused = actions.iter().filter(|report| report.hit).count();
    Ok(Report {
        jobs: jobs.max(1),
        built: actions.len() - reused,
        reused,
        seconds: started.elapsed().as_secs_f64(),
        cache_bytes,
        evicted,
        actions,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{compile as compile_with_limit, *};

    fn compile(plan: &Path, root: &Path, cache: &Path, jobs: usize) -> Result<Report> {
        compile_with_limit(
            plan,
            root,
            cache,
            jobs,
            crate::swiftbuild::CACHE_LIMIT_BYTES,
        )
    }

    #[test]
    fn exclusive_workers_are_bounded_by_cpu_and_memory() {
        assert_eq!(exclusive_jobs(11, 6, false), 2);
        assert_eq!(exclusive_jobs(11, 11, false), 5);
        assert_eq!(exclusive_jobs(4, 20, false), 4);
        assert_eq!(exclusive_jobs(11, 0, false), 1);
        assert_eq!(exclusive_jobs(11, 11, true), 1);
    }

    #[test]
    fn builds_a_compile_chain_and_reuses_the_declared_outputs() {
        let temp = crate::tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("cache");
        std::fs::write(root.join(".citrus-ios-stage"), "").unwrap();
        let source = root.join("source");
        std::fs::write(&source, "first").unwrap();
        let plan = root.join("plan.json");
        std::fs::write(
            &plan,
            serde_json::to_vec(&json!({
                "toolchain": "test compiler",
                "actions": [
                    {"label": "consume", "argv": ["/bin/cp", "intermediate", "out/final"],
                     "inputs": ["intermediate"], "outputs": ["out/final"]},
                    {"label": "produce", "argv": ["/bin/cp", "source", "intermediate"],
                     "inputs": ["source"], "outputs": ["intermediate"]},
                ],
            }))
            .unwrap(),
        )
        .unwrap();
        let first = compile(&plan, root, &cache, 3).unwrap();
        assert_eq!((first.built, first.reused), (2, 0));
        assert_eq!(
            std::fs::read_to_string(root.join("out/final")).unwrap(),
            "first"
        );

        std::fs::write(root.join("out/final"), "wrong").unwrap();
        let second = compile(&plan, root, &cache, 3).unwrap();
        assert_eq!((second.built, second.reused), (0, 2));
        assert!(
            second
                .actions
                .iter()
                .find(|action| action.label == "produce")
                .unwrap()
                .kept_outputs
        );
        assert!(
            !second
                .actions
                .iter()
                .find(|action| action.label == "consume")
                .unwrap()
                .kept_outputs
        );
        assert_eq!(
            std::fs::read_to_string(root.join("out/final")).unwrap(),
            "first"
        );

        let store = Store { dir: cache.clone() };
        {
            let _lease = store.lock().unwrap();
            assert_eq!(store.prune(0).unwrap(), (0, 2));
        }
        let retained = compile(&plan, root, &cache, 3).unwrap();
        assert_eq!(
            (retained.built, retained.reused, retained.cache_bytes),
            (0, 2, 0)
        );
        assert!(retained.actions.iter().all(|action| action.kept_outputs));

        std::fs::remove_file(root.join("out/final")).unwrap();
        let missing = compile(&plan, root, &cache, 3).unwrap();
        assert_eq!((missing.built, missing.reused), (1, 1));
        assert_eq!(
            std::fs::read_to_string(root.join("out/final")).unwrap(),
            "first"
        );

        let modified = source.metadata().unwrap().modified().unwrap();
        std::fs::write(&source, "other").unwrap();
        File::open(source)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let third = compile(&plan, root, &cache, 3).unwrap();
        assert_eq!((third.built, third.reused), (2, 0));
        assert_eq!(
            std::fs::read_to_string(root.join("out/final")).unwrap(),
            "other"
        );
    }

    #[test]
    fn refreshed_release_stage_rebuilds_only_changed_actions_and_consumers() {
        let temp = crate::tempfile::tempdir().unwrap();
        let cache = temp.path().join("artifacts");
        let root = temp.path().join("build");
        let plan = temp.path().join("plan.json");
        std::fs::write(
            &plan,
            serde_json::to_vec(&json!({
                "toolchain": "test tools",
                "actions": [
                    {"label": "changed module", "argv": ["/bin/cp", "a", "module-a"],
                     "inputs": ["a"], "outputs": ["module-a"]},
                    {"label": "stable module", "argv": ["/bin/cp", "b", "module-b"],
                     "inputs": ["b"], "outputs": ["module-b"]},
                    {"label": "link", "argv": ["/bin/sh", "-ec", "cat module-a module-b > app"],
                     "inputs": ["module-a", "module-b"], "outputs": ["app"]},
                ],
            }))
            .unwrap(),
        )
        .unwrap();

        for (contents, expected_built) in [("before", 3), ("before", 0), ("after", 2)] {
            std::fs::create_dir(&root).unwrap();
            std::fs::write(root.join(".citrus-ios-stage"), "").unwrap();
            std::fs::write(root.join("a"), contents).unwrap();
            std::fs::write(root.join("b"), "stable").unwrap();
            let report = compile_with_limit(&plan, &root, &cache, 3, 10 << 30).unwrap();
            assert_eq!(report.built, expected_built);
            let final_artifact = std::fs::read_to_string(root.join("app")).unwrap();
            assert_eq!(final_artifact, format!("{contents}stable"));
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn generates_executable_scripts_and_reuses_directory_artifacts() {
        let temp = crate::tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("cache");
        std::fs::write(root.join(".citrus-ios-stage"), "").unwrap();
        let plan = root.join("plan.json");
        std::fs::write(&plan, serde_json::to_vec(&json!({
            "toolchain": "test tools",
            "actions": [
                {"label": "generate", "write": {"content": "#!/bin/sh\nmkdir tree\nprintf asset > tree/result\n",
                  "executable": true}, "inputs": [], "outputs": ["generate.sh"]},
                {"label": "tool", "argv": [root.join("generate.sh")],
                  "inputs": ["generate.sh"], "outputs": ["tree"], "output_modes": {"tree/result": 0o555}},
                {"label": "consume", "argv": ["/bin/cp", "tree/result", "copy"],
                  "inputs": ["tree/result"], "outputs": ["copy"], "execute_bits": {"copy": 73}},
            ],
        })).unwrap()).unwrap();
        assert_eq!(compile(&plan, root, &cache, 3).unwrap().built, 3);
        std::fs::remove_dir_all(root.join("tree")).unwrap();
        std::fs::remove_file(root.join("copy")).unwrap();
        assert_eq!(compile(&plan, root, &cache, 3).unwrap().reused, 3);
        use std::os::unix::fs::PermissionsExt as _;
        let permissions = root.join("copy").metadata().unwrap().permissions();
        assert_eq!(permissions.mode() & 0o111, 0o111);
        let packed = root.join("tree/result").metadata().unwrap().permissions();
        assert_eq!(packed.mode() & 0o777, 0o555);
        assert_eq!(
            std::fs::read_to_string(root.join("tree/result")).unwrap(),
            "asset"
        );
    }

    #[cfg(unix)]
    #[test]
    fn relinks_consumers_against_the_current_stage_instead_of_the_bazel_execroot() {
        let temp = crate::tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("cache");
        std::fs::write(root.join(".citrus-ios-stage"), "").unwrap();
        let plan = root.join("plan.json");
        std::fs::write(
            &plan,
            serde_json::to_vec(&json!({
                "toolchain": "test linker",
                "actions": [
                    {"label": "consume", "argv": ["/bin/cp", "solib/lib.dylib", "app"],
                     "inputs": ["solib/lib.dylib"], "outputs": ["app"]},
                    {"label": "symlink", "link": "lib/framework.dylib",
                     "inputs": ["lib/framework.dylib"], "outputs": ["solib/lib.dylib"]},
                    {"label": "link", "write": {"content": "linked by Citrus"},
                     "inputs": [], "outputs": ["lib/framework.dylib"]},
                ],
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(compile(&plan, root, &cache, 3).unwrap().built, 3);
        let next_stage = root.join("next-stage");
        std::fs::create_dir(&next_stage).unwrap();
        std::fs::write(next_stage.join(".citrus-ios-stage"), "").unwrap();
        let next = compile(&plan, &next_stage, &cache, 3).unwrap();
        assert_eq!((next.built, next.reused), (1, 2));
        assert_eq!(compile(&plan, root, &cache, 3).unwrap().reused, 3);
        assert_eq!(
            std::fs::read_to_string(root.join("app")).unwrap(),
            "linked by Citrus"
        );
        assert_eq!(
            root.join("solib/lib.dylib").canonicalize().unwrap(),
            root.join("lib/framework.dylib").canonicalize().unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_changed_bundle_symlink_invalidates_a_cached_consumer() {
        let temp = crate::tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("cache");
        std::fs::write(root.join(".citrus-ios-stage"), "").unwrap();
        std::fs::create_dir(root.join("framework")).unwrap();
        for name in ["first", "second"] {
            std::fs::write(root.join("framework").join(name), "same content").unwrap();
        }
        let link = root.join("framework/library");
        std::os::unix::fs::symlink("first", &link).unwrap();
        let plan = root.join("plan.json");
        std::fs::write(
            &plan,
            serde_json::to_vec(&json!({
                "toolchain": "test bundler",
                "actions": [{"label": "bundle", "argv": ["/bin/sh", "-c", "readlink framework/library > bundle"],
                    "inputs": ["framework"], "outputs": ["bundle"]}],
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(compile(&plan, root, &cache, 1).unwrap().built, 1);
        assert_eq!(compile(&plan, root, &cache, 1).unwrap().reused, 1);
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("second", &link).unwrap();
        assert_eq!(compile(&plan, root, &cache, 1).unwrap().built, 1);
        assert_eq!(
            std::fs::read_to_string(root.join("bundle")).unwrap(),
            "second\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_repointed_input_parent_invalidates_a_file_receipt() {
        let temp = crate::tempfile::tempdir().unwrap();
        let root = temp.path();
        let cache = root.join("cache");
        std::fs::write(root.join(".citrus-ios-stage"), "").unwrap();
        for directory in ["first", "other"] {
            let directory_path = root.join(directory);
            std::fs::create_dir(&directory_path).unwrap();
            std::fs::write(directory_path.join("input"), directory).unwrap();
        }
        let sources = root.join("sources");
        std::os::unix::fs::symlink("first", &sources).unwrap();
        let plan = root.join("plan.json");
        std::fs::write(
            &plan,
            serde_json::to_vec(&json!({
                "toolchain": "test compiler",
                "actions": [{"label": "compile", "argv": ["/bin/cp", "sources/input", "output"],
                    "inputs": ["sources/input"], "outputs": ["output"]}],
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(compile(&plan, root, &cache, 1).unwrap().built, 1);
        assert_eq!(compile(&plan, root, &cache, 1).unwrap().reused, 1);
        std::fs::remove_file(&sources).unwrap();
        std::os::unix::fs::symlink("other", &sources).unwrap();
        assert_eq!(compile(&plan, root, &cache, 1).unwrap().built, 1);
        assert_eq!(
            std::fs::read_to_string(root.join("output")).unwrap(),
            "other"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_staged_source_symlink_cannot_host_an_output() {
        let temp = crate::tempfile::tempdir().unwrap();
        let root = temp.path().join("stage");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join(".citrus-ios-stage"), "").unwrap();
        std::fs::write(root.join("source"), "").unwrap();
        std::os::unix::fs::symlink(temp.path(), root.join("outside")).unwrap();
        let plan = root.join("plan.json");
        std::fs::write(
            &plan,
            serde_json::to_vec(&json!({
                "toolchain": "test compiler",
                "actions": [{"label": "compile", "argv": ["/bin/cp", "source", "outside/output"],
                    "inputs": ["source"], "outputs": ["outside/output"]}],
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(compile(&plan, &root, &temp.path().join("cache"), 1).is_err());
        assert!(!temp.path().join("output").exists());
    }
}
