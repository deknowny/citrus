//! Native pool jobs. The trusted parent owns TLS and input validation.
//! Only the sandbox sees the pinned executor and an ephemeral local database.
use super::*;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

#[derive(serde::Deserialize)]
struct Native {
    ticket: String,
    pack: String,
    exe: String,
    head: String,
    pin: String,
    target: String,
    profile: String,
}

fn blob(
    c: &mut Client,
    job: &Job,
    digest: &str,
    dest: &Path,
    cpus: i32,
    start: Instant,
) -> Result<()> {
    ensure!(
        digest.len() == 64 && digest.bytes().all(|x| x.is_ascii_hexdigit()),
        "bad digest"
    );
    // Keep only the last snapshot and executor. The sandbox cannot change
    // either. Verify each reuse before linking it into the new ticket.
    let slot =
        dest.parent()
            .and_then(Path::parent)
            .context("cache")?
            .join(if dest.ends_with("citrus") {
                "last-pin"
            } else {
                "last-pack"
            });
    if let Ok(mut old) = fs::File::open(&slot) {
        let mut hash = Sha256::new();
        let mut buf = [0u8; 65536];
        loop {
            let n = std::io::Read::read(&mut old, &mut buf)?;
            if n == 0 {
                break;
            }
            hash.update(&buf[..n]);
        }
        if hex::encode(hash.finalize()) == digest {
            fs::hard_link(&slot, dest)?;
            return Ok(());
        }
        fs::remove_file(&slot)?;
    }
    let mut sha = Sha256::new();
    let mut f = fs::File::create_new(dest)?;
    let mut beat = Instant::now();
    for n in 0..1024i32 {
        if beat.elapsed().as_millis() > 750 {
            ensure!(
                probe(0).is_some_and(|p| p >= cpus) && report(c, job, "beat", start)?,
                "lease lost"
            );
            beat = Instant::now();
        }
        let row = c.query_one(
            "select borrowed.part($1,$2,$3)",
            &[&job.ticket, &digest, &n],
        )?;
        let Some(bytes) = row.get::<_, Option<Vec<u8>>>(0) else {
            break;
        };
        sha.update(&bytes);
        f.write_all(&bytes)?;
    }
    ensure!(hex::encode(sha.finalize()) == digest, "partial pool input");
    fs::hard_link(dest, slot)?;
    Ok(())
}

fn execute_native(
    c: &mut Client,
    job: &Job,
    n: &Native,
    cpus: i32,
    start: Instant,
    tools: &Path,
) -> Result<bool> {
    for id in [&n.head, &n.pin] {
        ensure!(
            id.len() == 40 && id.bytes().all(|x| x.is_ascii_hexdigit()),
            "bad git id"
        );
    }
    ensure!(
        !n.target.is_empty()
            && [&n.target, &n.profile].iter().all(|s| !s.starts_with('-')
                && s.bytes()
                    .all(|x| x.is_ascii_alphanumeric() || b"._-".contains(&x))),
        "bad target"
    );
    let home = std::path::PathBuf::from(std::env::var("HOME")?);
    let cache = home.join("cache");
    ensure!(cache.join(".mounted").is_file(), "cache volume unavailable");
    let input = tempfile::tempdir_in(&cache)?;
    let work = tempfile::tempdir_in(&cache)?;
    let exe = input.path().join("citrus");
    blob(c, job, &n.exe, &exe, cpus, start)?;
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o500))?;
    blob(
        c,
        job,
        &n.pack,
        &input.path().join("tree.pack"),
        cpus,
        start,
    )?;
    let root = root()?;
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("CARGO_BUILD_JOBS", cpus.to_string())
        .current_dir(work.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    for (name, path) in [
        ("ROOT", root.as_path()),
        ("DATA", home.as_path()),
        ("TOOLS", tools),
        ("WORK", work.path()),
        ("INPUT", input.path()),
    ] {
        cmd.arg("-D").arg(format!("{name}={}", path.display()));
    }
    cmd.args([
        "-p",
        include_str!("../scripts/borrowed/native.sb"),
        "/bin/bash",
        "-c",
        include_str!("../scripts/borrowed/native.sh"),
        "citrus-native",
    ])
    .arg(tools)
    .arg(input.path())
    .arg(work.path())
    .args([&n.head, &n.pin, &n.target, &n.profile]);
    guarded(c, job, cpus, start, cmd)
}

pub(super) fn poll(c: &mut Client, cpus: i32, tools: &Path) -> Result<()> {
    let web = tools.join("bin/node").is_file()
        && tools.join("pnpm/pnpm").is_file()
        && tools.join("web.tar.gz").is_file();
    let row = c.query_one(
        "select borrowed.take_native($1,$2,$3)",
        &[&cpus, &web, &pool::VERSION],
    )?;
    if let Some(value) = row.get::<_, Option<serde_json::Value>>(0) {
        let n: Native = serde_json::from_value(value)?;
        let job = Job {
            ticket: n.ticket.clone(),
            files: BTreeMap::new(),
            argv: Vec::new(),
        };
        let start = Instant::now();
        log("native lease received");
        let ok = execute_native(c, &job, &n, cpus, start, tools).unwrap_or_else(|e| {
            let category = if e.is::<postgres::Error>() {
                "database"
            } else if e.is::<std::io::Error>() {
                "local I/O"
            } else {
                "input or lease"
            };
            log(&format!("native execution failed: {category}"));
            false
        });
        log(if ok {
            "native check passed"
        } else {
            "returning lease"
        });
        report(c, &job, if ok { "pass" } else { "return" }, start)?;
    }
    Ok(())
}
