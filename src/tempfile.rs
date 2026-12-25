//! Temporary files and directories removed on drop, and files published by
//! rename: the part of the `tempfile` crate Citrus uses, on std alone.
//!
//! Names are `.tmp` and six letters, as short as the crate's: the path of a Unix
//! socket inside may have at most 103 bytes. They are created exclusively
//! (`create_new`, `create_dir`), so a collision is retried, never shared.

use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn names<'a>(dir: &'a Path, prefix: &'a str) -> impl Iterator<Item = PathBuf> + 'a {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    (0..1000).map(move |_| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut seed = DefaultHasher::new();
        (std::process::id(), nanos, n).hash(&mut seed);
        let mut seed = seed.finish();
        let letters: String = std::iter::repeat_with(|| {
            let letter = b"abcdefghijklmnopqrstuvwxyz0123456789"[(seed % 36) as usize];
            seed /= 36;
            letter as char
        })
        .take(6)
        .collect();
        dir.join(format!("{prefix}{letters}"))
    })
}

fn create<T>(
    dir: &Path,
    prefix: &str,
    mut make: impl FnMut(&Path) -> io::Result<T>,
) -> io::Result<(PathBuf, T)> {
    for path in names(dir, prefix) {
        match make(&path) {
            Ok(value) => return Ok((path, value)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("no free temporary name in {}", dir.display()),
    ))
}

/// A directory removed with its contents on drop.
#[derive(Debug)]
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Remove the directory now, reporting a failure drop would hide.
    pub fn close(mut self) -> io::Result<()> {
        let path = std::mem::take(&mut self.path);
        fs::remove_dir_all(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if self.path.as_os_str().is_empty() {
            return;
        }
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// A new directory under the system temporary directory.
#[cfg_attr(not(test), allow(dead_code))]
pub fn tempdir() -> io::Result<TempDir> {
    tempdir_in(std::env::temp_dir())
}

/// A new directory (mode 0700) inside `dir`.
pub fn tempdir_in(dir: impl AsRef<Path>) -> io::Result<TempDir> {
    Builder::new().tempdir_in(dir)
}

/// Names with a chosen prefix (`.tmp` by default), so a sweeper can find
/// leftovers of killed runs.
#[derive(Debug)]
pub struct Builder<'a> {
    prefix: &'a str,
}

impl<'a> Builder<'a> {
    pub fn new() -> Self {
        Builder { prefix: ".tmp" }
    }

    pub fn prefix(&mut self, prefix: &'a str) -> &mut Self {
        self.prefix = prefix;
        self
    }

    /// A new directory (mode 0700) inside `dir`.
    pub fn tempdir_in(&self, dir: impl AsRef<Path>) -> io::Result<TempDir> {
        let (path, ()) = create(dir.as_ref(), self.prefix, |path| {
            fs::DirBuilder::new().mode(0o700).create(path)
        })?;
        Ok(TempDir { path })
    }
}

/// A file (mode 0600) removed on drop unless persisted.
#[derive(Debug)]
pub struct NamedTempFile {
    path: PathBuf,
    file: Option<File>,
}

impl NamedTempFile {
    pub fn new() -> io::Result<Self> {
        Self::new_in(std::env::temp_dir())
    }

    pub fn new_in(dir: impl AsRef<Path>) -> io::Result<Self> {
        let (path, file) = create(dir.as_ref(), ".tmp", |path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)
        })?;
        Ok(Self {
            path,
            file: Some(file),
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The open file.
    pub fn as_file(&self) -> &File {
        self.file.as_ref().expect("an open temporary file")
    }

    /// Another handle to the same file.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn reopen(&self) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(&self.path)
    }

    /// Move the file to `to` (atomically on one filesystem); it is kept.
    pub fn persist(mut self, to: impl AsRef<Path>) -> io::Result<File> {
        fs::rename(&self.path, to)?;
        Ok(self.file.take().expect("an open temporary file"))
    }

    fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("an open temporary file")
    }
}

impl Drop for NamedTempFile {
    fn drop(&mut self) {
        if self.file.is_some() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Write for NamedTempFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file().flush()
    }
}

impl Read for NamedTempFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file().read(buf)
    }
}

impl Seek for NamedTempFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file().seek(pos)
    }
}

/// An unnamed file: created, then unlinked while open.
#[cfg_attr(not(test), allow(dead_code))]
pub fn tempfile() -> io::Result<File> {
    let mut named = NamedTempFile::new()?;
    let file = named.file.take().expect("an open temporary file");
    fs::remove_file(&named.path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_is_removed_on_drop() {
        let dir = tempdir().unwrap();
        let path = dir.path().to_owned();
        fs::write(path.join("a"), "x").unwrap();
        let other = tempdir_in(&path).unwrap();
        assert_ne!(other.path(), path);
        // `.tmp` and six letters: a socket below must fit into 103 bytes.
        assert_eq!(other.path().file_name().unwrap().len(), 10);
        assert!(path.is_dir());
        drop(other);
        let named = Builder::new()
            .prefix("citrus-pg-")
            .tempdir_in(&path)
            .unwrap();
        let name = named.path().file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("citrus-pg-"), "{name}");
        drop(named);
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn file_is_removed_unless_persisted() {
        let dir = tempdir().unwrap();
        let mut file = NamedTempFile::new_in(dir.path()).unwrap();
        file.write_all(b"one").unwrap();
        let gone = file.path().to_owned();
        drop(file);
        assert!(!gone.exists());
        let mut file = NamedTempFile::new_in(dir.path()).unwrap();
        file.write_all(b"two").unwrap();
        let to = dir.path().join("kept");
        file.persist(&to).unwrap();
        assert_eq!(fs::read_to_string(&to).unwrap(), "two");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn unnamed_file_has_no_path_left() {
        let mut file = tempfile().unwrap();
        file.write_all(b"abc").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "abc");
    }
}
