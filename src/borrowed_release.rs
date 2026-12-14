//! The installed broker never executes a downloaded file during fetch.
//! Its launcher checks the Home signature and every digest before admission.
use super::*;
use std::io::Write;

pub(super) fn path() -> Option<std::path::PathBuf> {
    std::env::var_os("CITRUS_BORROWED_RELEASE").map(Into::into)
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
    let script = root()?.join("native.sh");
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
