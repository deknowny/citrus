//! Task worktrees: creation, a registry, and the garbage collector.
//!
//! `create` makes `<parent>/<repo>-wt/<task>` on a new branch and records it in
//! `~/.local/state/citrus/worktrees.jsonl`. `list` shows registered and other
//! agent worktrees with a state. `gc` removes the finished ones, a port of
//! `worktree-gc.py`; nothing unsaved is ever lost (OD-040). A worktree goes only when:
//!
//! - it is an agent worktree (`~/Code/<x>-wt/<y>` or `~/.codex/worktrees/...`),
//!   not locked or prunable;
//! - its branch is merged (HEAD in origin's default branch, or every commit
//!   patch-equivalent there) or its PR is merged/closed on GitHub;
//! - nothing is uncommitted or untracked (submodules included) and every
//!   commit is on a remote or already in the default branch;
//! - no process has its cwd inside, no tmux pane is inside, no tmux session
//!   name matches it, and git has not touched it for 2 hours.

#![allow(dead_code)]

use crate::error::{Context as _, Result, bail};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const IDLE_SECS: f64 = 2.0 * 3600.0;
const FRESH_SECS: f64 = 24.0 * 3600.0;

/// A created (or reused) task worktree.
#[derive(Debug, Clone)]
pub struct NewWorktree {
    pub path: PathBuf,
    pub branch: String,
    pub reused: bool,
}

/// One worktree of the registry or found on the machine.
#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub repo: PathBuf,
    pub branch: String,
    pub task: String,
    pub created: f64,
    pub size_bytes: Option<u64>,
    pub state: String,
}

/// What `gc` did.
#[derive(Debug, Default, Clone)]
pub struct GcReport {
    /// path, branch, why, MB
    pub removed: Vec<(PathBuf, String, String, u64)>,
    /// path, branch, why
    pub held: Vec<(PathBuf, String, String)>,
    pub free_gib: f64,
}

// ---------------------------------------------------------------- helpers

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn state_dir() -> PathBuf {
    home().join(".local/state/citrus")
}

