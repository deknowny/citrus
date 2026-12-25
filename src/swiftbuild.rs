//! `citrus swift build`: Swift modules compiled with `swiftc` directly, each
//! step cached by the hash of what it reads.
//!
//! The first stage of a Citrus builder for an iOS app that Bazel builds today
//! (the Telenok fork). It reads a module graph (JSON: modules, their sources,
//! dependencies and flags; an exporter on the project's side writes it) and
//! builds the closure of the requested modules. Split compilation uses two steps:
//!
//! - **module**: `swiftc -emit-module`, the `.swiftmodule` dependents import;
//! - **objects**: `swiftc -c`, the object files the link needs.
//!
//! An opt-in incremental batch runs one driver invocation for both outputs.
//! Its mutable workspace is scoped to the checkout and invalidated by changes
//! to compiler options or imported interfaces. The immutable result still
//! uses the exact source digests.
//!
//! A dependent's module step waits only for its dependencies' module steps,
//! not for their objects, so the long chain of large modules is pipelined.
//! Each step's key is the SHA-256 of the toolchain, the flags, the sources'
//! paths and contents, the extra inputs and, for every dependency, the hash of
//! its emitted `.swiftmodule` (its interface). A change that leaves a module's
//! interface as it was (a function body) rebuilds that module and nothing
//! above it. Results live in a content-addressed store (`--cache`, default
//! `~/.cache/citrus/swift`) shared by every checkout of the machine and are
//! copied into `--out` (APFS clones on macOS). The store retains up to 6 GB
//! after a build, evicting least recently used entries, including driver
//! workspaces and the optional shared SDK module cache. One build per store
//! holds the lease through materialization and eviction; compiler jobs within
//! that build still run in parallel. Worktree outputs are outside the budget.
//!
//! Not yet: C/Objective-C modules,
//! resources, linking, bundling and signing, a shared remote store. The
//! design and the stages to replacing Bazel are in the Telenok fork's
//! documentation (garvis `docs/telenok/citrus-ios-builder.md`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{File, FileTimes, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Condvar, Mutex};
use std::time::{Instant, SystemTime};

use crate::error::{Context as _, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Bumped when the meaning of a key changes: old entries are never reused.
const SPLIT_KEY_VERSION: &str = "citrus-swift/1";
const BATCH_KEY_VERSION: &str = "citrus-swift-batch/1";
pub(crate) const CACHE_LIMIT_BYTES: u64 = 6_000_000_000;

/// The module graph an exporter writes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Graph {
    pub toolchain: Toolchain,
    pub modules: Vec<Module>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Toolchain {
    /// The compiler command: `["/…/swiftc"]` (an absolute path: `xcrun` may be
    /// a lane shim that would wait for the lane this build already holds).
    pub swiftc: Vec<String>,
    /// Flags of every step (`-target`, `-sdk`, `-Onone`/`-Osize`, `-g`…).
    #[serde(default)]
    pub flags: Vec<String>,
    /// Flags of the module step only, such as
    /// `-experimental-skip-non-inlinable-function-bodies-without-types`.
    #[serde(default)]
    pub module_flags: Vec<String>,
    /// What else identifies the toolchain (Xcode build, SDK version). The
    /// compiler's `--version` is always part of the key.
    #[serde(default)]
    pub identity: String,
    /// Keep Swift/Clang's SDK module cache in the Citrus cache budget.
    #[serde(default)]
    pub share_module_cache: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Module {
    /// The module name (`-module-name`); also its directory in `--out`.
    pub name: String,
    /// The build system's name for it (`//submodules/TlkRing:TlkRing`);
    /// dependencies name modules by label or by name.
    #[serde(default)]
    pub label: String,
    /// Swift sources, relative to the graph's root.
    pub srcs: Vec<String>,
    #[serde(default)]
    pub deps: Vec<String>,
    #[serde(default)]
    pub flags: Vec<String>,
    /// Other files the compiler reads (headers, module maps), relative to the root.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Whole-module objects (`-wmo`, one object file): the release build.
    #[serde(default)]
    pub wmo: bool,
    /// Use one incremental driver invocation for the module and its objects.
    #[serde(default)]
    pub incremental: bool,
    /// Publish the generated Objective-C header beside the Swift module.
    #[serde(default)]
    pub emit_objc_header: bool,
}

pub struct Options {
    pub graph: PathBuf,
    pub root: PathBuf,
    pub targets: Vec<String>,
    pub out: PathBuf,
    pub cache: PathBuf,
    pub jobs: usize,
    pub dry_run: bool,
}

/// One step's result.
#[derive(Debug, Clone, Serialize)]
pub struct StepReport {
    pub module: String,
    pub step: &'static str,
    /// `hit` (from the store), `built`, `planned` (dry run) or `failed`.
    pub outcome: &'static str,
    pub key: String,
    pub seconds: f64,
    pub key_seconds: f64,
    pub compiler_seconds: f64,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub modules: usize,
    pub hits: usize,
    pub built: usize,
    pub failed: usize,
    pub seconds: f64,
    pub toolchain_seconds: f64,
    pub steps: Vec<StepReport>,
    pub cache_bytes: Option<u64>,
    pub evicted: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The default store: `$CITRUS_SWIFT_CACHE` or `~/.cache/citrus/swift`.
pub fn default_cache() -> PathBuf {
    if let Some(path) = std::env::var_os("CITRUS_SWIFT_CACHE") {
        return PathBuf::from(path);
    }
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".cache/citrus/swift")
}

pub fn load(path: &Path) -> Result<Graph> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// The requested modules and everything they depend on, dependencies first.
/// Every module when `targets` is empty.
pub fn closure(graph: &Graph, targets: &[String]) -> Result<Vec<usize>> {
    let mut index: HashMap<&str, usize> = HashMap::new();
    for (i, module) in graph.modules.iter().enumerate() {
        if index.insert(module.name.as_str(), i).is_some() {
            bail!("module {} is declared twice", module.name);
        }
        if !module.label.is_empty() && index.insert(module.label.as_str(), i).is_some() {
            bail!("label {} is declared twice", module.label);
        }
    }
    let resolve = |name: &str, from: &str| -> Result<usize> {
        index
            .get(name)
            .copied()
            .ok_or_else(|| anyhow!("{from} depends on {name}, which the graph does not declare"))
    };
    let roots: Vec<usize> = if targets.is_empty() {
        (0..graph.modules.len()).collect()
    } else {
        targets
            .iter()
            .map(|t| resolve(t, "the command line"))
            .collect::<Result<_>>()?
    };
    // Depth-first post-order; `on_path` finds cycles.
    let mut order = Vec::new();
    let mut done = vec![false; graph.modules.len()];
    let mut on_path = vec![false; graph.modules.len()];
    fn visit(
        graph: &Graph,
        i: usize,
        resolve: &dyn Fn(&str, &str) -> Result<usize>,
        done: &mut [bool],
        on_path: &mut [bool],
        path: &mut Vec<usize>,
        order: &mut Vec<usize>,
    ) -> Result<()> {
        if done[i] {
            return Ok(());
        }
        if on_path[i] {
            let start = path.iter().position(|&p| p == i).unwrap_or(0);
            let cycle: Vec<&str> = path[start..]
                .iter()
                .chain(std::iter::once(&i))
                .map(|&p| graph.modules[p].name.as_str())
                .collect();
            bail!("dependency cycle: {}", cycle.join(" -> "));
        }
        on_path[i] = true;
        path.push(i);
        for dep in &graph.modules[i].deps {
            let d = resolve(dep, &graph.modules[i].name)?;
            visit(graph, d, resolve, done, on_path, path, order)?;
        }
        path.pop();
        on_path[i] = false;
        done[i] = true;
        order.push(i);
        Ok(())
    }
    let mut path = Vec::new();
    for root in roots {
        visit(
            graph,
            root,
            &resolve,
            &mut done,
            &mut on_path,
            &mut path,
            &mut order,
        )?;
    }
    Ok(order)
}

fn sha256_hex(bytes: &[u8]) -> String {
    crate::hex::encode(Sha256::digest(bytes))
}

/// Feeds a length-prefixed field, so that no two field lists hash alike.
pub(crate) fn field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Cache the compiler probe for a pinned, directly invoked toolchain. A
/// wrapper or a command from PATH still supplies its version on every run.
fn toolchain_identity(toolchain: &Toolchain, store: Option<&Store>) -> Result<String> {
    let (program, args) = toolchain
        .swiftc
        .split_first()
        .ok_or_else(|| anyhow!("toolchain.swiftc is empty"))?;
    let executable = Path::new(program);
    let Some(store) = store.filter(|_| {
        executable.is_absolute()
            && executable.ends_with("XcodeDefault.xctoolchain/usr/bin/swiftc")
            && args.is_empty()
            && !toolchain.identity.is_empty()
    }) else {
        return probe_toolchain(program, args, &toolchain.identity);
    };
    let executable = executable.canonicalize()?;
    let metadata = executable.metadata()?;
    let key = sha256_hex(&serde_json::to_vec(&(
        "citrus/Swift-toolchain/1",
        executable,
        metadata.len(),
        metadata.modified()?,
        metadata.created().ok(),
        std::env::var("DEVELOPER_DIR").ok(),
        &toolchain.identity,
    ))?);
    if store.has(&key) {
        let identity = std::fs::read_to_string(store.entry(&key).join("version"))?;
        store.touch(&key)?;
        return Ok(identity);
    }
    let identity = probe_toolchain(program, args, &toolchain.identity)?;
    let dir = store.scratch(&key)?;
    std::fs::write(dir.join("version"), &identity)?;
    store.commit(&key, &dir)?;
    Ok(identity)
}

fn probe_toolchain(program: &str, args: &[String], identity: &str) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .arg("--version")
        .output()
        .with_context(|| format!("running {program} --version"))?;
    if !output.status.success() {
        bail!(
            "{program} --version failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout).trim(),
        identity
    ))
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct FileStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    change: (u64, u64, i64, i64),
}

impl FileStamp {
    pub(crate) fn read(path: &Path, follow: bool) -> Result<Self> {
        let metadata = if follow {
            path.metadata()?
        } else {
            path.symlink_metadata()?
        };
        crate::error::ensure!(
            metadata.is_file(),
            "not a regular artifact: {}",
            path.display()
        );
        Self::from_metadata(&metadata)
    }

    pub(crate) fn from_metadata(metadata: &std::fs::Metadata) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;

        Ok(Self {
            size: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            change: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        })
    }

    pub(crate) fn matches(&self, stamp: &Self) -> bool {
        cfg!(unix) && self == stamp
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct SourceStamp {
    digest: String,
    metadata: FileStamp,
}

fn previous_sources(path: &Path) -> Option<BTreeMap<String, SourceStamp>> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn read_sources<'a>(
    root: &Path,
    module: &'a Module,
    previous: Option<&BTreeMap<String, SourceStamp>>,
) -> Result<BTreeMap<&'a str, SourceStamp>> {
    module
        .srcs
        .iter()
        .map(|src| {
            let path = root.join(src);
            let metadata = FileStamp::read(&path, true)?;
            let digest = match previous.and_then(|previous| previous.get(src)) {
                Some(old) if metadata.matches(&old.metadata) => old.digest.clone(),
                _ => sha256_hex(&std::fs::read(&path)?),
            };
            Ok((src.as_str(), SourceStamp { metadata, digest }))
        })
        .collect::<Result<_>>()
        .with_context(|| format!("reading {} sources", module.name))
}

