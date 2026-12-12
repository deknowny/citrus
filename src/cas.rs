//! A result maps input identity to a tree. File identity depends only on bytes.
//! Hold a shared lease during I/O so host GC can evict an idle store safely.
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, tempdir_in};

use crate::worktree_cache;

fn touch(path: &Path) {
    if let Ok(file) = File::open(path) {
        let _ = file.set_modified(std::time::SystemTime::now());
    }
}

// GC holds the exclusive store lease. Evict cold individual objects instead of
// losing the entire store at its high-water mark. Missing blobs are cache misses.
pub(crate) fn trim(dir: &Path, excess: u64) -> Result<u64> {
    let mut files = vec![];
    for name in ["blobs", "results"] {
        let path = dir.join(name);
        if !path.is_dir() {
            continue;
        }
        for item in fs::read_dir(path)? {
            let item = item?;
            if item.file_type()?.is_file() {
                files.push((item.metadata()?.modified()?, item.path()));
            }
        }
    }
    files.sort_unstable();
    let mut freed = 0;
    for (_, path) in files {
        if freed >= excess {
            break;
        }
        let size = crate::hygiene::size(&path);
        fs::remove_file(path)?;
        freed += size;
    }
    Ok(freed)
}

fn hash_reader(mut reader: impl Read) -> Result<String> {
    let mut digest = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    Ok(hex::encode(digest.finalize()))
}

fn hash(path: &Path) -> Result<String> {
    hash_reader(File::open(path).with_context(|| format!("hash {}", path.display()))?)
}

fn clone_file(from: &Path, to: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        worktree_cache::clone(from, to).context("CAS needs APFS on the same volume")?;
    }
    #[cfg(not(target_os = "macos"))]
    fs::copy(from, to)?;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Cas {
    dir: PathBuf,
    _lease: File,
}

impl Cas {
    pub(crate) fn open() -> Result<Self> {
        let root = worktree_cache::root()?;
        let dir = root.join(hex::encode(Sha256::digest(b"citrus-cas-v1")));
        let lease = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.with_extension("lock"))?;
        lease.lock_shared()?;
        crate::repo::private_dir(&dir)?;
        fs::write(dir.join(".kind"), "cas")?;
        File::create(dir.join(".used"))?;
        Ok(Self { dir, _lease: lease })
    }

    // Stage before publishing. No writable inode is shared with any consumer.
    fn store(&self, source: &Path, digest: &str) -> Result<bool> {
        let dest = self.dir.join("blobs").join(digest);
        if dest.is_file() && hash(&dest)? == digest {
            touch(&dest);
            return Ok(false);
        }
        let parent = dest.parent().unwrap();
        fs::create_dir_all(parent)?;
        let tmp = tempdir_in(parent)?;
        let staged = tmp.path().join("blob");
        clone_file(source, &staged)?;
        ensure!(hash(&staged)? == digest, "file changed while caching");
        fs::set_permissions(&staged, Permissions::from_mode(0o400))?;
        fs::rename(staged, dest)?;
        Ok(true)
    }

    /// The caller holds the build tool's exclusive lease. Preserve the timestamp
    /// used by incremental compilers, and never follow a link out of the tree.
    #[cfg(target_os = "macos")]
    fn intern(&self, path: &Path, known: Option<&str>) -> Result<()> {
        let meta = path.symlink_metadata()?;
        if !meta.is_file() {
            return Ok(());
        }
        let digest = match known {
            Some(id) => id.to_owned(),
            None => hash(path)?,
        };
        if !self.store(path, &digest)? {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                return Ok(());
            }
            if known.is_some() && hash(path)? != digest {
                anyhow::bail!("output changed while caching");
            }
            let tmp = tempdir_in(path.parent().unwrap())?;
            let copy = tmp.path().join("clone");
            clone_file(&self.dir.join("blobs").join(digest), &copy)?;
            fs::set_permissions(&copy, meta.permissions())?;
            File::open(&copy)?.set_modified(meta.modified()?)?;
            let current = path.symlink_metadata()?;
            ensure!(
                (current.ino(), current.ctime(), current.ctime_nsec())
                    == (meta.ino(), meta.ctime(), meta.ctime_nsec()),
                "concurrent output change"
            );
            fs::rename(copy, path)?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn intern_tree(&self, dir: &Path) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                self.intern_tree(&entry.path())?;
            } else if entry.file_type()?.is_file() {
                self.intern(&entry.path(), None)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
enum Node {
    Directory,
    Link(PathBuf),
    File(String),
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    mode: u32,
    node: Node,
}

fn relative(path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path.components().all(|p| matches!(p, Component::Normal(_))),
        "expected relative path without traversal: {}",
        path.display()
    );
    Ok(())
}

