//! Preemptible, unprivileged slots. The normal agent can publish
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

#[path = "borrowed_android.rs"]
mod android;
#[path = "borrowed_diagnostics.rs"]
mod diagnostics;
#[cfg(target_os = "macos")]
#[path = "borrowed_leftovers.rs"]
mod leftovers;
#[path = "borrowed_native.rs"]
mod native;
#[path = "borrowed_relay.rs"]
pub(crate) mod relay;
#[path = "borrowed_release.rs"]
pub(crate) mod release;
#[path = "borrowed_render.rs"]
mod render;
#[path = "borrowed_runtime.rs"]
mod runtime;

fn safe(path: &str) -> bool {
    !path.is_empty()
        && (matches!(
            path,
            "Cargo.lock"
                | "Cargo.toml"
                | "build.rs"
                | "scripts/borrowed/check.sb"
                | "scripts/agent-shim.sh"
                | "scripts/agent-path.zsh"
        ) || (path.starts_with("src/")
            && (path.ends_with(".rs") || path == "src/trim-cargo-target.sh")))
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
    let listed = crate::repo::git()
        .current_dir(&context.repo.root)
        .args(["ls-tree", "-r", "--name-only", commit, "--"])
        .args(&paths)
        .output()?;
    ensure!(listed.status.success(), "cannot list snapshot");
    let mut files = BTreeMap::new();
    let mut bytes = 0;
    for path in std::str::from_utf8(&listed.stdout)?.lines() {
        ensure!(safe(path), "invalid borrowed path");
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
    ensure!(
        files.contains_key("Cargo.lock") && files.contains_key("Cargo.toml"),
        "missing manifest"
    );
    tx.execute(
        "insert into borrowed.inputs(run,check_name,files,argv) values($1,$2,$3,$4)",
        &[&run, &check, &serde_json::to_value(files)?, argv],
    )?;
    Ok(())
}

fn supported(argv: &[String]) -> bool {
    argv == ["cargo", "check", "--locked", "--bins"]
}

#[derive(serde::Deserialize)]
struct Job {
    #[serde(skip)]
    native: Option<native::Slot>,
    ticket: String,
    files: BTreeMap<String, String>,
    argv: Vec<String>,
}

static STOP: AtomicBool = AtomicBool::new(false);
extern "C" fn stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn report(c: &mut Client, job: &Job, action: &str, start: Instant) -> Result<bool> {
    if let Some(slot) = job.native {
        let (cpus, slots) = slot.capacity(probe(1).unwrap_or(0));
        return Ok(c
            .query_one(
                "select borrowed.report_slot($1,$2,$3,$4,$5)",
                &[
                    &job.ticket,
                    &action,
                    &start.elapsed().as_secs_f32(),
                    &cpus,
                    &slots,
                ],
            )?
            .get(0));
    }
    Ok(c.query_one(
        "select borrowed.report($1,$2,$3)",
        &[&job.ticket, &action, &start.elapsed().as_secs_f32()],
    )?
    .get(0))
}

fn executable_dir() -> Result<std::path::PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .context("missing installation")?
        .to_owned())
}

fn root() -> Result<std::path::PathBuf> {
    release::broker_root().map_or_else(executable_dir, Ok)
}

// A fresh TLS registration is required. The probe additionally
// checks power, lid, thermal state, the LAN registration and aggregate RSS.
fn log(message: &str) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    eprintln!("{} borrowed: {message}", now.as_secs());
}

fn admission(code: Option<i32>, stdout: &[u8], group: u32) -> Option<i32> {
    match code {
        Some(0) => std::str::from_utf8(stdout)
            .ok()?
            .trim()
            .parse()
            .ok()
            .filter(|n| matches!(n, 2 | 4 | 6 | 8 | 13)),
        Some(2) if group == 0 => Some(0),
        _ => None,
    }
}