fn registry_path() -> PathBuf {
    state_dir().join("worktrees.jsonl")
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn mtime_secs(p: &Path) -> Option<f64> {
    let m = fs::metadata(p).ok()?.modified().ok()?;
    Some(m.duration_since(UNIX_EPOCH).ok()?.as_secs_f64())
}

/// Stdout of a command that succeeded, `None` for any failure.
fn run(prog: &str, args: &[&str], cwd: Option<&Path>) -> Option<String> {
    let mut c = Command::new(prog);
    c.args(args).stdin(std::process::Stdio::null());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let out = c.output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Stdout of `git -C dir args`, `None` when git fails.
fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let d = dir.to_string_lossy();
    let mut full = vec!["-C", d.as_ref()];
    full.extend_from_slice(args);
    run("git", &full, None)
}

/// Like [`git`], with git's own message in the error.
fn git_try(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn inside(c: &str, p: &str) -> bool {
    c == p || (c.starts_with(p) && c[p.len()..].starts_with('/'))
}

/// One block of `git worktree list --porcelain`.
#[derive(Debug, PartialEq, Default)]
struct Block {
    path: String,
    branch: String,
    locked: bool,
    prunable: bool,
}

/// The linked worktrees (the first block is the main checkout and is skipped).
fn parse_porcelain(listing: &str, skip_main: bool) -> Vec<Block> {
    let mut blocks: Vec<&str> = listing
        .trim()
        .split("\n\n")
        .filter(|b| !b.is_empty())
        .collect();
    if skip_main && !blocks.is_empty() {
        blocks.remove(0);
    }
    blocks
        .into_iter()
        .map(|b| {
            let mut f = Block::default();
            for line in b.lines() {
                let (k, v) = line.split_once(' ').unwrap_or((line, ""));
                match k {
                    "worktree" => f.path = v.to_string(),
                    "branch" => f.branch = v.strip_prefix("refs/heads/").unwrap_or(v).to_string(),
                    "locked" => f.locked = true,
                    "prunable" => f.prunable = true,
                    _ => {}
                }
            }
            f
        })
        .collect()
}

/// `<home>/Code/<x>-wt/<y>` or `<home>/.codex/worktrees/<anything>`.
fn is_agent_path(home: &str, path: &str) -> bool {
    let Some(rest) = path.strip_prefix(home).and_then(|r| r.strip_prefix('/')) else {
        return false;
    };
    if let Some(r) = rest.strip_prefix(".codex/worktrees/") {
        return !r.is_empty();
    }
    let Some(r) = rest.strip_prefix("Code/") else {
        return false;
    };
    let mut it = r.split('/');
    let (Some(x), Some(y), None) = (it.next(), it.next(), it.next()) else {
        return false;
    };
    x.len() > 3 && x.ends_with("-wt") && !y.is_empty()
}

/// Every cherry line is `-`: all patches are already in the base (and there is at least one).
fn cherry_all_in_base(cherry: &str) -> bool {
    !cherry.trim().is_empty() && cherry.lines().all(|l| l.starts_with('-'))
}

/// Some cherry line is `+`: a patch the base does not have.
fn cherry_has_new(cherry: &str) -> bool {
    cherry.lines().any(|l| l.starts_with('+'))
}

/// tmux session names as tags: `opus-foo` -> `foo`.
fn session_tags(sessions: &HashSet<String>) -> Vec<String> {
    sessions
        .iter()
        .map(|s| s.strip_prefix("opus-").unwrap_or(s).to_string())
        .collect()
}

/// A session tag names this worktree (by dir name or branch, either direction).
fn tag_matches(tags: &[String], name: &str, branch: &str) -> bool {
    tags.iter().any(|t| {
        !t.is_empty()
            && (name.contains(t.as_str()) || branch.contains(t.as_str()) || t.contains(name))
    })
}

/// `owner/repo` from a GitHub remote url (repo stops at the first `.`).
fn github_slug(url: &str) -> Option<String> {
    let i = url.find("github.com")? + "github.com".len();
    let rest = url[i..].strip_prefix(['/', ':'])?;
    let (owner, tail) = rest.split_once('/')?;
    let repo: String = tail
        .chars()
        .take_while(|c| *c != '/' && *c != '.')
        .collect();
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

fn stamp() -> String {
    // SAFETY: plain libc time calls on local buffers.
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        let mut buf = [0u8; 64];
        let n = libc::strftime(
            buf.as_mut_ptr().cast::<libc::c_char>(),
            buf.len(),
            c"%Y-%m-%d %H:%M".as_ptr(),
            &tm,
        );
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

fn free_gib(dir: &Path) -> f64 {
    let Ok(c) = std::ffi::CString::new(dir.to_string_lossy().as_bytes()) else {
        return 0.0;
    };
    // SAFETY: statvfs fills a zeroed struct for a valid C string.
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c.as_ptr(), &mut st) != 0 {
            return 0.0;
        }
        (st.f_bavail as f64) * (st.f_frsize as f64) / (1u64 << 30) as f64
    }
}

fn try_lock(path: &Path) -> Option<File> {
    fs::create_dir_all(path.parent()?).ok()?;
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .ok()?;
    // SAFETY: flock on an fd we own.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f)
}

fn du_kb(path: &Path) -> Option<u64> {
    let out = run("du", &["-xsk", &path.to_string_lossy()], None)?;
    out.split_whitespace().next()?.parse().ok()
}

// --------------------------------------------------------------- registry

fn read_registry() -> Vec<Entry> {
    let Ok(text) = fs::read_to_string(registry_path()) else {
        return Vec::new();
    };
    let mut by_path: BTreeMap<String, Entry> = BTreeMap::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let path = s("path");
        if path.is_empty() {
            continue;
        }
        by_path.insert(
            path.clone(),
            Entry {
                path: PathBuf::from(&path),
                repo: PathBuf::from(s("repo")),
                branch: s("branch"),
                task: s("task"),
                created: v.get("created").and_then(Value::as_f64).unwrap_or(0.0),
                size_bytes: None,
                state: String::new(),
            },
        );
    }
    by_path.into_values().filter(|e| e.path.exists()).collect()
}

fn register(path: &Path, repo: &Path, branch: &str, task: &str) -> Result<()> {
    if read_registry().iter().any(|e| e.path == path) {
        return Ok(());
    }
    fs::create_dir_all(state_dir()).context("create state dir")?;
    let row = json!({
        "path": path.to_string_lossy(),
        "repo": repo.to_string_lossy(),
        "branch": branch,
        "task": task,
        "created": now_secs(),
    });
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(registry_path())
        .context("open registry")?;
    writeln!(f, "{row}").context("write registry")
}

/// Drop one path from the registry (rewrite without it).
fn unregister(path: &Path) {
    let reg = registry_path();
    let Ok(text) = fs::read_to_string(&reg) else {
        return;
    };
    let p = path.to_string_lossy();
    let keep: Vec<&str> = text
        .lines()
        .filter(|l| {
            serde_json::from_str::<Value>(l)
                .ok()
                .and_then(|v| v.get("path").and_then(Value::as_str).map(|s| s != p))
                .unwrap_or(true)
        })
        .collect();
    let mut out = keep.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    let _ = fs::write(&reg, out);
}

// ----------------------------------------------------------------- create

/// Create (or reuse) the task worktree of the repository at `repo_root`:
/// `<parent of repo_root>/<repo dir name>-wt/<task>`, new branch `branch` from `base`
/// (default: origin's default branch), after `git fetch -q origin`. An existing
/// worktree of this repo at the path is reused. An existing local `branch` is
/// checked out instead of created. Then `.citrus/worktree-setup` (if executable)
/// runs inside, and the worktree is recorded in the registry.
pub fn create(
    repo_root: &Path,
    task: &str,
    branch: &str,
    base: Option<&str>,
    sparse: Option<&str>,
) -> Result<NewWorktree> {
    if task.is_empty() || task.contains('/') || task == ".." || task == "." || task.starts_with('-')
    {
        bail!("bad task name {task:?}");
    }
    if branch.is_empty() || branch.starts_with('-') {
        bail!("bad branch name {branch:?}");
    }
    let name = repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .context("repo root has no directory name")?;
    let parent = repo_root.parent().context("repo root has no parent")?;
    let path = parent.join(format!("{name}-wt")).join(task);

    let listing = git_try(repo_root, &["worktree", "list", "--porcelain"])?;
    let want = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let known = parse_porcelain(&listing, false).into_iter().any(|b| {
        let p = PathBuf::from(&b.path);
        fs::canonicalize(&p).unwrap_or(p) == want
    });
    if known && path.exists() {
        let b = git(&path, &["symbolic-ref", "-q", "--short", "HEAD"])
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| branch.to_string());
        register(&path, repo_root, &b, task)?;
        return Ok(NewWorktree {
            path,
            branch: b,
            reused: true,
        });
    }

    git_try(repo_root, &["fetch", "-q", "origin"])?;
    let base = match base {
        Some(b) => b.to_string(),
        None => git(
            repo_root,
            &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "origin/main".to_string()),
    };
    let exists = git(
        repo_root,
        &[
            "rev-parse",
            "-q",
            "--verify",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_some();
    let p = path.to_string_lossy().into_owned();
    // `.citrus/worktree-sparse` at the start point: git sparse patterns (--no-cone) the task
    // checkout starts with, so left-out trees are never written (telenok-android: no jni).
    let start = if exists {
        branch.to_string()
    } else {
        base.clone()
    };
    let patterns: Vec<String> = if sparse == Some("full") {
        Vec::new()
    } else {
        git(
            repo_root,
            &["show", &format!("{start}:.citrus/worktree-sparse")],
        )
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
    };
    let no_checkout: &[&str] = if patterns.is_empty() {
        &[]
    } else {
        &["--no-checkout"]
    };
    if exists {
        let mut args = vec!["worktree", "add"];
        args.extend_from_slice(no_checkout);
        args.extend([p.as_str(), branch]);
        git_try(repo_root, &args)?;
    } else {
        let mut args = vec!["worktree", "add"];
        args.extend_from_slice(no_checkout);
        args.extend(["-b", branch, p.as_str(), base.as_str()]);
        git_try(repo_root, &args)?;
    }
    if !patterns.is_empty() {
        let mut args = vec!["sparse-checkout", "set", "--no-cone"];
        args.extend(patterns.iter().map(String::as_str));
        git_try(&path, &args)?;
        git_try(&path, &["checkout", branch])?;
    }

    let setup = path.join(".citrus/worktree-setup");
    let executable = fs::metadata(&setup)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false);
    if executable {
        let out = Command::new(&setup)
            .current_dir(&path)
            .env("CITRUS_WORKTREE_SPARSE", sparse.unwrap_or("default"))
            .env("CITRUS_WORKTREE_SOURCE", repo_root)
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("run {}", setup.display()))?;
        if !out.status.success() {
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            let lines: Vec<&str> = text.lines().collect();
            let tail = lines[lines.len().saturating_sub(20)..].join("\n");
            bail!("worktree-setup failed ({}):\n{tail}", out.status);
        }
    }
    register(&path, repo_root, branch, task)?;
    Ok(NewWorktree {
        path,
        branch: branch.to_string(),
        reused: false,
    })
}