/// Hash the inputs that determine the driver workspace. Split compilation
/// also hashes the source contents here, keeping the existing cache keys.
fn inputs_digest(
    root: &Path,
    module: &Module,
    flags: &[String],
    sources: &BTreeMap<&str, SourceStamp>,
    step: Step,
) -> Result<Sha256> {
    let mut hasher = Sha256::new();
    let version = if step == Step::Batch {
        BATCH_KEY_VERSION
    } else {
        SPLIT_KEY_VERSION
    };
    field(&mut hasher, version.as_bytes());
    field(&mut hasher, module.name.as_bytes());
    field(&mut hasher, if module.wmo { b"wmo" } else { b"files" });
    for flag in flags.iter().chain(&module.flags) {
        field(&mut hasher, flag.as_bytes());
    }
    field(&mut hasher, b"srcs");
    for src in &module.srcs {
        field(&mut hasher, src.as_bytes());
        if step == Step::Module {
            field(&mut hasher, sources[src.as_str()].digest.as_bytes());
        }
    }
    field(&mut hasher, b"inputs");
    let mut inputs: Vec<_> = module.inputs.iter().collect();
    inputs.sort();
    for input in inputs {
        let bytes = std::fs::read(root.join(input))
            .with_context(|| format!("{}: reading {input}", module.name))?;
        field(&mut hasher, input.as_bytes());
        field(&mut hasher, sha256_hex(&bytes).as_bytes());
    }
    Ok(hasher)
}

/// The content-addressed store: `<cache>/v1/<key>/` holds a finished step's files.
pub(crate) struct Store {
    pub(crate) dir: PathBuf,
}