fn inside(path: &Path, target: &Path) -> Result<()> {
    let mut depth = path.components().count().saturating_sub(1);
    for part in target.components() {
        match part {
            Component::CurDir => (),
            Component::Normal(_) => depth += 1,
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => anyhow::bail!("link escapes output directory"),
        }
    }
    Ok(())
}

fn scan(base: &Path, path: &Path, entries: &mut Vec<Entry>, inputs: bool) -> Result<()> {
    let source = base.join(path);
    let meta = source
        .symlink_metadata()
        .with_context(|| format!("read {}", source.display()))?;
    let node = if meta.is_dir() {
        Node::Directory
    } else if meta.is_symlink() {
        ensure!(!inputs, "declare real inputs instead of symlinks");
        let target = source.read_link()?;
        inside(path, &target)?;
        Node::Link(target)
    } else {
        ensure!(meta.is_file(), "unsupported file {}", path.display());
        Node::File(hash(&source)?)
    };
    entries.push(Entry {
        path: path.into(),
        mode: meta.permissions().mode() & 0o777,
        node,
    });
    if meta.is_dir() {
        let mut children = fs::read_dir(&source)?.collect::<io::Result<Vec<_>>>()?;
        children.sort_by_key(|e| e.file_name());
        for child in children {
            scan(base, &path.join(child.file_name()), entries, inputs)?;
        }
    }
    Ok(())
}

fn tree(output: &Path) -> Result<Vec<Entry>> {
    ensure!(
        output.symlink_metadata()?.is_dir(),
        "expected an output directory"
    );
    let mut entries = vec![];
    scan(output, Path::new(""), &mut entries, false)?;
    Ok(entries)
}

#[derive(Debug, Serialize, Deserialize)]
struct ResultTree {
    key: String,
    entries: Vec<Entry>,
}

impl ResultTree {
    fn files(&self) -> impl Iterator<Item = (&Path, &str)> {
        self.entries.iter().filter_map(|e| match &e.node {
            Node::File(id) => Some((e.path.as_path(), id.as_str())),
            _ => None,
        })
    }