// ------------------------------------------------------------ live / scan

/// Process cwds and tmux panes/sessions: what is in use right now.
struct Live {
    cwds: Vec<String>,
    tags: Vec<String>,
}

fn live_paths() -> Live {
    let mut cwds = Vec::new();
    if let Some(out) = run("lsof", &["-d", "cwd", "-Fn"], None) {
        cwds.extend(
            out.lines()
                .filter_map(|l| l.strip_prefix("n/").map(|r| format!("/{r}"))),
        );
    }
    let mut names = HashSet::new();
    if let Some(out) = run(
        "tmux",
        &[
            "list-panes",
            "-a",
            "-F",
            "#{session_name}\t#{pane_current_path}",
        ],
        None,
    ) {
        for line in out.lines() {
            if let Some((s, c)) = line.split_once('\t') {
                names.insert(s.to_string());
                cwds.push(c.to_string());
            }
        }
    }
    Live {
        cwds,
        tags: session_tags(&names),
    }
}

/// Per-repo facts, computed lazily.
struct RepoCtx {
    repo: PathBuf,
    head: String,
    closed: Option<HashSet<String>>,
}

impl RepoCtx {
    /// `None` when origin's default branch does not resolve.
    fn new(repo: &Path, fetch: bool) -> Option<RepoCtx> {
        if fetch {
            git(repo, &["fetch", "-q", "origin"]);
        }
        let head = git(
            repo,
            &["symbolic-ref", "-q", "--short", "refs/remotes/origin/HEAD"],
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "origin/main".to_string());
        git(repo, &["rev-parse", "-q", "--verify", &head])?;
        Some(RepoCtx {
            repo: repo.to_path_buf(),
            head,
            closed: None,
        })
    }

