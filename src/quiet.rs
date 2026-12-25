//! `citrus quiet`: a machine kept quiet for a measurement, for N minutes.
//!
//! While the window is open the pool agent of this machine starts no checks
//! and no lane gives a turn; what runs already finishes first. 22.12 two call
//! measurements were lost: the pool agent took checks beside `lane run --perf`,
//! and jobs of the heavy lane do not wait for one at all.
//!
//! The window is one file beside the lanes. It ends by itself: at its time, or
//! with the process that waits for quiet or runs the measured command. A state
//! that cannot be read counts as an open window, never as none.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::error::{Context as _, Result, bail};

use crate::lanes::now;

pub const MAX_MINUTES: u64 = 60;
/// How long opening waits for what runs already, by default.
pub const DRAIN_MINUTES: u64 = 30;
const ID_ENV: &str = "CITRUS_QUIET_ID";
pub const NOTE: &str = "quiet window";

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Window {
    pub id: String,
    pub label: String,
    pub cwd: String,
    /// The window lives with this process (0: until its time only).
    pub pid: i64,
    pub opened: f64,
    pub until: f64,
    /// Still waiting for running work to finish.
    pub draining: bool,
}

impl Window {
    /// Why others wait, for lane notes and the agent's status.
    pub fn note(&self, at: f64) -> String {
        format!(
            "{NOTE}: {} ({:.0} min left; `citrus quiet --end` ends it)",
            self.label,
            ((self.until - at) / 60.0).max(0.0).ceil()
        )
    }
}

/// Not `.json`: every such file beside the lanes is read as a lane's queue, and
/// one that is no queue is set aside. 23.12: any `citrus lane status` ended the
/// window that way.
fn path() -> PathBuf {
    crate::lanes::root().join("quiet.window")
}

fn read(path: &Path) -> std::io::Result<Option<Window>> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(std::io::Error::other),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn active_at(path: &Path, at: f64) -> Option<Window> {
    match read(path) {
        Ok(window) => window.filter(|w| at < w.until && (w.pid == 0 || crate::lanes::alive(w.pid))),
        Err(error) => {
            // Unreadable means busy, but not for good: at most the longest
            // window past the file's last change.
            let changed = std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(at, |time| time.as_secs_f64());
            let until = changed + (MAX_MINUTES * 60) as f64;
            (at < until).then(|| Window {
                id: String::new(),
                label: format!("unreadable state ({error}), taken as busy"),
                cwd: String::new(),
                pid: 0,
                opened: changed,
                until,
                draining: false,
            })
        }
    }
}

/// The window open on this machine now.
pub fn active() -> Option<Window> {
    active_at(&path(), now())
}

/// Whether the window lets this lane command through: the measured command
/// itself, and a `--perf` command from the window's own directory.
fn admits(window: &Window, id: Option<&str>, perf: bool, cwd: &str) -> bool {
    (!window.id.is_empty() && id == Some(window.id.as_str()))
        || (perf && !window.cwd.is_empty() && Path::new(cwd).starts_with(&window.cwd))
}

/// Why a lane command must wait for the window. Work that started before the
/// window (a pool batch, a command inside a lane) goes on: the window waits
/// for it, so stopping it there would block both.
pub fn blocks(perf: bool, cwd: &str) -> Option<String> {
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    if set("CITRUS_POOL_RUN") || set("CITRUS_LANE") {
        return None;
    }
    let window = active()?;
    let id = std::env::var(ID_ENV).ok();
    (!admits(&window, id.as_deref(), perf, cwd)).then(|| window.note(now()))
}

/// The open window when this command belongs to it. Waiters the window
/// [`keeps_out`] must not stand before it in a lane: they wait for the window,
/// it would wait for them, and the window would pass with nothing measured.
pub fn mine(perf: bool, cwd: &str) -> Option<Window> {
    let window = active()?;
    let id = std::env::var(ID_ENV).ok();
    admits(&window, id.as_deref(), perf, cwd).then_some(window)
}

