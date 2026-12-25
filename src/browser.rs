//! Safari on the Mac as a shared Citrus resource (owner 20.12, hub 24834).
//!
//! The owner's Safari (signed in to Threads, TikTok) serves every agent
//! session. Before this, three or four sessions each kept their own windows,
//! memory grew and Safari hung when the Mac ran short. Now a session takes a
//! lease in the `browser` lane (at most [`CAPACITY`] at once, memory admission
//! as for builds): `citrus browser hold` opens one window for the lease and
//! closes it on `citrus browser release`, at the end of `--minutes`, on a
//! signal, or when the agent session that asked is gone. A lease whose holder
//! died without closing (SIGKILL) is swept by the next hold, release or
//! status. Windows Citrus did not open are never touched. Every lease ends
//! with a line in `browser/journal.jsonl`: who, which window, how long, why.
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use crate::error::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const LANE: &str = "browser";
/// Windows open at once: Safari with two agent windows beside the owner's
/// fits in memory; four did not (20.12).
pub const CAPACITY: usize = 2;
pub const DEFAULT_MINUTES: u64 = 30;
pub const MAX_MINUTES: u64 = 240;

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Ordering::SeqCst);
}

fn root() -> PathBuf {
    crate::lanes::root().join("browser")
}

fn lease_path(window: i64) -> PathBuf {
    root().join(format!("{window}.json"))
}

fn release_path(window: i64) -> PathBuf {
    root().join(format!("{window}.release"))
}

/// An open lease: one Safari window held by one session.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Lease {
    pub window: i64,
    pub label: String,
    /// The `browser session` process that holds the window.
    pub pid: i64,
    /// The agent session that asked; the lease ends when it is gone.
    pub owner: i64,
    pub since: f64,
    pub url: String,
    pub cwd: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Ended {
    pub window: i64,
    pub label: String,
    pub owner: i64,
    pub since: f64,
    pub held_seconds: f64,
    pub reason: String,
    pub url: String,
}

fn alive(pid: i64) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 1 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

