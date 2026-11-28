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
        // `remove_idle` unlinks the lock file of a slot it deleted while it
        // holds it: whoever opened that file before the unlink would now lock
        // a file nobody else sees, beside a holder of the new one. Only a lock
        // on the file the path names now counts.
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

/// A free slot of `root` (`<agent cache>/slots/<repository>`), of `count`: the one
/// whose last batch shared most checks with `work` (a comma-separated list; its
/// build directories are warm for them), else the lowest free.
pub fn claim(root: &Path, count: usize, work: &str) -> Result<Slot> {
    std::fs::create_dir_all(root)?;
    let started = Instant::now();
    loop {
        let mut order: Vec<usize> = (0..count.max(1)).collect();
        order.sort_by_key(|index| {
            let last = std::fs::read_to_string(root.join(index.to_string()).join("last-work"))
                .unwrap_or_default();
            (std::cmp::Reverse(overlap(&last, work)), *index)
        });
        for index in order {
            let dir = root.join(index.to_string());
            std::fs::create_dir_all(&dir)?;
            if let Some(lock) = try_lock(&root.join(format!("{index}.lock")))? {
                let _ = std::fs::write(dir.join("last-work"), work);
                return Ok(Slot { index, dir, lock });
            }
        }
        if started.elapsed() > WAIT {
            bail!("no free slot in {} after {:?}", root.display(), WAIT);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Deletes the slots of `root` nobody used for `IDLE_DAYS`; returns their indices.
pub fn remove_idle(root: &Path, days: u64) -> Vec<usize> {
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
        let idle = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age > limit);
        if !idle {
            continue;
        }
        // Only a slot nobody holds right now.
        let Ok(Some(_lock)) = try_lock(&entry.path()) else {
            continue;
        };
        // The lock file goes while it is held: a claim that opened it before
        // sees it is no longer the file at the path (`try_lock`).
        if std::fs::remove_dir_all(root.join(index.to_string())).is_ok() {
            let _ = std::fs::remove_file(entry.path());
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

/// Deletes the idle slots of `root` (`remove_idle`) and, on a machine that
/// keeps slot targets in Docker volumes, those volumes too: they are the
/// slot's build directories, and nothing else removes them.
pub fn remove_idle_with_volumes(root: &Path, days: u64) -> Vec<usize> {
    let removed = remove_idle(root, days);
    if removed.is_empty() || std::env::consts::OS == "linux" {
        return removed;
    }
    let repo = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let listing = std::process::Command::new("docker")
        .args(["volume", "ls", "--format", "{{.Name}}"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    for index in &removed {
        let volumes = volumes_of(&listing, &repo, *index);
        if !volumes.is_empty() {
            let _ = std::process::Command::new("docker")
                .args(["volume", "rm"])
                .args(&volumes)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    removed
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

    #[test]
    fn a_slots_volumes_are_its_own() {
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
        let dir = tempfile::tempdir().unwrap();
        let a = claim(dir.path(), 3, "backend").unwrap();
        let b = claim(dir.path(), 3, "platform").unwrap();
        assert_eq!((a.index, b.index), (0, 1));
        drop(a);
        drop(b);
        // Slot 0 is free and lower, but slot 1 ran "platform" last.
        let again = claim(dir.path(), 3, "platform").unwrap();
        assert_eq!(again.index, 1);
        let other = claim(dir.path(), 3, "backend").unwrap();
        assert_eq!(other.index, 0);
        let new = claim(dir.path(), 3, "docs").unwrap();
        assert_eq!(new.index, 2, "unknown work takes the lowest free slot");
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
        assert!(dir.path().join("0").exists(), "a held slot stays");
        drop(held);
    }

    #[test]
    fn a_held_slot_cannot_be_held_by_a_trim() {
        let dir = tempfile::tempdir().unwrap();
        let slot = claim(dir.path(), 2, "a").unwrap();
        // Another open of the same lock file, as a cache trim does it.
        assert!(hold(&dir.path().join("0")).unwrap().is_none());
        assert!(hold(&dir.path().join("1")).unwrap().is_some());
        drop(slot);
        let trim = hold(&dir.path().join("0")).unwrap();
        assert!(trim.is_some());
        // And a batch does not get a slot a trim holds.
        assert_eq!(claim(dir.path(), 2, "a").unwrap().index, 1);
        assert!(hold(&dir.path().join("cache")).is_err());
    }

    #[test]
    fn a_lock_file_unlinked_under_its_holder_is_not_a_claim() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("0.lock");
        // A claim opens the file, then `remove_idle` unlinks it and lets go.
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
