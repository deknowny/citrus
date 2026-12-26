//! Cache hygiene: an agent shares its disk with production, so its caches stay small.
//!
//! The agent's Cargo target directories (one per slot) grow without bound:
//! incremental sessions of branches nobody builds any more, artifacts of old
//! dependency versions. Once an hour the agent
//!
//! * removes incremental sessions idle for 6 hours and dependency artifacts idle
//!   for three days (a check that needs one rebuilds it),
//! * drops all incremental data of a target above its own cap,
//! * empties the least recently used slots' build directories while the sum of
//!   all of them is above the total cap,
//! * keeps Docker's build cache and unused images within bounds.
//!
//! Only caches go; sources, results and production data are never touched,
//! and a slot's build directories only while no batch holds the slot.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const INCREMENTAL_IDLE: Duration = Duration::from_secs(6 * 3600);
const ARTIFACT_IDLE: Duration = Duration::from_secs(3 * 24 * 3600);
const GIB: u64 = 1 << 30;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// One target directory above this loses its incremental data.
    pub per_target: u64,
    /// All target directories together above this lose their least recently used slots.
    pub total: u64,
}

impl Limits {
    pub fn gib(per_target: u64, total: u64) -> Limits {
        Limits {
            per_target: per_target * GIB,
            total: total * GIB,
        }
    }
}

/// Neither written nor read for `limit` (Cargo does not touch the artifacts it
/// reuses, but the linker reading one counts as use).
fn idle(path: &Path, limit: Duration) -> bool {
    let Ok(meta) = path.symlink_metadata() else {
        return false;
    };
    let used = [meta.modified().ok(), meta.accessed().ok()]
        .into_iter()
        .flatten()
        .max();
    used.and_then(|time| SystemTime::now().duration_since(time).ok())
        .is_some_and(|age| age > limit)
}

/// Bytes under `path` (allocated blocks, symlinks not followed).
pub fn size(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let Ok(meta) = path.symlink_metadata() else {
        return 0;
    };
    let mut total = meta.blocks() * 512;
    if meta.is_dir()
        && let Ok(entries) = std::fs::read_dir(path)
    {
        for entry in entries.flatten() {
            total += size(&entry.path());
        }
    }
    total
}