    /// Branches with a PR and no PR still open.
    fn closed(&mut self) -> &HashSet<String> {
        if self.closed.is_none() {
            let set = closed_prs(&self.repo);
            self.closed = Some(set);
        }
        self.closed.as_ref().unwrap()
    }
}

fn closed_prs(repo: &Path) -> HashSet<String> {
    let url = git(repo, &["remote", "get-url", "origin"]).unwrap_or_default();
    let Some(slug) = github_slug(url.trim()) else {
        return HashSet::new();
    };
    let Ok(gh) = crate::repo::gh() else {
        return HashSet::new();
    };
    let Some(out) = run(
        &gh.to_string_lossy(),
        &[
            "pr",
            "list",
            "-R",
            &slug,
            "--state",
            "all",
            "--limit",
            "1000",
            "--json",
            "headRefName,state",
        ],
        None,
    ) else {
        return HashSet::new();
    };
    let Ok(Value::Array(prs)) = serde_json::from_str::<Value>(&out) else {
        return HashSet::new();
    };
    let mut states: HashMap<String, HashSet<String>> = HashMap::new();
    for pr in prs {
        let b = pr.get("headRefName").and_then(Value::as_str).unwrap_or("");
        let s = pr.get("state").and_then(Value::as_str).unwrap_or("");
        states
            .entry(b.to_string())
            .or_default()
            .insert(s.to_string());
    }
    states
        .into_iter()
        .filter(|(_, s)| !s.contains("OPEN"))
        .map(|(b, _)| b)
        .collect()
}

