//! Retire orphaned macOS Bazel outputs without discarding finished handoffs.
use std::fs::{self, File, OpenOptions};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Context, Result, bail};

fn inventory(home: &Path) -> Vec<(PathBuf, PathBuf)> {
    let roots = home.join("Library/Caches/bazel");
    let mut bases = Vec::new();
    for root in fs::read_dir(roots).into_iter().flatten().flatten() {
        if !root.file_name().to_string_lossy().starts_with("_bazel_")
            || !root.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        for item in fs::read_dir(root.path()).into_iter().flatten().flatten() {
            if item.file_name().len() != 32 || !item.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let base = item.path();
            let marker = base.join("DO_NOT_BUILD_HERE");
            if marker.is_symlink() {
                continue;
            }
            if let Ok(workspace) = fs::read_to_string(marker) {
                bases.push((base, PathBuf::from(workspace.trim())));
            }
        }
    }
    bases
}

fn has_users(base: &Path, workspace: &Path) -> Result<bool> {
    let files = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-Fpfn"])
        .current_dir("/")
        .output()?;
    if !files.status.success() || !files.stderr.is_empty() {
        bail!("cannot inspect open Bazel paths");
    }
    let mut pid = None;
    for line in String::from_utf8_lossy(&files.stdout).lines() {
        if let Some(value) = line.strip_prefix('p') {
            pid = value.parse::<u32>().ok();
        }
        if let Some(value) = line.strip_prefix('n') {
            let path = Path::new(value);
            if path == base.join("lock") && pid == Some(std::process::id()) {
                continue;
            }
            if path.starts_with(base) || path.starts_with(workspace) {
                return Ok(true);
            }
        }
    }
    let ps = Command::new("/bin/ps")
        .args(["-axww", "-o", "command="])
        .output()?;
    if !ps.status.success() {
        bail!("cannot inspect running Bazel commands");
    }
    let commands = String::from_utf8_lossy(&ps.stdout);
    Ok(
        commands.contains(base.to_str().context("Bazel path is not UTF-8")?)
            || commands.contains(workspace.to_str().context("slot path is not UTF-8")?),
    )
}

fn handoff(home: &Path, base: &Path) -> Result<()> {
    let outputs = base.join("execroot/_main/bazel-out");
    let mut paths = Vec::new();
    for config in fs::read_dir(&outputs).into_iter().flatten().flatten() {
        let target = config.path().join("bin/Telegram");
        for item in fs::read_dir(&target).into_iter().flatten().flatten() {
            let name = item.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".ipa")
                || name.ends_with(".dSYM")
                || name.ends_with(".dSYM.zip")
                || name.ends_with("_dsyms")
                || (name.starts_with("iOSAppUITestSuite") && name.ends_with(".zip"))
            {
                paths.push((
                    item.path(),
                    item.path().strip_prefix(&outputs)?.to_path_buf(),
                ));
            }
        }
    }
    // Preserve completed-build diagnostics too, and require evidence of a
    // finished command when the output tree has no deliverable.
    for name in ["command.profile.gz", "java.log", "command.log"] {
        let file = base.join(name);
        if file.is_file() {
            let resolved = file.canonicalize()?;
            if !resolved.starts_with(base) {
                bail!("diagnostics point outside the Bazel output base");
            }
            paths.push((resolved, PathBuf::from(name)));
        }
    }
    if paths.is_empty() {
        bail!("no build artifacts or diagnostics found");
    }
    let archive = home.join("garvis-owner/telenok/builds").join(format!(
        "bazel-handoff-citrus-{}-{}",
        crate::manifest::now(),
        &base.file_name().unwrap().to_string_lossy()[..8]
    ));
    crate::repo::private_dir(&archive)?;
    for (source, relative) in paths {
        let destination = archive.join(relative);
        crate::repo::private_dir(destination.parent().context("archive entry parent")?)?;
        let copied = Command::new("/bin/cp")
            .arg("-cRp")
            .arg(&source)
            .arg(&destination)
            .status()?;
        if !copied.success() {
            bail!("failed to archive {}", source.display());
        }
        let verified = if source.is_dir() {
            Command::new("/usr/bin/diff")
                .args(["-qr"])
                .arg(&source)
                .arg(&destination)
                .status()?
        } else {
            Command::new("/usr/bin/cmp")
                .arg("-s")
                .arg(&source)
                .arg(&destination)
                .status()?
        };
        if !verified.success() {
            bail!("Bazel handoff verification failed for {}", source.display());
        }
    }
    eprintln!("citrus: archived {}", archive.display());
    Ok(())
}

#[cfg(unix)]
fn writable_directories(root: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))?;
    for child in fs::read_dir(root)? {
        let child = child?;
        if child.file_type()?.is_dir() {
            writable_directories(&child.path())?;
        }
    }
    Ok(())
}

fn retire(home: &Path, base: &Path, workspace: &Path) -> Result<bool> {
    let slot = workspace
        .parent()
        .context("slot tree has no slot directory")?;
    let Some(_slot) = crate::slots::hold(slot)? else {
        return Ok(false);
    };
    if workspace.exists() || has_users(base, workspace)? {
        return Ok(false);
    }
    let bazel: File = OpenOptions::new()
        .read(true)
        .write(true)
        .open(base.join("lock"))?;
    // SAFETY: this live file owns the descriptor. F_TLOCK takes the same
    // POSIX record lock as the Bazel client on the output base.
    if unsafe { libc::lockf(bazel.as_raw_fd(), libc::F_TLOCK, 0) } != 0 {
        return Ok(false);
    }
    handoff(home, base)?;
    if workspace.exists() || has_users(base, workspace)? {
        return Ok(false);
    }
    let retired = base.with_extension(format!("retired-{}", std::process::id()));
    fs::rename(base, &retired)?;
    writable_directories(&retired)?;
    fs::remove_dir_all(&retired)?;
    eprintln!("citrus: retired {}", base.display());
    Ok(true)
}

pub fn gc(home: &Path, min_free: u64) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let slots = std::env::var_os("CITRUS_AGENT_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cache/citrus/agent"))
        .join("slots");
    let mut entries = inventory(home);
    entries.sort_by_key(|(base, _)| fs::metadata(base).and_then(|meta| meta.modified()).ok());
    for (base, workspace) in entries {
        if crate::disk::free_bytes(home).is_none_or(|free| free >= min_free) {
            break;
        }
        if !workspace
            .strip_prefix(&slots)
            .is_ok_and(|path| path.components().count() == 3)
            || workspace.file_name().and_then(|name| name.to_str()) != Some("tree")
            || workspace.exists()
            || !fs::metadata(&base)
                .and_then(|meta| meta.modified())
                .is_ok_and(|time| time.elapsed().is_ok_and(|age| age.as_secs() > 1800))
        {
            continue;
        }
        if let Err(error) = retire(home, &base, &workspace) {
            eprintln!("citrus: retained {}: {error:#}", base.display());
        }
    }
}