/// Incremental sessions (`<profile>/incremental/<session>`) idle for `INCREMENTAL_IDLE`
/// and `deps` files idle for `ARTIFACT_IDLE`.
pub fn trim_target(target: &Path) -> u64 {
    let mut freed = 0;
    let Ok(profiles) = std::fs::read_dir(target) else {
        return 0;
    };
    // <target>/<profile> and <target>/<triple>/<profile>
    let mut roots = Vec::new();
    for profile in profiles.flatten() {
        let path = profile.path();
        if path.join("incremental").is_dir() || path.join("deps").is_dir() {
            roots.push(path);
        } else if path.is_dir()
            && let Ok(inner) = std::fs::read_dir(&path)
        {
            roots.extend(inner.flatten().map(|entry| entry.path()));
        }
    }
    for root in roots {
        if let Ok(sessions) = std::fs::read_dir(root.join("incremental")) {
            for session in sessions.flatten() {
                // The crate directory holds the sessions: judge each session.
                if let Ok(inner) = std::fs::read_dir(session.path()) {
                    for one in inner.flatten() {
                        if idle(&one.path(), INCREMENTAL_IDLE) {
                            freed += size(&one.path());
                            let _ = std::fs::remove_dir_all(one.path());
                        }
                    }
                }
            }
        }
        if let Ok(files) = std::fs::read_dir(root.join("deps")) {
            for file in files.flatten() {
                let path = file.path();
                if path.is_file() && idle(&path, ARTIFACT_IDLE) {
                    freed += size(&path);
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    freed
}

fn drop_incremental(target: &Path) -> u64 {
    let mut freed = 0;
    let Ok(profiles) = std::fs::read_dir(target) else {
        return 0;
    };
    for profile in profiles.flatten() {
        let incremental = profile.path().join("incremental");
        if incremental.is_dir() {
            freed += size(&incremental);
            let _ = std::fs::remove_dir_all(&incremental);
        }
    }
    freed
}

/// Brings one target directory (its holder's or one nobody holds) under
/// `cap`: idle data first, then all incremental data, then the least recently
/// used build outputs until it fits. Size, not age, decides (17.12: two slots
/// that batches never left grew to 13 and 5.7 GiB, the hourly trim skipped
/// them as held). A unit whose output is gone is rebuilt by Cargo.
/// Returns (bytes freed, bytes left).
pub fn fit_target(target: &Path, cap: u64) -> (u64, u64) {
    let mut freed = trim_target(target);
    let mut bytes = size(target);
    if bytes > cap {
        freed += drop_incremental(target);
        bytes = size(target);
    }
    if bytes > cap {
        let gone = evict_lru(target, bytes - cap);
        freed += gone;
        bytes = bytes.saturating_sub(gone);
    }
    (freed, bytes)
}

/// Removes the least recently used files of the profiles' `deps`
/// directories until `need` bytes are gone; returns the bytes removed.
fn evict_lru(target: &Path, need: u64) -> u64 {
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for root in profile_roots(target) {
        for file in std::fs::read_dir(root.join("deps")).into_iter().flatten().flatten() {
            let path = file.path();
            let Ok(meta) = path.symlink_metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            use std::os::unix::fs::MetadataExt;
            let used = [meta.modified().ok(), meta.accessed().ok()]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(SystemTime::UNIX_EPOCH);
            files.push((used, meta.blocks() * 512, path));
        }
    }
    files.sort();
    let mut freed = 0;
    for (_, bytes, path) in files {
        if freed >= need {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            freed += bytes;
        }
    }
    freed
}

/// `<target>/<profile>` and `<target>/<triple>/<profile>`.
fn profile_roots(target: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for profile in std::fs::read_dir(target).into_iter().flatten().flatten() {
        let path = profile.path();
        if path.join("incremental").is_dir() || path.join("deps").is_dir() {
            roots.push(path);
        } else if path.is_dir()
            && let Ok(inner) = std::fs::read_dir(&path)
        {
            roots.extend(inner.flatten().map(|entry| entry.path()));
        }
    }
    roots
}

/// Every Cargo target directory under the agent's cache: slots first, then the
/// directories earlier agents kept per repository.
pub fn targets(cache: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let named = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                entry.path().is_dir() && (name.starts_with("cargo-target") || name == "target")
            })
            .map(|entry| entry.path())
            .collect()
    };
    for repo in std::fs::read_dir(cache.join("slots"))
        .into_iter()
        .flatten()
        .flatten()
    {
        for slot in std::fs::read_dir(repo.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            found.extend(named(&slot.path().join("cache")));
        }
    }
    for repo in std::fs::read_dir(cache.join("shared"))
        .into_iter()
        .flatten()
        .flatten()
    {
        found.extend(named(&repo.path()));
    }
    found
}

/// The slot directory (`<cache>/slots/<repo>/<index>`) a target of `targets`
/// belongs to, if it is a slot's.
fn slot_of(cache: &Path, target: &Path) -> Option<PathBuf> {
    target.strip_prefix(cache.join("slots")).ok()?;
    let slot = target.parent()?.parent()?;
    Some(slot.to_path_buf())
}

/// What may be deleted in `target` now: a slot's target only while its slot
/// is free, held (`Some(Some(lock))`) until the deletion is over. A batch
/// builds in a claimed slot; deleting under it fails the build ("failed to
/// move dependency graph … No such file or directory"). `None`: leave it.
fn may_delete(cache: &Path, target: &Path) -> Option<Option<std::fs::File>> {
    match slot_of(cache, target) {
        Some(slot) => crate::slots::hold(&slot).ok().flatten().map(Some),
        None => Some(None),
    }
}

/// When a target was last built in. Its own time does not change while Cargo
/// writes deeper inside (23.12: a slot minutes after its check looked idle for
/// hours); a claim of its slot touches the slot's lock.
fn last_use(cache: &Path, target: &Path) -> SystemTime {
    let lock = slot_of(cache, target).map(|slot| slot.with_extension("lock"));
    [Some(target.to_path_buf()), lock]
        .into_iter()
        .flatten()
        .filter_map(|path| path.metadata().ok()?.modified().ok())
        .max()
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Applies the limits; returns the bytes freed. Targets of slots a batch
/// holds are left alone (they count towards the total all the same).
pub fn prune(cache: &Path, limits: Limits) -> u64 {
    let mut freed = 0;
    let mut total: u64 = 0;
    let mut sizes: Vec<(PathBuf, u64)> = Vec::new();
    for target in targets(cache) {
        let Some(_hold) = may_delete(cache, &target) else {
            total += size(&target);
            continue;
        };
        let (gone, bytes) = fit_target(&target, limits.per_target);
        freed += gone;
        total += bytes;
        sizes.push((target, bytes));
    }
    // Over the total: the least recently used targets go first.
    sizes.sort_by_key(|(path, _)| last_use(cache, path));
    for (path, bytes) in sizes {
        if total <= limits.total {
            break;
        }
        // A batch may have claimed the slot since: ask again.
        let Some(_hold) = may_delete(cache, &path) else {
            continue;
        };
        let used = last_use(cache, &path);
        if std::fs::remove_dir_all(&path).is_ok() {
            let _ = std::fs::create_dir_all(&path);
            // The next check here builds from nothing: say who emptied it.
            eprintln!(
                "citrus agent: emptied {} ({:.1} GiB, last used {} min ago): all build \
                 directories together held {:.1} GiB of {:.1}",
                path.display(),
                bytes as f64 / GIB as f64,
                SystemTime::now()
                    .duration_since(used)
                    .map_or(0, |idle| idle.as_secs() / 60),
                total as f64 / GIB as f64,
                limits.total as f64 / GIB as f64,
            );
            freed += bytes;
            total = total.saturating_sub(bytes);
        }
    }
    freed
}

/// Remove dangling Docker images and release unused Docker Desktop VM blocks.
pub fn docker() {
    let context = std::env::var("DOCKER_CONTEXT").unwrap_or_default();
    let host = std::env::var("DOCKER_HOST").unwrap_or_default();
    let local = if context.is_empty() && !host.is_empty() {
        host.starts_with("unix://")
    } else {
        Command::new("docker")
            .args([
                "context",
                "inspect",
                "--format",
                "{{.Endpoints.docker.Host}}",
            ])
            .output()
            .is_ok_and(|out| out.status.success() && out.stdout.starts_with(b"unix://"))
    };
    if !local {
        return;
    }
    let Ok(_lease) = crate::worktree_cache::docker_lease("docker-cache-prune", true) else {
        return;
    };
    docker_maintenance(&["image", "prune", "--force", "--filter", "until=24h"]);
    if cfg!(target_os = "macos")
        && Command::new("docker")
            .args(["info", "--format", "{{.OperatingSystem}}"])
            .output()
            .is_ok_and(|out| out.status.success() && out.stdout.trim_ascii() == b"Docker Desktop")
    {
        docker_maintenance(&[
            "run",
            "--rm",
            "--privileged",
            "--pid=host",
            "alpine:3",
            "nsenter",
            "-t",
            "1",
            "-m",
            "--",
            "fstrim",
            "/var/lib",
        ]);
    }
}

fn docker_maintenance(args: &[&str]) {
    match Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => eprintln!("docker {} exited with {status}", args.join(" ")),
        Err(error) => eprintln!("docker {}: {error}", args.join(" ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    fn age(path: &Path, seconds: i64) {
        let when = SystemTime::now() - Duration::from_secs(seconds as u64);
        let secs = when
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs() as libc::time_t;
        let stamp = libc::timespec {
            tv_sec: secs,
            tv_nsec: 0,
        };
        let times = [stamp, stamp];
        let path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a NUL-terminated path and two timespecs.
        unsafe { libc::utimensat(libc::AT_FDCWD, path.as_ptr(), times.as_ptr(), 0) };
    }

    #[test]
    fn fit_target_evicts_least_recently_used_outputs_by_size() {
        let dir = tempfile::tempdir().unwrap();
        let deps = dir.path().join("debug/deps");
        std::fs::create_dir_all(&deps).unwrap();
        let mib = vec![1u8; 1 << 20];
        for (name, seconds) in [("old", 3000), ("mid", 2000), ("new", 1000)] {
            let path = deps.join(name);
            std::fs::write(&path, &mib).unwrap();
            age(&path, seconds);
        }
        // Recent (not idle) files: only the size cap removes them, oldest first.
        let (freed, left) = fit_target(dir.path(), 2 << 20);
        assert!(freed >= 1 << 20);
        assert!(left <= (2 << 20) + 65536);
        assert!(!deps.join("old").exists());
        assert!(deps.join("new").exists());
    }

    fn file(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![7u8; bytes]).unwrap();
        // These tests cap allocated blocks. Flush delayed allocation before
        // asking stat how much space the fixture consumes.
        std::fs::File::open(path).unwrap().sync_all().unwrap();
    }

    fn prune_until_removed(cache: &Path, limits: Limits, expected: &Path) {
        // Other tests spawn processes in parallel. A child can briefly inherit
        // a slot lock between fork and exec, so pruning may skip it for a pass.
        // On a busy CI runner half a second of passes was not enough (25.12).
        for _ in 0..1000 {
            prune(cache, limits);
            if !expected.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn old_incremental_sessions_and_artifacts_go_fresh_ones_stay() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("slots/repo/0/cache/cargo-target");
        file(
            &target.join("debug/incremental/backend-abc/s-old/data"),
            4096,
        );
        file(
            &target.join("debug/incremental/backend-abc/s-new/data"),
            4096,
        );
        file(&target.join("debug/deps/libold.rlib"), 4096);
        file(&target.join("debug/deps/libnew.rlib"), 4096);
        age(
            &target.join("debug/incremental/backend-abc/s-old"),
            7 * 3600,
        );
        age(&target.join("debug/deps/libold.rlib"), 4 * 24 * 3600);
        prune(dir.path(), Limits::gib(100, 100));
        assert!(!target.join("debug/incremental/backend-abc/s-old").exists());
        assert!(
            target
                .join("debug/incremental/backend-abc/s-new/data")
                .exists()
        );
        assert!(!target.join("debug/deps/libold.rlib").exists());
        assert!(target.join("debug/deps/libnew.rlib").exists());
    }

    #[test]
    fn a_target_over_its_cap_loses_incremental_data_and_the_total_cap_empties_the_oldest() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("shared/older/cargo-target");
        let b = dir.path().join("shared/newer/cargo-target");
        file(&a.join("debug/incremental/c/s/data"), 200_000);
        file(&a.join("debug/deps/liba.rlib"), 200_000);
        file(&b.join("debug/deps/libb.rlib"), 200_000);
        age(&a, 3600);
        let incremental = size(&a.join("debug/incremental"));
        let single_target = (size(&a) - incremental).max(size(&b));
        assert!(incremental > 0 && size(&a) > single_target);
        let limits = Limits {
            per_target: single_target,
            total: single_target,
        };
        prune(dir.path(), limits);
        assert!(!a.join("debug/incremental").exists(), "over its own cap");
        // The older build directory is emptied and the newer one stays.
        assert!(!a.join("debug/deps/liba.rlib").exists());
        assert!(a.exists(), "the directory itself stays for the next build");
        assert!(b.join("debug/deps/libb.rlib").exists());
    }

    /// 23.12: a slot's build directory kept its old time through a check that
    /// built deeper inside, so the slot in use went before the idle one.
    #[test]
    fn the_total_cap_empties_the_slot_claimed_longest_ago() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("slots/repo");
        let used = root.join("0/cache/cargo-target");
        let idle = root.join("1/cache/cargo-target");
        file(&used.join("debug/deps/liba.rlib"), 200_000);
        file(&idle.join("debug/deps/libb.rlib"), 200_000);
        file(&root.join("0.lock"), 0);
        file(&root.join("1.lock"), 0);
        age(&used, 5 * 3600);
        age(&idle, 2 * 3600);
        age(&root.join("0.lock"), 60);
        age(&root.join("1.lock"), 2 * 3600);
        let one = size(&used).max(size(&idle));
        let limits = Limits {
            per_target: one,
            total: one,
        };
        prune_until_removed(dir.path(), limits, &idle.join("debug/deps/libb.rlib"));
        assert!(
            !idle.join("debug/deps/libb.rlib").exists(),
            "still there; the slot is free: {}",
            may_delete(dir.path(), &idle).is_some()
        );
        assert!(used.join("debug/deps/liba.rlib").exists());
    }

    /// The incident of 28.11: the hourly trim dropped the incremental data of
    /// a slot a batch was building in, and the build failed.
    #[test]
    fn a_slot_a_batch_holds_is_not_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("slots/repo");
        let busy = crate::slots::claim(&root, 2, "misc.unit").unwrap();
        assert_eq!(busy.index, 0);
        let a = busy.cache("cargo-target");
        let b = root.join("1/cache/cargo-target");
        file(
            &a.join("debug/incremental/misc/s-working/dep-graph.part.bin"),
            200_000,
        );
        file(&a.join("debug/deps/libold.rlib"), 200_000);
        file(&b.join("debug/incremental/c/s/data"), 200_000);
        file(&b.join("debug/deps/libb.rlib"), 200_000);
        age(&a.join("debug/deps/libold.rlib"), 4 * 24 * 3600);
        age(&a.join("debug/incremental/misc/s-working"), 7 * 3600);
        // Above every cap: everything would go.
        let limits = Limits {
            per_target: 100_000,
            total: 100_000,
        };
        prune_until_removed(dir.path(), limits, &b.join("debug/deps/libb.rlib"));
        assert!(
            a.join("debug/incremental/misc/s-working/dep-graph.part.bin")
                .exists()
        );
        assert!(a.join("debug/deps/libold.rlib").exists());
        // The free slot is trimmed as before.
        assert!(!b.join("debug/incremental").exists());
        assert!(!b.join("debug/deps/libb.rlib").exists());
        drop(busy);
    }

    #[test]
    fn earlier_shared_targets_are_found_too() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("shared/r/cargo-target")).unwrap();
        std::fs::create_dir_all(dir.path().join("shared/r/cargo-target-clyerbot")).unwrap();
        std::fs::create_dir_all(dir.path().join("shared/r/pnpm-store")).unwrap();
        assert_eq!(targets(dir.path()).len(), 2);
    }
}
