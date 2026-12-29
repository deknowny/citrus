//! Declared checks (from `citrus.ci`), their input globs and input fingerprints.
//!
//! The fingerprint and receipt formats are specified in `docs/manifest.md`, so
//! other tools of a project can produce and reuse the same receipts.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone)]
pub struct Target {
    /// Its qualified name in the configuration (`clyer.bot`).
    pub name: String,
    /// Checks it runs instead of when the change goes beyond one of them.
    pub replaces: Vec<String>,
    pub description: Option<String>,
    pub inputs: Vec<String>,
    pub extra_inputs: Vec<String>,
    /// Files a pool run brings back (`#[outputs]`).
    pub outputs: Vec<String>,
    pub cache: bool,
    /// Resource classes the project's scheduler gives this target (free-form for Citrus).
    pub resources: Vec<String>,
    /// Project-specific data (`meta = { … }`), kept as written.
    pub extensions: BTreeMap<String, serde_json::Value>,
    /// Extra environment of its steps.
    pub env: BTreeMap<String, String>,
    /// Steps declared in `citrus.ci`; empty means `run.local` (`make <target>`).
    pub steps: Vec<crate::model::Step>,
    /// The group it is declared in, and whether it narrows the group's paths.
    pub group: Option<String>,
    pub narrows: bool,
    /// Groups whose paths select it too.
    pub via: Vec<String>,
    /// `file:line` of the declaration in `citrus.ci`.
    pub source: Option<String>,
    /// Profiles it belongs to; empty: all.
    pub profiles: Vec<String>,
    /// Checks that already run this one.
    pub covered_by: Vec<String>,
    /// Plan-time condition.
    pub when: Option<crate::model::Cond>,
    /// Order of declaration in `citrus.ci`: plans list checks in this order.
    pub position: usize,
    owned: GlobList,
    extra: GlobList,
    /// What its Make recipes read and its Cargo commands build (see `follows`).
    followed: GlobList,
    /// Its Cargo-inferred inputs (in `follows`) are what selects it.
    pub selected_by_follows: bool,
}

/// Globs in order; `!glob` removes matches of the globs before it, and the
/// last glob that matches a path decides (like `.gitignore`).
#[derive(Debug, Clone, Default)]
pub struct GlobList {
    globs: Vec<(bool, Glob)>,
    /// The lock packages the Cargo closures in the list reach (see `lock`);
    /// when set, `Cargo.lock` selects by them instead of as a plain file.
    lock_reach: Option<std::collections::BTreeSet<String>>,
}