impl Store {
    pub(crate) fn lock(&self) -> Result<File> {
        std::fs::create_dir_all(&self.dir)?;
        let lease = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join(".lock"))?;
        lease.lock().context("taking the Swift cache lock")?;
        Ok(lease)
    }

    pub(crate) fn clear_scratch(&self) -> Result<()> {
        // Every builder holds the lease. Only an interrupted build can leave scratch here.
        match std::fs::remove_dir_all(self.dir.join("tmp")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(crate) fn prune(&self, limit: u64) -> Result<(u64, usize)> {
        let version = self.dir.join("v1");
        let buckets = match std::fs::read_dir(&version) {
            Ok(buckets) => buckets,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok((0, 0)),
            Err(error) => return Err(error.into()),
        };
        let mut entries = Vec::new();
        let mut total = 0;
        for bucket in buckets {
            let bucket = bucket?;
            if !bucket.file_type()?.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(bucket.path())? {
                let entry = entry?;
                let path = entry.path();
                if !entry.file_type()?.is_dir() || !path.join(".done").is_file() {
                    continue;
                }
                let used = std::fs::metadata(path.join(".done"))?.modified()?;
                let done = std::fs::read_to_string(path.join(".done"))?;
                let bytes = match done
                    .lines()
                    .nth(1)
                    .and_then(|size| size.parse::<u64>().ok())
                {
                    Some(size) => size + done.len() as u64,
                    None => tree_bytes(&path)?,
                };
                total += bytes;
                entries.push((used, path, bytes));
            }
        }
        let mut evicted = 0;
        if total > limit {
            entries.sort_unstable();
            for (_, path, bytes) in entries {
                std::fs::remove_dir_all(path)?;
                total -= bytes;
                evicted += 1;
                if total <= limit {
                    break;
                }
            }
        }
        Ok((total, evicted))
    }

    // Mutable entries share the same LRU budget as immutable build outputs.
    // The store lease protects this creation and the subsequent build.
    fn workspace(&self, key: &str) -> Result<PathBuf> {
        let dir = self.entry(key);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(".done"), key)?;
        Ok(dir)
    }

    pub(crate) fn touch(&self, key: &str) -> Result<()> {
        OpenOptions::new()
            .write(true)
            .open(self.entry(key).join(".done"))?
            .set_times(FileTimes::new().set_modified(SystemTime::now()))?;
        Ok(())
    }

    pub(crate) fn entry(&self, key: &str) -> PathBuf {
        self.dir.join("v1").join(&key[..2]).join(key)
    }

    pub(crate) fn has(&self, key: &str) -> bool {
        self.entry(key).join(".done").is_file()
    }

    /// A fresh directory the step writes into before `commit`.
    pub(crate) fn scratch(&self, key: &str) -> Result<PathBuf> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = self
            .dir
            .join("tmp")
            .join(format!("{key}.{}.{n}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Moves a finished scratch directory into the store. Another process
    /// that stored the same key first wins; both results are the same step.
    pub(crate) fn commit(&self, key: &str, scratch: &Path) -> Result<()> {
        // Both Swift and the iOS graph publish through this point. Only touch
        // private scratch, never the mutable incremental workspace.
        #[cfg(target_os = "macos")]
        if let Ok(cas) = crate::cas::Cas::open() {
            let _ = cas.intern_tree(scratch);
        }
        let bytes = tree_bytes(scratch)?;
        std::fs::write(scratch.join(".done"), format!("{key}\n{bytes}"))?;
        let entry = self.entry(key);
        std::fs::create_dir_all(entry.parent().expect("an entry has a parent"))?;
        if std::fs::rename(scratch, &entry).is_err() {
            if self.has(key) {
                std::fs::remove_dir_all(scratch)?;
            } else {
                bail!("could not store {} in {}", key, entry.display());
            }
        }
        Ok(())
    }
}

fn tree_bytes(path: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            total += tree_bytes(&entry.path())?;
        } else {
            total += entry.metadata()?.len();
        }
    }
    Ok(total)
}

/// Copies a directory tree (`std::fs::copy` clones files on APFS).
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if name == ".done" {
            continue;
        }
        let target = to.join(&name);
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            std::fs::copy(entry.path(), &target)
                .with_context(|| format!("copying to {}", target.display()))?;
        }
    }
    Ok(())
}

/// Leave byte-identical interfaces in place so the driver sees a stable input mtime.
fn copy_if_changed(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for item in std::fs::read_dir(to)? {
        let item = item?;
        if !from.join(item.file_name()).is_file() {
            if item.file_type()?.is_dir() {
                std::fs::remove_dir_all(item.path())?;
            } else {
                std::fs::remove_file(item.path())?;
            }
        }
    }
    for item in std::fs::read_dir(from)? {
        let item = item?;
        if item.file_name() == ".done" {
            continue;
        }
        let target = to.join(item.file_name());
        if !target.is_file() || std::fs::read(item.path())? != std::fs::read(&target)? {
            std::fs::copy(item.path(), target)?;
        }
    }
    Ok(())
}

#[derive(Deserialize, Serialize)]
struct Materialized {
    key: String,
    files: BTreeMap<String, FileStamp>,
    interface: Option<String>,
}

fn artifact_stamps(dir: &Path) -> Result<BTreeMap<String, FileStamp>> {
    std::fs::read_dir(dir)?
        .map(|item| {
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| anyhow!("invalid Swift output name"))?;
            Ok((name, FileStamp::read(&item.path(), false)?))
        })
        .collect()
}

fn materialize(from: &Path, to: &Path, key: &str, module: Option<&str>) -> Result<Option<String>> {
    let path = to.with_extension("citrus-cache");
    if let Ok(bytes) = std::fs::read(&path)
        && let Ok(previous) = serde_json::from_slice::<Materialized>(&bytes)
        && previous.key == key
        && let Ok(files) = artifact_stamps(to)
        && cfg!(unix)
        && files == previous.files
    {
        return Ok(previous.interface);
    }

    let interface = if let Some(module) = module {
        copy_if_changed(from, to)?;
        let interface = to.join(format!("{module}.swiftmodule"));
        let bytes = std::fs::read(&interface)
            .with_context(|| format!("reading {}", interface.display()))?;
        Some(sha256_hex(&bytes))
    } else {
        if to.exists() {
            std::fs::remove_dir_all(to)?;
        }
        copy_tree(from, to)?;
        None
    };
    if let Ok(files) = artifact_stamps(to) {
        let receipt = Materialized {
            key: key.to_owned(),
            files,
            interface: interface.clone(),
        };
        std::fs::write(path, serde_json::to_vec(&receipt)?)?;
    }
    Ok(interface)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Module,
    Objects,
    Batch,
}

impl Step {
    fn name(self) -> &'static str {
        match self {
            Step::Module => "module",
            Step::Objects => "objects",
            Step::Batch => "batch",
        }
    }
}

/// Shared state of a build.
struct Build<'a> {
    graph: &'a Graph,
    root: PathBuf,
    out: PathBuf,
    store: Store,
    identity: String,
    dry_run: bool,
    module_cache: Option<PathBuf>,
    /// For each module: the hash of its `.swiftmodule` once its module step is done.
    interfaces: Mutex<HashMap<usize, String>>,
    /// Module keys, computed by the module step and reused by the objects step.
    keys: Mutex<HashMap<usize, String>>,
}