fn parent_and_name(pid: i64) -> Option<(i64, String)> {
    let output = Command::new("/bin/ps")
        .args(["-o", "ppid=,comm=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (ppid, name) = text.trim().split_once(char::is_whitespace)?;
    Some((ppid.trim().parse().ok()?, name.trim().to_owned()))
}

/// The agent session above this process: the nearest `claude` or `codex`
/// ancestor, else the parent.
pub fn owner() -> i64 {
    // SAFETY: getppid has no preconditions.
    let parent = i64::from(unsafe { libc::getppid() });
    let mut pid = parent;
    for _ in 0..32 {
        let Some((ppid, name)) = parent_and_name(pid) else {
            break;
        };
        let base = name.rsplit('/').next().unwrap_or(&name);
        if base == "claude" || base.starts_with("codex") {
            return pid;
        }
        if ppid <= 1 {
            break;
        }
        pid = ppid;
    }
    parent
}

fn osascript(lines: &[&str]) -> Result<String> {
    let mut command = Command::new("/usr/bin/osascript");
    for line in lines {
        command.arg("-e").arg(line);
    }
    let output = command.output().context("run osascript")?;
    if !output.status.success() {
        bail!(
            "osascript: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// A URL that is safe inside an AppleScript string.
fn checked_url(url: &str) -> Result<&str> {
    if url.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        bail!("the URL cannot contain quotes, backslashes or control characters");
    }
    Ok(url)
}

/// Open a window and return its id: the one window id that was not there
/// before. `id of front window` is not it: Safari reports a hidden window of
/// the owner's as front (20.12 smoke test closed the owner's Threads tab).
fn open_window(url: &str) -> Result<i64> {
    let make = format!("make new document with properties {{URL:\"{url}\"}}");
    let ids = osascript(&[
        "tell application \"Safari\"",
        "set oldIds to id of every window",
        &make,
        "delay 0.5",
        "set newIds to id of every window",
        "end tell",
        "set found to {}",
        "repeat with i from 1 to count of newIds",
        "set x to item i of newIds",
        "if oldIds does not contain x then set end of found to x",
        "end repeat",
        "return found",
    ])?;
    new_window(&ids)
}

/// The id osascript printed for the windows that appeared: exactly one.
fn new_window(ids: &str) -> Result<i64> {
    let found: Vec<i64> = ids
        .split(',')
        .filter_map(|id| id.trim().parse().ok())
        .collect();
    match found.as_slice() {
        [id] => Ok(*id),
        _ => bail!("expected one new Safari window, found {ids:?}: not holding any"),
    }
}

fn close_window(window: i64) {
    let close = format!("close (every window whose id is {window})");
    let _ = osascript(&[
        "tell application \"Safari\"",
        "if it is running then",
        &close,
        "end if",
        "end tell",
    ]);
}

fn journal(lease: &Lease, reason: &str) {
    let ended = Ended {
        window: lease.window,
        label: lease.label.clone(),
        owner: lease.owner,
        since: lease.since,
        held_seconds: crate::lanes::now() - lease.since,
        reason: reason.to_owned(),
        url: lease.url.clone(),
    };
    let Ok(line) = serde_json::to_string(&ended) else {
        return;
    };
    let _ = std::fs::create_dir_all(root());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root().join("journal.jsonl"))
    {
        let _ = writeln!(file, "{line}");
    }
}

/// Leases on record now (dead holders included until swept).
pub fn leases() -> Vec<Lease> {
    let mut out: Vec<Lease> = std::fs::read_dir(root())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .filter_map(|text| serde_json::from_str(&text).ok())
        .collect();
    out.sort_by(|a, b| a.since.total_cmp(&b.since));
    out
}

/// Close the windows of leases whose holder died without closing them.
pub fn sweep() -> usize {
    let mut swept = 0;
    for lease in leases() {
        if alive(lease.pid) {
            continue;
        }
        close_window(lease.window);
        journal(&lease, "holder died");
        let _ = std::fs::remove_file(lease_path(lease.window));
        let _ = std::fs::remove_file(release_path(lease.window));
        swept += 1;
    }
    swept
}

/// `citrus browser hold`: wait for the browser lane, then hold one window.
pub fn hold(label: Option<&str>, minutes: u64, url: Option<&str>, priority: i32) -> Result<i32> {
    if !cfg!(target_os = "macos") {
        bail!("the browser lane is Safari on the Mac");
    }
    let minutes = minutes.clamp(1, MAX_MINUTES);
    let url = checked_url(url.unwrap_or("about:blank"))?;
    sweep();
    let exe = std::env::current_exe().context("this Citrus executable")?;
    let label = label.map_or_else(|| format!("browser {url}"), str::to_owned);
    let command = vec![
        exe.display().to_string(),
        "browser".into(),
        "session".into(),
        "--minutes".into(),
        minutes.to_string(),
        "--owner".into(),
        owner().to_string(),
        "--url".into(),
        url.to_owned(),
        "--label".into(),
        label.clone(),
    ];
    crate::lanes::run(&crate::lanes::Request {
        lane: LANE,
        priority,
        label: Some(&label),
        command: &command,
        quiet: false,
        perf: false,
        exclusive: false,
        device: false,
        disk: Default::default(),
    })
}

/// The lane's command: open the window, hold it, close it.
pub fn session(minutes: u64, owner: i64, url: &str, label: &str) -> Result<i32> {
    let url = checked_url(url)?;
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only stores into an atomic.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
    std::fs::create_dir_all(root())?;
    let window = open_window(url)?;
    let lease = Lease {
        window,
        label: label.to_owned(),
        pid: i64::from(std::process::id()),
        owner,
        since: crate::lanes::now(),
        url: url.to_owned(),
        cwd: std::env::current_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default(),
    };
    std::fs::write(lease_path(window), serde_json::to_vec(&lease)?)?;
    println!(
        "ready browser window {window}; give back with `citrus browser release {window}` (ends in {minutes} min)"
    );
    let _ = std::io::stdout().flush();
    let end = Instant::now() + Duration::from_secs(minutes * 60);
    let reason = loop {
        if SIGNAL.load(Ordering::SeqCst) != 0 {
            break "signal";
        }
        if release_path(window).exists() {
            break "released";
        }
        if !alive(owner) {
            break "owner gone";
        }
        if Instant::now() >= end {
            break "time";
        }
        std::thread::sleep(Duration::from_millis(500));
    };
    close_window(window);
    journal(&lease, reason);
    let _ = std::fs::remove_file(lease_path(window));
    let _ = std::fs::remove_file(release_path(window));
    println!("browser window {window} closed ({reason})");
    Ok(0)
}

/// `citrus browser release [WINDOW…] [--all]`: end leases (by default the
/// ones this agent session holds).
pub fn release(windows: &[i64], all: bool) -> Result<i32> {
    sweep();
    let me = owner();
    let chosen: Vec<Lease> = leases()
        .into_iter()
        .filter(|lease| {
            if all {
                true
            } else if windows.is_empty() {
                lease.owner == me
            } else {
                windows.contains(&lease.window)
            }
        })
        .collect();
    if chosen.is_empty() {
        println!("no browser lease to release");
        return Ok(1);
    }
    for lease in chosen {
        std::fs::write(
            release_path(lease.window),
            format!("{}", crate::lanes::now()),
        )?;
        println!(
            "released browser window {} ({}, held {:.0} s)",
            lease.window,
            lease.label,
            crate::lanes::now() - lease.since
        );
    }
    Ok(0)
}

/// Leases now and the journal of the last `seconds`.
pub fn status(seconds: f64) -> serde_json::Value {
    let swept = sweep();
    let since = crate::lanes::now() - seconds;
    let ended: Vec<serde_json::Value> = std::fs::read_to_string(root().join("journal.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|line| line["since"].as_f64().is_some_and(|at| at >= since))
        .collect();
    let held: f64 = ended
        .iter()
        .filter_map(|line| line["held_seconds"].as_f64())
        .sum();
    serde_json::json!({
        "capacity": CAPACITY,
        "leases": leases(),
        "swept": swept,
        "ended": ended.len(),
        "held_seconds": held,
        "recent": ended.iter().rev().take(10).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_cannot_break_out_of_the_applescript_string() {
        assert!(checked_url("https://www.threads.net/@x").is_ok());
        assert!(checked_url("about:blank").is_ok());
        assert!(checked_url("https://x\" & do shell script \"id").is_err());
        assert!(checked_url("a\\b").is_err());
        assert!(checked_url("a\nb").is_err());
    }

    #[test]
    fn only_one_new_window_is_ours() {
        assert_eq!(new_window("1831").unwrap(), 1831);
        assert!(new_window("").is_err(), "no new window: nothing to hold");
        assert!(
            new_window("1831, 1832").is_err(),
            "two appeared at once: neither is surely ours"
        );
    }

    #[test]
    fn the_journal_line_says_who_and_how_long() {
        let lease = Lease {
            window: 7,
            label: "threads replies".into(),
            pid: 1,
            owner: 42,
            since: 100.0,
            url: "about:blank".into(),
            cwd: String::new(),
        };
        let ended = Ended {
            window: lease.window,
            label: lease.label.clone(),
            owner: lease.owner,
            since: lease.since,
            held_seconds: 60.0,
            reason: "released".into(),
            url: lease.url.clone(),
        };
        let text = serde_json::to_string(&ended).unwrap();
        assert!(text.contains("\"held_seconds\":60.0"));
        assert!(text.contains("\"reason\":\"released\""));
    }
}
