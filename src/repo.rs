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

/// The tracked files a sparse worktree leaves out. They are part of the commit all the same: a
/// pool run checks them, and a full worktree of the same tree reads them from the disk.
#[derive(Debug, Default)]
pub struct Sparse {
    root: PathBuf,
    /// Path → executable, blob.
    files: std::collections::BTreeMap<String, (bool, String)>,
    digests: std::cell::RefCell<std::collections::BTreeMap<String, [u8; 32]>>,
}

impl Sparse {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn paths(&self) -> impl Iterator<Item = &String> {
        self.files.keys()
    }

    /// Hash the blobs of `paths` in one `git cat-file`, once each.
    pub fn load<'a>(&self, paths: impl Iterator<Item = &'a str>) -> Result<()> {
        use sha2::{Digest, Sha256};
        use std::io::{BufRead, Read, Write};
        let mut known = self.digests.borrow_mut();
        let wanted: std::collections::BTreeSet<&str> = paths
            .filter_map(|path| self.files.get(path))
            .map(|(_, blob)| blob.as_str())
            .filter(|blob| !known.contains_key(*blob))
            .collect();
        if wanted.is_empty() {
            return Ok(());
        }
        let mut child = git()
            .arg("-C")
            .arg(&self.root)
            .args(["cat-file", "--batch"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .context("git cat-file")?;
        let mut stdin = child.stdin.take().context("no stdin")?;
        let mut asked = String::new();
        for blob in &wanted {
            asked.push_str(blob);
            asked.push('\n');
        }
        // Git answers while it still reads: a long list would block both sides.
        let writer = std::thread::spawn(move || stdin.write_all(asked.as_bytes()));
        let mut out = std::io::BufReader::new(child.stdout.take().context("no stdout")?);
        for blob in &wanted {
            let mut header = String::new();
            out.read_line(&mut header)?;
            let size: u64 = header
                .trim_end()
                .strip_prefix(&format!("{blob} blob "))
                .and_then(|size| size.parse().ok())
                .with_context(|| format!("git cat-file {blob}: {}", header.trim_end()))?;
            let mut digest = Sha256::new();
            let mut body = out.by_ref().take(size + 1);
            let mut left = size;
            let mut buf = [0; 65536];
            loop {
                let n = body.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                let content = usize::try_from(left).unwrap_or(usize::MAX).min(n);
                digest.update(&buf[..content]);
                left -= content as u64;
            }
            if left > 0 {
                bail!("git cat-file {blob}: cut short");
            }
            known.insert((*blob).to_owned(), digest.finalize().into());
        }
        let _ = writer.join();
        child.wait()?;
        Ok(())
    }

    /// Whether `path` is executable and the digest of its content; `load` comes first.
    pub fn content(&self, path: &str) -> Option<(bool, [u8; 32])> {
        let (executable, blob) = self.files.get(path)?;
        Some((*executable, *self.digests.borrow().get(blob)?))
    }

    pub fn text(&self, path: &str) -> Option<String> {
        let (_, blob) = self.files.get(path)?;
        let output = git()
            .arg("-C")
            .arg(&self.root)
            .args(["cat-file", "blob", blob])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }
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

    /// Tracked files a sparse worktree keeps off the disk; empty in a full one.
    pub fn sparse(&self) -> Result<Sparse> {
        let mut sparse = Sparse {
            root: self.root.clone(),
            ..Sparse::default()
        };
        let on = self
            .git(&["config", "--type=bool", "--get", "core.sparseCheckout"])
            .is_ok_and(|value| value.trim() == "true");
        if !on {
            return Ok(sparse);
        }
        let list = |flag: &str| -> Result<String> {
            let output = git()
                .arg("-C")
                .arg(&self.root)
                .args(["ls-files", flag, "-z"])
                .output()?;
            if !output.status.success() {
                bail!(
                    "git ls-files {flag} failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        };
        let skipped: std::collections::BTreeSet<String> = list("-t")?
            .split('\0')
            .filter_map(|line| line.strip_prefix("S "))
            .filter(|path| !self.root.join(path).exists())
            .map(str::to_owned)
            .collect();
        if skipped.is_empty() {
            return Ok(sparse);
        }
        for line in list("-s")?.split('\0') {
            // <mode> <blob> <stage>\t<path>; symlinks and submodules stay unknown.
            let Some((entry, path)) = line.split_once('\t') else {
                continue;
            };
            let mut entry = entry.split(' ');
            let (Some(mode), Some(blob)) = (entry.next(), entry.next()) else {
                continue;
            };
            if mode.starts_with("100") && skipped.contains(path) {
                sparse
                    .files
                    .insert(path.to_owned(), (mode == "100755", blob.to_owned()));
            }
        }
        Ok(sparse)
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