impl Build<'_> {
    fn module_dir(&self, i: usize) -> PathBuf {
        self.out.join(&self.graph.modules[i].name)
    }

    fn dep_indices(&self, i: usize, index: &HashMap<&str, usize>) -> Vec<usize> {
        self.graph.modules[i]
            .deps
            .iter()
            .filter_map(|d| index.get(d.as_str()).copied())
            .collect()
    }

    fn base_command(&self, deps: &[usize]) -> Command {
        let toolchain = &self.graph.toolchain;
        let mut command = Command::new(&toolchain.swiftc[0]);
        command.args(&toolchain.swiftc[1..]);
        command.args(&toolchain.flags);
        if let Some(cache) = &self.module_cache {
            command.arg("-module-cache-path").arg(cache);
        }
        // The checkout's path stays out of the outputs: one store serves every worktree.
        command
            .arg("-file-prefix-map")
            .arg(format!("{}=.", self.root.display()));
        for &d in deps {
            command.arg("-I").arg(self.module_dir(d).join("module"));
        }
        command
    }

    fn run_compiler(&self, mut command: Command, i: usize, step: Step) -> Result<f64> {
        let started = Instant::now();
        let output = command
            .output()
            .with_context(|| format!("{}: starting the compiler", self.graph.modules[i].name))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail: Vec<&str> = stderr.lines().rev().take(30).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            bail!(
                "{} ({} step): swiftc failed ({})\n{}",
                self.graph.modules[i].name,
                step.name(),
                output.status,
                tail.join("\n")
            );
        }
        Ok(started.elapsed().as_secs_f64())
    }

    fn run_step(&self, i: usize, step: Step, index: &HashMap<&str, usize>) -> Result<StepReport> {
        let started = Instant::now();
        let module = &self.graph.modules[i];
        let deps = self.dep_indices(i, index);
        let toolchain = &self.graph.toolchain;
        let mut batch = None;
        let key = if step == Step::Objects {
            let keys = self.keys.lock().unwrap_or_else(|p| p.into_inner());
            sha256_hex(format!("objects\n{}", keys[&i]).as_bytes())
        } else {
            let sources = if step == Step::Module {
                read_sources(&self.root, module, None)?
            } else {
                BTreeMap::new()
            };
            let mut context = inputs_digest(&self.root, module, &toolchain.flags, &sources, step)?;
            if toolchain.share_module_cache {
                field(&mut context, b"shared-module-cache");
            }
            field(&mut context, self.identity.as_bytes());
            if module.emit_objc_header {
                field(&mut context, b"emit-objc-header");
            }
            field(&mut context, b"module-flags");
            for flag in &toolchain.module_flags {
                field(&mut context, flag.as_bytes());
            }
            field(&mut context, b"deps");
            let interfaces = self.interfaces.lock().unwrap_or_else(|p| p.into_inner());
            let named: BTreeMap<_, _> = deps
                .iter()
                .map(|&d| (self.graph.modules[d].name.as_str(), &interfaces[&d]))
                .collect();
            for (name, interface) in named {
                field(&mut context, name.as_bytes());
                field(&mut context, interface.as_bytes());
            }
            drop(interfaces);
            if step == Step::Batch {
                let mut workspace = context.clone();
                field(&mut workspace, b"workspace");
                field(&mut workspace, self.root.as_os_str().as_encoded_bytes());
                field(&mut workspace, self.out.as_os_str().as_encoded_bytes());
                let workspace = crate::hex::encode(workspace.finalize());
                let previous = previous_sources(&self.store.entry(&workspace).join("sources.json"));
                let sources = read_sources(&self.root, module, previous.as_ref())?;
                for src in &module.srcs {
                    field(&mut context, sources[src.as_str()].digest.as_bytes());
                }
                batch = Some((workspace, sources, previous));
                crate::hex::encode(context.finalize())
            } else {
                let key = crate::hex::encode(context.finalize());
                self.keys
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(i, key.clone());
                key
            }
        };
        let key_seconds = started.elapsed().as_secs_f64();
        let report = |outcome: &'static str, compiler_seconds| StepReport {
            module: module.name.clone(),
            step: step.name(),
            outcome,
            key: key[..16].to_owned(),
            seconds: started.elapsed().as_secs_f64(),
            key_seconds,
            compiler_seconds,
        };
        let hit = self.store.has(&key);
        if self.dry_run {
            if step != Step::Objects {
                // Without a build the interface is unknown: the module's own key stands in.
                self.interfaces
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(i, key.clone());
            }
            return Ok(report(if hit { "hit" } else { "planned" }, 0.0));
        }
        let compiler_seconds = if hit {
            0.0
        } else {
            let scratch = self.store.scratch(&key)?;
            let seconds = if let Some((workspace_key, sources, previous)) = batch {
                self.run_batch(i, &deps, &workspace_key, sources, previous, &scratch)?
            } else {
                self.run_split(i, step, &deps, &scratch)?
            };
            if step == Step::Module
                && !scratch
                    .join(format!("{}.swiftmodule", module.name))
                    .is_file()
            {
                bail!("{}: swiftc did not emit a .swiftmodule", module.name);
            }
            self.store.commit(&key, &scratch)?;
            seconds
        };
        let entry = self.store.entry(&key);
        let module_dir = self.module_dir(i);
        let interface = match step {
            Step::Batch => {
                let interface = materialize(
                    &entry.join("module"),
                    &module_dir.join("module"),
                    &key,
                    Some(&module.name),
                )?;
                materialize(
                    &entry.join("objects"),
                    &module_dir.join("objects"),
                    &key,
                    None,
                )?;
                interface
            }
            Step::Module => {
                materialize(&entry, &module_dir.join("module"), &key, Some(&module.name))?
            }
            Step::Objects => materialize(&entry, &module_dir.join("objects"), &key, None)?,
        };
        if hit {
            self.store.touch(&key)?;
        }
        if let Some(interface) = interface {
            self.interfaces
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(i, interface);
        }
        Ok(report(if hit { "hit" } else { "built" }, compiler_seconds))
    }

    fn run_split(&self, i: usize, step: Step, deps: &[usize], scratch: &Path) -> Result<f64> {
        let module = &self.graph.modules[i];
        let toolchain = &self.graph.toolchain;
        let mut command = self.base_command(deps);
        command.arg("-module-name").arg(&module.name);
        command.args(&module.flags);
        match step {
            Step::Module => {
                command.args(&toolchain.module_flags);
                command
                    .arg("-emit-module")
                    .arg("-emit-module-path")
                    .arg(scratch.join(format!("{}.swiftmodule", module.name)));
                objc_header(&mut command, module, scratch);
            }
            Step::Objects => {
                // The objects step reads the module's own interface only through its sources.
                command.arg("-c");
                if module.wmo {
                    command
                        .arg("-wmo")
                        .arg("-o")
                        .arg(scratch.join(format!("{}.o", module.name)));
                } else {
                    let map = output_file_map(&self.root, module, scratch)?;
                    let map_path = scratch.join("output-file-map.json");
                    std::fs::write(&map_path, map)?;
                    command.arg("-output-file-map").arg(&map_path);
                }
            }
            Step::Batch => unreachable!("batch is a separate compiler invocation"),
        }
        command.args(module.srcs.iter().map(|src| self.root.join(src)));
        command.current_dir(scratch);
        let seconds = self.run_compiler(command, i, step)?;
        if step == Step::Module {
            check_objc_header(module, scratch)?;
        }
        let _ = std::fs::remove_file(scratch.join("output-file-map.json"));
        Ok(seconds)
    }

    fn run_batch(
        &self,
        i: usize,
        deps: &[usize],
        workspace_key: &str,
        sources: BTreeMap<&str, SourceStamp>,
        previous: Option<BTreeMap<String, SourceStamp>>,
        scratch: &Path,
    ) -> Result<f64> {
        let module = &self.graph.modules[i];
        let workspace = self.store.workspace(workspace_key)?;
        let stamp_path = workspace.join("sources.json");
        let state = workspace.join("driver");
        // Swift's incremental record uses mtimes. A changed input with a
        // preserved or backdated mtime must invalidate the driver's state.
        let reusable = previous.is_some_and(|previous| {
            sources.iter().all(|(src, stamp)| {
                previous.get(*src).is_some_and(|old| {
                    old.digest == stamp.digest || old.metadata.modified < stamp.metadata.modified
                })
            })
        });
        if stamp_path.exists() {
            std::fs::remove_file(&stamp_path)?;
        }
        if !reusable && state.exists() {
            std::fs::remove_dir_all(&state)?;
        }
        let fragments = state.join("fragments");
        let modules = state.join("module");
        std::fs::create_dir_all(&fragments)?;
        std::fs::create_dir_all(&modules)?;
        let mut map = BTreeMap::new();
        map.insert(
            PathBuf::new(),
            serde_json::json!({
                "swift-dependencies": state.join("module.swiftdeps"),
            }),
        );
        let objects = scratch.join("objects");
        std::fs::create_dir_all(&objects)?;
        for src in &module.srcs {
            let stem = sha256_hex(src.as_bytes());
            map.insert(
                self.root.join(src),
                serde_json::json!({
                    "object": fragments.join(format!("{stem}.o")),
                    "swift-dependencies": fragments.join(format!("{stem}.swiftdeps")),
                }),
            );
        }
        let map_path = state.join("output-file-map.json");
        std::fs::write(&map_path, serde_json::to_vec(&map)?)?;
        let mut command = self.base_command(deps);
        command
            .args(&module.flags)
            .args([
                "-module-name",
                &module.name,
                "-c",
                "-emit-module",
                "-incremental",
                "-enable-batch-mode",
                "-output-file-map",
            ])
            .arg(map_path)
            .arg("-emit-module-path")
            .arg(modules.join(format!("{}.swiftmodule", module.name)))
            .args(module.srcs.iter().map(|src| self.root.join(src)))
            .current_dir(&state);
        objc_header(&mut command, module, &modules);
        let seconds = self.run_compiler(command, i, Step::Batch)?;
        check_objc_header(module, &modules)?;
        for src in &module.srcs {
            let stem = sha256_hex(src.as_bytes());
            let name = format!("{stem}.o");
            std::fs::copy(fragments.join(&name), objects.join(&name))
                .with_context(|| format!("missing Swift object for {src}"))?;
        }
        if !modules
            .join(format!("{}.swiftmodule", module.name))
            .is_file()
        {
            bail!("{}: swiftc did not emit a .swiftmodule", module.name);
        }
        copy_tree(&modules, &scratch.join("module"))?;
        std::fs::write(stamp_path, serde_json::to_vec(&sources)?)?;
        Ok(seconds)
    }
}

