//! A single, preemptible, unprivileged slot. The normal agent can publish
//! binaries, overlay machine files and administer schemas. This one cannot.
use anyhow::{Context, Result, ensure};
use postgres::{Client, Transaction};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::{model::Work, pool};

fn safe(path: &str) -> bool {
    !path.is_empty()
        && path.starts_with("scripts/")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b))
        && Path::new(path)
            .components()
            .all(|p| matches!(p, Component::Normal(_)))
}

// Only explicit portable checks. A Home-side policy selects the exact
// command and files, never a path glob or a shell command from the laptop.
pub fn offer(
    tx: &mut Transaction<'_>,
    context: &crate::exec::Context,
    repo: &str,
    commit: &str,
    run: &str,
    check: &str,
) -> Result<()> {
    let Some(t) = context.manifest.targets.get(check) else {
        return Ok(());
    };
    if t.extensions.get("borrowed") != Some(&serde_json::Value::Bool(true))
        || !t.outputs.is_empty()
        || !t.resources.is_empty()
        || !t.env.is_empty()
        || t.steps.len() != 1
        || !context.repo.config.run.prepare.is_empty()
    {
        return Ok(());
    }
    let Work::Process {
        argv,
        env,
        portable: true,
    } = &t.steps[0].work
    else {
        return Ok(());
    };
    if !env.is_empty() || !supported(argv) {
        return Ok(());
    }
    // Avoid undefined-table errors on unextended pools.
    if !tx
        .query_one("select to_regnamespace('borrowed') is not null", &[])?
        .get::<_, bool>(0)
    {
        return Ok(());
    }
    let Some(row) = tx.query_opt(
        "select paths from borrowed.policy where repo=$1 and target=$2 and argv=$3",
        &[&repo, &check, argv],
    )?
    else {
        return Ok(());
    };
    let paths: Vec<String> = row.get(0);
    if paths.is_empty() || !paths.contains(&argv[2]) {
        return Ok(());
    }
    let mut files = BTreeMap::new();
    let mut bytes = 0;
    for path in paths {
        ensure!(safe(&path), "invalid borrowed path");
        let output = crate::repo::git()
            .current_dir(&context.repo.root)
            .args(["cat-file", "blob", &format!("{commit}:{path}")])
            .output()?;
        bytes += output.stdout.len();
        ensure!(
            output.status.success() && bytes <= 4 << 20,
            "missing or oversized input"
        );
        files.insert(path, String::from_utf8(output.stdout)?);
    }
    tx.execute(
        "insert into borrowed.inputs(run,check_name,files,argv) values($1,$2,$3,$4)",
        &[&run, &check, &serde_json::to_value(files)?, argv],
    )?;
    Ok(())
}

fn supported(argv: &[String]) -> bool {
    matches!(argv, [python, flag, script] if python=="python3" && flag=="-I" && safe(script) && script.ends_with(".py"))
}