    fn restore(&self, base: &Path, output: Option<&Path>) -> Result<()> {
        let Some(output) = output else {
            ensure!(self.entries.is_empty(), "unexpected outputs");
            return Ok(());
        };
        ensure!(
            self.entries
                .first()
                .is_some_and(|e| e.path.as_os_str().is_empty() && e.node == Node::Directory),
            "invalid tree root"
        );
        if output.try_exists()? {
            ensure!(tree(output)? == self.entries, "output differs");
            return Ok(());
        }
        let parent = output.parent().unwrap();
        fs::create_dir_all(parent)?;
        let tmp = tempdir_in(parent)?;
        let stage = tmp.path().join("out");
        // Create links last so no manifest path can traverse a link.
        for entry in &self.entries {
            if !entry.path.as_os_str().is_empty() {
                relative(&entry.path)?;
            }
            let dest = stage.join(&entry.path);
            match &entry.node {
                Node::Directory => fs::create_dir(dest)?,
                Node::File(id) => {
                    ensure!(
                        id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                        "invalid digest"
                    );
                    let blob = base.join("blobs").join(id);
                    ensure!(blob.symlink_metadata()?.is_file(), "invalid object");
                    clone_file(&blob, &dest)?;
                    ensure!(hash(&dest)? == *id, "bad CAS digest");
                    fs::set_permissions(dest, Permissions::from_mode(entry.mode & 0o777))?;
                }
                Node::Link(target) => inside(&entry.path, target)?,
            }
        }
        for entry in &self.entries {
            if let Node::Link(target) = &entry.node {
                symlink(target, stage.join(&entry.path))?;
            }
        }
        let real_stage = stage.canonicalize()?;
        for entry in &self.entries {
            if matches!(entry.node, Node::Link(_)) {
                ensure!(
                    stage
                        .join(&entry.path)
                        .canonicalize()?
                        .starts_with(&real_stage),
                    "link resolves outside output tree"
                );
            }
        }
        for entry in self.entries.iter().rev() {
            if entry.node == Node::Directory {
                fs::set_permissions(
                    stage.join(&entry.path),
                    Permissions::from_mode(entry.mode & 0o777),
                )?;
            }
        }
        ensure!(
            output.symlink_metadata().is_err(),
            "output appeared during restore"
        );
        fs::rename(stage, output)?;
        Ok(())
    }

    fn save(&self, dir: &Path, source: Option<&Path>, cas: &Cas) -> Result<()> {
        if let Some(output) = source {
            for (relative, id) in self.files() {
                #[cfg(target_os = "macos")]
                cas.intern(&output.join(relative), Some(id))?;
                #[cfg(not(target_os = "macos"))]
                cas.store(&output.join(relative), id)?;
            }
        }
        if dir != cas.dir {
            fs::create_dir_all(dir.join("blobs"))?;
            for (_, id) in self.files() {
                let dest = dir.join("blobs").join(id);
                if !dest.exists() {
                    clone_file(&cas.dir.join("blobs").join(id), &dest)?;
                }
            }
        }
        let results = dir.join("results");
        fs::create_dir_all(&results)?;
        let mut temp = NamedTempFile::new_in(&results)?;
        temp.write_all(&serde_json::to_vec(self)?)?;
        temp.persist(results.join(&self.key))?;
        Ok(())
    }
}

#[derive(Debug, clap::Args)]
pub struct Step {
    /// Complete input files or directories relative to the invocation (repeatable).
    #[arg(long = "input", required = true)]
    inputs: Vec<PathBuf>,
    /// Exact toolchain and SDK identity supplied by the caller.
    #[arg(long)]
    toolchain: String,
    /// Other environment variables that affect this command.
    #[arg(long = "env")]
    envs: Vec<String>,
    /// Fresh output directory. Omit for a pure check.
    #[arg(long)]
    output: Option<PathBuf>,
    /// Allow a read from Home after a local miss (pinned pool CA required).
    #[arg(long, conflicts_with = "publish_pool")]
    from_pool: bool,
    /// Publish this one safe result to the borrowed pool using Home credentials.
    #[arg(long)]
    publish_pool: bool,
    /// Export just this result and reachable blobs.
    #[arg(long)]
    export: Option<PathBuf>,
    /// Optional downloaded CAS, authenticated by the manifest SHA-256.
    #[arg(long, requires = "manifest_sha256")]
    import: Option<PathBuf>,
    /// Obtain independently of the untrusted cache (e.g. trusted Actions run).
    #[arg(long, requires = "import")]
    manifest_sha256: Option<String>,
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

impl Step {
    fn key(&self) -> Result<String> {
        ensure!(!self.toolchain.is_empty(), "missing toolchain identity");
        let mut inputs = vec![];
        for path in &self.inputs {
            relative(path)?;
            scan(Path::new("."), path, &mut inputs, true)?;
        }
        for name in [
            "Cargo.lock",
            "pnpm-lock.yaml",
            "package-lock.json",
            "yarn.lock",
            "Package.resolved",
            "MODULE.bazel.lock",
        ] {
            if Path::new(name).try_exists()? && !self.inputs.iter().any(|p| p == Path::new(name)) {
                scan(Path::new("."), Path::new(name), &mut inputs, true)?;
            }
        }
        let mut env = std::collections::BTreeMap::new();
        for name in [
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "CFLAGS",
            "CXXFLAGS",
            "LDFLAGS",
            "SWIFTFLAGS",
            "SDKROOT",
            "DEVELOPER_DIR",
            "MACOSX_DEPLOYMENT_TARGET",
            "NODE_OPTIONS",
        ]
        .into_iter()
        .chain(self.envs.iter().map(String::as_str))
        {
            env.insert(name, std::env::var_os(name).map(|v| v.into_encoded_bytes()));
        }
        let data = serde_json::to_vec(&(
            "step-v1",
            inputs,
            &self.toolchain,
            env,
            &self.output,
            &self.command,
        ))?;
        Ok(crate::manifest::artifact_key(&hex::encode(Sha256::digest(
            data,
        ))))
    }