fn objc_header(command: &mut Command, module: &Module, directory: &Path) {
    if module.emit_objc_header {
        command
            .args(["-emit-objc-header", "-emit-objc-header-path"])
            .arg(directory.join(format!("{}-Swift.h", module.name)));
    }
}

fn check_objc_header(module: &Module, directory: &Path) -> Result<()> {
    if module.emit_objc_header && !directory.join(format!("{}-Swift.h", module.name)).is_file() {
        bail!("{}: swiftc did not emit an Objective-C header", module.name);
    }
    Ok(())
}

/// `-output-file-map` for a non-WMO objects step: one object per source,
/// named by the source's path so that equal file names do not collide.
fn output_file_map(root: &Path, module: &Module, dir: &Path) -> Result<String> {
    let mut map = serde_json::Map::new();
    for src in &module.srcs {
        let flat: String = src
            .chars()
            .map(|c| if c == '/' { '_' } else { c })
            .collect();
        let object = dir.join(format!("{flat}.o"));
        // Keys are the source arguments exactly as the command passes them.
        map.insert(
            root.join(src).display().to_string(),
            serde_json::json!({"object": object.display().to_string()}),
        );
    }
    Ok(serde_json::to_string(&serde_json::Value::Object(map))?)
}

/// Builds the closure of `options.targets`.
pub fn build(options: &Options) -> Result<Report> {
    let started = Instant::now();
    let graph = load(&options.graph)?;
    build_graph(&graph, options, started)
}

