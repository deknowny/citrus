//! Repositories pin Citrus in `.citrus/pin`. Any Citrus binary finds that
//! build in the Git common directory's cache or the pool, and builds it
//! once on cache miss. `citrus self pin` changes the pinned commit.

use anyhow::{Context as _, Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");

pub(crate) fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The commit pinned by this repository, if present.
fn pinned_in(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(".citrus/pin")).ok()?;
    let commit = text.trim();
    is_commit(commit).then(|| commit.to_owned())
}

/// The repository around the working directory.
fn root() -> Option<PathBuf> {
    let mut dir = std::env::current_dir().ok()?;
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        if !dir.pop() {
            return None;
        }
    }
}

fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Warn before submission takes its lock, after the normal pin handover.
pub(crate) fn warn_stale_global(root: &Path) {
    let (Some(home), Ok(own)) = (std::env::var_os("HOME"), std::env::current_exe()) else {
        return;
    };
    let local = PathBuf::from(home).join(".local");
    let global = local.join("bin/citrus");
    if global.canonicalize().ok().as_deref() != Some(&own) {
        return;
    }
    let version = crate::pool::VERSION;
    if let Some(newer) = newer_installed(root, &local.join("lib/citrus"), version) {
        eprintln!(
            "citrus: {} is running an older build ({}). Run {} or update the global binary",
            global.display(),
            &version[..12],
            newer.display()
        );
    }
}

fn newer_installed(root: &Path, installs: &Path, version: &str) -> Option<PathBuf> {
    if !is_commit(version) {
        return None;
    }
    let git_succeeds = |args: &[&str]| {
        crate::repo::git()
            .arg("-C")
            .arg(root)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    };
    let entries = std::fs::read_dir(installs).ok()?;
    // Order Git revisions by ancestry. Install times also change on reinstall,
    // and a different commit could be an older build or from another branch.
    if !git_succeeds(&["cat-file", "-e", &format!("{version}^{{commit}}")]) {
        return None;
    }
    entries.filter_map(Result::ok).find_map(|entry| {
        let commit = entry.file_name();
        let commit = commit.to_str()?;
        let binary = entry.path().join("citrus");
        (is_commit(commit)
            && !commit.eq_ignore_ascii_case(version)
            && binary
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            && git_succeeds(&["merge-base", "--is-ancestor", version, commit]))
        .then_some(binary)
    })
}

/// Hand the command over to the pinned build unless this is it. Returns
/// only when this process should run the command itself.
pub fn handover() -> Result<()> {
    use std::os::unix::process::CommandExt;
    if std::env::var_os("CITRUS_NO_PIN").is_some_and(|value| !value.is_empty()) {
        return Ok(());
    }
    let own = std::env::current_exe()?;
    // A pool executor or a caller names the build to use.
    if let Some(binary) = std::env::var_os("CITRUS_BIN").filter(|value| !value.is_empty()) {
        let binary = PathBuf::from(binary);
        if binary.canonicalize().ok() == own.canonicalize().ok() {
            return Ok(());
        }
        let error = Command::new(&binary)
            .args(std::env::args_os().skip(1))
            .exec();
        bail!("run {}: {error}", binary.display());
    }
    let Some(root) = root() else { return Ok(()) };
    let Some(commit) = pinned_in(&root) else {
        return Ok(());
    };
    if crate::pool::VERSION == commit {
        return Ok(());
    }
    let binary = prepare(&root, &commit)?;
    // CITRUS_BIN: every `citrus` the command starts (checks call it) runs
    // this same build, not whichever one is first on their PATH.
    let error = Command::new(&binary)
        .args(std::env::args_os().skip(1))
        .env("CITRUS_BIN", &binary)
        .exec();
    bail!("run {}: {error}", binary.display())
}

/// After a merge moved the pin: hand the rest of the command to the newly
/// pinned build, so the checks run with the Citrus the merged tree names.
pub fn follow() -> Result<()> {
    use std::os::unix::process::CommandExt;
    if std::env::var_os("CITRUS_NO_PIN").is_some_and(|value| !value.is_empty()) {
        return Ok(());
    }
    let Some(root) = root() else { return Ok(()) };
    let Some(commit) = pinned_in(&root) else {
        return Ok(());
    };
    if crate::pool::VERSION == commit {
        return Ok(());
    }
    let binary = prepare(&root, &commit)?;
    eprintln!(
        "citrus: the merge pins Citrus {}; continuing with it",
        &commit[..12]
    );
    let error = Command::new(&binary)
        .args(std::env::args_os().skip(1))
        .env("CITRUS_BIN", &binary)
        .exec();
    bail!("run {}: {error}", binary.display())
}