fn probe_state(result: Option<i32>, reason: &str) -> Option<String> {
    if let Some(charge) = reason.strip_prefix("battery=") {
        let percent = charge.parse::<u8>().ok().filter(|n| *n <= 100)?;
        return Some(match result {
            Some(4) => format!("battery {percent}%: half cores (eligible cpus=4)"),
            Some(n @ (2 | 6)) => format!("battery {percent}%: eligible cpus={n}"),
            _ => format!("hold battery {percent}%"),
        });
    }
    if let Some(n @ 1..) = result {
        return Some(format!("eligible cpus={n}"));
    }
    (!reason.is_empty()
        && reason.len() <= 48
        && reason
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'))
    .then(|| format!("hold {reason}"))
}

/// What the last probe said, and its memory sample.
static LAST: std::sync::Mutex<(String, String)> =
    std::sync::Mutex::new((String::new(), String::new()));

thread_local! {
    /// What this slot's last probe said, and why its last job was stopped.
    /// Each slot probes and watches on its own thread; `LAST` is everyone's.
    static HELD: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static STOPPED: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

fn held(state: &str, memory: Option<&str>) {
    let mut text = state.to_owned();
    if let Some(memory) = memory {
        text.push_str(", ");
        text.push_str(memory);
    }
    HELD.set(text);
}

/// The probe's own words for a refusal.
fn refusal() -> String {
    HELD.with_borrow(|held| match held.as_str() {
        "" => "eligibility or budget changed".to_owned(),
        held => format!("eligibility or budget changed ({held})"),
    })
}

fn stopping(reason: &str) {
    log(&format!("stopping executor: {reason}"));
    STOPPED.set(reason.to_owned());
}

/// Why this slot's job was stopped, once; none for a job that ended by itself.
fn stopped() -> Option<String> {
    let reason = STOPPED.take();
    (!reason.is_empty()).then_some(reason)
}

fn probe(group: u32) -> Option<i32> {
    if STOP.load(Ordering::SeqCst) {
        held("broker stopping", None);
        return None;
    }
    let signed_broker = release::broker_root().is_some();
    let mut guard = Command::new(executable_dir().ok()?.join("probe"));
    guard.env_remove("CITRUS_CONDITION_ONLY");
    // Both the supervisor and its probe have passed the launcher's signature
    // checks when the broker itself is supplied by the signed channel.
    let condition_release = if signed_broker { None } else { release::path() };
    if condition_release.is_some() {
        guard
            .env_remove("CITRUS_BATTERY_MIN_PERCENT")
            .env_remove("CITRUS_BATTERY_CORE_PERCENT");
    }
    let output = guard.arg(group.to_string()).output();
    let memory = output
        .as_ref()
        .ok()
        .and_then(|out| std::str::from_utf8(&out.stderr).ok())
        .and_then(|details| details.lines().find(|line| line.starts_with("memory ")))
        .map(str::to_owned);
    // A replacement may tighten the trusted probe, never waive its LAN,
    // pause, power, temperature or aggregate memory checks.
    let output = match (output, condition_release) {
        (Ok(hard), Some(dir)) if hard.status.success() => {
            let cap = admission(hard.status.code(), &hard.stdout, group)?;
            match release::condition(&dir, group) {
                Ok(extra)
                    if admission(extra.status.code(), &extra.stdout, group)
                        .is_some_and(|n| n > cap) =>
                {
                    Ok(hard)
                }
                Ok(extra) => Ok(extra),
                Err(_) => {
                    log("hold condition-launch-failed");
                    held("hold condition-launch-failed", None);
                    return None;
                }
            }
        }
        (other, _) => other,
    };
    let (result, state) = match output {
        Ok(out) => {
            let result = admission(out.status.code(), &out.stdout, group);
            let reason = std::str::from_utf8(&out.stderr)
                .unwrap_or("")
                .lines()
                .find(|line| !line.starts_with("memory "))
                .unwrap_or("");
            let state = probe_state(result, reason)
                .unwrap_or_else(|| format!("probe failed status={}", out.status));
            (result, state)
        }
        Err(e) => (None, format!("probe unavailable: {}", e.kind())),
    };
    held(&state, memory.as_deref());
    let sample = memory
        .as_deref()
        .and_then(|detail| detail.split_once(" sample="))
        .map_or("", |(_, sample)| sample);
    if let Ok(mut last) = LAST.lock()
        && (state != last.0 || sample != last.1)
    {
        log(&state);
        if let Some(detail) = memory.as_deref() {
            log(detail);
        }
        *last = (state, sample.to_owned());
    }
    result
}

// Native local workers detach their session. Stop the tree before
// terminating it so no worker can continue after the ticket is returned.
#[cfg(target_os = "macos")]
fn freeze_tree(pid: i32, pids: &mut Vec<i32>) {
    unsafe extern "C" {
        fn proc_listchildpids(pid: i32, buf: *mut i32, len: i32) -> i32;
    }
    if pids.len() >= 1024 || pids.contains(&pid) {
        return;
    }
    // SAFETY: the root is the unreaped child. libproc writes at most len bytes.
    unsafe {
        if libc::kill(pid, libc::SIGSTOP) != 0 {
            return;
        }
        pids.push(pid);
        let mut children = [0i32; 1024];
        let count = proc_listchildpids(pid, children.as_mut_ptr(), 4096).max(0) as usize;
        for &c in children.iter().take(count).filter(|&&c| c > 1) {
            freeze_tree(c, pids);
        }
    }
}

fn watch(
    mut child: std::process::Child,
    cpus: i32,
    beats: &std::sync::mpsc::Receiver<()>,
    sample: impl Fn(u32) -> Option<i32>,
) -> Result<Option<std::process::ExitStatus>> {
    let mut last = SystemTime::now();
    let mut live = Instant::now();
    let start = Instant::now();
    loop {
        match beats.try_recv() {
            Ok(()) => live = Instant::now(),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                stopping("lease heartbeat disconnected");
                break;
            }
            Err(_) => {}
        }
        let reason = if !last.elapsed().is_ok_and(|d| d <= Duration::from_secs(8)) {
            "suspended"
        } else if start.elapsed() > Duration::from_secs(900) {
            "time limit"
        } else if live.elapsed() > Duration::from_secs(15) {
            "lease heartbeat delayed"
        } else {
            ""
        };
        if !reason.is_empty() {
            stopping(reason);
            break;
        }
        last = SystemTime::now();
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                log(&format!("executor exited {status}"));
            }
            return Ok(Some(status));
        }
        if sample(child.id()).is_none_or(|budget| budget < cpus) {
            // The child can exit while libproc is sampling its process group.
            if let Some(status) = child.try_wait()? {
                return Ok(Some(status));
            }
            stopping(&refusal());
            break;
        }
        std::thread::sleep(Duration::from_millis(750));
    }
    #[cfg(target_os = "macos")]
    {
        let mut pids = Vec::new();
        freeze_tree(child.id() as i32, &mut pids);
        for pid in pids.into_iter().rev() {
            // SAFETY: these are the frozen descendants of our own child.
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
    // SAFETY: this is our unreaped child's private process group.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    child.wait()?;
    Ok(None)
}

fn execute(c: &mut Client, job: &Job, cpus: i32, start: Instant) -> Result<bool> {
    ensure!(
        supported(&job.argv) && job.files.contains_key("Cargo.lock"),
        "unsupported check"
    );
    let cache = Path::new(&std::env::var("HOME")?).join("cache");
    ensure!(cache.join(".mounted").is_file(), "cache volume unavailable");
    let dir = tempfile::tempdir_in(&cache)?;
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
    let rust = Command::new(root()?.join("sdk/bin/rustc"))
        .arg("-vV")
        .output()?;
    ensure!(rust.status.success(), "Rust unavailable");
    cmd.args([
        "--toolchain",
        std::str::from_utf8(&rust.stdout)?.trim(),
        "--",
    ])
    .args(&job.argv)
    .env("CITRUS_BORROWED_WORKER", "1")
    .env("CITRUS_POOL_SHARE", cpus.to_string())
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(0);
    Ok(guarded(c, job, cpus, start, cmd, probe)?.is_some_and(|status| status.success()))
}

fn guarded(
    c: &mut Client,
    job: &Job,
    cpus: i32,
    start: Instant,
    mut cmd: Command,
    sample: impl Fn(u32) -> Option<i32>,
) -> Result<Option<std::process::ExitStatus>> {
    stopped();
    if sample(0).is_none_or(|n| n < cpus) {
        stopping(&refusal());
        return Ok(None);
    }
    if !report(c, job, "beat", start)? {
        stopping("lease lost before the start");
        return Ok(None);
    }
    // The slot lends its single TLS connection to the heartbeat thread.
    // The local resource monitor must still preempt a child during a network stall.
    std::thread::scope(|scope| {
        let (send, beats) = std::sync::mpsc::channel();
        let (done, stop) = std::sync::mpsc::channel::<()>();
        scope.spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                stop.recv_timeout(Duration::from_secs(4))
            {
                if !report(c, job, "beat", start).unwrap_or(false) || send.send(()).is_err() {
                    break;
                }
            }
        });
        let result = watch(cmd.spawn()?, cpus, &beats, sample);
        drop(done);
        result
    })
}