pub fn build_graph(graph: &Graph, options: &Options, started: Instant) -> Result<Report> {
    let order = closure(graph, &options.targets)?;
    // Sources are relative to the root in the graph and in the keys; the
    // compiler gets them as `root/path`.
    let root = std::fs::canonicalize(&options.root)
        .with_context(|| format!("root {}", options.root.display()))?;
    std::fs::create_dir_all(&options.out)?;
    let store = Store {
        dir: std::path::absolute(&options.cache)?,
    };
    let _lease = if options.dry_run {
        None
    } else {
        Some(store.lock()?)
    };
    let mut evicted = 0;
    if !options.dry_run {
        store.clear_scratch()?;
    }
    let toolchain_started = Instant::now();
    let identity = toolchain_identity(&graph.toolchain, (!options.dry_run).then_some(&store))?;
    let toolchain_seconds = toolchain_started.elapsed().as_secs_f64();
    let out = std::fs::canonicalize(&options.out)?;
    let module_cache = if graph.toolchain.share_module_cache && !options.dry_run {
        let mut key = Sha256::new();
        field(&mut key, b"citrus/SDK-module-cache/1");
        field(&mut key, identity.as_bytes());
        Some(store.workspace(&crate::hex::encode(key.finalize()))?)
    } else {
        None
    };
    for &i in &order {
        let module = &graph.modules[i];
        if module.incremental && (module.wmo || !graph.toolchain.module_flags.is_empty()) {
            bail!(
                "{}: incremental compilation requires file objects and common compiler flags",
                module.name
            );
        }
    }
    let build = Build {
        graph,
        root: root.clone(),
        out,
        store,
        identity,
        dry_run: options.dry_run,
        module_cache,
        interfaces: Mutex::new(HashMap::new()),
        keys: Mutex::new(HashMap::new()),
    };
    let mut index: HashMap<&str, usize> = HashMap::new();
    for (i, module) in graph.modules.iter().enumerate() {
        index.insert(module.name.as_str(), i);
        if !module.label.is_empty() {
            index.insert(module.label.as_str(), i);
        }
    }
    let wanted: BTreeSet<usize> = order.iter().copied().collect();

    // Steps and what each waits for: a module step waits for its dependencies'
    // module steps, an objects step for its own module step.
    let mut waits: HashMap<(usize, u8), usize> = HashMap::new();
    let mut unblocks: HashMap<(usize, u8), Vec<(usize, u8)>> = HashMap::new();
    for &i in &order {
        let deps: BTreeSet<usize> = build
            .dep_indices(i, &index)
            .into_iter()
            .filter(|d| wanted.contains(d))
            .collect();
        waits.insert((i, 0), deps.len());
        for d in deps {
            unblocks.entry((d, 0)).or_default().push((i, 0));
        }
        if !graph.modules[i].incremental {
            waits.insert((i, 1), 1);
            unblocks.entry((i, 0)).or_default().push((i, 1));
        }
    }
    struct Queue {
        ready: Vec<(usize, u8)>,
        waits: HashMap<(usize, u8), usize>,
        running: usize,
        remaining: usize,
        reports: Vec<StepReport>,
        error: Option<String>,
    }
    let ready: Vec<(usize, u8)> = order
        .iter()
        .rev()
        .filter(|&&i| waits[&(i, 0)] == 0)
        .map(|&i| (i, 0))
        .collect();
    let queue = Mutex::new(Queue {
        ready,
        remaining: waits.len(),
        waits,
        running: 0,
        reports: Vec::new(),
        error: None,
    });
    let signal = Condvar::new();
    let jobs = options.jobs.max(1);
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                loop {
                    let next = {
                        let mut q = queue.lock().unwrap_or_else(|p| p.into_inner());
                        loop {
                            if q.error.is_some() || q.remaining == 0 {
                                break None;
                            }
                            // Module steps first: they unblock dependents.
                            if let Some(pos) = q.ready.iter().rposition(|s| s.1 == 0) {
                                let step = q.ready.remove(pos);
                                q.running += 1;
                                break Some(step);
                            }
                            if let Some(step) = q.ready.pop() {
                                q.running += 1;
                                break Some(step);
                            }
                            if q.running == 0 {
                                // Nothing ready, nothing running, steps left: cannot happen
                                // for an acyclic closure, but never wait forever.
                                q.error = Some("the build stalled".to_owned());
                                break None;
                            }
                            q = signal.wait(q).unwrap_or_else(|p| p.into_inner());
                        }
                    };
                    let Some((i, s)) = next else {
                        signal.notify_all();
                        return;
                    };
                    let step = if s == 1 {
                        Step::Objects
                    } else if graph.modules[i].incremental {
                        Step::Batch
                    } else {
                        Step::Module
                    };
                    let result = build.run_step(i, step, &index);
                    let mut q = queue.lock().unwrap_or_else(|p| p.into_inner());
                    q.running -= 1;
                    q.remaining -= 1;
                    match result {
                        Ok(report) => {
                            eprintln!(
                                "swift: {:<9} {:<8} {:>7.1}s {}",
                                report.outcome, report.step, report.seconds, report.module
                            );
                            q.reports.push(report);
                            for next in unblocks.get(&(i, s)).cloned().unwrap_or_default() {
                                let left = q.waits.get_mut(&next).expect("every step waits");
                                *left -= 1;
                                if *left == 0 {
                                    q.ready.push(next);
                                }
                            }
                        }
                        Err(error) => {
                            q.reports.push(StepReport {
                                module: graph.modules[i].name.clone(),
                                step: step.name(),
                                outcome: "failed",
                                key: String::new(),
                                seconds: 0.0,
                                key_seconds: 0.0,
                                compiler_seconds: 0.0,
                            });
                            if q.error.is_none() {
                                q.error = Some(format!("{error:#}"));
                            }
                        }
                    }
                    signal.notify_all();
                }
            });
        }
    });
    let q = queue.into_inner().unwrap_or_else(|p| p.into_inner());
    let cache_bytes = if options.dry_run {
        None
    } else {
        build.store.clear_scratch()?;
        let (bytes, removed) = build.store.prune(CACHE_LIMIT_BYTES)?;
        evicted += removed;
        Some(bytes)
    };
    let count = |outcome: &str| q.reports.iter().filter(|r| r.outcome == outcome).count();
    Ok(Report {
        modules: order.len(),
        hits: count("hit"),
        built: count("built"),
        failed: count("failed"),
        seconds: started.elapsed().as_secs_f64(),
        toolchain_seconds,
        steps: q.reports.clone(),
        cache_bytes,
        evicted,
        error: q.error.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for swiftc: checks imports against `-I`, writes the
    /// `public` lines as the interface and one object per source.
    const FAKE_SWIFTC: &str = r#"
import hashlib, json, os, sys
a = sys.argv[1:]
if '--version' in a:
    print('fake-swiftc 1.0')
    sys.exit(0)
def opt(n):
    return a[a.index(n) + 1] if n in a else None
incs = [a[i + 1] for i, x in enumerate(a) if x == '-I']
srcs = [x for x in a if x.endswith('.swift')]
text = {s: open(s).read() for s in srcs}
for s, t in text.items():
    for line in t.splitlines():
        if line.startswith('import '):
            dep = line.split()[1]
            if not any(os.path.exists(os.path.join(i, dep + '.swiftmodule')) for i in incs):
                sys.stderr.write(s + ': no such module ' + dep + '\n')
                sys.exit(1)
        if 'COMPILE_ERROR' in line:
            sys.stderr.write(s + ': error: boom\n')
            sys.exit(1)
if '-emit-module' in a:
    iface = sorted(l for t in text.values() for l in t.splitlines() if l.startswith('public '))
    open(opt('-emit-module-path'), 'w').write('\n'.join(iface))
    step = 'module'
if '-emit-objc-header' in a:
    open(opt('-emit-objc-header-path'), 'w').write('void citrus(void);\n')
if '-c' in a:
    step = 'objects'
    if '-wmo' in a:
        open(opt('-o'), 'w').write('wmo')
    else:
        m = json.load(open(opt('-output-file-map')))
        if '-incremental' in a:
            record = m['']['swift-dependencies']
            step = 'batch-warm' if os.path.isfile(record) else 'batch-cold'
            open(record, 'w').close()
        for s in srcs:
            open(m[s]['object'], 'w').write(hashlib.sha256(text[s].encode()).hexdigest())
log = opt('--fake-log')
if log:
    open(log, 'a').write(opt('-module-name') + ' ' + step + '\n')
"#;

    struct Fixture {
        dir: crate::tempfile::TempDir,
        log: PathBuf,
    }

    impl Fixture {
        fn new() -> Fixture {
            let dir = crate::tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("fake_swiftc.py"), FAKE_SWIFTC).unwrap();
            let log = dir.path().join("calls.log");
            let fixture = Fixture { dir, log };
            fixture.write("src/Base/a.swift", "public func base() {}\nlet body = 1\n");
            fixture.write("src/Base/b.swift", "public struct B {}\n");
            fixture.write("src/Mid/m.swift", "import Base\npublic func mid() {}\n");
            fixture.write(
                "src/App/main.swift",
                "import Mid\nimport Base\nlet app = 1\n",
            );
            fixture.write("src/Other/o.swift", "let other = 1\n");
            fixture
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn graph(&self, extra: serde_json::Value) -> Graph {
            let mut modules = serde_json::json!([
                {"name": "Base", "label": "//Base:Base", "srcs": ["Base/a.swift", "Base/b.swift"]},
                {"name": "Mid", "srcs": ["Mid/m.swift"], "deps": ["//Base:Base"]},
                {"name": "App", "srcs": ["App/main.swift"], "deps": ["Mid", "Base"], "wmo": true},
                {"name": "Other", "srcs": ["Other/o.swift"]},
            ]);
            if let serde_json::Value::Array(more) = extra {
                modules.as_array_mut().unwrap().extend(more);
            }
            let fake = self.dir.path().join("fake_swiftc.py");
            serde_json::from_value(serde_json::json!({
                "toolchain": {
                    "swiftc": ["python3", "-I", fake.display().to_string(), "--fake-log", self.log.display().to_string()],
                    "flags": ["-g"],
                },
                "modules": modules,
            }))
            .unwrap()
        }

        fn options(&self, root: &str, targets: &[&str]) -> Options {
            Options {
                graph: PathBuf::new(),
                root: self.dir.path().join(root),
                targets: targets.iter().map(|t| t.to_string()).collect(),
                out: self.dir.path().join(format!("out-{root}")),
                cache: self.dir.path().join("cache"),
                jobs: 3,
                dry_run: false,
            }
        }

        /// Builds and returns the report and the compiler calls it made.
        fn build(&self, graph: &Graph, options: &Options) -> (Report, Vec<String>) {
            let _ = std::fs::remove_file(&self.log);
            let report = build_graph(graph, options, Instant::now()).unwrap();
            let mut calls: Vec<String> = std::fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect();
            calls.sort();
            (report, calls)
        }
    }

    #[test]
    fn pruning_keeps_recently_used_entries_and_clears_interrupted_writes() {
        let dir = crate::tempfile::tempdir().unwrap();
        let store = Store {
            dir: dir.path().into(),
        };
        let _lease = store.lock().unwrap();
        let old = "aa-old";
        let recent = "aa-recent";
        for key in [recent, old] {
            let scratch = store.scratch(key).unwrap();
            std::fs::write(scratch.join("object"), [0; 128]).unwrap();
            store.commit(key, &scratch).unwrap();
        }
        let marker = OpenOptions::new()
            .write(true)
            .open(store.entry(old).join(".done"))
            .unwrap();
        marker
            .set_times(FileTimes::new().set_modified(SystemTime::UNIX_EPOCH))
            .unwrap();
        store.touch(recent).unwrap();
        let partial = store.scratch("aa-interrupted").unwrap();
        let latest_size = tree_bytes(&store.entry(recent)).unwrap();
        assert_eq!(store.prune(latest_size).unwrap(), (latest_size, 1));
        assert!(store.has(recent));
        assert!(!store.has(old));
        store.clear_scratch().unwrap();
        assert!(!partial.exists());
        assert_eq!(store.prune(0).unwrap(), (0, 1));
    }

    #[cfg(unix)]
    #[test]
    fn pinned_xcode_version_is_reused_and_refreshed_when_the_binary_changes() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new();
        let store = Store {
            dir: fixture.dir.path().join("cache"),
        };
        let _lease = store.lock().unwrap();
        let compiler = fixture
            .dir
            .path()
            .join("XcodeDefault.xctoolchain/usr/bin/swiftc");
        let script = format!(
            "#!/bin/sh\nprintf 'version 1\\n'\nprintf x >> '{}'\n",
            fixture.log.display()
        );
        std::fs::create_dir_all(compiler.parent().unwrap()).unwrap();
        std::fs::write(&compiler, script).unwrap();
        std::fs::set_permissions(&compiler, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut graph = fixture.graph(serde_json::json!([]));
        graph.toolchain.swiftc = vec![compiler.display().to_string()];
        graph.toolchain.identity = "test Xcode build".to_owned();
        assert_eq!(
            toolchain_identity(&graph.toolchain, Some(&store)).unwrap(),
            "version 1\ntest Xcode build"
        );
        assert_eq!(
            toolchain_identity(&graph.toolchain, Some(&store)).unwrap(),
            "version 1\ntest Xcode build"
        );
        assert_eq!(std::fs::read_to_string(&fixture.log).unwrap(), "x");

        std::fs::write(&compiler, "#!/bin/sh\nprintf 'version 2 is newer\\n'\n").unwrap();
        assert_eq!(
            toolchain_identity(&graph.toolchain, Some(&store)).unwrap(),
            "version 2 is newer\ntest Xcode build"
        );
    }

    #[test]
    fn caches_generated_objc_headers_in_both_compilation_modes() {
        for incremental in [false, true] {
            let fixture = Fixture::new();
            let mut graph = fixture.graph(serde_json::json!([]));
            graph.modules[0].incremental = incremental;
            let options = fixture.options("src", &["Base"]);
            assert_eq!(fixture.build(&graph, &options).0.error, None);

            graph.modules[0].emit_objc_header = true;
            let (changed, calls) = fixture.build(&graph, &options);
            assert_eq!(changed.error, None);
            assert!(!calls.is_empty());
            let header = options.out.join("Base/module/Base-Swift.h");
            assert!(header.is_file());
            std::fs::remove_file(&header).unwrap();
            let (reused, calls) = fixture.build(&graph, &options);
            assert_eq!(reused.error, None);
            assert!(calls.is_empty());
            assert!(header.is_file());
        }
    }

    #[test]
    fn exact_hits_repair_modified_materialized_objects() {
        let fixture = Fixture::new();
        let mut graph = fixture.graph(serde_json::json!([]));
        graph.modules[0].incremental = true;
        let options = fixture.options("src", &["Base"]);
        assert_eq!(fixture.build(&graph, &options).0.error, None);

        let objects = options.out.join("Base/objects");
        let object = std::fs::read_dir(objects)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let result = std::fs::read(&object).unwrap();
        let stamp = std::fs::metadata(&object).unwrap().modified().unwrap();
        let file = File::options().write(true).open(&object).unwrap();
        std::fs::write(&object, vec![b'x'; result.len()]).unwrap();
        file.set_times(FileTimes::new().set_modified(stamp))
            .unwrap();

        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert_eq!(report.hits, 1);
        assert!(calls.is_empty());
        assert_eq!(std::fs::read(object).unwrap(), result);
    }

    #[test]
    fn incremental_state_reuses_interfaces_and_checks_preserved_source_times() {
        let fixture = Fixture::new();
        let mut graph = fixture.graph(serde_json::json!([]));
        graph.modules[0].incremental = true;
        graph.modules[1].incremental = true;
        graph.toolchain.share_module_cache = true;
        let options = fixture.options("src", &["Mid"]);
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert_eq!(calls, ["Base batch-cold", "Mid batch-cold"]);
        assert_eq!(fixture.build(&graph, &options).0.hits, 2);

        let source = options.root.join("Base/a.swift");
        let initial_mtime = std::fs::metadata(&source).unwrap().modified().unwrap();
        let interface = options.out.join("Base/module/Base.swiftmodule");
        let interface_mtime = std::fs::metadata(&interface).unwrap().modified().unwrap();
        let set_time = |time| {
            File::options()
                .write(true)
                .open(&source)
                .unwrap()
                .set_times(FileTimes::new().set_modified(time))
                .unwrap();
        };

        fixture.write("src/Base/a.swift", "public func base() {}\nlet body = 2\n");
        let edited_at = initial_mtime + std::time::Duration::from_secs(2);
        set_time(edited_at);
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!((report.built, report.hits), (1, 1));
        assert_eq!(calls, ["Base batch-warm"]);
        assert_eq!(
            std::fs::metadata(interface).unwrap().modified().unwrap(),
            interface_mtime
        );

        fixture.write("src/Base/a.swift", "public func base() {}\nlet body = 3\n");
        set_time(edited_at);
        assert_eq!(fixture.build(&graph, &options).1, ["Base batch-cold"]);

        fixture.write("src/Base/a.swift", "public func changed() {}\n");
        set_time(edited_at + std::time::Duration::from_secs(2));
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert_eq!(calls, ["Base batch-warm", "Mid batch-cold"]);
    }

    #[test]
    fn builds_dependencies_first_and_reuses_everything_the_second_time() {
        let fixture = Fixture::new();
        let graph = fixture.graph(serde_json::json!([]));
        let options = fixture.options("src", &[]);
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert_eq!(report.modules, 4);
        assert_eq!(report.built, 8);
        assert_eq!(calls.len(), 8);
        let out = &options.out;
        assert!(out.join("Base/module/Base.swiftmodule").is_file());
        assert!(out.join("App/objects/App.o").is_file());
        assert!(out.join("Base/objects/Base_a.swift.o").is_file());

        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert_eq!((report.hits, report.built), (8, 0));
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    fn a_body_change_rebuilds_only_its_module() {
        let fixture = Fixture::new();
        let graph = fixture.graph(serde_json::json!([]));
        let options = fixture.options("src", &[]);
        fixture.build(&graph, &options);
        fixture.write("src/Base/a.swift", "public func base() {}\nlet body = 2\n");
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert_eq!(calls, ["Base module", "Base objects"]);
        assert_eq!(report.hits, 6);
    }

    #[test]
    fn an_interface_change_rebuilds_the_dependents() {
        let fixture = Fixture::new();
        let graph = fixture.graph(serde_json::json!([]));
        let options = fixture.options("src", &[]);
        fixture.build(&graph, &options);
        fixture.write(
            "src/Base/a.swift",
            "public func base() {}\npublic func more() {}\n",
        );
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert_eq!(
            calls,
            [
                "App module",
                "App objects",
                "Base module",
                "Base objects",
                "Mid module",
                "Mid objects"
            ]
        );
    }

    #[test]
    fn a_target_builds_its_closure_only() {
        let fixture = Fixture::new();
        let graph = fixture.graph(serde_json::json!([]));
        let options = fixture.options("src", &["Mid"]);
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.modules, 2);
        assert_eq!(
            calls,
            ["Base module", "Base objects", "Mid module", "Mid objects"]
        );
    }

    #[test]
    fn another_checkout_with_the_same_sources_reuses_the_store() {
        let fixture = Fixture::new();
        let graph = fixture.graph(serde_json::json!([]));
        fixture.build(&graph, &fixture.options("src", &[]));
        for path in [
            "Base/a.swift",
            "Base/b.swift",
            "Mid/m.swift",
            "App/main.swift",
            "Other/o.swift",
        ] {
            let text = std::fs::read_to_string(fixture.dir.path().join("src").join(path)).unwrap();
            fixture.write(&format!("copy/{path}"), &text);
        }
        let options = fixture.options("copy", &[]);
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert!(calls.is_empty(), "{calls:?}");
        assert!(options.out.join("App/objects/App.o").is_file());
    }

    #[test]
    fn a_failed_step_stores_nothing_and_stops_the_dependents() {
        let fixture = Fixture::new();
        let graph = fixture.graph(serde_json::json!([]));
        let options = fixture.options("src", &[]);
        fixture.write("src/Mid/m.swift", "import Base\nCOMPILE_ERROR\n");
        let (report, calls) = fixture.build(&graph, &options);
        let error = report.error.unwrap();
        assert!(
            error.contains("Mid (module step): swiftc failed"),
            "{error}"
        );
        assert!(error.contains("error: boom"), "{error}");
        assert!(!calls.iter().any(|c| c.starts_with("App")), "{calls:?}");
        fixture.write("src/Mid/m.swift", "import Base\npublic func mid() {}\n");
        let (report, calls) = fixture.build(&graph, &options);
        assert_eq!(report.error, None);
        assert!(calls.contains(&"Mid module".to_owned()), "{calls:?}");
    }

    #[test]
    fn a_dry_run_compiles_nothing() {
        let fixture = Fixture::new();
        let graph = fixture.graph(serde_json::json!([]));
        let mut options = fixture.options("src", &[]);
        options.dry_run = true;
        let (report, calls) = fixture.build(&graph, &options);
        assert!(calls.is_empty(), "{calls:?}");
        assert_eq!(report.steps.len(), 8);
        assert!(report.steps.iter().all(|s| s.outcome == "planned"));
    }

    #[test]
    fn cycles_and_unknown_dependencies_are_errors() {
        let fixture = Fixture::new();
        let graph: Graph = serde_json::from_value(serde_json::json!({
            "toolchain": {"swiftc": ["swiftc"]},
            "modules": [
                {"name": "A", "srcs": [], "deps": ["B"]},
                {"name": "B", "srcs": [], "deps": ["A"]},
                {"name": "C", "srcs": [], "deps": ["Missing"]},
            ],
        }))
        .unwrap();
        let error = closure(&graph, &["A".to_owned()]).unwrap_err().to_string();
        assert_eq!(error, "dependency cycle: A -> B -> A");
        let error = closure(&graph, &["C".to_owned()]).unwrap_err().to_string();
        assert_eq!(
            error,
            "C depends on Missing, which the graph does not declare"
        );
        drop(fixture);
    }
}