/// The pinned build on this machine: cached, fetched from the pool, or
/// compiled once.
pub(crate) fn prepare(root: &Path, commit: &str) -> Result<PathBuf> {
    let common = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
        .unwrap_or_else(|| root.join(".git"));
    let cache = std::env::var_os("CITRUS_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| common.join("citrus/build"));
    let binary = cache.join(format!("citrus-{commit}"));
    if binary.exists() {
        return Ok(binary);
    }
    std::fs::create_dir_all(&cache)?;
    if crate::pool::fetch_published(commit, &platform(), &binary).unwrap_or(false) {
        eprintln!("citrus: took {} from the pool", &commit[..12]);
        return Ok(binary);
    }
    eprintln!("citrus: building {} (once)…", &commit[..12]);
    let staging = cache.join(format!(".build-{commit}-{}", std::process::id()));
    let status = Command::new("cargo")
        .args(["install", "--quiet", "--locked", "--git", REPOSITORY])
        .args(["--rev", commit, "--profile", "fast", "--root"])
        .arg(&staging)
        .env("CITRUS_BUILD_COMMIT", commit)
        .env_remove("CARGO_TARGET_DIR")
        .stdin(Stdio::null())
        .status()
        .context("cargo builds the pinned Citrus")?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&staging);
        bail!("could not build Citrus {commit}");
    }
    std::fs::rename(staging.join("bin/citrus"), &binary)?;
    let _ = std::fs::remove_dir_all(&staging);
    Ok(binary)
}

/// Move the pin to `commit` in the repository's configuration; the pool
/// should hold its builds for this machine and Linux agents.
pub fn pin(commit: &str) -> Result<String> {
    if !is_commit(commit) {
        bail!("pin a full 40-character commit, not {commit:?}");
    }
    let root = root().context("not inside a Git repository")?;
    let directory = root.join(".citrus");
    std::fs::create_dir_all(&directory)?;
    let file = directory.join("pin");
    std::fs::write(&file, format!("{commit}\n"))?;
    let held: Vec<String> = crate::pool::binaries()
        .unwrap_or_default()
        .into_iter()
        .filter(|(held, ..)| held == commit)
        .map(|(_, platform, ..)| platform)
        .collect();
    let mut missing = Vec::new();
    for wanted in [platform(), "linux-x86_64".to_owned()] {
        if !held.contains(&wanted) && !missing.contains(&wanted) {
            missing.push(wanted);
        }
    }
    let relative = file
        .strip_prefix(&root)
        .unwrap_or(&file)
        .display()
        .to_string();
    Ok(if missing.is_empty() {
        format!("{relative} pins {}", &commit[..12])
    } else {
        format!(
            "{relative} pins {}; the pool holds no build for {} (compiled on first use)",
            &commit[..12],
            missing.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warns_only_for_an_executable_descendant_of_the_global_build() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .current_dir(dir.path())
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
                .args(args)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "--allow-empty", "-qm", "global"]);
        let old = git(&["rev-parse", "HEAD"]);
        git(&["commit", "--allow-empty", "-qm", "installed"]);
        let new = git(&["rev-parse", "HEAD"]);
        let installs = dir.path().join("installs");
        let install = |commit: &str, mode| {
            let directory = installs.join(commit);
            std::fs::create_dir_all(&directory).unwrap();
            let binary = directory.join("citrus");
            std::fs::write(&binary, "").unwrap();
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(mode)).unwrap();
            binary
        };
        install(&old, 0o755);
        install(&new, 0o644);
        assert_eq!(newer_installed(dir.path(), &installs, &old), None);
        let binary = install(&new, 0o755);
        assert_eq!(newer_installed(dir.path(), &installs, &old), Some(binary));
        assert_eq!(newer_installed(dir.path(), &installs, &new), None);
    }

    #[test]
    fn reads_only_a_full_commit_pin() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join(".citrus");
        std::fs::create_dir(&directory).unwrap();
        let pin_file = directory.join("pin");
        let commit = "0123456789abcdef0123456789abcdef01234567";
        std::fs::write(&pin_file, format!("{commit}\n")).unwrap();
        assert_eq!(pinned_in(dir.path()).as_deref(), Some(commit));
        std::fs::write(&pin_file, "abc\n").unwrap();
        assert_eq!(pinned_in(dir.path()), None);
    }
}