/// Most leases the native broker runs at once; the command line accepts no more.
pub const MAX_SLOTS: i32 = native::MAX_SLOTS;

pub fn serve(check: bool, share: i32, slots: i32) -> Result<i32> {
    ensure!(
        (1..=native::MAX_SLOTS).contains(&slots) && (8..=13).contains(&share),
        "invalid slot budget"
    );
    let url = pool::url().context("missing borrowed credentials")?;
    if check {
        let row=pool::borrowed_connection(&url)?.query_one(
            "select current_user='citrus_borrowed' and borrowed.take_job(0,false,'probe') is null and not has_schema_privilege('citrus','usage')",&[])?;
        ensure!(row.get::<_, bool>(0), "incorrect borrowed role");
        return Ok(0);
    }
    ensure!(cfg!(target_os = "macos"), "expected macOS");
    // SAFETY: the handler only stores to a lock-free atomic.
    unsafe {
        libc::signal(libc::SIGTERM, stop as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, stop as *const () as libc::sighandler_t);
    }
    log(&format!(
        "start version={} pid={}",
        pool::VERSION,
        std::process::id()
    ));
    let tools = root()?.join("native");
    if release::broker_root().is_some() {
        ensure!(tools.is_dir(), "missing native broker tools");
        pool::borrowed_connection(&url)?.query_one("select borrowed.generation()", &[])?;
        release::broker_ready()?;
    }
    if tools.is_dir() {
        return native::serve(&url, share, slots, &tools);
    }
    ensure!(slots == 1, "multiple slots require the native bundle");
    while !STOP.load(Ordering::SeqCst) {
        if let Some(cpus) = probe(0).map(|n| n.min(share)) {
            let mut c = pool::borrowed_connection(&url)
                .inspect_err(|_| log("pool connection failed; exiting for launchd restart"))?;
            if probe(0).map(|n| n.min(share)) == Some(cpus) {
                let row = c.query_one(
                    "select borrowed.take_job($1,$2,$3)",
                    &[&cpus, &(cpus > 8), &pool::VERSION],
                )?;
                if let Some(value) = row.get::<_, Option<serde_json::Value>>(0) {
                    let job: Job = serde_json::from_value(value)?;
                    let start = Instant::now();
                    let ok = execute(&mut c, &job, cpus, start).unwrap_or(false);
                    report(&mut c, &job, if ok { "pass" } else { "return" }, start)?;
                    crate::worktree_cache::gc(35, 0)?;
                }
            }
        }
        for _ in 0..5 {
            if STOP.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    log("stop requested");
    Ok(0)
}

pub fn sandbox(argv: &[String]) -> Result<Command> {
    ensure!(supported(argv), "unsupported borrowed command");
    let cwd = std::env::current_dir()?;
    let root = root()?;
    let sdk = root.join("sdk/bin");
    let cache = cwd.parent().context("cache")?;
    let jobs = std::env::var("CITRUS_POOL_SHARE")?;
    ensure!(
        matches!(jobs.parse::<i32>(), Ok(2 | 4 | 6 | 8..=13)),
        "invalid budget"
    );
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.env_clear()
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", sdk.display()),
        )
        .env("HOME", &cwd)
        .env("TMPDIR", &cwd)
        .env("CARGO_HOME", cache.join("cargo"))
        .env("CARGO_TARGET_DIR", cache.join("target"))
        .env("CARGO_BUILD_JOBS", &jobs)
        .env("CARGO_NET_OFFLINE", "true")
        .env("RAYON_NUM_THREADS", &jobs)
        .env("CITRUS_BUILD_COMMIT", "borrowed")
        .arg("-D")
        .arg(format!("CACHE={}", cache.display()))
        .arg("-D")
        .arg(format!("ROOT={}", root.display()))
        .args(["-p", include_str!("../scripts/borrowed/check.sb")])
        .arg(sdk.join("cargo"))
        .args(&argv[1..]);
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eligibility_failure_never_grants_cpu() {
        assert_eq!(admission(Some(2), b"13", 0), Some(0));
        assert_eq!(admission(Some(2), b"13", 42), None);
        assert_eq!(admission(Some(1), b"8", 0), None);
        assert_eq!(admission(Some(0), b"9", 0), None);
        assert_eq!(admission(Some(0), b"8\n", 0), Some(8));
    }

    #[test]
    fn battery_budgets_and_log_messages() {
        for n in [2, 4, 6] {
            assert_eq!(admission(Some(0), n.to_string().as_bytes(), 0), Some(n));
        }
        let state = |code, group, detail| probe_state(admission(Some(code), b"4", group), detail);
        assert!(
            state(0, 0, "battery=72")
                .unwrap()
                .contains("battery 72%: half cores")
        );
        assert_eq!(state(2, 0, "battery=43").unwrap(), "hold battery 43%");
        assert_eq!(state(2, 42, "battery=50").unwrap(), "hold battery 50%");
        assert_eq!(state(2, 0, "battery=101"), None);
        assert_eq!(state(2, 0, "battery=43\nprivate"), None);
    }

    #[test]
    fn only_a_locked_rust_check() {
        for file in ["Cargo.toml", "Cargo.lock", "build.rs", "src/main.rs"] {
            assert!(safe(file))
        }
        for file in [
            "src/../sign.rs",
            "/Users/owner/key",
            "scripts/release.sh",
            ".cargo/config.toml",
            ".env",
        ] {
            assert!(!safe(file))
        }
        for command in [
            "cargo publish",
            "cargo check --bins",
            "codesign -s key",
            "cargo check --locked --bins --release",
        ] {
            assert!(!supported(
                &command
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            ));
        }
    }
    #[test]
    fn pause_and_budget_drop_preempt_even_during_a_network_stall() {
        let _serial = crate::slots::tests::serial();
        for (cpus, sample) in [(13, None), (13, Some(8)), (8, Some(4)), (4, None)] {
            let (_tx, rx) = std::sync::mpsc::channel();
            let child = Command::new("sleep")
                .arg("60")
                .process_group(0)
                .spawn()
                .unwrap();
            assert!(watch(child, cpus, &rx, |_| sample).unwrap().is_none());
        }
    }
    #[test]
    fn a_stopped_job_carries_the_probes_reason_once() {
        let _serial = crate::slots::tests::serial();
        let run = |script: &str, sample: Option<i32>, beating: bool| {
            let (tx, rx) = std::sync::mpsc::channel();
            let _beat = beating.then_some(tx);
            let child = Command::new("/bin/sh")
                .args(["-c", script])
                .process_group(0)
                .spawn()
                .unwrap();
            watch(child, 4, &rx, |_| sample).unwrap()
        };
        held(
            "hold memory-limit",
            Some("memory rss_kib=25165825 limit_kib=25165824 sample=complete"),
        );
        assert!(run("sleep 60", None, true).is_none());
        // Another slot's probe never speaks for this one.
        std::thread::spawn(|| held("hold lid-closed", None))
            .join()
            .unwrap();
        assert_eq!(
            stopped().unwrap(),
            "eligibility or budget changed (hold memory-limit, \
             memory rss_kib=25165825 limit_kib=25165824 sample=complete)"
        );
        assert_eq!(stopped(), None);
        assert!(run("sleep 60", Some(4), false).is_none());
        assert_eq!(stopped().unwrap(), "lease heartbeat disconnected");
        // A job that ended by itself has nobody to name.
        assert!(run("exit 101", Some(4), true).is_some());
        assert_eq!(stopped(), None);
    }
}