/// Whether the window holds back a waiter known by its lane entry.
pub fn keeps_out(window: &Window, perf: bool, cwd: &str) -> bool {
    !admits(window, None, perf, cwd)
}

fn save(path: &Path, window: &Window) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temporary = path.with_extension(format!("window.{}", std::process::id()));
    std::fs::write(&temporary, serde_json::to_string_pretty(window)?)?;
    std::fs::rename(&temporary, path).with_context(|| format!("write {}", path.display()))
}

fn close(path: &Path, id: &str) {
    if matches!(read(path), Ok(Some(window)) if window.id == id) {
        let _ = std::fs::remove_file(path);
    }
}

/// Closes the window of a process that leaves early.
struct Closing {
    path: PathBuf,
    id: String,
    armed: bool,
}

impl Drop for Closing {
    fn drop(&mut self) {
        if self.armed {
            close(&self.path, &self.id);
        }
    }
}

/// What still runs here: started lane commands and the agent's own checks.
/// An unreadable source is itself a reason to keep waiting.
fn running() -> Vec<String> {
    let mut found = Vec::new();
    for lane in crate::lanes::lanes() {
        match crate::lanes::entries(&lane) {
            Ok(entries) => found.extend(
                entries
                    .into_iter()
                    .filter(|entry| entry.started.is_some() && entry.host == crate::lanes::host())
                    .map(|entry| format!("{} ({lane})", entry.label)),
            ),
            Err(error) => found.push(format!("lane {lane} unreadable: {error:#}")),
        }
    }
    match crate::slots::busy_here() {
        Ok(slots) => found.extend(slots),
        Err(error) => found.push(format!("pool slots unreadable: {error:#}")),
    }
    found
}

pub struct Options<'a> {
    pub minutes: u64,
    pub label: Option<&'a str>,
    pub drain_minutes: u64,
    pub command: &'a [String],
}

fn outside() -> Vec<String> {
    crate::lanes::outside_heavy()
        .into_iter()
        .map(|process| match process.cwd {
            Some(cwd) => format!("{} pid {} ({cwd})", process.tool, process.pid),
            None => format!("{} pid {}", process.tool, process.pid),
        })
        .chain(crate::lanes::busy_processes())
        .collect()
}