    fn lookup(&self, dir: &Path, key: &str, pin: Option<&str>) -> Result<ResultTree> {
        let bytes = fs::read(dir.join("results").join(key))?;
        if let Some(pin) = pin {
            ensure!(
                hex::encode(Sha256::digest(&bytes)) == pin,
                "untrusted result"
            );
        }
        let tree: ResultTree = serde_json::from_slice(&bytes)?;
        ensure!(tree.key == key, "wrong action key");
        tree.restore(dir, self.output.as_deref())?;
        if pin.is_none() {
            touch(&dir.join("results").join(key));
            for (_, id) in tree.files() {
                touch(&dir.join("blobs").join(id));
            }
        }
        Ok(tree)
    }

    fn pool_result(&self, key: &str) -> Result<ResultTree> {
        let mut c = crate::pool::borrowed_connection(&crate::pool::url().context("missing pool")?)?;
        let bytes: Vec<u8> = c
            .query_one(
                "select manifest from borrowed.results where key=$1",
                &[&key],
            )?
            .get(0);
        let tree: ResultTree = serde_json::from_slice(&bytes)?;
        ensure!(tree.key == key, "wrong pool manifest");
        let dir = tempdir_in(worktree_cache::root()?)?;
        fs::create_dir(dir.path().join("blobs"))?;
        for (_, id) in tree.files() {
            ensure!(
                id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                "invalid pool digest"
            );
            let path = dir.path().join("blobs").join(id);
            if !path.exists() {
                let data: Vec<u8> = c
                    .query_one("select data from borrowed.blobs where digest=$1", &[&id])?
                    .get(0);
                fs::write(path, data)?;
            }
        }
        // The TLS-authenticated Home role owns manifests. Restore checks every blob.
        tree.restore(dir.path(), self.output.as_deref())?;
        Ok(tree)
    }

