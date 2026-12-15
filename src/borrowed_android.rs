//! Android builds of the Telenok client (14.12). The root-owned toolchain lives in
//! `native/android`; the build tree, Gradle home and NDK intermediates persist in
//! a private directory on the cache volume. The broker pre-opens the APK or
//! engine output and uploads its bytes with the passing verdict.
use super::*;
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

/// The checks with this contract (telenok-android `.citrus/android.ci`).
pub(super) const TARGETS: [&str; 3] = ["build-android", "android-apk", ENGINE];
pub(super) const ENGINE: &str = "android-engine";
const APK: &str = "android.apk";
const APK_LIMIT: u64 = 256 << 20;
const ENGINE_LIMIT: u64 = 64 << 20;

pub(super) fn target(name: &str) -> bool {
    TARGETS.contains(&name)
}

/// The installer writes `ready` last, after the whole toolchain is in place.
pub(super) fn ready(tools: &Path) -> bool {
    tools.join("android/ready").is_file()
}

/// The persistent build directory: owned by the service user, never shared with
/// another sandbox (Home claims at most one Android job at a time).
pub(super) fn cache(home: &Path, target: &str) -> Result<std::path::PathBuf> {
    let dir = home
        .join("cache")
        .join(if target == ENGINE { ENGINE } else { "android" });
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(meta.is_dir(), "android cache is not a directory");
    Ok(dir)
}

pub(super) fn create(work: &Path, target: &str) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .mode(0o600)
        .read(true)
        .write(true)
        .create_new(true)
        .open(work.join(if target == ENGINE {
            "android-engine.so"
        } else {
            APK
        }))?)
}

pub(super) fn finish(
    c: &mut Client,
    job: &Job,
    start: Instant,
    file: fs::File,
    target: &str,
) -> Result<()> {
    let mut data = Vec::new();
    let limit = if target == ENGINE {
        ENGINE_LIMIT
    } else {
        APK_LIMIT
    };
    file.take(limit + 1).read_to_end(&mut data)?;
    ensure!(
        data.len() as u64 <= limit && data.len() > 22,
        "{target} output size out of bounds"
    );
    let upload = if target == ENGINE {
        ensure!(
            data.len() >= 64
                && data.starts_with(b"\x7fELF\x02\x01\x01")
                && data[16..20] == [3, 0, 183, 0],
            "engine output is not an AArch64 ELF shared object"
        );
        "select borrowed.finish_android_engine($1,$2,$3)"
    } else {
        ensure!(data.starts_with(b"PK\x03\x04"), "output is not an APK");
        "select borrowed.finish_artifact($1,$2,$3)"
    };
    ensure!(
        probe(1).is_some_and(|budget| budget > 0),
        "android build preempted"
    );
    ensure!(
        c.query_one(
            upload,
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
        assert!(target(ENGINE));
        assert!(!target("owner-kit-apk"));
        assert!(!target("game.godot-render"));
    }
    #[test]
    fn the_output_descriptor_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        create(dir.path(), "android-apk").unwrap();
        assert!(create(dir.path(), "android-apk").is_err());
    }
}
