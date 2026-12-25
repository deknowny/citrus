//! Slot trees: the checks of a pool agent run in a few trees whose paths never change.
//!
//! Cargo bakes absolute paths into what it builds (`env!("CARGO_MANIFEST_DIR")`
//! and friends) and trusts source modification times. A tree at a new path for
//! every run would recompile the workspace every time; one shared build
//! directory beside trees at changing paths would reuse artifacts that point
//! into trees long gone. A slot is a tree with a fixed path and its own build
//! directories: `git checkout` leaves unchanged files alone, so their times
//! stay and Cargo rebuilds exactly what changed, and what Cargo baked into the
//! artifacts is always the tree it is looking at.

use anyhow::{Context, Result, bail};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a batch waits for a free slot before giving up.
const WAIT: Duration = Duration::from_secs(30 * 60);
/// A slot idle this long is deleted with its build directories.
pub const IDLE_DAYS: u64 = 14;

/// A claimed slot; the claim ends when it is dropped.
///
/// The claim is a `flock` on `<root>/<index>.lock`: everything that deletes
/// inside a slot (idle slots, cache trims of this agent or of the machine's
/// own scripts) takes the same lock first and leaves a held slot alone. So the
/// lock must be held for as long as anything uses the slot's directory: the
/// agent keeps it until the batch's executor and containers are gone, and the
/// Docker client of a containerized executor holds it too (`lock_fd`), so a
/// container still running after the agent died keeps its slot.
#[derive(Debug)]
pub struct Slot {
    #[cfg(test)]
    pub index: usize,
    dir: PathBuf,
    lock: File,
}

impl Slot {
    /// The descriptor holding the claim, for a child that should hold it too
    /// (it stays `O_CLOEXEC` here; see `pool::execute`).
    pub fn lock_fd(&self) -> std::os::fd::RawFd {
        self.lock.as_raw_fd()
    }

    /// The tree: the same path every time this slot is used.
    pub fn tree(&self) -> PathBuf {
        self.dir.join("tree")
    }

    /// A cache directory of this slot (Cargo's target directory, for one).
    pub fn cache(&self, name: &str) -> PathBuf {
        self.dir.join("cache").join(name)
    }

    /// The slot's directory (`<root>/<index>`).
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Names who holds the slot (`<pid> <run>` in `<slot>/holder`) for
    /// `citrus lane run` in its tree: the lock alone does not say whether the
    /// caller or a pool batch holds it. It goes when the claim does.
    pub fn name_holder(&self, run: &str) {
        let _ = std::fs::write(
            self.dir.join(HOLDER),
            format!("{} {run}\n", std::process::id()),
        );
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.dir.join(HOLDER));
    }
}

const HOLDER: &str = "holder";

/// What the agent gives a native batch's executor: the commit its slot's tree
/// must stay at, the tree, and a file of the tracked files the batch itself
/// changed (`Guard`).
pub const ENV_COMMIT: &str = "CITRUS_SLOT_COMMIT";
pub const ENV_TREE: &str = "CITRUS_SLOT_TREE";
pub const ENV_OWN: &str = "CITRUS_SLOT_OWN";

/// A batch's watch over its slot's tree: before and after each step of its
/// checks (and once a lane is held, after a wait of hours) the tree must still
/// be the run's commit. Someone who checked out another commit there while the
/// batch waited for a lane made its checks pass on a tree that was not the
/// run's (2026-12-01); now they fail and say so.
#[derive(Debug, Clone)]
pub struct Guard {
    tree: PathBuf,
    commit: String,
    own: Option<PathBuf>,
}

impl Guard {
    pub fn new(tree: &Path, commit: &str, own: Option<&Path>) -> Guard {
        Guard {
            tree: tree.to_path_buf(),
            commit: commit.to_owned(),
            own: own.map(Path::to_path_buf),
        }
    }

    /// The guard of the batch this process runs for, when it runs in its slot's tree.
    pub fn from_env() -> Option<Guard> {
        let commit = std::env::var(ENV_COMMIT).ok().filter(|v| !v.is_empty())?;
        let tree = std::env::var_os(ENV_TREE).filter(|v| !v.is_empty())?;
        let own = std::env::var_os(ENV_OWN).filter(|v| !v.is_empty());
        Some(Guard::new(
            Path::new(&tree),
            &commit,
            own.as_deref().map(Path::new),
        ))
    }

    /// The guard of this process's batch when `dir` is in its slot's tree.
    pub fn of(dir: &Path) -> Option<Guard> {
        let guard = Guard::from_env()?;
        let tree = guard.tree.canonicalize().ok()?;
        dir.canonicalize()
            .ok()
            .is_some_and(|dir| dir.starts_with(&tree))
            .then_some(guard)
    }

