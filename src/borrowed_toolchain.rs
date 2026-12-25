//! Rust toolchains of a signed broker. The signed job script names them with their digests,
//! so a new compiler needs no administrator on the laptop. An archive is unpacked only after
//! its digest matches, outside every job, into a directory the jobs can read.
use super::*;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::PathBuf;

/// `# citrus-toolchain <version> <sha256>` lines of the job script.
fn named(script: &str) -> Vec<(String, String)> {
    let version = |text: &str| {
        let parts: Vec<&str> = text.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| (1..=4).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
    };
    script
        .lines()
        .filter_map(|line| line.strip_prefix("# citrus-toolchain "))
        .filter_map(|line| line.split_once(' '))
        .filter(|(v, sha)| {
            version(v)
                && sha.len() == 64
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .map(|(v, sha)| (v.to_owned(), sha.to_owned()))
        .collect()
}

pub(super) fn dir() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var("HOME")?).join("toolchains"))
}

/// A download that takes longer is given up; the archive takes about two minutes.
const ATTEMPT: Duration = Duration::from_secs(900);
const PAUSE: Duration = Duration::from_secs(300);

/// Removes what the script does not name, before the first job is taken, and installs the
/// rest beside the jobs. Until a version is there, only the checks that need it go to Home.
pub(super) fn prepare(url: &str) {
    let result = (|| {
        let Some(release) = release::path() else {
            return Ok(());
        };
        let store = dir()?;
        fs::create_dir_all(&store)?;
        let mut wanted = named(&fs::read_to_string(release.join("native.sh"))?);
        // What could not be removed only takes space: the download goes on.
        if let Err(error) = remove_others(&store, &wanted) {
            log(&format!("old toolchains stay: {error:#}"));
        }
        wanted.retain(|(version, sha)| !installed(&store, version, sha));
        if !wanted.is_empty() {
            let url = url.to_owned();
            std::thread::spawn(move || keep_trying(&url, &store, &wanted));
        }
        anyhow::Ok(())
    })();
    if let Err(error) = result {
        log(&format!("toolchains: {error:#}"));
    }
}

/// Each attempt has its own thread: a connection the laptop slept through may never answer.
/// The thread left behind sees its deadline at the next part and installs nothing.
fn keep_trying(url: &str, store: &Path, wanted: &[(String, String)]) {
    while !STOP.load(Ordering::SeqCst) {
        let deadline = Instant::now() + ATTEMPT;
        let (send, done) = std::sync::mpsc::channel();
        let (url, to, list) = (url.to_owned(), store.to_owned(), wanted.to_vec());
        std::thread::spawn(move || send.send(download(&url, &to, &list, deadline)));
        match done.recv_timeout(ATTEMPT) {
            Ok(Ok(())) => return,
            Ok(Err(error)) => log(&format!("toolchain not installed: {error:#}")),
            Err(_) => log("toolchain not installed: the download hangs"),
        }
        std::thread::sleep(PAUSE);
    }
}

fn download(url: &str, store: &Path, wanted: &[(String, String)], deadline: Instant) -> Result<()> {
    for (version, sha) in wanted {
        if installed(store, version, sha) {
            continue;
        }
        log(&format!("downloading Rust {version}"));
        let mut c = pool::borrowed_connection(url)?;
        install(store, version, sha, |n| {
            ensure!(Instant::now() < deadline, "out of time");
            Ok(
                c.query_one("select borrowed.toolchain_part($1,$2)", &[sha, &n])?
                    .get(0),
            )
        })?;
        log(&format!("installed Rust {version}"));
    }
    Ok(())
}

fn sync_tree(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            sync_tree(&entry.path())?;
        } else if kind.is_file() {
            fs::File::open(entry.path())?.sync_all()?;
        }
    }
    Ok(fs::File::open(dir)?.sync_all()?)
}

fn installed(store: &Path, version: &str, sha: &str) -> bool {
    fs::read_to_string(store.join(version).join(".sha256")).is_ok_and(|have| have == sha)
}

