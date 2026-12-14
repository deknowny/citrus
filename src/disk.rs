//! `citrus disk`: free space and the Cargo `target` directories of every worktree.
//!
//! Many worktrees each keep a `target` of tens of gigabytes; together they fill the disk and
//! take Docker (and the Citrus state in it) down with them. This lists them, trims what
//! no build has touched for hours or days, and removes whole targets idle for a chosen time.
//! Only build caches go: sources, results and other people's uncommitted work stay.

use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::hygiene;
use crate::repo::Repo;

const GIB: u64 = 1 << 30;
/// Below this much free space `citrus run` and `citrus doctor` warn.
pub const LOW_FREE: u64 = 20 * GIB;

/// Bytes available to this user on the filesystem holding `path`.
pub fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path is a valid NUL-terminated string and stat a valid out-pointer.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    Some(stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// Bytes available to this user and the size of the filesystem holding `path`.
pub fn space(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: c_path is a valid NUL-terminated string and stat a valid out-pointer.
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return None;
    }
    let block = stat.f_frsize as u64;
    Some((stat.f_bavail as u64 * block, stat.f_blocks as u64 * block))
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

/// A one-line warning when the disk of `path` is nearly full.
pub fn low_space_warning(path: &Path) -> Option<String> {
    let free = free_bytes(path)?;
    (free < LOW_FREE).then(|| {
        format!(
            "only {} free on the disk of {}: Docker and the Citrus state stop when it fills up (`citrus disk` lists what can go)",
            gib(free),
            path.display()
        )
    })
}

struct Target {
    worktree: PathBuf,
    target: PathBuf,
    bytes: u64,
    idle: Option<Duration>,
    current: bool,
}

/// When something under the target was last written: its newest entry two levels deep.
fn idle_for(target: &Path) -> Option<Duration> {
    let mut newest = target.symlink_metadata().ok()?.modified().ok()?;
    for profile in std::fs::read_dir(target).ok()?.flatten() {
        if let Ok(time) = profile.metadata().and_then(|meta| meta.modified()) {
            newest = newest.max(time);
        }
        if let Ok(inner) = std::fs::read_dir(profile.path()) {
            for entry in inner.flatten() {
                if let Ok(time) = entry.metadata().and_then(|meta| meta.modified()) {
                    newest = newest.max(time);
                }
            }
        }
    }
    std::time::SystemTime::now().duration_since(newest).ok()
}

fn worktrees(repo: &Repo) -> Result<Vec<PathBuf>> {
    let listing = repo.git(&["worktree", "list", "--porcelain"])?;
    Ok(listing
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(PathBuf::from)
        .collect())
}

fn targets(repo: &Repo) -> Result<Vec<Target>> {
    let here = repo
        .root
        .canonicalize()
        .unwrap_or_else(|_| repo.root.clone());
    let mut found = Vec::new();
    for worktree in worktrees(repo)? {
        let target = worktree.join("target");
        if !target.is_dir() {
            continue;
        }
        let current = worktree.canonicalize().is_ok_and(|path| path == here);
        found.push(Target {
            bytes: hygiene::size(&target),
            idle: idle_for(&target),
            current,
            worktree,
            target,
        });
    }
    found.sort_by_key(|target| std::cmp::Reverse(target.bytes));
    Ok(found)
}

pub const DOCKER_CARGO_TARGET: &str = "citrus-build-target";
pub const DOCKER_CARGO_TARGET_GIB: u64 = 12;

fn docker_text(args: &[&str]) -> Option<String> {
    let output = Command::new("docker")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn local_docker() -> bool {
    let context = std::env::var("DOCKER_CONTEXT").unwrap_or_default();
    let host = std::env::var("DOCKER_HOST").unwrap_or_default();
    if context.is_empty() && !host.is_empty() {
        return host.starts_with("unix://");
    }
    let host = docker_text(&[
        "context",
        "inspect",
        "--format",
        "{{.Endpoints.docker.Host}}",
    ]);
    host.is_some_and(|host| host.starts_with("unix://"))
}

pub const DOCKER_CHECK_IMAGES: &str = "docker-check-images";

fn docker_prune(args: &[&str], builder: Option<&str>) -> Result<()> {
    let mut command = Command::new("docker");
    command.args(args).stdin(Stdio::null());
    if let Some(builder) = builder {
        // With Buildx, select the current context's Docker builder even when
        // the user has selected a different builder for publishing images.
        command.env("BUILDX_BUILDER", builder);
    }
    let status = command
        .status()
        .with_context(|| format!("docker {}", args.join(" ")))?;
    if !status.success() {
        bail!("docker {} exited with {status}", args.join(" "));
    }
    Ok(())
}

pub fn prune_docker() -> Result<()> {
    if !local_docker() || docker_text(&["info", "--format", "{{.ServerVersion}}"]).is_none() {
        return Ok(());
    }
    let _lease = match crate::worktree_cache::docker_lease("docker-cache-prune", true) {
        Ok(lease) => lease,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let images = match crate::worktree_cache::docker_lease(DOCKER_CHECK_IMAGES, true) {
        Ok(_lease) => docker_prune(
            &["image", "prune", "--force", "--filter", "until=30m"],
            None,
        ),
        // A check may be about to use an old cached image by ID.
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        Err(error) => Err(error.into()),
    };
    let builder = docker_text(&["context", "show"]).context("identify the local Docker builder")?;
    let cache = docker_prune(
        &[
            "builder", "prune", "--all", "--force", "--filter", "until=1h",
        ],
        Some(&builder),
    );
    images.and(cache)
}

/// Discard Docker's free VM blocks so that Docker.raw can shrink on macOS.
pub fn trim_desktop() -> Result<()> {
    if !cfg!(target_os = "macos")
        || !local_docker()
        || docker_text(&["info", "--format", "{{.OperatingSystem}}"]).as_deref()
            != Some("Docker Desktop")
    {
        return Ok(());
    }
    let _lease = match crate::worktree_cache::docker_lease("docker-desktop-trim", true) {
        Ok(lease) => lease,
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let status = Command::new("docker")
        .args([
            "run",
            "--rm",
            "--privileged",
            "--pid=host",
            "alpine",
            "nsenter",
            "-t",
            "1",
            "-m",
            "-u",
            "-i",
            "-n",
            "fstrim",
            "-v",
            "/var/lib",
        ])
        .stdin(Stdio::null())
        .status()
        .context("run fstrim in Docker Desktop")?;
    if !status.success() {
        bail!("Docker Desktop fstrim exited with {status}");
    }
    Ok(())
}

/// Sweep the whole shared volume. The host lease excludes cooperating writers
/// between their Docker calls. Docker also detects surviving or older writers.
pub fn trim_docker_target(cap_gib: u64, reclaim: u64, report: bool) -> Result<u64> {
    if !local_docker()
        || docker_text(&[
            "volume",
            "inspect",
            DOCKER_CARGO_TARGET,
            "--format",
            "{{.Name}}",
        ])
        .as_deref()
            != Some(DOCKER_CARGO_TARGET)
    {
        return Ok(0);
    }
    let lease = match crate::worktree_cache::docker_lease(DOCKER_CARGO_TARGET, true) {
        Ok(lease) => Some(lease),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => None,
        Err(error) => return Err(error.into()),
    };
    let Some(lease) = lease.filter(|_| crate::slots::volume_unused(DOCKER_CARGO_TARGET)) else {
        if report {
            println!("{DOCKER_CARGO_TARGET}: in use, sweep deferred");
        }
        return Ok(0);
    };
    let mut command = Command::new("docker");
    command
        .args(["run", "--rm", "--network", "none", "--mount"])
        .arg(format!(
            "type=volume,source={DOCKER_CARGO_TARGET},target=/target,volume-nocopy"
        ))
        .args([
            "python:3-alpine",
            "python3",
            "-B",
            "-c",
            include_str!("trim-cargo-target.py"),
            "/target",
        ])
        .arg(cap_gib.saturating_mul(GIB).to_string())
        .arg(reclaim.to_string())
        .stdin(Stdio::null());
    crate::pool::inherit_fd(&mut command, lease.as_raw_fd());
    let output = command
        .output()
        .context("sweep the shared Docker Cargo target")?;
    if !output.status.success() {
        bail!(
            "{DOCKER_CARGO_TARGET}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let sizes = String::from_utf8(output.stdout)?;
    let sizes: Vec<u64> = sizes
        .split_whitespace()
        .map(str::parse)
        .collect::<std::result::Result<_, _>>()?;
    let [before, after, cap] = sizes.as_slice() else {
        bail!("{DOCKER_CARGO_TARGET}: invalid sweep result");
    };
    if report || before != after || after > cap {
        println!(
            "{DOCKER_CARGO_TARGET}: {} → {} (goal {})",
            gib(*before),
            gib(*after),
            gib(*cap)
        );
    }
    Ok(before.saturating_sub(*after))
}

/// List the targets; `trim` drops idle incremental data and old artifacts everywhere;
/// `remove_idle_days` removes the whole target of other worktrees idle that long.
pub fn run(repo: &Repo, trim: bool, remove_idle_days: Option<u64>) -> Result<i32> {
    let free = free_bytes(&repo.root);
    if let Some(free) = free {
        println!("free: {}", gib(free));
    }
    let mut freed = 0;
    for target in targets(repo)? {
        let mut note = String::new();
        let age = target.idle.map_or(u64::MAX, |idle| idle.as_secs() / 3600);
        if trim {
            let gone = hygiene::trim_target(&target.target);
            freed += gone;
            if gone > 0 {
                note = format!("  trimmed {}", gib(gone));
            }
        }
        if let Some(days) = remove_idle_days
            && !target.current
            && age >= days * 24
            && target.idle.is_some()
        {
            let gone = hygiene::size(&target.target);
            if std::fs::remove_dir_all(&target.target).is_ok() {
                freed += gone;
                note = format!("  removed (idle {days} days or more, rebuilt on demand)");
            }
        }
        let idle = match target.idle {
            Some(idle) if idle.as_secs() >= 86400 => format!("{} d", idle.as_secs() / 86400),
            Some(idle) => format!("{} h", idle.as_secs() / 3600),
            None => "?".into(),
        };
        println!(
            "{:>10}  idle {:>5}  {}{}{}",
            gib(target.bytes),
            idle,
            target.worktree.display(),
            if target.current { "  (this one)" } else { "" },
            note
        );
    }
    let mut docker_result = Ok(());
    if trim {
        let pruned = prune_docker();
        let swept = trim_docker_target(DOCKER_CARGO_TARGET_GIB, 0, true);
        let discarded = trim_desktop();
        docker_result = swept.map(|bytes| freed += bytes).and(pruned).and(discarded);
    }
    if trim || remove_idle_days.is_some() {
        println!("freed: {}", gib(freed));
        if let Some(after) = free_bytes(&repo.root) {
            println!("free now: {}", gib(after));
        }
    } else if free.is_some_and(|free| free < LOW_FREE) {
        println!(
            "low on space: `citrus disk --trim` drops idle caches, `--remove-idle 7` also removes targets idle for 7 days"
        );
    }
    docker_result.map(|()| 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_space_of_a_real_directory_is_known_and_a_missing_one_is_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(free_bytes(dir.path()).is_some_and(|bytes| bytes > 0));
        assert_eq!(free_bytes(&dir.path().join("missing")), None);
    }

    #[test]
    fn idle_time_follows_the_newest_entry_of_a_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        std::fs::create_dir_all(target.join("debug/deps")).expect("dirs");
        let idle = idle_for(&target).expect("idle");
        assert!(idle < Duration::from_secs(60), "{idle:?}");
        assert_eq!(idle_for(&dir.path().join("none")), None);
    }
}