    fn publish(tree: &ResultTree, cas: &Cas) -> Result<()> {
        let mut c = crate::pool::connect(&crate::pool::url().context("missing pool")?)?;
        let mut tx = c.transaction()?;
        let mut bytes = 0;
        for (_, id) in tree.files() {
            let path = cas.dir.join("blobs").join(id);
            bytes += path.metadata()?.len();
            ensure!(
                bytes <= 32 << 20 && hash(&path)? == id,
                "oversized or invalid pool export"
            );
            tx.execute(
                "insert into borrowed.blobs values ($1,$2) on conflict do nothing",
                &[&id, &fs::read(path)?],
            )?;
        }
        tx.execute(
            "insert into borrowed.results values ($1,$2) on conflict do nothing",
            &[&tree.key, &serde_json::to_vec(tree)?],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn run(&self) -> Result<i32> {
        let start = Instant::now();
        if let Some(path) = &self.output {
            relative(path)?;
            for parent in path
                .ancestors()
                .skip(1)
                .filter(|p| !p.as_os_str().is_empty())
            {
                ensure!(!parent.is_symlink(), "output parent traverses a symlink");
            }
        }
        let key = self.key()?;
        let cas = Cas::open();
        // Avoid racing cold producers of the same step in different copies.
        let _producer = cas.as_ref().ok().and_then(|store| {
            let lock = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(store.dir.join(format!(".{key}.lock")))
                .ok()?;
            lock.lock().ok()?;
            Some(lock)
        });
        let fresh = self
            .output
            .as_ref()
            .is_none_or(|p| p.symlink_metadata().is_err());
        let local = cas
            .as_ref()
            .ok()
            .and_then(|c| self.lookup(&c.dir, &key, None).ok());
        let (source, tree) = if let Some(tree) = local {
            ("local", tree)
        } else if let (Some(dir), Some(pin)) = (&self.import, &self.manifest_sha256)
            && let Ok(tree) = self.lookup(dir, &key, Some(pin))
        {
            ("remote", tree)
        } else if self.from_pool
            && let Ok(tree) = self.pool_result(&key)
        {
            ("pool", tree)
        } else {
            let status = if std::env::var_os("CITRUS_BORROWED_WORKER").is_some() {
                crate::borrowed::sandbox(&self.command)?.status()?
            } else {
                Command::new(&self.command[0])
                    .args(&self.command[1..])
                    .status()?
            };
            if !status.success() {
                return Ok(status.code().unwrap_or(1));
            }
            if !fresh || self.key()? != key {
                eprintln!(
                    "Citrus CAS bypass: pre-existing output or inputs changed during command"
                );
                return Ok(0);
            }
            (
                "miss",
                ResultTree {
                    key,
                    entries: self
                        .output
                        .as_deref()
                        .map(tree)
                        .transpose()?
                        .unwrap_or_default(),
                },
            )
        };
        eprintln!(
            "Citrus CAS {source} {} {} ms",
            tree.key,
            start.elapsed().as_millis()
        );
        if let Ok(cas) = cas {
            if source != "local"
                && let Err(e) = tree.save(&cas.dir, self.output.as_deref(), &cas)
            {
                eprintln!("Citrus CAS write skipped: {e:#}");
                return Ok(0);
            }
            if self.publish_pool {
                Self::publish(&tree, &cas)?;
            }
            if let Some(export) = &self.export {
                tree.save(export, None, &cas)?;
            }
            drop(_producer);
            drop(cas);
            if let Ok(root) = worktree_cache::root() {
                let _ = worktree_cache::periodic_gc(&root, 24 << 30);
            }
        }
        Ok(0)
    }
}

/// Cargo and Xcode decide freshness. Only coalesce completed tool outputs.
/// ctime catches replacements even if a generator preserved the previous mtime.
#[cfg(target_os = "macos")]
pub(crate) fn intern_build(dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    fn visit(cas: &Cas, dir: &Path, since: (i64, i64), generated: bool) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let path = entry.path();
            if ty.is_dir() {
                if !matches!(
                    entry.file_name().to_str(),
                    Some("incremental" | ".fingerprint" | "Index.noindex" | "Logs")
                ) {
                    visit(cas, &path, since, generated || entry.file_name() == "out")?;
                }
            } else if ty.is_file()
                && (generated
                    || matches!(
                        path.extension().and_then(|e| e.to_str()),
                        Some(
                            "rlib"
                                | "rmeta"
                                | "dylib"
                                | "a"
                                | "o"
                                | "swiftmodule"
                                | "swiftdoc"
                                | "pcm"
                                | "swiftinterface"
                        )
                    ))
            {
                let meta = entry.metadata()?;
                if (meta.ctime(), meta.ctime_nsec()) > since {
                    cas.intern(&path, None)?;
                }
            }
        }
        Ok(())
    }
    let marker = dir.join(".citrus-interned");
    let since = marker
        .symlink_metadata()
        .map(|m| (m.ctime(), m.ctime_nsec()))
        .unwrap_or_default();
    visit(&Cas::open()?, dir, since, false)?;
    NamedTempFile::new_in(dir)?.persist(marker)?;
    Ok(())
}