#[derive(serde::Deserialize)]
struct Job {
    ticket: String,
    files: BTreeMap<String, String>,
    argv: Vec<String>,
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn report(c: &mut Client, job: &Job, action: &str, start: Instant) -> Result<bool> {
    Ok(c.query_one(
        "select borrowed.report($1,$2,$3)",
        &[&job.ticket, &action, &start.elapsed().as_secs_f32()],
    )?
    .get(0))
}

fn probe(idle: u32) -> Option<i32> {
    if STOP.load(Ordering::SeqCst) {
        return None;
    }
    let output = Command::new("/Library/CitrusBorrowed/probe")
        .arg(idle.to_string())
        .output()
        .ok()?;
    let cpus = std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse()
        .ok()?;
    (output.status.success() && cpus >= 2).then_some(cpus)
}

fn execute(c: &mut Client, job: &Job, idle: u32, cpus: i32, start: Instant) -> Result<bool> {
    ensure!(
        supported(&job.argv) && job.files.contains_key(&job.argv[2]),
        "unsupported check"
    );
    let dir = tempfile::tempdir_in(std::env::var("HOME")?)?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.current_dir(dir.path())
        .args(["cache", "step", "--from-pool"]);
    for (name, data) in &job.files {
        ensure!(safe(name), "bad input name");
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, data)?;
        cmd.args(["--input", name]);
    }
    let python = Command::new("/usr/bin/python3").arg("-VV").output()?;
    ensure!(python.status.success(), "Python unavailable");
    cmd.args([
        "--toolchain",
        std::str::from_utf8(&python.stdout)?.trim(),
        "--",
    ])
    .args(&job.argv)
    .env("CITRUS_BORROWED_WORKER", "1")
    .env("CITRUS_POOL_SHARE", (cpus / 2).to_string())
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(0);
    if probe(idle) != Some(cpus) || !report(c, job, "beat", start)? {
        return Ok(false);
    }
    let mut child = cmd.spawn()?;
    let mut beat = Instant::now();
    let mut last = SystemTime::now();
    loop {
        if !last.elapsed().is_ok_and(|d| d <= Duration::from_secs(8))
            || start.elapsed() > Duration::from_secs(900)
            || probe(idle) != Some(cpus)
        {
            break;
        }
        last = SystemTime::now();
        if let Some(status) = child.try_wait()? {
            return Ok(status.success());
        }
        if beat.elapsed() >= Duration::from_secs(5) {
            if !matches!(report(c, job, "beat", start), Ok(true)) {
                break;
            }
            beat = Instant::now();
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    // SAFETY: this is our unreaped child's private process group.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    child.wait()?;
    Ok(false)
}

pub fn serve(idle: u32) -> Result<i32> {
    ensure!(
        cfg!(target_os = "macos") && idle > 0 && idle <= 1440,
        "expected macOS and 1..1440 idle minutes"
    );
    // SAFETY: the handler only stores to a lock-free atomic.
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
    let xcode = Command::new("/usr/bin/xcrun")
        .args(["--find", "xcodebuild"])
        .output()
        .is_ok_and(|o| {
            o.status.success()
                && String::from_utf8_lossy(&o.stdout).contains(".app/Contents/Developer/")
        });
    let url = pool::url().context("missing borrowed credentials")?;
    while !STOP.load(Ordering::SeqCst) {
        if let Some(cpus) = probe(idle) {
            let mut c = pool::borrowed_connection(&url)?;
            if probe(idle) == Some(cpus) {
                let row = c.query_one(
                    "select borrowed.take_job($1,$2,$3)",
                    &[&cpus, &xcode, &pool::VERSION],
                )?;
                if let Some(value) = row.get::<_, Option<serde_json::Value>>(0) {
                    let job: Job = serde_json::from_value(value)?;
                    let start = Instant::now();
                    let ok = execute(&mut c, &job, idle, cpus, start).unwrap_or(false);
                    report(&mut c, &job, if ok { "pass" } else { "return" }, start)?;
                    crate::worktree_cache::gc(64, 0)?;
                }
            }
        }
        for _ in 0..10 {
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    Ok(0)
}

pub fn sandbox(argv: &[String]) -> Result<Command> {
    ensure!(supported(argv), "unsupported borrowed command");
    let python = Command::new("/usr/bin/xcrun")
        .args(["--find", "python3"])
        .output()?;
    ensure!(python.status.success(), "Python missing");
    let cwd = std::env::current_dir()?;
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &cwd)
        .env("TMPDIR", &cwd)
        .env("OMP_NUM_THREADS", "1")
        .env("OPENBLAS_NUM_THREADS", "1")
        .arg("-D")
        .arg(format!("WORK={}", cwd.display()))
        .args([
            "-p",
            include_str!("../scripts/borrowed/check.sb"),
            std::str::from_utf8(&python.stdout)?.trim(),
        ])
        .args(&argv[1..]);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn accepts(words: &str) -> bool {
        supported(
            &words
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>(),
        )
    }
    #[test]
    fn only_a_single_isolated_script() {
        assert!(accepts("python3 -I scripts/test-cas-actions.py"));
        for cmd in [
            "codesign -s key",
            "python3 -I /Users/owner/x.py",
            "python3 -I scripts/../release.py",
            "python3 scripts/test.py",
            "python3 -I scripts/test.py --publish",
            "sh -c scripts/test.py",
        ] {
            assert!(!accepts(cmd));
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn sandbox_cannot_fork_or_read_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = sandbox(&["python3".into(), "-I".into(), "scripts/test.py".into()]).unwrap();
        fs::create_dir(dir.path().join("scripts")).unwrap();
        fs::write(
            dir.path().join("scripts/test.py"),
            r#"
import os
for operation in [lambda: open('/Users'), lambda: os.fork()]:
    try: operation()
    except PermissionError: continue
    raise AssertionError('sandbox failed')
"#,
        )
        .unwrap();
        let status = cmd.current_dir(dir.path()).status().unwrap();
        assert!(status.success());
    }
}