fn remove_others(store: &Path, wanted: &[(String, String)]) -> Result<()> {
    for entry in fs::read_dir(store)? {
        let entry = entry?;
        let name = entry.file_name();
        let keep = wanted
            .iter()
            .any(|(version, sha)| name == version.as_str() && installed(store, version, sha));
        if !keep && entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn install(
    store: &Path,
    version: &str,
    sha: &str,
    mut part: impl FnMut(i32) -> Result<Option<Vec<u8>>>,
) -> Result<()> {
    let work = tempfile::tempdir_in(store)?;
    let archive = work.path().join("rust.tar");
    let mut file = fs::File::create_new(&archive)?;
    let mut hash = Sha256::new();
    let mut complete = false;
    for n in 0..512 {
        let bytes = part(n)?.unwrap_or_default();
        if bytes.is_empty() {
            complete = true;
            break;
        }
        hash.update(&bytes);
        file.write_all(&bytes)?;
        ensure!(!STOP.load(Ordering::SeqCst), "stop requested");
    }
    ensure!(complete, "oversized toolchain");
    ensure!(hex::encode(hash.finalize()) == sha, "toolchain digest");
    let to = work.path().join("rust");
    fs::create_dir(&to)?;
    ensure!(
        Command::new("/usr/bin/tar")
            .env_clear()
            .arg("-xf")
            .arg(&archive)
            .arg("-C")
            .arg(&to)
            .status()?
            .success(),
        "toolchain archive"
    );
    ensure!(
        to.join("bin/rustc").is_file() && to.join("bin/cargo").is_file(),
        "toolchain without a compiler"
    );
    // The mark must not outlive a power cut that the files did not.
    // `sync` on macOS may return before the data is written, so each file is asked for.
    sync_tree(&to)?;
    let mut mark = fs::File::create_new(to.join(".sha256"))?;
    mark.write_all(sha.as_bytes())?;
    mark.sync_all()?;
    // Jobs may be running: a version in place is never replaced. Rename fails on one.
    fs::rename(to, store.join(version))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_whole_lines_of_the_script_name_a_toolchain() {
        let sha = "a".repeat(64);
        let script = format!(
            "#!/bin/bash\n# citrus-toolchain 1.101.0 {sha}\n# citrus-toolchain ../x {sha}\n\
             # citrus-toolchain 1.2.3 short\n# citrus-toolchain 1.2.3 {sha} more\n\
             echo '# citrus-toolchain 1.0.0 {sha}'\n"
        );
        assert_eq!(named(&script), [("1.101.0".to_owned(), sha)]);
    }

    #[test]
    fn a_toolchain_is_installed_once_verified_and_removed_when_no_longer_named() {
        let store = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        fs::create_dir(source.path().join("bin")).unwrap();
        for name in ["bin/rustc", "bin/cargo"] {
            fs::write(source.path().join(name), name).unwrap();
        }
        let tar = Command::new("/usr/bin/tar")
            .args(["-cf", "-", "-C"])
            .arg(source.path())
            .arg("bin")
            .output()
            .unwrap()
            .stdout;
        let sha = hex::encode(Sha256::digest(&tar));
        let parts = |n: i32| {
            Ok(tar
                .chunks(1000)
                .nth(usize::try_from(n)?)
                .map(<[u8]>::to_vec))
        };

        let wrong = "0".repeat(64);
        assert!(install(store.path(), "1.101.0", &wrong, parts).is_err());
        assert!(!store.path().join("1.101.0").exists());

        install(store.path(), "1.101.0", &sha, parts).unwrap();
        assert!(installed(store.path(), "1.101.0", &sha));
        assert!(store.path().join("1.101.0/bin/rustc").is_file());
        // A second one never replaces it: jobs may be using it.
        assert!(install(store.path(), "1.101.0", &sha, parts).is_err());
        // Nothing but the toolchain itself stays behind.
        assert_eq!(fs::read_dir(store.path()).unwrap().count(), 1);

        remove_others(store.path(), &[("1.101.0".to_owned(), sha)]).unwrap();
        assert!(store.path().join("1.101.0").exists());
        remove_others(store.path(), &[]).unwrap();
        assert!(!store.path().join("1.101.0").exists());
    }
}