/// Open a window, wait for quiet, then run the command in it or return.
pub fn open(options: &Options) -> Result<i32> {
    if options.minutes == 0 || options.minutes > MAX_MINUTES {
        bail!("a quiet window takes 1 to {MAX_MINUTES} minutes");
    }
    if options.drain_minutes > MAX_MINUTES {
        bail!("--drain takes at most {MAX_MINUTES} minutes");
    }
    if crate::lanes::mac_held() {
        bail!("open the window outside a lane: it waits for running lane commands to finish");
    }
    let path = path();
    let id = crate::lanes::new_id();
    let label = options.label.map_or_else(
        || {
            if options.command.is_empty() {
                "measurement".to_owned()
            } else {
                options.command.join(" ").chars().take(80).collect()
            }
        },
        str::to_owned,
    );
    let opened = now();
    let deadline = opened + (options.drain_minutes * 60) as f64;
    let mut window = Window {
        id: id.clone(),
        label,
        cwd: std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default(),
        pid: i64::from(std::process::id()),
        opened,
        until: deadline + (options.minutes * 60) as f64,
        draining: true,
    };
    {
        // Two openers at once: one lock, one window.
        std::fs::create_dir_all(crate::lanes::root())?;
        let lock = std::fs::File::create(path.with_extension("lock"))?;
        lock.lock()?;
        if let Some(other) = active_at(&path, now()) {
            bail!("{}; one window at a time", other.note(now()));
        }
        save(&path, &window)?;
    }
    let mut closing = Closing {
        path: path.clone(),
        id: id.clone(),
        armed: true,
    };
    // Two empty looks in a row: an agent may have claimed a check just before
    // it saw the window.
    let (mut empty, mut said) = (0, String::new());
    loop {
        let busy = running();
        if busy.is_empty() {
            empty += 1;
            if empty >= 2 {
                break;
            }
        } else {
            empty = 0;
            if now() >= deadline {
                eprintln!(
                    "citrus quiet: not quiet after {} min, the window is closed; still running: {}",
                    options.drain_minutes,
                    busy.join("; ")
                );
                return Ok(75);
            }
            let text = busy.join("; ");
            if text != said {
                eprintln!("citrus quiet: nothing new starts here; waiting for: {text}");
                said = text;
            }
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    window.draining = false;
    window.until = now() + (options.minutes * 60) as f64;
    if options.command.is_empty() {
        window.pid = 0;
    }
    save(&path, &window)?;
    println!(
        "quiet for {} min: the pool agent and the lanes of this machine start nothing",
        options.minutes
    );
    let outside = outside();
    if !outside.is_empty() {
        println!(
            "warning, busy outside the lanes (Citrus does not stop these): {}",
            outside.join("; ")
        );
    }
    if options.command.is_empty() {
        closing.armed = false;
        println!(
            "run the measurement from this directory; `citrus quiet --end` ends the window early"
        );
        return Ok(0);
    }
    let argv = crate::lanes::argv(options.command);
    let status = std::process::Command::new(&argv[0])
        .args(&argv[1..])
        .env(ID_ENV, &id)
        .status()
        .with_context(|| format!("run {}", argv[0]))?;
    if now() > window.until {
        eprintln!(
            "citrus quiet: the command outlived its {} min; the last part was not quiet",
            options.minutes
        );
    }
    Ok(status.code().unwrap_or(1))
}

pub fn end() -> Result<()> {
    match active() {
        Some(window) => {
            std::fs::remove_file(path())?;
            println!("ended: {}", window.label);
        }
        None => println!("no quiet window"),
    }
    Ok(())
}

pub fn status(json: bool) -> Result<()> {
    let window = active();
    if json {
        println!("{}", serde_json::json!({"quiet": window}));
    } else {
        match window {
            Some(window) => println!("{}", window.note(now())),
            None => println!("no quiet window"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(until: f64, pid: i64) -> Window {
        Window {
            id: "w1".into(),
            label: "calls".into(),
            cwd: "/work/calls".into(),
            pid,
            opened: 0.0,
            until,
            draining: false,
        }
    }

    #[test]
    fn a_window_ends_with_its_time_or_its_process() {
        let dir = crate::tempfile::tempdir().unwrap();
        let path = dir.path().join("quiet.window");
        assert_eq!(active_at(&path, 10.0), None);
        save(&path, &window(100.0, 0)).unwrap();
        assert!(active_at(&path, 99.0).is_some());
        assert_eq!(active_at(&path, 100.0), None);
        save(&path, &window(100.0, i64::from(std::process::id()))).unwrap();
        assert!(active_at(&path, 99.0).is_some());
        save(&path, &window(100.0, i64::from(i32::MAX))).unwrap();
        assert_eq!(active_at(&path, 99.0), None);
        close(&path, "another");
        assert!(path.exists());
        close(&path, "w1");
        assert!(!path.exists());
    }

    /// 22.12: a failed read was taken as "no measurement here".
    #[test]
    fn an_unreadable_state_is_busy_for_a_while() {
        let dir = crate::tempfile::tempdir().unwrap();
        let path = dir.path().join("quiet.window");
        std::fs::write(&path, "{ half").unwrap();
        let at = now();
        assert!(
            active_at(&path, at)
                .unwrap()
                .label
                .contains("taken as busy")
        );
        assert_eq!(active_at(&path, at + 3700.0), None);
    }

    #[test]
    fn only_the_measurement_passes() {
        let w = window(100.0, 0);
        assert!(admits(&w, Some("w1"), false, "/elsewhere"));
        assert!(admits(&w, None, true, "/work/calls/sub"));
        assert!(!admits(&w, None, true, "/work/other"));
        assert!(!admits(&w, None, false, "/work/calls"));
        assert!(!admits(&w, Some("w0"), false, "/work/calls"));
    }
}
