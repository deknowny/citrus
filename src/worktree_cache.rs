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
    Xcode,
    Bazel,
    Next,
    IosArtifacts,
}

pub(super) fn root() -> Result<PathBuf> {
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
    lock_with(
        path,
        libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 },
    )
}

fn lock_with(path: &Path, flags: libc::c_int) -> io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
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
    match kind {
        Kind::Pnpm => {}
        Kind::Bazel | Kind::Cargo | Kind::Xcode | Kind::IosArtifacts => {
            if let Ok(origin) = repo.git(&["remote", "get-url", "origin"]) {
                field(origin.as_bytes());
            } else {
                field(repo.common.as_os_str().as_encoded_bytes());
            }
        }
        Kind::Next => field(repo.common.as_os_str().as_encoded_bytes()),
    }
    // A single lease guards each mutable target. Next embeds checkout paths.
    if matches!(kind, Kind::Next) {
        field(repo.root.as_os_str().as_encoded_bytes());
    }
    if matches!(kind, Kind::Xcode) {
        let version = Command::new("xcodebuild").arg("-version").output()?;
        anyhow::ensure!(version.status.success(), "xcodebuild -version failed");
        field(&version.stdout);
        for var in [
            "DEVELOPER_DIR",
            "SDKROOT",
            "TOOLCHAINS",
            "OTHER_SWIFT_FLAGS",
            "OTHER_CFLAGS",
        ] {
            field(std::env::var_os(var).unwrap_or_default().as_encoded_bytes());
        }
    }
    for input in inputs {
        field(input.as_os_str().as_encoded_bytes());
        field(&fs::read(input).with_context(|| format!("read {}", input.display()))?);
    }
    Ok(hex::encode(hash.finalize()))
}

const GIB: u64 = 1 << 30;

const KINDS: &[(&str, u64)] = &[
    ("cas", 16),
    ("deps", 10),
    ("cargo", 12),
    ("next", 6),
    ("bazel", 10),
    ("docker", 12),
    ("ios", 16),
    ("ios_artifacts", 6),
    ("other", 12),
];

fn category_limit(category: &str) -> u64 {
    let name = format!("CITRUS_CACHE_{}_GIB", category.to_ascii_uppercase());
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_else(|| {
            KINDS
                .iter()
                .find(|(kind, _)| *kind == category)
                .map_or(12, |(_, limit)| *limit)
        })
        .saturating_mul(GIB)
}

fn class(path: &Path) -> &'static str {
    if let Ok(value) = fs::read_to_string(path.join(".kind"))
        && let Some((kind, _)) = KINDS.iter().find(|(kind, _)| *kind == value.trim())
    {
        return kind;
    }
    let data = path.join("data");
    if ["v10", "v11", "files"]
        .iter()
        .any(|name| data.join(name).is_dir())
    {
        "deps"
    } else if ["ac", "cas"].iter().any(|name| data.join(name).is_dir()) {
        "bazel"
    } else if ["server", "standalone"]
        .iter()
        .any(|name| data.join(name).is_dir())
    {
        "next"
    } else if ["debug", "release"]
        .iter()
        .any(|name| data.join(name).is_dir())
    {
        "cargo"
    } else {
        "other"
    }
}

fn last_used(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path.join(".used"))
        .and_then(|meta| meta.modified())
        .ok()
}

fn host_entries(root: &Path) -> Result<Vec<Entry>> {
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
        entries.push(Entry {
            category: class(&path),
            bytes: crate::hygiene::size(&path),
            used: last_used(&path),
            path,
        });
    }
    Ok(entries)
}

struct Entry {
    category: &'static str,
    bytes: u64,
    used: Option<std::time::SystemTime>,
    path: PathBuf,
}

