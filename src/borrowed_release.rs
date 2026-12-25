//! The installed broker never executes a downloaded file during fetch.
//! Its launcher checks the Home signature and every digest before admission.
use super::*;
use std::io::Write;

pub(super) fn path() -> Option<std::path::PathBuf> {
    std::env::var_os("CITRUS_BORROWED_RELEASE").map(Into::into)
}

pub(super) fn broker_root() -> Option<std::path::PathBuf> {
    std::env::var_os("CITRUS_BORROWED_ROOT").map(Into::into)
}

pub(super) fn broker_ready() -> Result<()> {
    let dir = executable_dir()?;
    ensure!(
        path().as_deref() == Some(&dir),
        "invalid signed broker path"
    );
    let generation = dir
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .context("missing broker generation")?
        .parse::<u64>()?;
    let store = dir.parent().context("missing signed broker store")?;
    let mut readiness = tempfile::NamedTempFile::new_in(store)?;
    writeln!(readiness, "{generation}")?;
    readiness.persist(store.join("broker-ready"))?;
    log(&format!("broker ready generation={generation}"));
    Ok(())
}

pub(super) fn signed_update(c: &mut Client, current: i64) -> Result<bool> {
    static REJECTED: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
    let head: i64 = c.query_one("select borrowed.generation()", &[])?.get(0);
    if head <= current || head == REJECTED.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let Some(row) = c.query_opt(
        "select build,manifest,signature from borrowed.release_info() where generation=$1",
        &[&head],
    )?
    else {
        return Ok(false);
    };
    let build: String = row.get(0);
    let manifest: Vec<u8> = row.get(1);
    let signature: Vec<u8> = row.get(2);
    let broker_header = format!("CITRUS_MACBOOK_BROKER_V2 {head} {build}\n");
    let worker_header = format!("CITRUS_MACBOOK_V1 {head} {build}\n");
    let valid_role = manifest.starts_with(broker_header.as_bytes())
        || (broker_root().is_none() && manifest.starts_with(worker_header.as_bytes()));
    if valid_role {
        let files = tempfile::tempdir()?;
        let message = files.path().join("manifest");
        let proof = files.path().join("signature");
        fs::write(&message, manifest)?;
        fs::write(&proof, signature)?;
        if Command::new("/usr/bin/openssl")
            .env_clear()
            .args(["dgst", "-sha256", "-verify"])
            .arg(root()?.join("release.pem"))
            .arg("-signature")
            .arg(proof)
            .arg(message)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?
            .success()
        {
            return Ok(true);
        }
    }
    log(&format!(
        "ignored unauthenticated or incompatible generation={head}"
    ));
    REJECTED.store(head, Ordering::Relaxed);
    Ok(false)
}

pub(crate) fn fetch(to: &Path) -> Result<()> {
    let mut c = pool::borrowed_connection(&pool::url().context("missing borrowed credentials")?)?;
    let Some(row) = c.query_opt("select * from borrowed.release_info()", &[])? else {
        return Ok(());
    };
    let generation: i64 = row.get(0);
    if let Ok(current) = std::env::var("CITRUS_CHANNEL_GENERATION")
        && generation <= current.parse::<i64>()?
    {
        return Ok(());
    }
    let build: String = row.get(1);
    ensure!(
        generation > 0 && build.len() == 40 && build.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid release"
    );
    for (i, name) in ["manifest", "signature", "probe", "limits", "native.sh"]
        .iter()
        .enumerate()
    {
        let data: Vec<u8> = row.get(i + 2);
        fs::File::create_new(to.join(name))?.write_all(&data)?;
    }
    let mut file = fs::File::create_new(to.join("citrus"))?;
    for n in 0..128i32 {
        let bytes: Vec<u8> = c
            .query_one("select borrowed.release_part($1,$2)", &[&generation, &n])?
            .try_get(0)
            .context("release changed during fetch")?;
        file.write_all(&bytes)?;
        if bytes.len() < 1048576 {
            println!("{generation} {build}");
            return Ok(());
        }
    }
    anyhow::bail!("oversized release")
}

// The fixed broker owns network access. The signed worker is started only
// inside native.sb, with no pool credentials and a private work directory.
pub(crate) fn task(args: &[String]) -> Result<i32> {
    let script = executable_dir()?.join("native.sh");
    if args.is_empty() {
        ensure!(
            Command::new("/bin/bash")
                .arg("-n")
                .arg(script)
                .status()?
                .success(),
            "invalid task script"
        );
        println!("CITRUS_WORKER_READY");
        return Ok(0);
    }
    ensure!(args.len() == 7, "bad task arguments");
    Err(Command::new("/bin/bash")
        .arg(script)
        .args(args)
        .exec()
        .into())
}

pub(super) fn condition(dir: &Path, group: u32) -> Result<std::process::Output> {
    Ok(Command::new("/usr/bin/sandbox-exec")
        .env("CITRUS_CONDITION_ONLY", "1")
        .args([
            "-D",
            &format!("DATA={}", std::env::var("HOME")?),
            "-D",
            &format!("ROOT={}", root()?.display()),
            "-D",
            &format!("WORKER={}", dir.display()),
            "-p",
            include_str!("../scripts/borrowed/condition.sb"),
        ])
        .arg(dir.join("probe"))
        .arg(group.to_string())
        .output()?)
}