/// Why the worktree's work is done, if it is.
fn finished(path: &Path, ctx: &mut RepoCtx, branch: &str) -> Option<&'static str> {
    if git(path, &["merge-base", "--is-ancestor", "HEAD", &ctx.head]).is_some() {
        return Some("merged");
    }
    if let Some(c) = git(path, &["cherry", &ctx.head, "HEAD"])
        && cherry_all_in_base(&c)
    {
        return Some("merged (patches in main)");
    }
    if !branch.is_empty() && ctx.closed().contains(branch) {
        return Some("PR merged/closed");
    }
    None
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Saved {
    No,
    Yes,
    Submodules,
}

/// Nothing uncommitted, nothing only local (submodules too).
fn saved(path: &Path, base: &str) -> Saved {
    let status = git(
        path,
        &[
            "status",
            "--porcelain",
            "--ignore-submodules=none",
            "--untracked-files=all",
        ],
    );
    if status.as_deref() != Some("") {
        return Saved::No;
    }
    let Some(unpushed) = git(path, &["rev-list", "HEAD", "--not", "--remotes"]) else {
        return Saved::No;
    };
    if !unpushed.trim().is_empty() {
        let cherry = git(path, &["cherry", base, "HEAD"]).unwrap_or_default();
        if cherry_has_new(&cherry) {
            return Saved::No;
        }
    }
    if path.join(".gitmodules").exists() {
        let sub = git(
            path,
            &[
                "submodule",
                "foreach",
                "--quiet",
                "--recursive",
                "git status --porcelain --untracked-files=all; git rev-list HEAD --not --remotes",
            ],
        );
        return match sub {
            Some(s) if s.trim().is_empty() => Saved::Submodules,
            _ => Saved::No,
        };
    }
    Saved::Yes
}

fn touched(path: &Path) -> f64 {
    let gd = git(path, &["rev-parse", "--absolute-git-dir"]).map(|s| PathBuf::from(s.trim()));
    let Some(gd) = gd else { return 0.0 };
    ["HEAD", "index"]
        .iter()
        .filter_map(|x| mtime_secs(&gd.join(x)))
        .fold(0.0, f64::max)
}

enum Class {
    Active,
    Open,
    Finished { why: &'static str, saved: Saved },
}

fn classify(path: &Path, branch: &str, ctx: &mut RepoCtx, live: &Live, now: f64) -> Class {
    let p = path.to_string_lossy();
    if live.cwds.iter().any(|c| inside(c, &p)) {
        return Class::Active;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if tag_matches(&live.tags, name, branch) {
        return Class::Active;
    }
    let t = touched(path);
    if now - t < IDLE_SECS {
        return Class::Active;
    }
    let Some(why) = finished(path, ctx, branch) else {
        return Class::Open;
    };
    // A fresh worktree of main with no commit yet looks "merged": wait a day for it.
    if why == "merged"
        && !ctx.closed().contains(branch)
        && now - t < FRESH_SECS
        && git(
            &ctx.repo,
            &[
                "rev-parse",
                "-q",
                "--verify",
                &format!("refs/remotes/origin/{branch}"),
            ],
        )
        .is_none()
    {
        return Class::Open;
    }
    let head = ctx.head.clone();
    Class::Finished {
        why,
        saved: saved(path, &head),
    }
}

/// Repositories `~/Code/*/.git` (directories only, sorted).
fn repos() -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(home().join("Code")) else {
        return Vec::new();
    };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join(".git").is_dir())
        .collect();
    v.sort();
    v
}

