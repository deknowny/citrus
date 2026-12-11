//! Host build caches leased for the lifetime of a command.
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub enum Kind {
    Pnpm,
    Cargo,
    Bazel,
    Next,
    IosArtifacts,
}

fn root() -> Result<PathBuf> {
    let path = if let Some(value) = std::env::var_os("CITRUS_WORKTREE_CACHE") {
        PathBuf::from(value)
    } else {
        PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?)
            .join(".cache/citrus/worktrees")
    };
    crate::repo::private_dir(&path)?;
    Ok(path.canonicalize()?)
}

fn lock(path: &Path, nonblocking: bool) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    let flags = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
    // SAFETY: the descriptor belongs to this File, which retains the lock on success.
    if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
        Ok(file)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn key(kind: Kind, repo: &crate::repo::Repo, inputs: &[PathBuf]) -> Result<String> {
    let mut hash = Sha256::new();
    let mut field = |data: &[u8]| {
        hash.update((data.len() as u64).to_le_bytes());
        hash.update(data);
    };
    field(b"citrus-host-cache-v1");
    field(format!("{kind:?}").as_bytes());
    field(std::env::consts::OS.as_bytes());
    field(std::env::consts::ARCH.as_bytes());
    if !matches!(kind, Kind::Pnpm) {
        field(repo.common.as_os_str().as_encoded_bytes());
    }
    // Cargo and Next embed absolute source paths and maintain mutable build
    // state. Bazel's disk cache and pnpm's store already address blobs by content.
    if matches!(kind, Kind::Cargo | Kind::Next) {
        field(repo.root.as_os_str().as_encoded_bytes());
    }
    for input in inputs {
        field(input.as_os_str().as_encoded_bytes());
        field(&fs::read(input).with_context(|| format!("read {}", input.display()))?);
    }
    Ok(hex::encode(hash.finalize()))
}

