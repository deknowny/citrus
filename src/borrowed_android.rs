//! Android builds of the Telenok client (14.12). The root-owned toolchain lives in
//! `native/android`; the build tree, Gradle home and NDK intermediates persist in
//! one private directory on the cache volume, so a build is incremental like on
//! Mac Home. The only output is the APK, read through a descriptor the broker
//! opened before the recipe started, and uploaded with the passing verdict.
use super::*;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

/// The checks with this contract (telenok-android `.citrus/android.ci`).
pub(super) const TARGETS: [&str; 2] = ["build-android", "android-apk"];
const APK: &str = "android.apk";
const LIMIT: u64 = 256 << 20;

pub(super) fn target(name: &str) -> bool {
    TARGETS.contains(&name)
}

/// The installer writes `ready` last, after the whole toolchain is in place.
pub(super) fn ready(tools: &Path) -> bool {
    tools.join("android/ready").is_file()
}

/// The persistent build directory: owned by the service user, never shared with
/// another sandbox (Home claims at most one Android job at a time).
pub(super) fn cache(home: &Path) -> Result<std::path::PathBuf> {
    let dir = home.join("cache/android");
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(meta.is_dir(), "android cache is not a directory");
    Ok(dir)
}

pub(super) fn create(work: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .mode(0o600)
        .read(true)
        .write(true)
        .create_new(true)
        .open(work.join(APK))?)
}

pub(super) fn finish(c: &mut Client, job: &Job, start: Instant, file: fs::File) -> Result<()> {
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= LIMIT && data.len() > 22,
        "APK size out of bounds"
    );
    ensure!(data.starts_with(b"PK\x03\x04"), "output is not an APK");
    ensure!(
        probe(1).is_some_and(|budget| budget > 0),
        "android build preempted"
    );
    ensure!(
        c.query_one(
            "select borrowed.finish_artifact($1,$2,$3)",
            &[&job.ticket, &start.elapsed().as_secs_f32(), &data],
        )?
        .get::<_, bool>(0),
        "android lease expired before upload"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_the_declared_checks_use_the_android_contract() {
        assert!(target("build-android"));
        assert!(target("android-apk"));
        assert!(!target("owner-kit-apk"));
        assert!(!target("game.godot-render"));
    }
    #[test]
    fn the_output_descriptor_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path()).unwrap();
        assert!(create(dir.path()).is_err());
    }
}