fn evict(root: &Path, limit: u64, include_docker: bool) -> Result<()> {
    let mut total = 0u64;
    let mut categories = std::collections::BTreeMap::new();
    let mut entries = host_entries(root)?;
    if include_docker && let Some(volumes) = docker_volumes() {
        entries.extend(
            volumes
                .into_iter()
                .filter(|(volume, _)| managed_docker(volume))
                .map(|(volume, bytes)| {
                    let path = root.join(volume);
                    Entry {
                        category: "docker",
                        bytes,
                        used: docker_used(&path),
                        path,
                    }
                }),
        );
    }
    for item in &entries {
        total = total.saturating_add(item.bytes);
        *categories.entry(item.category).or_insert(0u64) += item.bytes;
    }
    entries.sort_unstable_by(|a, b| (&a.used, &a.path).cmp(&(&b.used, &b.path)));
    for Entry {
        category,
        bytes,
        used,
        path,
    } in entries
    {
        let used_by_kind = categories.get_mut(category).context("cache category")?;
        if total <= limit && *used_by_kind <= category_limit(category) {
            continue;
        }
        let _lease = match lock(&path.with_extension("lock"), true) {
            Ok(lease) => lease,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error.into()),
        };
        if category == "docker" {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if docker_used(&path) == used
                && crate::slots::volume_unused(name)
                && Command::new("docker")
                    .args(["volume", "rm", name])
                    .output()?
                    .status
                    .success()
            {
                total = total.saturating_sub(bytes);
                *used_by_kind = used_by_kind.saturating_sub(bytes);
            }
            continue;
        }
        if last_used(&path) != used {
            continue;
        }
        if category == "cas" && limit > 0 && category_limit(category) > 0 {
            let excess = total
                .saturating_sub(limit)
                .max(used_by_kind.saturating_sub(category_limit(category)));
            let freed = crate::cas::trim(&path, excess)?;
            total = total.saturating_sub(freed);
            *used_by_kind = used_by_kind.saturating_sub(freed);
            continue;
        }
        match fs::remove_dir_all(&path) {
            Ok(()) => {
                total = total.saturating_sub(bytes);
                *used_by_kind = used_by_kind.saturating_sub(bytes);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

pub fn docker_lease(volume: &str, nonblocking: bool) -> io::Result<File> {
    let root = root().map_err(io::Error::other)?;
    lock(&root.join(format!("{volume}.lock")), nonblocking)
}

pub fn docker_shared_lease(volume: &str) -> io::Result<File> {
    let root = root().map_err(io::Error::other)?;
    lock_with(&root.join(format!("{volume}.lock")), libc::LOCK_SH)
}

fn docker_bytes(text: &str) -> Option<u64> {
    let pos = text.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let (value, units) = text.split_at(pos);
    let scale = match units {
        "B" => 1.0,
        "kB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        _ => return None,
    };
    Some((value.parse::<f64>().ok()? * scale) as u64)
}

fn docker_volumes() -> Option<Vec<(String, u64)>> {
    let output = Command::new("docker")
        .args(["system", "df", "-v"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let (_, volumes) = text.split_once("Local Volumes space usage:")?;
    Some(
        volumes
            .lines()
            .skip_while(|line| !line.starts_with("VOLUME NAME"))
            .skip(1)
            .take_while(|line| !line.trim().is_empty())
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let name = fields.next()?;
                fields.next()?;
                Some((name.to_owned(), docker_bytes(fields.next()?)?))
            })
            .collect(),
    )
}

pub fn status(json: bool) -> Result<i32> {
    let mut stats = serde_json::Map::new();
    for (kind, _) in KINDS {
        stats.insert(
            (*kind).to_owned(),
            serde_json::json!({"entries": 0, "bytes": 0, "managed_bytes": 0,
            "limit_bytes": category_limit(kind)}),
        );
    }
    let mut add = |kind: &str, bytes: u64, managed: bool| {
        let item = &mut stats[kind];
        item["bytes"] = (item["bytes"].as_u64().unwrap_or_default() + bytes).into();
        item["entries"] = (item["entries"].as_u64().unwrap_or_default() + 1).into();
        if managed {
            item["managed_bytes"] =
                (item["managed_bytes"].as_u64().unwrap_or_default() + bytes).into();
        }
    };
    for entry in host_entries(&root()?)? {
        add(entry.category, entry.bytes, true);
    }
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?);
    for (kind, path) in [
        ("cargo", ".cache/sccache"),
        ("ios", ".cache/citrus/swift"),
        ("bazel", "Library/Caches/telenok-bazel-disk"),
    ] {
        let path = home.join(path);
        if path.is_dir() {
            add(kind, crate::hygiene::size(&path), false);
        }
    }
    let mut ios_bases = 0;
    let bazel = home.join("Library/Caches/bazel");
    if let Ok(roots) = fs::read_dir(bazel) {
        for entry in roots
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("_bazel_"))
        {
            for item in fs::read_dir(entry.path()).into_iter().flatten().flatten() {
                if item.path().join("DO_NOT_BUILD_HERE").is_file() {
                    ios_bases += 1;
                    add("ios", crate::hygiene::size(&item.path()), false);
                } else {
                    add("bazel", crate::hygiene::size(&item.path()), false);
                }
            }
        }
    }
    let docker = docker_volumes();
    let mut legacy_groups: std::collections::BTreeMap<_, Vec<_>> =
        std::collections::BTreeMap::new();
    for (name, bytes) in docker.iter().flatten() {
        let managed = managed_docker(name);
        let legacy = name.strip_prefix("citrus-slot-").and_then(|value| {
            let (repo, rest) = value.split_once('-')?;
            let (_, target) = rest.split_once('-')?;
            target.starts_with("cargo-target").then_some((repo, target))
        });
        if let Some(key) = legacy {
            legacy_groups.entry(key).or_default().push(*bytes);
        }
        // Exclude databases, source volumes and application data.
        if managed
            || legacy.is_some()
            || name.starts_with("citrus-cache-")
            || matches!(
                name.as_str(),
                "citrus-cache"
                    | "citrus-build-target"
                    | "citrus-cargo-registry"
                    | "citrus-cargo-git"
            )
        {
            add("docker", *bytes, managed);
        }
    }
    let duplicates = legacy_groups
        .values()
        .map(|sizes| sizes.len().saturating_sub(1))
        .sum::<usize>();
    let parallel_bytes = legacy_groups
        .values()
        .map(|sizes| sizes.iter().sum::<u64>() - sizes.iter().max().copied().unwrap_or_default())
        .sum::<u64>();
    let total = stats
        .values()
        .map(|value| value["bytes"].as_u64().unwrap_or_default())
        .sum::<u64>();
    if json {
        println!(
            "{}",
            serde_json::json!({"kinds": stats, "total_bytes": total,
            "legacy_docker_parallel_copies": duplicates, "legacy_docker_parallel_bytes": parallel_bytes,
                "ios_output_bases": ios_bases,
            "docker_available": docker.is_some()})
        );
    } else {
        for (kind, value) in stats {
            println!(
                "{kind:>8} {:>12} bytes  {:>3} entries  {:>12} managed (limit {} GiB)",
                value["bytes"],
                value["entries"],
                value["managed_bytes"],
                category_limit(&kind) >> 30
            );
        }
        println!("total: {total} bytes; iOS Bazel output bases: {ios_bases}");
        if docker.is_some() {
            println!(
                "legacy Docker parallel copies by repo/target: {duplicates}, {parallel_bytes} bytes in extra volumes"
            );
        } else {
            println!("Docker volume usage unavailable");
        }
    }
    Ok(0)
}

fn managed_docker(name: &str) -> bool {
    name.strip_prefix("citrus-cargo-")
        .is_some_and(|key| key.len() == 16 && key.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn docker_used(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path.with_extension("lock"))
        .and_then(|meta| meta.modified())
        .ok()
}

/// A large dependency store can contain hundreds of thousands of files.
/// Bound the cost of measuring it across concurrent worktrees.
pub(super) fn periodic_gc(root: &Path, limit: u64) -> Result<()> {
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
    evict(root, limit, false)?;
    File::create(stamp)?;
    Ok(())
}

pub fn gc(limit_gib: u64, min_free_gib: u64) -> Result<i32> {
    evict(&root()?, limit_gib.saturating_mul(GIB), true)?;
    if min_free_gib > 0 {
        let home = PathBuf::from(std::env::var_os("HOME").context("HOME is unset")?);
        crate::ios_cache::gc(&home, min_free_gib.saturating_mul(GIB));
    }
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
    fs::write(
        path.join(".kind"),
        match kind {
            Kind::Pnpm => "deps",
            Kind::Cargo => "cargo",
            Kind::Xcode => "ios",
            Kind::Bazel => "bazel",
            Kind::Next => "next",
            Kind::IosArtifacts => "ios_artifacts",
        },
    )?;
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
        let data = if matches!(kind, Kind::Xcode) {
            let mut flags = Sha256::new();
            for arg in args {
                flags.update(arg.as_encoded_bytes());
                flags.update([0]);
            }
            data.join(hex::encode(flags.finalize()))
        } else {
            data.to_owned()
        };
        let result = run_cached(kind, &data, program, args)?;
        #[cfg(target_os = "macos")]
        if result == 0
            && matches!(kind, Kind::Cargo | Kind::Xcode)
            && let Err(error) = crate::cas::intern_build(&data)
        {
            eprintln!("Citrus: artifact sharing skipped: {error:#}");
        }
        Ok(result)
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
        Kind::Xcode => {
            anyhow::ensure!(
                Path::new(program)
                    .file_name()
                    .is_some_and(|p| p == "xcodebuild")
                    && !args.iter().any(|arg| arg == "-derivedDataPath"),
                "expected xcodebuild without -derivedDataPath"
            );
            command
                .arg("-derivedDataPath")
                .arg(data)
                .arg(format!(
                    "CLANG_MODULE_CACHE_PATH={}/ModuleCache.noindex",
                    data.display()
                ))
                .arg(format!(
                    "SWIFT_MODULE_CACHE_PATH={}/ModuleCache.noindex",
                    data.display()
                ));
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

#[cfg(target_os = "macos")]
pub(super) fn clone(source: &Path, dest: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let source = CString::new(source.as_os_str().as_bytes())?;
    let dest = CString::new(dest.as_os_str().as_bytes())?;
    // SAFETY: both C strings are NUL-terminated and live throughout the call.
    if unsafe { libc::clonefile(source.as_ptr(), dest.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Dedupe committed regular files without sharing writable inodes with other worktrees.
#[cfg(target_os = "macos")]
pub fn share(directory: &Path) -> Result<i32> {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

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
            false,
        )
        .unwrap();
        assert!(leased.exists());
        assert!(!old.exists());
        assert!(recent.exists());
        // A concurrent test can briefly inherit the descriptor before exec.
        lease.unlock().unwrap();
        drop(lease);
        evict(root.path(), 0, false).unwrap();
        assert!(!leased.exists());
        assert!(!recent.exists());
    }
}
