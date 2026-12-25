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

/// Installs what the script names and removes the rest. Runs before the first job is taken.
/// A failure costs only the checks that need the missing version.
pub(super) fn prepare(url: &str) {
    let result = (|| {
        let Some(release) = release::path() else {
            return Ok(());
        };
        let store = dir()?;
        fs::create_dir_all(&store)?;
        let wanted = named(&fs::read_to_string(release.join("native.sh"))?);
        remove_others(&store, &wanted)?;
        for (version, sha) in &wanted {
            if installed(&store, version, sha) {
                continue;
            }
            log(&format!("downloading Rust {version}"));
            let mut c = pool::borrowed_connection(url)?;
            install(&store, version, sha, |n| {
                Ok(
                    c.query_one("select borrowed.toolchain_part($1,$2)", &[sha, &n])?
                        .get(0),
                )
            })?;
            log(&format!("installed Rust {version}"));
        }
        Ok(())
    })();
    if let Err(error) = result {
        let error: anyhow::Error = error;
        log(&format!("toolchain not installed: {error:#}"));
    }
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
    fs::write(to.join(".sha256"), sha)?;
    let target = store.join(version);
    if target.exists() {
        fs::remove_dir_all(&target)?;
    }
    fs::rename(to, target)?;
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
        // Nothing but the toolchain itself stays behind.
        assert_eq!(fs::read_dir(store.path()).unwrap().count(), 1);

        remove_others(store.path(), &[("1.101.0".to_owned(), sha)]).unwrap();
        assert!(store.path().join("1.101.0").exists());
        remove_others(store.path(), &[]).unwrap();
        assert!(!store.path().join("1.101.0").exists());
    }
}
