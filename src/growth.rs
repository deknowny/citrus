//! How much a check writes into the build cache of its slot, by its last runs, and which
//! checks the free space cannot take now.
//!
//! 25.12: a check that began at 16 GiB free, the agent's own floor, rebuilt what a cache cap
//! had just removed, wrote 4 GiB, and the release beside it was stopped for want of space.
//! The floor alone looks at the disk before a check, never at what the check will add.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

/// How many runs of a check are remembered; the largest of them counts. A warm cache makes
/// most runs small, and the cold one is the run the space is kept for.
const RUNS: usize = 10;
/// Older runs say nothing: a check that waits does not run and would never correct them.
const FORGET: u64 = 3 * 24 * 3600;

/// What one run of a check wrote, and when it ended (Unix seconds).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub mib: u64,
    pub ended: u64,
}

/// Check -> its last runs, oldest first.
pub type Growth = BTreeMap<String, Vec<Run>>;

fn file(cache: &Path) -> PathBuf {
    cache.join("growth.json")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |at| at.as_secs())
}

/// The runs of the last days; an unreadable file holds nobody.
pub fn load(cache: &Path) -> Growth {
    let mut growth: Growth = std::fs::read(file(cache))
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    let now = now();
    for runs in growth.values_mut() {
        runs.retain(|run| run.ended + FORGET > now);
    }
    growth.retain(|_, runs| !runs.is_empty());
    growth
}

pub fn record(cache: &Path, check: &str, bytes: u64) -> std::io::Result<()> {
    static WRITER: Mutex<()> = Mutex::new(());
    let _one = WRITER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut growth = load(cache);
    let runs = growth.entry(check.to_owned()).or_default();
    runs.push(Run {
        mib: bytes >> 20,
        ended: now(),
    });
    let old = runs.len().saturating_sub(RUNS);
    runs.drain(..old);
    let new = file(cache).with_extension("json.new");
    std::fs::write(&new, serde_json::to_vec(&growth)?)?;
    std::fs::rename(new, file(cache))
}

/// Bytes of the files under `dir` written since `since`: at least what the disk lost, since
/// a file written again counts whole. The programs Cargo puts beside `deps` are clones of
/// files in it and take no space of their own.
pub fn written(dir: &Path, since: SystemTime) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let (mut total, mut dirs) = (0, vec![dir.to_owned()]);
    while let Some(dir) = dirs.pop() {
        let profile = dir.join("deps").is_dir();
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if !profile && meta.modified().is_ok_and(|at| at >= since) {
                total += meta.blocks() * 512;
            }
        }
    }
    total
}

/// The most a check wrote in its last runs (GiB).
pub fn largest(growth: &Growth, check: &str) -> f64 {
    let runs = growth.get(check).into_iter().flatten();
    runs.map(|run| run.mib).max().unwrap_or(0) as f64 / 1024.0
}

/// Checks that would take the disk under `floor`, with the free space each one needs (GiB).
/// What the running checks may still write is counted in full: how far they are is unknown.
pub fn too_big(
    growth: &Growth,
    free: f64,
    floor: f64,
    running: &[String],
) -> BTreeMap<String, f64> {
    let taken: f64 = running.iter().map(|check| largest(growth, check)).sum();
    growth
        .keys()
        .map(|check| (check.clone(), largest(growth, check)))
        // A check that writes next to nothing is not what fills the disk.
        .filter(|(_, size)| *size >= 0.5)
        .map(|(check, size)| (check, floor + taken + size))
        .filter(|(_, need)| free < *need)
        .collect()
}

#[cfg(test)]
pub fn known(sizes: &[(&str, &[u64])]) -> Growth {
    let run = |mib: &u64| Run {
        mib: *mib,
        ended: now(),
    };
    sizes
        .iter()
        .map(|(check, runs)| ((*check).to_owned(), runs.iter().map(run).collect()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_check_waits_for_the_space_it_will_write() {
        let growth = known(&[
            ("backend.db", &[100, 4198, 0]),
            ("docs.lint", &[0, 3]),
            ("userbot.db", &[2048]),
        ]);
        let names = |free, running: &[String]| -> Vec<String> {
            too_big(&growth, free, 14.0, running).into_keys().collect()
        };
        // 25.12: it began at 16.0 GiB free and left 12.4.
        assert_eq!(names(16.5, &[]), ["backend.db"]);
        assert!(names(18.2, &[]).is_empty());
        // Beside a running one the space for both is needed.
        assert_eq!(
            names(18.2, &["backend.db".to_owned()]),
            ["backend.db", "userbot.db"]
        );
        // Little writers go on at any free space: the agent's own floor stops them.
        assert_eq!(names(1.0, &[]), ["backend.db", "userbot.db"]);
    }

    #[test]
    fn the_last_runs_are_kept_and_the_file_survives() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).is_empty());
        for gib in 0..12u64 {
            record(dir.path(), "backend.db", (12 - gib) << 30).unwrap();
        }
        let runs = &load(dir.path())["backend.db"];
        // The two oldest, 12 and 11 GiB, are forgotten.
        let mib = (runs[0].mib, runs[9].mib);
        assert_eq!((runs.len(), mib), (RUNS, (10 << 10, 1 << 10)));
        // A run of four days ago holds nobody.
        let mut old = load(dir.path());
        old.get_mut("backend.db").unwrap().truncate(1);
        old.get_mut("backend.db").unwrap()[0].ended -= 4 * 24 * 3600;
        std::fs::write(file(dir.path()), serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(load(dir.path()).is_empty());
    }

    #[test]
    fn only_new_files_count_and_a_clone_of_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let deps = dir.path().join("debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        let write = |name: &str, age: u64| {
            let mut file = std::fs::File::create(deps.join(name)).unwrap();
            std::io::Write::write_all(&mut file, &[1; 1 << 20]).unwrap();
            file.sync_all().unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
        };
        write("old.rlib", 3600);
        write("new", 0);
        std::fs::copy(deps.join("new"), dir.path().join("debug/new")).unwrap();
        let bytes = written(dir.path(), SystemTime::now() - Duration::from_secs(60));
        assert!((1 << 20..2 << 20).contains(&bytes), "{bytes}");
    }
}