fn evict(root: &Path, limit: u64) -> Result<()> {
    let mut total = 0u64;
    let mut entries = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() != 64
            || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        let bytes = crate::hygiene::size(&path);
        total = total.saturating_add(bytes);
        entries.push((
            fs::metadata(path.join(".used"))
                .and_then(|meta| meta.modified())
                .ok(),
            path,
            bytes,
        ));
    }
    entries.sort_unstable();
    for (last_used, path, bytes) in entries {
        if total <= limit {
            break;
        }
        let _lease = match lock(&path.with_extension("lock"), true) {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error.into()),
        };
        let current = fs::metadata(path.join(".used"))
            .and_then(|meta| meta.modified())
            .ok();
        if current != last_used {
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => total = total.saturating_sub(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// A large dependency store can contain hundreds of thousands of files.
/// Bound the cost of measuring it across concurrent worktrees.
fn periodic_gc(root: &Path, limit: u64) -> Result<()> {
    let _guard = match lock(&root.join(".gc.lock"), true) {
        Ok(guard) => guard,
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let stamp = root.join(format!(".gc-{limit}"));
    if fs::metadata(&stamp)
        .and_then(|meta| meta.modified())
        .ok()
        .is_some_and(|time| time.elapsed().is_ok_and(|age| age.as_secs() < 900))
    {
        return Ok(());
    }
    evict(root, limit)?;
    File::create(stamp)?;
    Ok(())
}

pub fn gc(limit_gib: u64) -> Result<i32> {
    evict(&root()?, limit_gib.saturating_mul(1 << 30))?;
    Ok(0)
}

pub(crate) fn with_data<T>(
    kind: Kind,
    inputs: &[PathBuf],
    limit_gib: u64,
    action: impl FnOnce(&Path) -> Result<T>,
) -> Result<T> {
    let repo = crate::repo::Repo::discover()?;
    let root = root()?;
    let limit = limit_gib.saturating_mul(1 << 30);
    let path = root.join(key(kind, &repo, inputs)?);
    let lease = lock(&path.with_extension("lock"), false)?;
    let data = path.join("data");
    crate::repo::private_dir(&data)?;
    let used = File::create(path.join(".used"))?;
    let result = action(&data);
    used.set_modified(std::time::SystemTime::now())?;
    periodic_gc(&root, limit)?;
    drop(lease);
    result
}

pub fn run(kind: Kind, inputs: &[PathBuf], limit_gib: u64, argv: &[OsString]) -> Result<i32> {
    let (program, args) = argv.split_first().context("missing build command")?;
    with_data(kind, inputs, limit_gib, |data| {
        run_cached(kind, data, program, args)
    })
}

fn run_cached(kind: Kind, data: &Path, program: &OsString, args: &[OsString]) -> Result<i32> {
    let mut command = Command::new(program);
    match kind {
        Kind::Pnpm => {
            if Path::new(program)
                .file_name()
                .and_then(|name| name.to_str())
                != Some("pnpm")
            {
                bail!("the pnpm cache expects a direct pnpm command");
            }
            command
                .arg("--store-dir")
                .arg(data)
                .arg("--package-import-method=hardlink");
        }
        Kind::Cargo => {
            command.env("CARGO_TARGET_DIR", data);
        }
        Kind::Bazel => {
            command.env("CITRUS_BAZEL_DISK_CACHE", data);
        }
        Kind::IosArtifacts => {
            command
                .env("CITRUS_SWIFT_CACHE", data)
                .env("CITRUS_IOS_ARTIFACT_CACHE", data);
        }
        Kind::Next => {
            let cwd = std::env::current_dir()?;
            let relative = ".next";
            if !crate::repo::git()
                .current_dir(&cwd)
                .args(["check-ignore", "-q", "--", relative])
                .status()?
                .success()
            {
                bail!("Next cache path {relative} must be ignored by Git");
            }
            let link = cwd.join(relative);
            match fs::read_link(&link) {
                Ok(target) if target == data => {}
                Ok(target)
                    if target.ends_with("data")
                        && target.parent().and_then(Path::parent)
                            == data.parent().and_then(Path::parent) =>
                {
                    let replacement = cwd.join(format!(".next.citrus-{}", std::process::id()));
                    std::os::unix::fs::symlink(data, &replacement)?;
                    fs::rename(replacement, &link)?;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    std::os::unix::fs::symlink(data, &link)?;
                }
                _ => bail!("{} already exists with a different target", link.display()),
            }
            // Turbopack evaluates PostCSS from generated chunks under distDir.
            // Node's ancestor lookup then starts outside the checkout.
            let mut modules = vec![cwd.join("node_modules")];
            if let Some(existing) = std::env::var_os("NODE_PATH") {
                modules.extend(std::env::split_paths(&existing));
            }
            command.env("NODE_PATH", std::env::join_paths(modules)?);
            command.env("NEXT_DIST_DIR", relative);
        }
    }
    let status = command
        .args(args)
        .status()
        .with_context(|| format!("run {program:?}"))?;
    use std::os::unix::process::ExitStatusExt;
    Ok(status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)))
}

/// Dedupe committed regular files without sharing writable inodes with other worktrees.
#[cfg(target_os = "macos")]
pub fn share(directory: &Path) -> Result<i32> {
    use std::ffi::CString;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    fn clone(source: &Path, dest: &Path) -> io::Result<()> {
        let source = CString::new(source.as_os_str().as_bytes())?;
        let dest = CString::new(dest.as_os_str().as_bytes())?;
        // SAFETY: both C strings are NUL-terminated and live throughout the call.
        if unsafe { libc::clonefile(source.as_ptr(), dest.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    let repo = crate::repo::Repo::discover()?;
    if directory.as_os_str().is_empty()
        || !directory
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        bail!("expected a repository-relative tracked directory");
    }
    let working = repo.root.join(directory);
    if working.canonicalize()? != working {
        bail!("tracked directory traverses a symlink");
    }
    let status = crate::repo::git()
        .current_dir(&repo.root)
        .args(["status", "--porcelain", "--untracked-files=no", "--"])
        .arg(directory)
        .output()?;
    if !status.status.success() || !status.stdout.is_empty() {
        bail!("{} has uncommitted changes", directory.display());
    }
    let listing = crate::repo::git()
        .current_dir(&repo.root)
        .args(["ls-files", "--stage", "-z", "--"])
        .arg(directory)
        .output()?;
    if !listing.status.success() {
        bail!("could not read tracked files");
    }
    let root = root()?;
    let key = hex::encode(Sha256::digest(b"citrus-apfs-git-blobs-v1"));
    let entry = root.join(key);
    let _lease = lock(&entry.with_extension("lock"), false)?;
    let objects = entry.join("data");
    crate::repo::private_dir(&objects)?;
    let mut shared = 0;
    for row in listing
        .stdout
        .split(|byte| *byte == 0)
        .filter(|row| !row.is_empty())
    {
        let Some(tab) = row.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let header = std::str::from_utf8(&row[..tab])?;
        let parts: Vec<_> = header.split_whitespace().collect();
        if !matches!(parts.as_slice(), ["100644" | "100755", _, "0"]) {
            continue;
        }
        let source = repo.root.join(std::ffi::OsStr::from_bytes(&row[tab + 1..]));
        if source.canonicalize()? != source {
            continue;
        }
        let meta = fs::symlink_metadata(&source)?;
        let replacement = source.with_extension(format!("citrus-clone-{}", std::process::id()));
        if let Err(error) = clone(&source, &replacement) {
            if matches!(error.raw_os_error(), Some(libc::EXDEV | libc::ENOTSUP)) {
                break;
            }
            return Err(error.into());
        }
        // Key the actual checkout bytes, including Git smudge/EOL conversion.
        let mut digest = Sha256::new();
        let mut file = File::open(&replacement)?;
        let mut buffer = [0; 65536];
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
        }
        let object = objects.join(format!(
            "{:o}-{}",
            meta.mode(),
            hex::encode(digest.finalize())
        ));
        if object.exists() {
            fs::remove_file(&replacement)?;
            clone(&object, &replacement)?;
        } else {
            // The first checkout already owns these blocks. Seed the store
            // from its CoW copy without changing that checkout's inode.
            fs::rename(&replacement, &object)?;
            continue;
        }
        let current = fs::symlink_metadata(&source)?;
        if meta.ino() == current.ino()
            && meta.modified()? == current.modified()?
            && meta.ctime() == current.ctime()
            && meta.ctime_nsec() == current.ctime_nsec()
            && meta.len() == current.len()
        {
            fs::rename(&replacement, &source)?;
            shared += 1;
        } else {
            fs::remove_file(&replacement)?;
        }
    }
    File::create(entry.join(".used"))?;
    periodic_gc(&root, 12 << 30)?;
    eprintln!(
        "Citrus: APFS shared {shared} files in {}",
        directory.display()
    );
    Ok(0)
}

#[cfg(not(target_os = "macos"))]
pub fn share(_directory: &Path) -> Result<i32> {
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn gc_preserves_leased_entries_and_evicts_oldest_first() {
        let root = tempfile::tempdir().unwrap();
        let create = |name: char, age: u64| {
            let path = root.path().join(name.to_string().repeat(64));
            fs::create_dir(&path).unwrap();
            fs::write(path.join("artifact"), vec![1; 32768]).unwrap();
            File::create(path.join(".used"))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
            path
        };
        let leased = create('a', 30);
        let old = create('b', 20);
        let recent = create('c', 10);
        let lease = lock(&leased.with_extension("lock"), false).unwrap();
        evict(
            root.path(),
            crate::hygiene::size(&leased) + crate::hygiene::size(&recent),
        )
        .unwrap();
        assert!(leased.exists());
        assert!(!old.exists());
        assert!(recent.exists());
        drop(lease);
        evict(root.path(), 0).unwrap();
        assert!(!leased.exists());
        assert!(!recent.exists());
    }
}