/// Agent worktrees of a repo: (path, branch), skipping locked/prunable/missing.
fn agent_worktrees(repo: &Path) -> Vec<(PathBuf, String)> {
    let Some(listing) = git(repo, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    let h = home().to_string_lossy().into_owned();
    parse_porcelain(&listing, true)
        .into_iter()
        .filter(|b| !b.path.is_empty() && !b.locked && !b.prunable)
        .filter(|b| Path::new(&b.path).is_dir() && is_agent_path(&h, &b.path))
        .map(|b| (PathBuf::from(b.path), b.branch))
        .collect()
}

// ------------------------------------------------------------------- list

/// Registered worktrees plus every other agent worktree found, with state:
/// `active`, `finished` (gc removes it), `unsaved` (finished, holds work), `open`.
pub fn list(with_size: bool) -> Result<Vec<Entry>> {
    let live = live_paths();
    let now = now_secs();
    let mut cands: Vec<Entry> = read_registry();
    let mut seen: HashSet<PathBuf> = cands.iter().map(|e| e.path.clone()).collect();
    for repo in repos() {
        for (path, branch) in agent_worktrees(&repo) {
            if seen.insert(path.clone()) {
                let task = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string();
                let created = mtime_secs(&path).unwrap_or(0.0);
                cands.push(Entry {
                    path,
                    repo: repo.clone(),
                    branch,
                    task,
                    created,
                    size_bytes: None,
                    state: String::new(),
                });
            }
        }
    }
    let mut ctxs: HashMap<PathBuf, Option<RepoCtx>> = HashMap::new();
    for e in &mut cands {
        let ctx = ctxs
            .entry(e.repo.clone())
            .or_insert_with(|| RepoCtx::new(&e.repo, false));
        e.state = match ctx {
            None => "open".to_string(),
            Some(ctx) => match classify(&e.path, &e.branch, ctx, &live, now) {
                Class::Active => "active",
                Class::Open => "open",
                Class::Finished {
                    saved: Saved::No, ..
                } => "unsaved",
                Class::Finished { .. } => "finished",
            }
            .to_string(),
        };
        if with_size {
            e.size_bytes = du_kb(&e.path).map(|k| k * 1024);
        }
    }
    cands.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(cands)
}

// --------------------------------------------------------------------- gc

fn append_tsv(path: &Path, text: &str) {
    if let Some(d) = path.parent() {
        let _ = fs::create_dir_all(d);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(text.as_bytes());
    }
}

/// Remove finished worktrees whose work is saved. `dry` removes nothing.
pub fn gc(dry: bool) -> Result<GcReport> {
    let mut report = GcReport {
        free_gib: free_gib(&home()),
        ..GcReport::default()
    };
    let sd = state_dir();
    let Some(_lock) = try_lock(&sd.join("worktree-gc.lock")) else {
        return Ok(report);
    };
    let live = live_paths();
    let now = now_secs();
    // Shadow of the kernel's cleanup rule: (worktree, removed here, by the kernel).
    let mut shadow: Vec<(String, bool, bool)> = Vec::new();
    for repo in repos() {
        let wts = agent_worktrees(&repo);
        if wts.is_empty() {
            continue;
        }
        let Some(mut ctx) = RepoCtx::new(&repo, true) else {
            continue;
        };
        for (path, branch) in wts {
            let class = classify(&path, &branch, &mut ctx, &live, now);
            let (ended, unsaved) = match &class {
                Class::Finished { saved, .. } => (true, *saved == Saved::No),
                _ => (false, false),
            };
            let idle = ((now - touched(&path)).max(0.0) * 1000.0) as i64;
            shadow.push((
                path.to_string_lossy().into_owned(),
                ended && !unsaved,
                crate::kernel::asks::removes_worktree(ended, unsaved, idle),
            ));
            let (why, ok) = match class {
                Class::Finished { why, saved } => (why, saved),
                _ => continue,
            };
            let label = if branch.is_empty() {
                "detached".to_string()
            } else {
                branch.clone()
            };
            if ok == Saved::No {
                report.held.push((path, label, why.to_string()));
                continue;
            }
            let mb = du_kb(&path).unwrap_or(0) >> 10;
            if dry {
                report.removed.push((path, label, why.to_string(), mb));
                continue;
            }
            let p = path.to_string_lossy().into_owned();
            let mut args = vec!["worktree", "remove"];
            if ok == Saved::Submodules {
                args.push("--force");
            }
            args.push(&p);
            if git(&repo, &args).is_none() || path.exists() {
                continue;
            }
            unregister(&path);
            let row = format!("{}\t{}\t{}\t{}\t{} MB\n", stamp(), p, label, why, mb);
            append_tsv(&sd.join("worktree-gc.removed.tsv"), &row);
            let owner = home().join("garvis-owner/codex-tasks");
            if owner.is_dir() {
                append_tsv(&owner.join("worktree-gc.removed.tsv"), &row);
            }
            report.removed.push((path, label, why.to_string(), mb));
        }
    }
    if !dry && !shadow.is_empty() {
        let removed = |kernel: bool| -> Vec<&str> {
            shadow
                .iter()
                .filter(|row| if kernel { row.2 } else { row.1 })
                .map(|row| row.0.as_str())
                .collect()
        };
        crate::shadow::record(
            "cleanup",
            &serde_json::json!(removed(false)),
            &serde_json::json!(removed(true)),
            None,
            serde_json::json!({"worktrees": shadow.len()}),
        );
    }
    let kept: String = report
        .held
        .iter()
        .map(|(p, b, w)| format!("{}\t{}\t{}\tuncommitted/unpushed work\n", p.display(), b, w))
        .collect();
    let _ = fs::create_dir_all(&sd);
    let _ = fs::write(sd.join("worktree-gc.kept.tsv"), kept);
    report.free_gib = free_gib(&home());
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_skips_main_and_reads_flags() {
        let l = "worktree /h/Code/r\nHEAD aaa\nbranch refs/heads/main\n\n\
                 worktree /h/Code/r-wt/a\nHEAD bbb\nbranch refs/heads/claude-a\n\n\
                 worktree /h/Code/r-wt/b\nHEAD ccc\ndetached\nlocked why not\n\n\
                 worktree /h/Code/r-wt/c\nHEAD ddd\nbranch refs/heads/c\nprunable gone\n";
        let b = parse_porcelain(l, true);
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].path, "/h/Code/r-wt/a");
        assert_eq!(b[0].branch, "claude-a");
        assert!(b[1].locked && b[1].branch.is_empty());
        assert!(b[2].prunable);
        assert_eq!(parse_porcelain(l, false).len(), 4);
        assert!(parse_porcelain("", true).is_empty());
    }

    #[test]
    fn agent_path_rule() {
        let h = "/Users/me";
        assert!(is_agent_path(h, "/Users/me/Code/garvis-wt/task"));
        assert!(is_agent_path(h, "/Users/me/.codex/worktrees/ab/garvis"));
        assert!(!is_agent_path(h, "/Users/me/Code/garvis"));
        assert!(!is_agent_path(h, "/Users/me/Code/garvis-wt"));
        assert!(!is_agent_path(h, "/Users/me/Code/garvis-wt/a/b"));
        assert!(!is_agent_path(h, "/Users/me/Code/garvis/x"));
        assert!(!is_agent_path(h, "/Users/me/Code/-wt/x"));
        assert!(!is_agent_path(h, "/Users/me/.codex/worktrees/"));
        assert!(!is_agent_path(h, "/Users/me/Code/garvis.citrus-queue/x"));
        assert!(!is_agent_path(h, "/Users/mex/Code/garvis-wt/x"));
    }

    #[test]
    fn cherry_logic() {
        assert!(cherry_all_in_base("- aaa\n- bbb\n"));
        assert!(!cherry_all_in_base(""));
        assert!(!cherry_all_in_base("- aaa\n+ bbb\n"));
        assert!(cherry_has_new("- aaa\n+ bbb\n"));
        assert!(!cherry_has_new("- aaa\n"));
        assert!(!cherry_has_new(""));
    }

    #[test]
    fn tmux_tags() {
        let s: HashSet<String> = ["opus-parity".to_string(), "main".to_string()].into();
        let mut tags = session_tags(&s);
        tags.sort();
        assert_eq!(tags, vec!["main".to_string(), "parity".to_string()]);
        let tags = vec!["parity".to_string()];
        assert!(tag_matches(&tags, "parity-ios", "x"));
        assert!(tag_matches(&tags, "z", "claude-parity"));
        assert!(tag_matches(
            &["device-pool-long".to_string()],
            "device-pool",
            "b"
        ));
        assert!(!tag_matches(&tags, "other", "claude-other"));
        assert!(!tag_matches(&["".to_string()], "other", "b"));
    }

    #[test]
    fn inside_and_slug() {
        assert!(inside("/a/b", "/a/b"));
        assert!(inside("/a/b/c", "/a/b"));
        assert!(!inside("/a/bc", "/a/b"));
        assert_eq!(
            github_slug("git@github.com:deknowny/garvis.git").as_deref(),
            Some("deknowny/garvis")
        );
        assert_eq!(
            github_slug("https://github.com/deknowny/citrus").as_deref(),
            Some("deknowny/citrus")
        );
        assert_eq!(github_slug("https://example.com/x/y"), None);
    }
}