impl GlobList {
    pub fn new(patterns: &[String]) -> Result<GlobList> {
        let mut reach: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut found = false;
        let mut plain: Vec<&String> = Vec::new();
        for pattern in patterns {
            if let Some(names) = pattern.strip_prefix(crate::lock::MARKER) {
                found = true;
                reach.extend(
                    names
                        .split(',')
                        .filter(|name| !name.is_empty())
                        .map(str::to_owned),
                );
            } else {
                plain.push(pattern);
            }
        }
        let globs = plain
            .into_iter()
            // The whole lock file is replaced by the packages that matter.
            .filter(|pattern| !(found && pattern.as_str() == "Cargo.lock"))
            .map(|pattern| match pattern.strip_prefix('!') {
                Some(rest) => Ok((false, Glob::new(rest)?)),
                None => Ok((true, Glob::new(pattern)?)),
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(GlobList {
            globs,
            lock_reach: found.then_some(reach),
        })
    }

    /// Files by name only: what a fingerprint hashes.
    pub fn matches(&self, path: &str) -> bool {
        self.globs
            .iter()
            .rev()
            .find(|(_, glob)| glob.matches(path))
            .is_some_and(|(include, _)| *include)
    }

    /// What a change selects by: the files, and `Cargo.lock` when a package
    /// this list's crates reach changed in it.
    pub fn selects(&self, path: &str) -> bool {
        self.matches(path)
            || (path == "Cargo.lock" && self.lock_reach.as_ref().is_some_and(crate::lock::relevant))
    }

    pub fn lock_reach(&self) -> Option<&std::collections::BTreeSet<String>> {
        self.lock_reach.as_ref()
    }
}

/// The globs without the lock markers (those are derived, not declared).
fn without_markers(globs: &[String]) -> Vec<String> {
    globs
        .iter()
        .filter(|glob| !glob.starts_with(crate::lock::MARKER))
        .cloned()
        .collect()
}

impl Target {
    /// A check declared in `citrus.ci`.
    pub fn declared(check: &crate::model::Check, source: String) -> Result<Target> {
        let owned = GlobList::new(&check.owns)?;
        let extra = GlobList::new(&check.reads)?;
        Ok(Target {
            name: check.name.clone(),
            replaces: check.replaces.clone(),
            description: check.description.clone(),
            inputs: without_markers(&check.owns),
            extra_inputs: without_markers(&check.reads),
            outputs: check.outputs.clone(),
            cache: check.cache,
            resources: check.resources.clone(),
            extensions: check.meta.clone(),
            env: check.env.iter().cloned().collect(),
            steps: check.steps.clone(),
            group: check.group.clone(),
            narrows: check.narrows,
            via: check.via.clone(),
            source: Some(source),
            profiles: check.profiles.clone(),
            covered_by: check.covered_by.clone(),
            when: check.when.clone(),
            position: 0,
            owned,
            extra,
            followed: GlobList::new(&check.follows)?,
            selected_by_follows: check.inferred,
        })
    }

    /// A change to `path` selects it because its recipes read the path.
    pub fn follows(&self, path: &str) -> bool {
        self.followed.selects(path)
    }

    /// Same inputs, cache and resources: a reformatted entry is not a new check.
    pub fn same_declaration(&self, other: &Target) -> bool {
        self.declaration() == other.declaration()
            && self.cache == other.cache
            && self.resources == other.resources
            && self.extensions == other.extensions
    }

    /// What a PASS of this check proves, as hashed first in its fingerprint
    /// (docs/manifest.md): its globs, what it runs and with which environment.
    pub fn declaration(&self) -> serde_json::Value {
        serde_json::json!({
            "env": self.env,
            "extra_inputs": self.extra_inputs,
            "inputs": self.inputs,
            "run": self.steps.iter().map(|step| step.work.canonical()).collect::<Vec<_>>(),
            "target": self.name,
        })
    }

    pub fn owns(&self, path: &str) -> bool {
        self.owned.selects(path)
    }

    /// The lock packages this check's crates reach, when it follows them.
    pub fn lock_reach(&self) -> Option<std::collections::BTreeSet<String>> {
        let mut reach = std::collections::BTreeSet::new();
        let mut any = false;
        for list in [&self.owned, &self.extra, &self.followed] {
            if let Some(names) = list.lock_reach() {
                any = true;
                reach.extend(names.iter().cloned());
            }
        }
        any.then_some(reach)
    }

    pub fn reads(&self, path: &str) -> bool {
        self.owned.matches(path) || self.extra.matches(path)
    }
}

#[derive(Debug, Default, Clone)]
pub struct Manifest {
    pub targets: BTreeMap<String, Target>,
    /// The `.ci` files the checks were declared in.
    pub files: Vec<String>,
    /// Named path sets for conditions and plan notes.
    pub groups: Vec<PathGroup>,
    /// Prints `SIGNAL <name>` lines for changed paths.
    pub signals: Vec<String>,
    /// Named conditions reported with a plan.
    pub labels: Vec<(String, crate::model::Cond)>,
}

/// A group: a named path set and the checks inside it.
#[derive(Debug, Clone)]
pub struct PathGroup {
    pub name: String,
    globs: GlobList,
}

impl PathGroup {
    pub fn owns(&self, path: &str) -> bool {
        self.globs.selects(path)
    }
}

impl Manifest {
    /// The checks of a compiled `citrus.ci`.
    pub fn from_project(
        project: &crate::model::Project,
        sources: &crate::lang::Sources,
    ) -> Result<Manifest> {
        let mut targets = BTreeMap::new();
        for (position, check) in project.checks.iter().enumerate() {
            let (file, line, _) = sources.locate(check.span);
            let mut target = Target::declared(check, format!("{file}:{line}"))?;
            target.position = position;
            targets.insert(check.name.clone(), target);
        }
        let groups = project
            .groups
            .iter()
            .map(|group| {
                Ok(PathGroup {
                    name: group.name.clone(),
                    globs: GlobList::new(&group.owns)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Manifest {
            targets,
            files: project.files.clone(),
            groups,
            signals: project.signals.clone(),
            labels: project.labels.clone(),
        })
    }

    /// The declared checks as other tools of the project read them
    /// (`CITRUS_CHECKS`, `citrus targets --json`; docs/manifest.md).
    pub fn export(&self, toolchain: &[String]) -> serde_json::Value {
        let checks: Vec<serde_json::Value> = self
            .targets
            .values()
            .map(|target| {
                serde_json::json!({
                    "target": target.name,
                    "description": target.description,
                    "cache": target.cache,
                    "inputs": target.inputs,
                    "extra_inputs": target.extra_inputs,
                    "resources": target.resources,
                    "meta": target.extensions,
                    "profiles": target.profiles,
                    "covered_by": target.covered_by,
                    "when": target.when,
                    "source": target.source,
                    "declaration": target.declaration(),
                })
            })
            .collect();
        serde_json::json!({"toolchain": toolchain, "files": self.files, "checks": checks})
    }

    /// `export` in a file under the state directory, named by its content.
    pub fn export_file(&self, repo: &crate::repo::Repo) -> Result<PathBuf> {
        let text = serde_json::to_string_pretty(&self.export(&repo.config.toolchain_files))?;
        let dir = repo.state_dir().join("tmp");
        crate::repo::private_dir(&dir)?;
        let path = dir.join(format!(
            "checks-{}.json",
            &hex::encode(Sha256::digest(&text))[..16]
        ));
        if !path.exists() {
            let partial = path.with_extension(format!("{}.part", crate::exec::unique()));
            fs::write(&partial, &text)?;
            fs::rename(&partial, &path)?;
        }
        Ok(path)
    }

    pub fn owners(&self, path: &str) -> Vec<&str> {
        self.targets
            .values()
            .filter(|target| target.owns(path))
            .map(|target| target.name.as_str())
            .collect()
    }
}

pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// Whether `pattern` (a manifest glob) matches at least one of `files`.
/// An exclusion (`!glob`) is checked for what it excludes.
pub fn pattern_matches_any(pattern: &str, files: &[String]) -> Result<bool> {
    let glob = Glob::new(pattern.strip_prefix('!').unwrap_or(pattern))?;
    Ok(files.iter().any(|path| glob.matches(path)))
}

/// `pattern_matches_any` over one file list, for many patterns: each answered
/// once, a literal one (most inputs name a file) without a scan.
#[derive(Debug)]
pub struct Matcher<'a> {
    files: &'a [String],
    listed: std::collections::HashSet<&'a str>,
    answered: std::collections::HashMap<String, bool>,
}

impl<'a> Matcher<'a> {
    pub fn new(files: &'a [String]) -> Matcher<'a> {
        Matcher {
            files,
            listed: files.iter().map(String::as_str).collect(),
            answered: std::collections::HashMap::new(),
        }
    }

    /// Whether `pattern` matches a file; `None` for an invalid pattern.
    pub fn any(&mut self, pattern: &str) -> Option<bool> {
        if let Some(&known) = self.answered.get(pattern) {
            return Some(known);
        }
        let bare = pattern.strip_prefix('!').unwrap_or(pattern);
        let found = if !bare.contains(['*', '?', '[', '{']) && self.listed.contains(bare) {
            true
        } else {
            pattern_matches_any(pattern, self.files).ok()?
        };
        self.answered.insert(pattern.to_owned(), found);
        Some(found)
    }
}

/// Path glob: `**/` spans whole directories, `**` anything, `*` and `?` stay in one segment.
/// `dir/**` is the directory with everything in it: it also matches `dir`
/// itself, as a gitlink or a removed directory appears in a diff.
#[derive(Debug, Clone)]
struct Glob(Vec<Token>, Option<Box<Glob>>);

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Dirs,
    Any,
    Star,
    One,
    Char(char),
}

impl Glob {
    fn new(pattern: &str) -> Result<Glob> {
        if pattern.starts_with('/') || pattern.split('/').any(|part| part == "..") {
            bail!("input glob must be repository-relative: {pattern}");
        }
        let whole = match pattern.strip_suffix("/**") {
            Some(dir) if !dir.is_empty() => Some(Box::new(Glob::new(dir)?)),
            _ => None,
        };
        let chars: Vec<char> = pattern.chars().collect();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < chars.len() {
            let rest = &chars[index..];
            if rest.starts_with(&['*', '*', '/']) {
                tokens.push(Token::Dirs);
                index += 3;
            } else if rest.starts_with(&['*', '*']) {
                tokens.push(Token::Any);
                index += 2;
            } else {
                tokens.push(match rest[0] {
                    '*' => Token::Star,
                    '?' => Token::One,
                    other => Token::Char(other),
                });
                index += 1;
            }
        }
        Ok(Glob(tokens, whole))
    }

    fn matches(&self, path: &str) -> bool {
        let chars: Vec<char> = path.chars().collect();
        matches_at(&self.0, &chars) || self.1.as_ref().is_some_and(|whole| whole.matches(path))
    }
}

fn matches_at(tokens: &[Token], text: &[char]) -> bool {
    let Some((token, rest)) = tokens.split_first() else {
        return text.is_empty();
    };
    match token {
        Token::Char(c) => text.first() == Some(c) && matches_at(rest, &text[1..]),
        Token::One => text.first().is_some_and(|c| *c != '/') && matches_at(rest, &text[1..]),
        Token::Star => {
            for split in 0..=text.len() {
                if matches_at(rest, &text[split..]) {
                    return true;
                }
                if text.get(split) == Some(&'/') {
                    break;
                }
            }
            false
        }
        Token::Any => (0..=text.len()).any(|split| matches_at(rest, &text[split..])),
        Token::Dirs => {
            // Zero or more complete "segment/" prefixes.
            if matches_at(rest, text) {
                return true;
            }
            let mut start = 0;
            while let Some(offset) = text[start..].iter().position(|c| *c == '/') {
                if offset == 0 {
                    return false;
                }
                start += offset + 1;
                if matches_at(rest, &text[start..]) {
                    return true;
                }
            }
            false
        }
    }
}

/// Input fingerprint of a declared target plus the per-file digests it covers.
#[derive(Debug, Clone)]
pub struct Fingerprint {
    pub value: String,
    pub files: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy)]
struct CacheEnvironment<'a> {
    os: &'a str,
    arch: &'a str,
    citrus_commit: &'a str,
    rustc: &'a str,
}

fn result_cache_key(inputs: &str, environment: CacheEnvironment<'_>) -> String {
    let mut digest = Sha256::new();
    digest.update(b"citrus-check-result/1\0");
    for field in [
        inputs,
        environment.os,
        environment.arch,
        environment.citrus_commit,
        environment.rustc,
    ] {
        digest.update((field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    hex::encode(digest.finalize())
}

/// Artifact keys are host-specific. Keep portable pool receipts unchanged.
pub fn artifact_key(inputs: &str) -> String {
    result_cache_key(
        inputs,
        CacheEnvironment {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            citrus_commit: env!("CITRUS_COMMIT"),
            rustc: env!("CITRUS_BUILD_RUSTC"),
        },
    )
}

/// Keep one buffer even for large tracked assets. Fingerprints use the raw
/// digest, while the CAS and the file list use its hexadecimal encoding.
pub fn content_digest(path: &Path) -> Result<[u8; 32]> {
    use std::io::Read;
    let mut file = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => digest.update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        }
    }
    Ok(digest.finalize().into())
}

/// `toolchain` lists files every receipt depends on in addition to declared inputs. `sparse`:
/// the tracked files a sparse worktree lacks, read from Git, for a check that runs on the whole
/// commit; empty for one that runs in this worktree and does not see them.
pub fn fingerprint(
    root: &Path,
    files: &[String],
    sparse: &crate::repo::Sparse,
    target: &Target,
    toolchain: &[String],
) -> Result<Fingerprint> {
    let mut digest = Sha256::new();
    digest.update(py_json(&target.declaration()).as_bytes());
    let mut covered = Vec::new();
    let mut inputs: Vec<&str> = files
        .iter()
        .chain(sparse.paths())
        .filter(|path| target.reads(path))
        .map(String::as_str)
        .collect();
    if !sparse.is_empty() {
        // The order of a full worktree.
        inputs.sort_unstable();
        inputs.dedup();
    }
    let paths: Vec<&str> = inputs
        .into_iter()
        .chain(toolchain.iter().map(String::as_str))
        .collect();
    sparse.load(paths.iter().copied())?;
    for path in paths {
        let file = root.join(path);
        if let Some((executable, content)) = sparse.content(path) {
            let executable = if executable { "x" } else { "-" };
            digest.update(format!("{path}\0{executable}\0").as_bytes());
            digest.update(content);
            covered.push((
                path.to_owned(),
                format!("{executable}{}", hex::encode(content)),
            ));
            continue;
        }
        if !file.is_file() {
            digest.update(format!("missing:{path}\0").as_bytes());
            covered.push((path.to_owned(), "missing".to_owned()));
            continue;
        }
        let executable = if is_executable(&file) { "x" } else { "-" };
        digest.update(format!("{path}\0{executable}\0").as_bytes());
        let content = content_digest(&file)?;
        digest.update(content);
        covered.push((
            path.to_owned(),
            format!("{executable}{}", hex::encode(content)),
        ));
    }
    // Of the lock file only the packages this check's crates reach.
    if let Some(reach) = target.lock_reach() {
        let slice = std::fs::read_to_string(root.join("Cargo.lock"))
            .ok()
            .or_else(|| sparse.text("Cargo.lock"))
            .map_or_else(
                || "missing".to_owned(),
                |text| crate::lock::slice_digest(&text, &reach),
            );
        digest.update(format!("Cargo.lock#reach\0{slice}\0").as_bytes());
        covered.push(("Cargo.lock#reach".to_owned(), slice));
    }
    let value = hex::encode(digest.finalize());
    Ok(Fingerprint {
        value,
        files: covered,
    })
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: c_path is a valid NUL-terminated string for the duration of the call.
    unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
}

/// `json.dumps` with default separators and `ensure_ascii=True`.
fn py_json_str(value: &str) -> String {
    let encoded = serde_json::to_string(value).unwrap_or_default();
    let mut out = String::with_capacity(encoded.len());
    for c in encoded.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// `json.dumps(value, sort_keys=True)` of Python: `", "` and `": "`
/// separators, non-ASCII escaped.
fn py_json(value: &serde_json::Value) -> String {
    use serde_json::Value;
    match value {
        Value::String(text) => py_json_str(text),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_json).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            format!(
                "{{{}}}",
                keys.iter()
                    .map(|key| format!("{}: {}", py_json_str(key), py_json(&map[*key])))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
        other => other.to_string(),
    }
}

/// PASS receipts: one file per target and input fingerprint (`docs/manifest.md`).
#[derive(Debug, Clone)]
pub struct Receipts {
    pub dir: PathBuf,
    pub max_age: u64,
}

impl Receipts {
    fn path(&self, target: &str, fingerprint: &str) -> PathBuf {
        self.dir.join(format!("{target}-{fingerprint}.pass"))
    }

    pub fn valid(&self, target: &str, fingerprint: &str) -> bool {
        let path = self.path(target, fingerprint);
        let Ok(mut receipt) = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        else {
            return false;
        };
        let Ok(info) = receipt.metadata() else {
            return false;
        };
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        if !info.is_file() || info.uid() != uid || info.permissions().mode() & 0o022 != 0 {
            return false;
        }
        let current = now();
        if current.saturating_sub(info.mtime().max(0) as u64) >= self.max_age {
            return false;
        }
        let mut contents = String::new();
        if receipt.read_to_string(&mut contents).is_err() {
            return false;
        }
        let mut fields = BTreeMap::new();
        for line in contents.lines() {
            let Some((key, value)) = line.split_once('=') else {
                return false;
            };
            if fields.insert(key, value).is_some() {
                return false;
            }
        }
        if fields.len() != 4
            || fields.get("target") != Some(&target)
            || fields.get("fingerprint") != Some(&fingerprint)
            || fields.get("result") != Some(&"PASS")
        {
            return false;
        }
        let Some(completed) = fields
            .get("completed_epoch")
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return false;
        };
        current.saturating_sub(completed) < self.max_age && completed <= current
    }

    pub fn write(&self, target: &str, fingerprint: &str) -> Result<()> {
        crate::repo::private_dir(&self.dir)?;
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        let path = self.path(target, fingerprint);
        let temporary = self
            .dir
            .join(format!(".receipt-citrus-{}", crate::exec::unique()));
        fs::write(
            &temporary,
            format!(
                "target={target}\nfingerprint={fingerprint}\nresult=PASS\ncompleted_epoch={}\n",
                now()
            ),
        )?;
        fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600))?;
        fs::rename(&temporary, &path)?;
        Ok(())
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_digest_preserves_fingerprint_bytes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for len in [0, 65536, 131073] {
            let bytes = vec![37u8; len];
            fs::write(file.path(), &bytes).unwrap();
            let expected: [u8; 32] = Sha256::digest(&bytes).into();
            assert_eq!(content_digest(file.path()).unwrap(), expected);
        }
    }

    #[test]
    fn result_cache_key_changes_with_inputs_and_compatible_environment() {
        let mac = CacheEnvironment {
            os: "macos",
            arch: "aarch64",
            citrus_commit: "commit-a",
            rustc: "rustc 1.89.0|host: aarch64-apple-darwin",
        };
        let base = result_cache_key("input-a", mac);

        assert_ne!(base, result_cache_key("input-b", mac));
        assert_ne!(
            base,
            result_cache_key("input-a", CacheEnvironment { os: "linux", ..mac })
        );
        assert_ne!(
            base,
            result_cache_key(
                "input-a",
                CacheEnvironment {
                    citrus_commit: "commit-b",
                    ..mac
                }
            )
        );
        assert_ne!(
            base,
            result_cache_key(
                "input-a",
                CacheEnvironment {
                    rustc: "rustc 1.90.0|host: aarch64-apple-darwin",
                    ..mac
                }
            )
        );
    }

    #[test]
    fn receipt_must_match_its_name_and_record_a_recent_pass() {
        let dir = tempfile::tempdir().unwrap();
        let receipts = Receipts {
            dir: dir.path().to_path_buf(),
            max_age: 60,
        };
        let target = "api.unit";
        let fingerprint = "a".repeat(64);
        receipts.write(target, &fingerprint).unwrap();
        assert!(receipts.valid(target, &fingerprint));
        assert!(!receipts.valid("web.build", &fingerprint));
        assert!(!receipts.valid(target, &"b".repeat(64)));

        let path = receipts.path(target, &fingerprint);
        fs::write(
            &path,
            format!(
                "target={target}\nfingerprint={fingerprint}\nresult=FAIL\ncompleted_epoch={}\n",
                now()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!receipts.valid(target, &fingerprint));
    }

    #[test]
    fn receipt_rejects_duplicate_fields_and_future_completion() {
        let dir = tempfile::tempdir().unwrap();
        let receipts = Receipts {
            dir: dir.path().to_path_buf(),
            max_age: 60,
        };
        let target = "api.unit";
        let fingerprint = "a".repeat(64);
        let path = receipts.path(target, &fingerprint);
        let valid = format!(
            "target={target}\nfingerprint={fingerprint}\nresult=PASS\ncompleted_epoch={}\n",
            now()
        );
        fs::create_dir_all(&receipts.dir).unwrap();
        fs::set_permissions(&receipts.dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&path, format!("{valid}result=PASS\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!receipts.valid(target, &fingerprint));

        fs::write(
            &path,
            format!(
                "target={target}\nfingerprint={fingerprint}\nresult=PASS\ncompleted_epoch={}\n",
                now().saturating_add(3600)
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!receipts.valid(target, &fingerprint));
    }

    #[test]
    fn receipt_symlinks_are_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let receipts = Receipts {
            dir: dir.path().to_path_buf(),
            max_age: 60,
        };
        let target = "api.unit";
        let fingerprint = "a".repeat(64);
        receipts.write(target, &fingerprint).unwrap();
        let linked = receipts.path("web.build", &fingerprint);
        std::os::unix::fs::symlink(receipts.path(target, &fingerprint), &linked).unwrap();
        assert!(!receipts.valid("web.build", &fingerprint));
    }

    fn glob(pattern: &str, path: &str) -> bool {
        Glob::new(pattern).unwrap().matches(path)
    }

    #[test]
    fn globs_follow_ci_targets_semantics() {
        assert!(glob("scripts/*.py", "scripts/a.py"));
        assert!(!glob("scripts/*.py", "scripts/x/a.py"));
        assert!(glob("deploy/**", "deploy/a/b/c.yaml"));
        assert!(glob("deploy/**/c.yaml", "deploy/c.yaml"));
        assert!(glob("deploy/**/c.yaml", "deploy/a/b/c.yaml"));
        assert!(!glob("deploy/**/c.yaml", "deploy/a/b/d.yaml"));
        assert!(glob("a?c", "abc"));
        assert!(!glob("a?c", "a/c"));
        // A directory with everything in it, and the directory (a gitlink) itself.
        assert!(glob("vendor/xray/**", "vendor/xray"));
        assert!(glob("crates/*/**", "crates/api"));
        assert!(!glob("vendor/xray/**", "vendor/xray-core"));
        assert!(Glob::new("/abs").is_err());
        assert!(Glob::new("a/../b").is_err());
    }

    #[test]
    fn exclusions_follow_the_last_matching_glob() {
        let list = GlobList::new(&[
            "crates/backend/**".into(),
            "!crates/backend/src/bots/clyer/**".into(),
            "crates/backend/src/bots/clyer/shared.rs".into(),
        ])
        .unwrap();
        assert!(list.matches("crates/backend/src/main.rs"));
        assert!(!list.matches("crates/backend/src/bots/clyer/mod.rs"));
        assert!(list.matches("crates/backend/src/bots/clyer/shared.rs"));
        assert!(!list.matches("crates/other/x.rs"));
    }

    #[test]
    fn python_json_escaping() {
        assert_eq!(
            py_json(&serde_json::json!(["a\"b", "\u{e9}"])),
            "[\"a\\\"b\", \"\\u00e9\"]"
        );
        assert_eq!(
            py_json(&serde_json::json!({"b": [], "a": {"x": true}})),
            "{\"a\": {\"x\": true}, \"b\": []}"
        );
    }
}