    fn git(&self, args: &[&str]) -> std::result::Result<String, String> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.tree)
            .args(args)
            // Reads only: no index refresh under a build that is running.
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("git: {error}"))?;
        if !output.status.success() {
            return Err(format!("git {} failed", args.join(" ")));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Tracked files that differ from HEAD.
    fn dirty(&self) -> std::result::Result<std::collections::BTreeSet<String>, String> {
        Ok(self
            .git(&["diff", "--name-only", "--no-renames", "HEAD", "--"])?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn owned(&self) -> std::collections::BTreeSet<String> {
        self.own
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// The tree is still the run's: HEAD is its commit and, with `tracked`,
    /// no tracked file differs from it that the batch did not change itself
    /// (`record`). The error says what was found.
    pub fn verify(&self, tracked: bool) -> std::result::Result<(), String> {
        let head = self
            .git(&["rev-parse", "HEAD"])
            .map_err(|error| self.swapped(&format!("its HEAD cannot be read ({error})")))?;
        let head = head.trim();
        if head != self.commit {
            return Err(self.swapped(&format!(
                "HEAD is {}, the run checks {}",
                short(head),
                short(&self.commit)
            )));
        }
        if tracked {
            let own = self.owned();
            let foreign: Vec<String> = self
                .dirty()
                .map_err(|error| self.swapped(&format!("its files cannot be read ({error})")))?
                .into_iter()
                .filter(|path| !own.contains(path))
                .collect();
            if !foreign.is_empty() {
                let shown: Vec<&str> = foreign.iter().take(5).map(String::as_str).collect();
                return Err(self.swapped(&format!(
                    "tracked files changed by something other than this run: {}{}",
                    shown.join(", "),
                    if foreign.len() > shown.len() {
                        ", …"
                    } else {
                        ""
                    }
                )));
            }
        }
        Ok(())
    }

    /// The tracked files that differ from HEAD now are the batch's own doing
    /// (its checkout's machine files, what its own steps rewrote).
    pub fn record(&self) {
        let (Some(path), Ok(dirty)) = (&self.own, self.dirty()) else {
            return;
        };
        let mut all = self.owned();
        all.extend(dirty);
        let text: String = all.into_iter().map(|path| path + "\n").collect();
        let _ = std::fs::write(path, text);
    }

    fn swapped(&self, what: &str) -> String {
        let lock = slot_of(&self.tree).map_or_else(
            || "<slot>.lock".to_owned(),
            |(_, lock)| lock.display().to_string(),
        );
        format!(
            "the slot's tree was swapped under this run: {what}. Its checks did not check the run's sources. \
             Work in a slot's tree takes the slot's lock first: /usr/bin/lockf -k {lock} <command> (flock {lock} <command> on Linux)"
        )
    }
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The slot whose tree `dir` is in (`…/slots/<repo>/<index>/tree[/…]`): its
/// directory and its lock file.
pub fn slot_of(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let parts: Vec<_> = dir.components().collect();
    let at = parts.windows(4).rposition(|window| {
        window[0].as_os_str() == "slots"
            && window[2]
                .as_os_str()
                .to_string_lossy()
                .parse::<usize>()
                .is_ok()
            && window[3].as_os_str() == "tree"
    })?;
    let slot: PathBuf = parts[..at + 3].iter().collect();
    let index = parts[at + 2].as_os_str().to_string_lossy().into_owned();
    let lock = slot.parent()?.join(format!("{index}.lock"));
    Some((slot, lock))
}

/// Why work started by hand in `dir` (`citrus lane run` outside a pool batch)
/// may not go on: `dir` is a slot's tree and the caller does not hold the
/// slot's lock — nobody does (take it), or a pool batch does (it checks a run
/// there). `None` outside slot trees and for a caller under the lock.
pub fn unheld(dir: &Path) -> Option<String> {
    let (slot, lock) = slot_of(dir)?;
    match try_lock(&lock) {
        Ok(Some(_free)) => Some(format!(
            "{} is a Citrus pool slot's tree: a pool batch may check out another commit there at any moment. \
             Take the slot's lock for the whole job: /usr/bin/lockf -k {lock} <command> (flock {lock} <command> on Linux)",
            slot.join("tree").display(),
            lock = lock.display()
        )),
        Ok(None) => {
            let holder = std::fs::read_to_string(slot.join(HOLDER)).unwrap_or_default();
            let mut words = holder.split_whitespace();
            let pid: i64 = words.next().and_then(|pid| pid.parse().ok()).unwrap_or(0);
            let run = words.next().unwrap_or("?");
            (pid > 0 && alive(pid)).then(|| {
                format!(
                    "{} is a Citrus pool slot's tree and pool run {run} is checking its sources there; \
                     wait for it under the slot's lock: /usr/bin/lockf -k {lock} <command> (flock {lock} <command> on Linux)",
                    slot.join("tree").display(),
                    lock = lock.display()
                )
            })
        }
        Err(_) => None,
    }
}

/// The slots of this user's pool agent that a batch holds now.
pub fn busy_here() -> Result<Vec<String>> {
    busy_in(&crate::pool::cache_root().join("slots"))
}

fn busy_in(root: &Path) -> Result<Vec<String>> {
    let mut busy = Vec::new();
    let repos = match std::fs::read_dir(root) {
        Ok(repos) => repos,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(busy),
        Err(error) => return Err(error).with_context(|| format!("read {}", root.display())),
    };
    for repo in repos {
        let repo = repo?.path();
        if !repo.is_dir() {
            continue;
        }
        for slot in std::fs::read_dir(&repo)? {
            let holder = match std::fs::read_to_string(slot?.path().join(HOLDER)) {
                Ok(holder) => holder,
                // No holder, or a lock file beside the slots.
                Err(_) => continue,
            };
            let mut words = holder.split_whitespace();
            let pid: i64 = words.next().and_then(|pid| pid.parse().ok()).unwrap_or(0);
            if pid > 0 && alive(pid) {
                busy.push(format!("pool run {}", words.next().unwrap_or("?")));
            }
        }
    }
    Ok(busy)
}

fn alive(pid: i64) -> bool {
    // SAFETY: signal 0 only checks for existence.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// How many checks two comma-separated lists share.
fn overlap(left: &str, right: &str) -> usize {
    let left: std::collections::BTreeSet<&str> = left
        .trim()
        .split(',')
        .filter(|name| !name.is_empty())
        .collect();
    right
        .split(',')
        .filter(|name| !name.is_empty() && left.contains(name))
        .count()
}

fn try_lock(path: &Path) -> Result<Option<File>> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    // SAFETY: flock on a descriptor this process owns.
    let status = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if status == 0 {
        // An external cleanup may have replaced the inode since we opened it.
        // Only a lock on the file the path names now counts.
        return Ok(same_file(&file, path).then_some(file));
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(error).with_context(|| format!("flock {}", path.display()))
    }
}

/// Whether `file` is (still) the file at `path`.
fn same_file(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
        _ => false,
    }
}

/// The lock of the slot whose directory is `slot` (`<root>/<index>`), taken
/// without waiting: `None` while a batch (or anyone else) holds it. Whoever
/// deletes inside a slot holds this first.
pub fn hold(slot: &Path) -> Result<Option<File>> {
    let (Some(root), Some(index)) = (slot.parent(), slot.file_name()) else {
        bail!("{} is not a slot directory", slot.display());
    };
    let index = index.to_string_lossy();
    if index.parse::<usize>().is_err() {
        bail!("{} is not a slot directory", slot.display());
    }
    try_lock(&root.join(format!("{index}.lock")))
}

/// Every slot stayed held (by batches, or by hand under its lock) for the
/// whole wait: the batch goes back to the queue rather than failing.
#[derive(Debug)]
pub struct NoSlot(pub String);

impl std::fmt::Display for NoSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for NoSlot {}

/// A free slot of `root` (`<agent cache>/slots/<repository>`), of `count`: the one
/// whose last batch shared most checks with `work` (a comma-separated list; its
/// build directories are warm for them), else the lowest free.
#[cfg(test)]
pub fn claim(root: &Path, count: usize, work: &str) -> Result<Slot> {
    claim_within(root, count, work, 0, WAIT)
}

/// A slot for a command run by hand. Alone it holds nothing yet and may wait long; inside a
/// lane it holds what the build in the slot may need, so it gives up as soon as a batch.
pub fn claim_by_hand(root: &Path, count: usize, work: &str, in_lane: bool) -> Result<Slot> {
    let slot = claim_within(root, count, work, 0, hand_wait(in_lane));
    if in_lane {
        return slot.context("take the slot first and the lane inside it: citrus cache ios-run -- citrus lane run <lane> -- <command>");
    }
    slot
}

fn hand_wait(in_lane: bool) -> Duration {
    if in_lane { TREE_WAIT } else { 4 * WAIT }
}

/// A slot of `root` for an agent's batch: of the batches of this process that wait for a
/// slot of `root`, the highest priority gets the next one, then the longest wait.
pub fn claim_by_priority(root: &Path, count: usize, work: &str, priority: i32) -> Result<Slot> {
    claim_within(root, count, work, priority, batch_wait())
}

/// How long a batch waits for its tree. On a Mac it holds a lock (Xcode, Docker) or a share
/// of the memory by then, and what builds in the tree may be waiting for just that: a local
/// iOS build takes its tree first and the lock after. So the batch gives up soon and lets
/// go of everything; the check goes back to the queue.
fn batch_wait() -> Duration {
    if cfg!(target_os = "macos") {
        TREE_WAIT
    } else {
        WAIT
    }
}

/// Longer than a trim holds a slot, and the pause of an agent whose batch got no tree.
pub const TREE_WAIT: Duration = Duration::from_secs(60);

/// Who of this process waits for a slot: its root, priority and turn of arrival.
static WAITING: Mutex<Vec<(PathBuf, i32, u64)>> = Mutex::new(Vec::new());

/// A place among [`WAITING`], given up when it is dropped.
struct Place(u64);

impl Place {
    fn take(root: &Path, priority: i32) -> Place {
        static ARRIVALS: AtomicU64 = AtomicU64::new(0);
        let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
        let arrival = ARRIVALS.fetch_add(1, Ordering::Relaxed);
        waiting.push((root.to_owned(), priority, arrival));
        Place(arrival)
    }

    fn first(&self, root: &Path) -> bool {
        let waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
        waiting
            .iter()
            .filter(|(of, _, _)| of == root)
            .min_by_key(|(_, priority, arrival)| (std::cmp::Reverse(*priority), *arrival))
            .is_none_or(|(_, _, arrival)| *arrival == self.0)
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut waiting = WAITING.lock().unwrap_or_else(PoisonError::into_inner);
        waiting.retain(|(_, _, arrival)| *arrival != self.0);
    }
}

fn claim_within(
    root: &Path,
    count: usize,
    work: &str,
    priority: i32,
    wait: Duration,
) -> Result<Slot> {
    std::fs::create_dir_all(root)?;
    let started = Instant::now();
    let place = Place::take(root, priority);
    loop {
        if !place.first(root) && started.elapsed() <= wait {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let mut order: Vec<usize> = (0..count.max(1)).collect();
        order.sort_by_key(|index| {
            let last = std::fs::read_to_string(root.join(index.to_string()).join("last-work"))
                .unwrap_or_default();
            (std::cmp::Reverse(overlap(&last, work)), *index)
        });
        for index in order {
            let dir = root.join(index.to_string());
            if let Some(lock) = try_lock(&root.join(format!("{index}.lock")))? {
                std::fs::create_dir_all(&dir)?;
                let _ = std::fs::write(dir.join("last-work"), work);
                // `remove_idle` reads idleness from the lock file's time: a
                // slot in use every hour is not idle for a day.
                let _ = lock.set_modified(std::time::SystemTime::now());
                return Ok(Slot {
                    #[cfg(test)]
                    index,
                    dir,
                    lock,
                });
            }
        }
        if started.elapsed() > wait {
            return Err(NoSlot(format!(
                "no free slot in {} after {:?}",
                root.display(),
                wait
            ))
            .into());
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Deletes the slots of `root` nobody used for `IDLE_DAYS`; returns their indices.
#[cfg(test)]
fn remove_idle(root: &Path, days: u64) -> Vec<usize> {
    remove_idle_slots(root, days, |_| {})
}

fn remove_idle_slots(root: &Path, days: u64, remove_volumes: impl Fn(usize)) -> Vec<usize> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let limit = Duration::from_secs(days * 24 * 3600);
    let mut removed = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(index) = name
            .strip_suffix(".lock")
            .and_then(|n| n.parse::<usize>().ok())
        else {
            continue;
        };
        let idle = || {
            entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.elapsed().ok())
                .is_some_and(|age| age > limit)
        };
        if !idle() {
            continue;
        }
        // Recheck age under the lock: a batch could have run since the first read.
        let Ok(Some(_lock)) = try_lock(&entry.path()) else {
            continue;
        };
        if !idle() {
            continue;
        }
        // Keep the lock inode stable across cleanup and reuse of the slot.
        if std::fs::remove_dir_all(root.join(index.to_string())).is_ok() {
            remove_volumes(index);
            removed.push(index);
        }
    }
    removed
}

/// The Docker volumes holding a slot's Cargo targets where the agent keeps
/// them in volumes (Docker Desktop: `citrus-slot-<repo>-<index>-<name>`),
/// among the volume names `listing` holds one per line.
pub fn volumes_of(listing: &str, repo: &str, index: usize) -> Vec<String> {
    let prefix = format!("citrus-slot-{repo}-{index}-");
    listing
        .lines()
        .map(str::trim)
        .filter(|name| name.starts_with(&prefix))
        .map(str::to_owned)
        .collect()
}

/// Deletes idle slots and their volumes under the same lock.
pub fn remove_idle_with_volumes(root: &Path, days: u64) -> Vec<usize> {
    remove_idle_slots(root, days, |index| {
        if cfg!(target_os = "linux") {
            return;
        }
        if let Some(repo) = root.file_name().and_then(|name| name.to_str()) {
            for volume in volumes_of(&volume_listing(), repo, index) {
                remove_volume(&volume);
            }
        }
    })
}

fn docker_output(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("docker")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn volume_listing() -> String {
    docker_output(&["volume", "ls", "--format", "{{.Name}}"]).unwrap_or_default()
}

pub fn volume_unused(volume: &str) -> bool {
    docker_output(&["ps", "-aq", "--filter", &format!("volume={volume}")])
        .is_some_and(|containers| containers.trim().is_empty())
}

fn remove_volume(volume: &str) -> bool {
    // Without --force, Docker also refuses a volume referenced by any container.
    docker_output(&["volume", "rm", volume]).is_some()
}

fn cargo_volume_slot(volume: &str) -> Option<(&str, usize)> {
    let (repo, rest) = volume.strip_prefix("citrus-slot-")?.split_once('-')?;
    let (index, target) = rest.split_once('-')?;
    let parsed = index.parse::<usize>().ok()?;
    (repo.len() == 16
        && repo.bytes().all(|c| c.is_ascii_hexdigit())
        && parsed.to_string() == index
        && target.starts_with("cargo-target"))
    .then_some((repo, parsed))
}

/// Reclaim one idle Cargo volume each maintenance pass, giving Docker
/// Desktop time to return the blocks to the host before deleting another.
pub fn evict_volume_under_pressure(root: &Path, host_disk: &Path, min_free: u64) {
    let low = || crate::disk::free_bytes(host_disk).is_some_and(|free| free < min_free);
    if min_free == 0 || !low() {
        return;
    }
    if let Some(volume) = evict_idle_volume(root, &volume_listing(), low, remove_volume) {
        eprintln!(
            "citrus agent: removed idle {volume} (host below {} GiB free)",
            min_free >> 30
        );
    }
}

fn evict_idle_volume<'a>(
    root: &Path,
    listing: &'a str,
    low: impl Fn() -> bool,
    remove: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    let mut candidates: Vec<_> = listing
        .lines()
        .filter_map(|volume| {
            let (repo, index) = cargo_volume_slot(volume)?;
            let repo = root.join(repo);
            if !repo.is_dir() {
                return None;
            }
            let used = repo
                .join(format!("{index}.lock"))
                .metadata()
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((used, volume, repo.join(index.to_string())))
        })
        .collect();
    candidates.sort();
    for (_, volume, slot) in candidates {
        let Ok(Some(_lock)) = hold(&slot) else {
            continue;
        };
        if !low() {
            break;
        }
        if remove(volume) {
            return Some(volume);
        }
    }
    None
}

/// The directories under /citrus-cache an image's environment points Cargo at
/// (`CARGO_TARGET_DIR=/citrus-cache/cargo-target`, a second target, …): each
/// becomes a directory of the slot.
pub fn target_dirs(environment: &str) -> Vec<String> {
    let mut names: Vec<String> = environment
        .lines()
        .filter_map(|line| line.split_once('='))
        .filter_map(|(_, value)| value.strip_prefix("/citrus-cache/"))
        .filter_map(|rest| rest.split('/').next())
        .filter(|name| name.starts_with("cargo-target"))
        .map(str::to_owned)
        .collect();
    names.sort();
    names.dedup();
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One at a time: a process another test spawns holds a copy of every
    /// open lock until it execs, and a slot dropped meanwhile stays locked.
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A child another test just forked holds copies of our descriptors
    /// (and their flocks) until it execs: retry briefly.
    fn soon<T>(mut attempt: impl FnMut() -> Option<T>) -> Option<T> {
        for _ in 0..50 {
            if let Some(value) = attempt() {
                return Some(value);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    }

    /// Wait until slot `index` under `dir` is free again.
    fn settle(dir: &Path, index: usize) {
        drop(soon(|| hold(&dir.join(index.to_string())).unwrap()));
    }

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A slot tree at `<root>/slots/repo/0/tree` with two commits; HEAD at the first.
    fn slot_tree(root: &Path) -> (PathBuf, String, String) {
        let tree = root.join("slots/repo/0/tree");
        std::fs::create_dir_all(&tree).unwrap();
        git(&tree, &["init", "-q"]);
        std::fs::write(tree.join("a.txt"), "one\n").unwrap();
        std::fs::write(tree.join("lock.txt"), "x\n").unwrap();
        git(&tree, &["add", "-A"]);
        git(&tree, &["commit", "-qm", "one"]);
        let first = git(&tree, &["rev-parse", "HEAD"]);
        std::fs::write(tree.join("a.txt"), "two\n").unwrap();
        git(&tree, &["commit", "-qam", "two"]);
        let second = git(&tree, &["rev-parse", "HEAD"]);
        git(&tree, &["checkout", "-q", "--detach", &first]);
        (tree, first, second)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn trims_incremental_then_profiles_by_last_access_or_write() {
        use std::fs::{File, FileTimes, create_dir_all, write};
        use std::os::unix::fs::symlink;
        use std::process::Command;
        use std::time::SystemTime;

        let dir = tempfile::tempdir().unwrap();
        let data = vec![1; 128 * 1024];
        let now = SystemTime::now();
        let past = now - Duration::from_secs(86_400);
        for (file, accessed, modified) in [
            ("debug/deps/unread", past, past),
            ("aarch64-unknown-linux-gnu/ci/deps/reused", now, past),
            ("aarch64-unknown-linux-gnu/ci/incremental/session", now, now),
        ] {
            let path = dir.path().join(file);
            create_dir_all(path.parent().unwrap()).unwrap();
            write(&path, &data).unwrap();
            File::open(path)
                .unwrap()
                .set_times(
                    FileTimes::new()
                        .set_accessed(accessed)
                        .set_modified(modified),
                )
                .unwrap();
        }
        let external = tempfile::tempdir().unwrap();
        create_dir_all(external.path().join("deps")).unwrap();
        symlink(external.path(), dir.path().join("linked")).unwrap();
        let trim = |limit| {
            let output = Command::new("sh")
                .current_dir(dir.path())
                .args(["-c", include_str!("trim-cargo-target.sh"), "citrus", limit])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        trim("1024");
        assert!(dir.path().join("debug/deps/unread").is_file());
        trim("200");
        assert!(!dir.path().join("debug").exists());
        assert!(
            !dir.path()
                .join("aarch64-unknown-linux-gnu/ci/incremental")
                .exists()
        );
        assert!(
            dir.path()
                .join("aarch64-unknown-linux-gnu/ci/deps/reused")
                .is_file()
        );
        assert!(external.path().join("deps").is_dir());
    }

    #[test]
    fn pressure_evicts_only_one_idle_cargo_volume() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("d5f3947fda80a99a");
        let busy = claim(&repo, 1, "build").unwrap();
        let idle = claim(&repo, 2, "build").unwrap();
        idle.lock.unlock().unwrap();
        drop(idle);
        let listing = "citrus-slot-d5f3947fda80a99a-0-cargo-target\n\
                       citrus-slot-d5f3947fda80a99a-1-cargo-target-extra\n\
                       citrus-slot-d5f3947fda80a99a-1-pgdata\n\
                       citrus-slot-ef58927bfe9211b6-0-cargo-target";
        let evicted = evict_idle_volume(
            dir.path(),
            listing,
            || true,
            |volume| {
                assert_eq!(volume, "citrus-slot-d5f3947fda80a99a-1-cargo-target-extra");
                assert!(hold(&repo.join("1")).unwrap().is_none());
                true
            },
        );
        assert_eq!(
            evicted,
            Some("citrus-slot-d5f3947fda80a99a-1-cargo-target-extra")
        );
        assert_eq!(
            evict_idle_volume(dir.path(), listing, || false, |_| panic!()),
            None
        );
        drop(busy);
    }

    #[test]
    fn a_swapped_slot_tree_fails_the_guard() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let (tree, first, second) = slot_tree(dir.path());
        let own = dir.path().join("slots/repo/0/own");
        let guard = Guard::new(&tree, &first, Some(&own));
        guard.record();
        assert_eq!(guard.verify(true), Ok(()));
        // The run's own step rewrites a tracked file (Bazel's lock file): still its tree.
        std::fs::write(tree.join("lock.txt"), "y\n").unwrap();
        guard.record();
        assert_eq!(guard.verify(true), Ok(()));
        // Someone edits another tracked file while the batch waits.
        std::fs::write(tree.join("a.txt"), "edited\n").unwrap();
        let why = guard.verify(true).unwrap_err();
        assert!(why.contains("swapped") && why.contains("a.txt"), "{why}");
        assert_eq!(guard.verify(false), Ok(()), "HEAD alone is still the run's");
        git(&tree, &["checkout", "-q", "--", "a.txt"]);
        // Someone checks out another commit in the tree.
        git(&tree, &["checkout", "-q", "--force", "--detach", &second]);
        let why = guard.verify(false).unwrap_err();
        assert!(why.contains("the slot's tree was swapped"), "{why}");
        assert!(
            why.contains(&second[..12]) && why.contains(&first[..12]),
            "{why}"
        );
        assert!(
            why.contains(&dir.path().join("slots/repo/0.lock").display().to_string()),
            "names the lock to take: {why}"
        );
    }

    #[test]
    fn the_guard_covers_only_its_slots_tree() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let (tree, first, _) = slot_tree(dir.path());
        let guard = Guard::new(&tree, &first, None);
        assert!(guard.verify(false).is_ok());
        assert_eq!(
            slot_of(&tree.join("sub/dir")),
            Some((
                dir.path().join("slots/repo/0"),
                dir.path().join("slots/repo/0.lock")
            ))
        );
        assert_eq!(slot_of(&dir.path().join("slots/repo/0")), None);
        assert_eq!(slot_of(&dir.path().join("work/tree")), None);
    }

    #[test]
    fn work_by_hand_in_a_slot_tree_needs_its_lock() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("slots/repo");
        let tree = root.join("0/tree");
        std::fs::create_dir_all(&tree).unwrap();
        assert!(unheld(&dir.path().join("elsewhere")).is_none());
        // Nobody holds it: take the lock.
        let why = unheld(&tree).expect("refused");
        assert!(why.contains("lockf -k") && why.contains("0.lock"), "{why}");
        // A pool batch holds it and names itself: refused, the run named.
        let slot = claim(&root, 1, "a").unwrap();
        slot.name_holder("r-1");
        let why = unheld(&tree).expect("refused");
        assert!(why.contains("r-1"), "{why}");
        drop(slot);
        assert!(
            !root.join("0/holder").exists(),
            "the holder goes with the claim"
        );
        // The caller holds it (`lockf -k 0.lock …`): allowed, and a batch waits.
        // A subprocess forked by another test can briefly hold the dropped descriptor.
        let deadline = Instant::now() + Duration::from_secs(2);
        let by_hand = loop {
            if let Some(lock) = try_lock(&root.join("0.lock")).unwrap() {
                break lock;
            }
            assert!(
                Instant::now() < deadline,
                "slot lock stayed held after drop"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(unheld(&tree).is_none());
        let error = claim_within(&root, 1, "a", 0, Duration::from_millis(300)).unwrap_err();
        assert!(error.downcast_ref::<NoSlot>().is_some(), "{error:#}");
        drop(by_hand);
        assert_eq!(claim(&root, 1, "a").unwrap().index, 0);
    }

    #[test]
    fn a_slot_held_by_a_waiting_batch_is_not_given_to_the_next() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        // The first batch holds slot 0 for as long as it lives, waiting for a lane or not.
        let waiting = claim(dir.path(), 2, "build-ios").unwrap();
        let next = claim(dir.path(), 2, "build-ios").unwrap();
        assert_eq!((waiting.index, next.index), (0, 1));
        // With both held, a third batch gets none (and goes back to the queue).
        let error =
            claim_within(dir.path(), 2, "build-ios", 0, Duration::from_millis(300)).unwrap_err();
        assert!(error.downcast_ref::<NoSlot>().is_some(), "{error:#}");
        drop(next);
        assert_eq!(claim(dir.path(), 2, "build-ios").unwrap().index, 1);
    }

    /// 24.12: four checks were claimed for two trees, and the one of priority 60
    /// watched later ones of 56 to 58 take the trees.
    #[test]
    fn the_highest_priority_waiting_gets_the_next_slot() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let held = claim(dir.path(), 1, "held").unwrap();
        let waiting = |count: usize| {
            soon(|| {
                let places = WAITING.lock().unwrap();
                (places
                    .iter()
                    .filter(|(root, ..)| root == dir.path())
                    .count()
                    == count)
                    .then_some(())
            })
            .unwrap();
        };
        let (send, order) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for (turn, priority) in [56, 60, 58, 60].into_iter().enumerate() {
                let (send, root) = (send.clone(), dir.path());
                scope.spawn(move || {
                    let slot = claim_by_priority(root, 1, "check", priority).unwrap();
                    send.send((priority, turn)).unwrap();
                    drop(slot);
                });
                waiting(turn + 1);
            }
            drop(held);
        });
        let order: Vec<(i32, usize)> = order.try_iter().collect();
        assert_eq!(order, [(60, 1), (60, 3), (58, 2), (56, 0)]);
    }

    /// Short of space the agent claims with one slot: the second stays empty, a release with
    /// two takes it, and the check that waits gets the first.
    #[test]
    fn a_claim_of_one_slot_waits_for_the_first() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let within = |count, priority| {
            claim_within(dir.path(), count, "b", priority, Duration::from_millis(300))
        };
        let zero = within(1, 0).unwrap();
        assert!(within(1, 0).unwrap_err().is::<NoSlot>());
        assert_eq!(within(2, 50).unwrap().index, 1);
        drop(zero);
        // The second built "b" last; the first is taken all the same.
        assert_eq!(within(1, 0).unwrap().index, 0);
    }

    /// 25.12: the holder of the only tree wants the lock of the batch that waits for the tree.
    #[test]
    fn a_batch_that_gets_no_tree_lets_its_lock_go() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let build = claim(dir.path(), 1, "local-ios").unwrap();
        let xcode = dir.path().join("mac-xcode.lock");
        let held = try_lock(&xcode).unwrap().unwrap();
        std::thread::scope(|scope| {
            assert!(try_lock(&xcode).unwrap().is_none());
            scope.spawn(|| {
                let _held = held;
                let wait = Duration::from_millis(300);
                let error = claim_within(dir.path(), 1, "check", 0, wait).unwrap_err();
                assert!(error.is::<NoSlot>(), "{error:#}");
            });
        });
        assert!(soon(|| try_lock(&xcode).unwrap()).is_some());
        drop(build);
        #[cfg(target_os = "macos")]
        assert_eq!(batch_wait(), TREE_WAIT);
        assert_eq!(hand_wait(true), TREE_WAIT);
        assert!(hand_wait(false) > WAIT);
    }

    #[test]
    fn a_slots_volumes_are_its_own() {
        let _serial = serial();
        let listing = "citrus-slot-abc-1-cargo-target\ncitrus-slot-abc-10-cargo-target\n\
                       citrus-slot-abc-1-cargo-target-clyerbot\ncitrus-slot-xyz-1-cargo-target\n\
                       citrus-cache-abc\n";
        assert_eq!(
            volumes_of(listing, "abc", 1),
            vec![
                "citrus-slot-abc-1-cargo-target".to_owned(),
                "citrus-slot-abc-1-cargo-target-clyerbot".to_owned()
            ]
        );
        assert!(volumes_of(listing, "abc", 2).is_empty());
    }

    #[test]
    fn slots_are_claimed_lowest_first_and_given_back_on_drop() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let first = claim(dir.path(), 2, "a").unwrap();
        let second = claim(dir.path(), 2, "b").unwrap();
        assert_eq!((first.index, second.index), (0, 1));
        assert_ne!(first.tree(), second.tree());
        assert_eq!(first.tree(), dir.path().join("0/tree"));
        drop(first);
        let again = claim(dir.path(), 2, "a").unwrap();
        assert_eq!(again.index, 0, "the same path comes back");
        assert_eq!(
            again.cache("cargo-target"),
            dir.path().join("0/cache/cargo-target")
        );
    }

    #[test]
    fn a_batch_prefers_the_slot_that_last_ran_the_same_work() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let a = claim(dir.path(), 3, "backend").unwrap();
        let b = claim(dir.path(), 3, "platform").unwrap();
        assert_eq!((a.index, b.index), (0, 1));
        // Other tests can fork while these files are open. End the leases
        // before closing the descriptors so a child between fork and exec
        // cannot turn the affinity assertion into a test of lock contention.
        a.lock.unlock().unwrap();
        b.lock.unlock().unwrap();
        drop(a);
        drop(b);
        settle(dir.path(), 0);
        settle(dir.path(), 1);
        // Slot 0 is free and lower, but slot 1 ran "platform" last.
        let again = claim(dir.path(), 3, "platform").unwrap();
        assert_eq!(again.index, 1);
        let other = claim(dir.path(), 3, "backend").unwrap();
        assert_eq!(other.index, 0);
        let new = claim(dir.path(), 3, "docs").unwrap();
        assert_eq!(new.index, 2, "unknown work takes the lowest free slot");
        again.lock.unlock().unwrap();
        other.lock.unlock().unwrap();
        new.lock.unlock().unwrap();
        drop((again, other, new));
        // One shared check is enough to count.
        let partial = claim(dir.path(), 3, "platform,docs").unwrap();
        assert!(
            partial.index == 1 || partial.index == 2,
            "overlap decides: {}",
            partial.index
        );
    }

    #[test]
    fn only_idle_unheld_slots_are_removed() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let held = claim(dir.path(), 2, "a").unwrap();
        drop(claim(dir.path(), 2, "b").unwrap_or_else(|_| unreachable!()));
        let other = dir.path().join("1");
        std::fs::create_dir_all(other.join("tree")).unwrap();
        std::fs::write(other.join("tree/file"), "x").unwrap();
        // Nothing is old yet.
        assert!(remove_idle(dir.path(), 14).is_empty());
        // Everything is "idle" for a zero-day limit, except what is held.
        std::thread::sleep(Duration::from_millis(20));
        let removed = remove_idle(dir.path(), 0);
        assert_eq!(removed, vec![1]);
        assert!(!other.exists());
        assert!(
            dir.path().join("1.lock").exists(),
            "cleanup keeps the lock inode"
        );
        assert!(dir.path().join("0").exists(), "a held slot stays");
        drop(held);
    }

    #[test]
    fn a_held_slot_cannot_be_held_by_a_trim() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let slot = claim(dir.path(), 2, "a").unwrap();
        // Another open of the same lock file, as a cache trim does it.
        assert!(hold(&dir.path().join("0")).unwrap().is_none());
        assert!(hold(&dir.path().join("1")).unwrap().is_some());
        drop(slot);
        let trim = soon(|| hold(&dir.path().join("0")).unwrap());
        assert!(trim.is_some());
        // And a batch does not get a slot a trim holds.
        assert_eq!(claim(dir.path(), 2, "a").unwrap().index, 1);
        assert!(hold(&dir.path().join("cache")).is_err());
    }

    #[test]
    fn a_lock_file_unlinked_under_its_holder_is_not_a_claim() {
        let _serial = serial();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0.lock");
        // A claim opens the file, then external cleanup unlinks it.
        let early = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let now = try_lock(&path).unwrap().expect("the new file is free");
        // SAFETY: flock on a descriptor this test owns.
        let locked = unsafe { libc::flock(early.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(locked, 0, "the unlinked file is lockable");
        assert!(
            !same_file(&early, &path),
            "but it is not the slot's lock any more"
        );
        drop(now);
    }

    #[test]
    fn cargo_targets_are_found_in_an_images_environment() {
        let _serial = serial();
        let environment = "PATH=/usr/bin\nCARGO_TARGET_DIR=/citrus-cache/cargo-target\n\
            CLYER_TARGET=/citrus-cache/cargo-target-clyerbot\nCARGO_HOME=/citrus-cache/cargo-home\n\
            SCCACHE_DIR=/citrus-cache/sccache\nOTHER=/citrus-cache/cargo-target/debug\n";
        assert_eq!(
            target_dirs(environment),
            ["cargo-target", "cargo-target-clyerbot"]
        );
        assert!(target_dirs("A=b").is_empty());
    }
}
