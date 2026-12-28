//! Repositories pin Citrus in `.citrus/pin`. Any Citrus binary finds that
//! build in the Git common directory's cache or the pool, and builds it
//! once on cache miss. `citrus self pin` changes the pinned commit.

use anyhow::{Context as _, Result, bail};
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

/// Lanes, devices and browser windows belong to the machine: every project goes by the rules of the
/// installed build. 23.12: `device run` in a checkout with an older pin took the
/// simulator lane by that build's rules: 26 of the day's 98 kernel shadow records.
/// 28.12: `browser hold` there still closed a window at its end without asking its form.
/// The board is one for all checkouts too, and asked all day: 24.12 the sessions in
/// a checkout 1156 commits behind paid 2 s of CPU for a card, not 0.03. A release
/// unit is a name in the project's configuration: that is for the pinned build.
fn of_the_machine(args: impl Iterator<Item = std::ffi::OsString>) -> bool {
    let mut args = args.skip_while(|arg| arg == "--json" || arg == "--text");
    let Some(command) = args.next() else {
        return false;
    };
    match command.to_str() {
        Some("lane" | "device" | "browser" | "works" | "tasks") => true,
        Some("work") => !args.any(|arg| arg.to_string_lossy().starts_with("--unit")),
        _ => false,
    }
}

/// Hand the command over to the pinned build unless this is it. Returns
/// only when this process should run the command itself.
pub fn handover() -> Result<()> {
    if of_the_machine(std::env::args_os().skip(1)) {
        return Ok(());
    }
    to_the_pinned()
}

/// [`handover`], whatever the command is: the installed build could not read the
/// project's configuration, the pinned one was chosen for it.
pub fn to_the_pinned() -> Result<()> {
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
