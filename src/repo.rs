//! The Git checkout Citrus works in and the exact snapshot of its sources.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::config::Config;
use crate::manifest::Receipts;

#[derive(Debug, Clone)]
pub struct Repo {
    pub root: PathBuf,
    pub common: PathBuf,
    pub config: Config,
}

impl Repo {
    pub fn discover() -> Result<Repo> {
        Self::discover_at(Path::new("."))
    }

    pub fn discover_at(start: &Path) -> Result<Repo> {
        let root = PathBuf::from(
            git_in(start, &["rev-parse", "--show-toplevel"])
                .context("not inside a Git checkout")?,
        );
        let common = PathBuf::from(git_in(
            &root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?);
        let config = Config::default();
        Ok(Repo {
            root,
            common,
            config,
        })
    }

    pub fn git(&self, args: &[&str]) -> Result<String> {
        git_in(&self.root, args)
    }

    /// Shared by every worktree of this clone.
    pub fn state_dir(&self) -> PathBuf {
        Config::in_common(&self.common, &self.config.state.path)
    }

    pub fn receipts(&self) -> Receipts {
        Receipts {
            dir: Config::in_common(&self.common, &self.config.receipts.dir),
            max_age: self.config.receipts.max_age_days * 24 * 60 * 60,
        }
    }

    pub fn log_dir(&self) -> PathBuf {
        match &self.config.log_dir {
            Some(dir) => self.root.join(dir),
            None => self.common.join("citrus/logs"),
        }
    }

    pub fn branch(&self) -> String {
        self.git(&["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|_| "?".into())
    }

    /// The clone's own checkout while it has others: nobody's task, so it is on
    /// whatever commit it was last left at. A clone without worktrees has no other
    /// place to work from and is not one.
    pub fn is_main_checkout(&self) -> Result<bool> {
        let own = PathBuf::from(self.git(&["rev-parse", "--absolute-git-dir"])?);
        if own.canonicalize()? != self.common.canonicalize()? {
            return Ok(false);
        }
        let list = self.git(&["worktree", "list", "--porcelain"])?;
        let live = list
            .split("\n\n")
            .filter(|entry| !entry.lines().any(|line| line.starts_with("prunable")))
            .count();
        Ok(live > 1)
    }

    /// Whether `commit` is HEAD or in its history; None when this clone does not have it.
    pub fn contains(&self, commit: &str) -> Result<Option<bool>> {
        let status = git()
            .arg("-C")
            .arg(&self.root)
            .args(["merge-base", "--is-ancestor", commit, "HEAD"])
            .stderr(std::process::Stdio::null())
            .status()?;
        Ok(match status.code() {
            Some(0) => Some(true),
            Some(1) => Some(false),
            _ => None,
        })
    }

    pub fn head(&self) -> String {
        self.git(&["rev-parse", "--short", "HEAD"])
            .unwrap_or_else(|_| "?".into())
    }

    /// Tracked and untracked, non-ignored files that exist on disk, sorted.
    /// Files plus submodule paths (gitlinks): what a declared glob may name.
    pub fn paths(&self) -> Result<Vec<String>> {
        let mut paths = self.files()?;
        let listing = self.git(&["ls-files", "--stage"])?;
        paths.extend(listing.lines().filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            meta.starts_with("160000 ").then(|| path.to_owned())
        }));
        paths.sort();
        paths.dedup();
        Ok(paths)
    }

    pub fn files(&self) -> Result<Vec<String>> {
        let output = git()
            .arg("-C")
            .arg(&self.root)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .output()?;
        if !output.status.success() {
            bail!(
                "git ls-files failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let mut files: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter(|path| !path.is_empty() && self.root.join(path).is_file())
            .map(str::to_owned)
            .collect();
        files.sort();
        files.dedup();
        Ok(files)
    }

    /// Git tree id of the working tree as it is now: committed, modified and
    /// untracked non-ignored files. Equal ids mean byte-identical sources.
    pub fn snapshot(&self) -> Result<String> {
        let dir = self.state_dir().join("tmp");
        private_dir(&dir)?;
        // Batches of one agent share the mirror's Git directory: the name
        // carries the tree and a random part besides the pid.
        let index = dir.join(format!(
            "index-{}-{}-{}",
            crate::exec::unique(),
            crate::manifest::now(),
            short_path_hash(&self.root)
        ));
        let current = PathBuf::from(self.git(&[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "index",
        ])?);
        if current.exists() {
            fs::copy(&current, &index)?;
        }
        let run = |args: &[&str]| -> Result<String> {
            let output = git()
                .arg("-C")
                .arg(&self.root)
                .args(args)
                .env("GIT_INDEX_FILE", &index)
                .output()?;
            if !output.status.success() {
                bail!(
                    "git {} failed: {}",
                    args.join(" "),
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
        };
        let result = run(&["add", "-A", "--", "."]).and_then(|_| run(&["write-tree"]));
        let _ = fs::remove_file(&index);
        result
    }

    /// Paths that differ between two snapshots.
    pub fn changed_between(&self, old: &str, new: &str) -> Vec<String> {
        self.git(&["diff", "--name-only", old, new])
            .map(|out| out.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }
}

/// Create `path` and missing parents readable by the owner only: logs and
/// state may hold command output, and tools often refuse group-readable state.
/// `git` for Citrus's own questions. With CITRUS_GIT_DIR set (a snapshot
/// recorded outside the tree, as on a builder), Citrus reads that repository
/// while the programs its checks run still see no Git checkout.
pub fn git() -> Command {
    let mut command = Command::new("git");
    if let Some(dir) = std::env::var_os("CITRUS_GIT_DIR").filter(|dir| !dir.is_empty()) {
        command.env("GIT_DIR", dir);
    }
    command
}

pub fn private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .map_err(|error| anyhow::anyhow!("create {}: {error}", path.display()))
}

fn git_in(dir: &Path, args: &[&str]) -> Result<String> {
    let output = git().arg("-C").arg(dir).args(args).output()?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// A short stable name for a path (temporary files of different trees).
pub fn short_path_hash(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(path.to_string_lossy().as_bytes())[..4])
}

/// The GitHub CLI: `CITRUS_GH`, or the first in `PATH` and where installers put it. The queue
/// processor inherits the environment of whoever started it, and a launchd job has only
/// `/usr/bin:/bin` (25.12: such a processor failed every waiting PR, three times in a night).
pub fn gh() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("CITRUS_GH").filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        anyhow::ensure!(
            path.is_file(),
            "no GitHub CLI at CITRUS_GH={}",
            path.display()
        );
        return Ok(path);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from))
        .map(|dir| dir.join("gh"))
        .find(|gh| gh.is_file())
        .context("no GitHub CLI (gh) in PATH, /opt/homebrew/bin, /usr/local/bin or /usr/bin")
}
