//! The browsers of the Mac as a shared Citrus resource (owner 20.12, hub 24834;
//! 25.12, hub 27892).
//!
//! The owner's Safari (signed in to Threads, TikTok) and the Chrome with the
//! Google and Yandex sign-ins (debugging port [`CHROME_PORT`]) serve every
//! agent session. Before this, sessions kept their own windows, memory grew
//! and Safari hung when the Mac ran short. Now a session takes a lease:
//! `citrus browser hold` opens one Safari window (`--app chrome`: one Chrome
//! tab) and closes it on `citrus browser release`, at the end of `--minutes`,
//! on a signal, or when the agent session that asked is gone. A lease whose
//! holder died without closing (SIGKILL) is swept by the next hold, release,
//! status or sweep.
//!
//! What a sweep may close: windows Citrus opened itself (a lease or a line of
//! `browser/journal.jsonl` from the same launch of the browser), and headless
//! Chromes whose agent session is gone. Any other window is only counted and
//! shown. A page that objects to closing (an unsaved form that asks "leave?")
//! is never closed on its own, nor is a window that got another tab, maybe
//! the owner's: the lease stays, marked, until somebody releases it. A form
//! whose page does not ask cannot be told from a finished one.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const LANE: &str = "browser";
/// Tabs of the signed-in Chrome wait in their own lane: a tab costs less than
/// a Safari window and must not take its place.
pub const CHROME_LANE: &str = "browser-chrome";
/// Safari windows of agents at once: a TikTok form and its reader (one session
/// needs both) and one more. Four did not fit in memory (20.12).
pub const CAPACITY: usize = 3;
/// Chrome tabs of agents at once.
pub const CHROME_CAPACITY: usize = 4;
/// The debugging port of the signed-in Chrome.
pub const CHROME_PORT: u16 = 9333;
/// More windows than this outside leases is worth a word to the lead.
pub const OUTSIDE_LIMIT: usize = 5;
pub const DEFAULT_MINUTES: u64 = 30;
pub const MAX_MINUTES: u64 = 240;

static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    SIGNAL.store(signal, Ordering::SeqCst);
}

fn root() -> PathBuf {
    crate::lanes::root().join("browser")
}

/// Whether `lane` is one of the browser lanes.
pub fn is_lane(lane: &str) -> bool {
    lane == LANE || lane == CHROME_LANE
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum App {
    #[default]
    Safari,
    Chrome,
}

impl App {
    pub fn parse(name: &str) -> Result<Self> {
        match name {
            "safari" => Ok(Self::Safari),
            "chrome" => Ok(Self::Chrome),
            other => bail!("no browser {other:?}: safari or chrome"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Safari => "safari",
            Self::Chrome => "chrome",
        }
    }

    fn lane(self) -> &'static str {
        match self {
            Self::Safari => LANE,
            Self::Chrome => CHROME_LANE,
        }
    }
}

/// A Safari window number or a Chrome tab id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    Window(i64),
    Tab(String),
}

impl Default for Id {
    fn default() -> Self {
        Self::Window(0)
    }
}

impl std::fmt::Display for Id {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Window(id) => write!(f, "{id}"),
            Self::Tab(id) => write!(f, "{id}"),
        }
    }
}

impl std::str::FromStr for Id {
    type Err = anyhow::Error;

    /// Chrome ids are 32 hex digits; anything else but a number is a mistake
    /// (the id becomes a file name).
    fn from_str(text: &str) -> Result<Self> {
        if text.len() == 32 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(Self::Tab(text.to_owned()));
        }
        match text.parse() {
            Ok(id) => Ok(Self::Window(id)),
            Err(_) => bail!("{text:?} is neither a Safari window nor a Chrome tab"),
        }
    }
}

fn lease_path(window: &Id) -> PathBuf {
    root().join(format!("{window}.json"))
}

fn release_path(window: &Id) -> PathBuf {
    root().join(format!("{window}.release"))
}

/// An open lease: one window or tab held by one session.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Lease {
    pub window: Id,
    #[serde(default)]
    pub app: App,
    /// The launch of the browser the id belongs to: ids start over with it.
    #[serde(default)]
    pub launch: String,
    pub label: String,
    /// The `browser session` process that holds the window.
    pub pid: i64,
    /// The agent session that asked; the lease ends when it is gone.
    pub owner: i64,
    pub since: f64,
    /// When the lease ends by itself (0: a lease of an older Citrus).
    #[serde(default)]
    pub until: f64,
    pub url: String,
    pub cwd: String,
    /// Why the window outlives its lease ("unsaved form").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
    /// The window was seen with other tabs. When one is left nobody can tell
    /// whose it is, so the lease ends without closing it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Ended {
    pub window: Id,
    #[serde(default)]
    pub app: App,
    #[serde(default)]
    pub launch: String,
    pub label: String,
    pub owner: i64,
    pub since: f64,
    pub held_seconds: f64,
    pub reason: String,
    pub url: String,
}

fn extend_path(window: &Id) -> PathBuf {
    root().join(format!("{window}.extend"))
}

/// Only "no such process" is dead: one that may not be signalled lives.
fn alive(pid: i64) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid > 1
        && (unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH))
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

/// A window as the browser reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Open {
    pub id: Id,
    pub url: String,
}

/// What closing a window now would lose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Gone,
    Clean,
    Unsaved,
    /// More tabs than the lease opened, maybe the owner's: only a release
    /// with `--discard` closes it.
    Tabs,
    /// Clean, but with a large frame of another site that cannot be asked: only
    /// a release closes it.
    Frame,
    /// The browser did not answer: nothing is closed on a guess.
    Unknown,
}

/// The browser behind a lease; tests put a fake one here.
trait Surface {
    /// The running launch (none: the browser is not running; an error: it did
    /// not say, which is no proof that it is gone).
    fn launch(&self) -> Result<Option<String>>;
    fn open(&self, url: &str) -> Result<Id>;
    /// Send a window that `open` left at its mark to the page (again, too).
    fn go(&self, _id: &Id, _url: &str) -> Result<()> {
        Ok(())
    }
    /// How long a browser that does not answer is asked again.
    fn patience(&self) -> Duration {
        Duration::from_secs(5)
    }
    fn page(&self, id: &Id) -> Page {
        self.look(id).0
    }
    /// What the page says and how many tabs its window has (0: not known).
    /// The number stands apart: a form that objects or a page that is silent
    /// must not hide that a tab of somebody else is there.
    fn look(&self, id: &Id) -> (Page, usize);
    /// Take away the objection of the page to closing.
    fn discard(&self, id: &Id);
    fn close(&self, id: &Id);
    fn windows(&self) -> Result<Vec<Open>>;
}

/// Asks the page and its frames the question the browser asks before it leaves:
/// `unsaved` when one of them would object, `frame` when a large frame of
/// another site cannot be asked. Its own handlers run as for a real close.
/// Not seen: a frame inside a shadow root. A frame of another site may still
/// open the dialog of Safari when a release closes the window.
const UNSAVED_JS: &str = "(function(){var far=false;function ask(w){var e=w.document.createEvent('BeforeUnloadEvent');e.initEvent('beforeunload',false,true);w.dispatchEvent(e);if(e.defaultPrevented||!!e.returnValue&&e.returnValue!==true)return true;var f=w.document.querySelectorAll('iframe,frame');for(var i=0;i<f.length;i++){var d=null;try{d=f[i].contentWindow&&f[i].contentWindow.document}catch(x){}if(d){if(ask(f[i].contentWindow))return true}else{var r=f[i].getBoundingClientRect();if(r.width>=200&&r.height>=200)far=true}}return false}return ask(window)?'unsaved':far?'frame':'clean'})()";
/// Takes the objections away, so that closing opens no dialog (a dialog in
/// Safari hangs every window, 22.12). A handler that still runs first is found
/// by asking again.
const DISCARD_JS: &str = "(function(){function free(w){w.onbeforeunload=null;w.addEventListener('beforeunload',function(e){e.stopImmediatePropagation()},true);var f=w.document.querySelectorAll('iframe,frame');for(var i=0;i<f.length;i++){try{if(f[i].contentWindow.document)free(f[i].contentWindow)}catch(x){}}}free(window);return 'free'})()";

/// A page that has nothing to lose whatever it answers.
fn blank(url: &str) -> bool {
    url.is_empty() || url.starts_with("about:blank") || url.starts_with("favorites:")
}

/// Close and look: a close that did nothing left a window open for two days
/// while the journal called it closed (window 3945, 23.12).
fn close_window(surface: &dyn Surface, id: &Id) -> bool {
    for _ in 0..3 {
        surface.close(id);
        for _ in 0..6 {
            if surface.page(id) == Page::Gone {
                return true;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    false
}

/// No answer in time, from Safari or from `ps`: the Mac is busy.
fn silence(error: &anyhow::Error) -> bool {
    let text = error.to_string();
    text.contains("(-1712)") || text.contains(PS_SILENT)
}

/// Asks until the browser answers, yes or no.
fn patiently<T>(patience: Duration, mut ask: impl FnMut() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    loop {
        match ask() {
            Err(error)
                if silence(&error)
                    && SIGNAL.load(Ordering::SeqCst) == 0
                    && start.elapsed() < patience =>
            {
                std::thread::sleep(Duration::from_millis(500).min(patience / 10));
            }
            answer => return answer,
        }
    }
}

/// The address a new window of ours shows first, before the pid and the time.
const MARK: &str = "about:blank#citrus-";
const NOT_RUNNING: &str = "Safari is not running";
const PS_SILENT: &str = "ps did not answer";

struct Safari;

impl Safari {
    fn script(&self, lines: &[&str]) -> Result<String> {
        // `tell application "Safari"` would start it.
        if self.launch()?.is_none() {
            bail!(NOT_RUNNING);
        }
        // Inside the tell block `tab` is Safari's class, not the character.
        let mut all = vec![
            "set sep to character id 9",
            "with timeout of 20 seconds",
            "tell application \"Safari\"",
        ];
        all.extend_from_slice(lines);
        all.extend_from_slice(&["end tell", "end timeout"]);
        osascript(&all)
    }

    /// The answer of every tab of the window to `code`, one per line.
    fn ask(&self, id: i64, code: &str) -> Result<String> {
        let tabs = format!("repeat with t in tabs of (first window whose id is {id})");
        let each = format!(
            "set out to out & (URL of t as text) & sep & (do JavaScript \"{code}\" in t) & linefeed"
        );
        let url_only = "set out to out & (URL of t as text) & sep & \"?\" & linefeed";
        self.script(&[
            "set out to \"\"",
            &tabs,
            "try",
            &each,
            "on error",
            "try",
            url_only,
            "on error",
            "set out to out & sep & \"?\" & linefeed",
            "end try",
            "end try",
            "end repeat",
            "return out",
        ])
    }
}

/// What the tabs of one window said: one that objects decides, and one that
/// said nothing leaves the window alone unless it is a blank page.
fn window_page(answers: &str) -> Page {
    let mut page = Page::Clean;
    let mut tabs = 0;
    for line in answers.lines().filter(|line| !line.is_empty()) {
        tabs += 1;
        let (url, answer) = line.rsplit_once('\t').unwrap_or((line, "?"));
        let url = if url == "missing value" { "" } else { url };
        match answer.trim() {
            "unsaved" => return Page::Unsaved,
            "clean" => {}
            "frame" if page == Page::Clean => page = Page::Frame,
            "frame" => {}
            _ if blank(url) => {}
            _ => page = Page::Unknown,
        }
    }
    match (tabs, page) {
        // A closed window may stay in Safari's list, without tabs.
        (0, _) => Page::Gone,
        (2.., Page::Clean | Page::Frame) => Page::Tabs,
        (_, page) => page,
    }
}

/// How long an asked-for Safari window may take. 26.12, load 89 and Safari
/// swapped out: 16 s for a count of its windows, and no window in a minute.
const PATIENCE: Duration = Duration::from_secs(600);
/// What a caller is told only once.
const SLOW: Duration = Duration::from_secs(30);

/// The window that shows `mark`. It is asked for already, so giving up early
/// would only leave it behind; a look that fails is no answer either. One that
/// comes after all is closed by the next sweep.
fn appeared(
    mark: &str,
    mut windows: impl FnMut() -> Result<Vec<Open>>,
    patience: Duration,
    pause: Duration,
) -> Result<Id> {
    let start = Instant::now();
    let mut told = false;
    loop {
        let failed = match windows() {
            Ok(open) => match open.into_iter().find(|open| open.url == mark) {
                Some(open) => return Ok(open.id),
                None => String::new(),
            },
            Err(error) if error.to_string().contains(NOT_RUNNING) => return Err(error),
            Err(error) => format!(" ({error})"),
        };
        if SIGNAL.load(Ordering::SeqCst) != 0 {
            bail!("stopped before the Safari window appeared: not holding any");
        }
        if start.elapsed() >= patience {
            bail!(
                "the new Safari window did not appear in {} min{failed}: not holding any",
                patience.as_secs() / 60
            );
        }
        if !told && start.elapsed() >= SLOW {
            told = true;
            eprintln!(
                "citrus browser: Safari is slow, the Mac is busy; its window is asked for, waiting up to {} min",
                patience.as_secs() / 60
            );
        }
        std::thread::sleep(pause);
    }
}

impl Surface for Safari {
    fn launch(&self) -> Result<Option<String>> {
        let output = Command::new("/bin/ps")
            .args(["-Axo", "pid=,lstart=,comm="])
            .env("LC_ALL", "C")
            // The start is printed in the caller's zone, and sessions differ.
            .env("TZ", "UTC")
            .output()
            .context("run ps")?;
        let text = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() || text.trim().is_empty() {
            bail!(PS_SILENT);
        }
        Ok(safari_launch(&text))
    }

    fn patience(&self) -> Duration {
        PATIENCE
    }

    fn go(&self, id: &Id, url: &str) -> Result<()> {
        if url != "about:blank" {
            self.script(&[&format!(
                "set URL of current tab of window id {id} to \"{url}\""
            )])?;
        }
        Ok(())
    }

    /// The window that shows this open's own mark. [`Surface::go`] sends it to
    /// the page once its lease is written: without the mark and without a lease
    /// no sweep would know it.
    /// Neither `id of front window` (Safari reports a hidden window of the
    /// owner's as front: the 20.12 smoke test closed the owner's Threads tab)
    /// nor "the one window more" (another session or the owner opens one at the
    /// same moment) is surely ours.
    fn open(&self, _url: &str) -> Result<Id> {
        let mark = format!(
            "{MARK}{}-{:.0}",
            std::process::id(),
            crate::lanes::now() * 1000.0
        );
        let asked = osascript(&[
            "with timeout of 30 seconds",
            &format!(
                "tell application \"Safari\" to make new document with properties {{URL:\"{mark}\"}}"
            ),
            "end timeout",
        ]);
        // -1712: no answer in time, but the window is on its way.
        if let Err(error) = asked
            && !silence(&error)
        {
            return Err(error);
        }
        // A Safari started again has forgotten the window.
        let first = self.launch().ok().flatten();
        let windows = || {
            if let (Some(first), Ok(Some(now))) = (&first, self.launch())
                && now != *first
            {
                bail!("{NOT_RUNNING} any more: another one was started");
            }
            self.windows()
        };
        appeared(&mark, windows, PATIENCE, Duration::from_millis(500))
    }

    fn look(&self, id: &Id) -> (Page, usize) {
        let Id::Window(id) = id else {
            return (Page::Unknown, 0);
        };
        match self.launch() {
            Ok(Some(_)) => {}
            Ok(None) => return (Page::Gone, 0),
            Err(_) => return (Page::Unknown, 0),
        }
        // Safari knows its tabs also when a page does not answer.
        let there = self.script(&[
            &format!("if (count of (every window whose id is {id})) is 0 then return 0"),
            &format!("return (count of tabs of window id {id})"),
        ]);
        let tabs = match there.as_deref().map(|text| text.trim().parse::<usize>()) {
            // A closed window may stay in the list, without tabs.
            Ok(Ok(0)) => return (Page::Gone, 0),
            Ok(Ok(tabs)) => tabs,
            _ => return (Page::Unknown, 0),
        };
        match self.ask(*id, UNSAVED_JS) {
            Ok(answers) => (window_page(&answers), tabs),
            Err(_) => (Page::Unknown, tabs),
        }
    }

    fn discard(&self, id: &Id) {
        if let Id::Window(id) = id {
            let _ = self.ask(*id, DISCARD_JS);
        }
    }

    fn close(&self, id: &Id) {
        let Id::Window(id) = id else {
            return;
        };
        let _ = self.script(&[&format!("close (every window whose id is {id})")]);
    }

    fn windows(&self) -> Result<Vec<Open>> {
        // A closed window may stay in the list without tabs: it holds no page.
        let text = self.script(&[
            "set out to \"\"",
            "repeat with w in windows",
            "try",
            "repeat with t in tabs of w",
            "set u to \"\"",
            "try",
            "set u to URL of t as text",
            "end try",
            "set out to out & (id of w) & sep & u & linefeed",
            "end repeat",
            "end try",
            "end repeat",
            "return out",
        ])?;
        Ok(safari_windows(&text))
    }
}

/// The process that opened the window still showing its mark.
fn marked_by(url: &str) -> Option<i64> {
    let (pid, _) = url.strip_prefix(MARK)?.split_once('-')?;
    pid.parse().ok()
}

/// Pid and start of the Safari in `ps -Axo pid=,lstart=,comm=`.
fn safari_launch(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (start, _) = line
            .trim()
            .strip_suffix("/Safari.app/Contents/MacOS/Safari")?
            .split_once(" /")?;
        Some(start.split_whitespace().collect::<Vec<_>>().join(" "))
    })
}

/// One row per window: its first tab with a page speaks for it.
fn safari_windows(text: &str) -> Vec<Open> {
    let mut out: Vec<Open> = Vec::new();
    for line in text.lines() {
        let Some((id, url)) = line.split_once('\t') else {
            continue;
        };
        let Ok(id) = id.trim().parse() else {
            continue;
        };
        let url = if url == "missing value" { "" } else { url };
        match out.iter_mut().find(|open| open.id == Id::Window(id)) {
            Some(open) if blank(&open.url) => url.clone_into(&mut open.url),
            Some(_) => {}
            None => out.push(Open {
                id: Id::Window(id),
                url: url.to_owned(),
            }),
        }
    }
    out
}

struct Chrome {
    port: u16,
}

impl Chrome {
    fn connect(&self) -> Result<TcpStream> {
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], self.port));
        let stream = TcpStream::connect_timeout(&address, Duration::from_secs(3))
            .with_context(|| format!("Chrome does not answer on port {}", self.port))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        Ok(stream)
    }

    /// Nothing listens on the port: Chrome is not running. A timeout is no proof.
    fn refused(&self) -> bool {
        self.connect().is_err_and(|error| {
            error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
        })
    }

    fn http(&self, method: &str, path: &str) -> Result<String> {
        let mut stream = self.connect()?;
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            self.port
        )?;
        let (head, mut body) = http_head(&mut stream)?;
        if !head.starts_with("HTTP/1.1 200") {
            bail!(
                "Chrome: {} on {path}",
                head.lines().next().unwrap_or_default()
            );
        }
        // Chrome keeps the connection open after the body it announced.
        let length: usize = header(&head, "content-length")
            .and_then(|value| value.parse().ok())
            .context("Chrome sent no Content-Length")?;
        while body.len() < length {
            let mut part = [0_u8; 16384];
            let read = stream.read(&mut part)?;
            if read == 0 {
                bail!("Chrome cut its answer short");
            }
            body.extend_from_slice(&part[..read]);
        }
        body.truncate(length);
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    fn pages(&self) -> Result<Vec<serde_json::Value>> {
        let all: Vec<serde_json::Value> = serde_json::from_str(&self.http("GET", "/json/list")?)?;
        Ok(all
            .into_iter()
            .filter(|target| target["type"] == "page")
            .collect())
    }

    /// `Runtime.evaluate` in the tab, over its debugging WebSocket.
    fn evaluate(&self, id: &str, code: &str) -> Result<String> {
        let mut stream = self.connect()?;
        write!(
            stream,
            "GET /devtools/page/{id} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: Y2l0cnVzLWJyb3dzZXItMQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
            self.port
        )?;
        let (head, mut rest) = http_head(&mut stream)?;
        if !head.starts_with("HTTP/1.1 101") {
            bail!("Chrome refused the tab {id}");
        }
        let call = serde_json::json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {"expression": code, "returnByValue": true, "timeout": 5000},
        });
        stream.write_all(&text_frame(call.to_string().as_bytes()))?;
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            while let Some((payload, used)) = frame(&rest) {
                rest.drain(..used);
                let answer: serde_json::Value =
                    serde_json::from_slice(&payload).unwrap_or_default();
                if answer["id"] == 1 {
                    return answer["result"]["result"]["value"]
                        .as_str()
                        .map(str::to_owned)
                        .context("the page gave no answer");
                }
            }
            let mut part = [0_u8; 16384];
            let read = stream.read(&mut part)?;
            if read == 0 {
                break;
            }
            rest.extend_from_slice(&part[..read]);
        }
        bail!("the page gave no answer")
    }
}

/// The head of an HTTP answer and the bytes read after it.
fn http_head(stream: &mut TcpStream) -> Result<(String, Vec<u8>)> {
    let mut data = Vec::new();
    loop {
        if let Some(at) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            let rest = data.split_off(at + 4);
            return Ok((String::from_utf8_lossy(&data).into_owned(), rest));
        }
        if data.len() > 65536 {
            bail!("Chrome sent no HTTP head");
        }
        let mut part = [0_u8; 4096];
        let read = stream.read(&mut part)?;
        if read == 0 {
            bail!("Chrome closed the connection");
        }
        data.extend_from_slice(&part[..read]);
    }
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then_some(value.trim())
    })
}

/// A client's text frame. The mask is a rule of the protocol, not a secret:
/// the connection never leaves this machine.
fn text_frame(payload: &[u8]) -> Vec<u8> {
    const MASK: [u8; 4] = [0x43, 0x69, 0x74, 0x72];
    let mut out = vec![0x81];
    if let Ok(short) = u8::try_from(payload.len())
        .map_err(drop)
        .and_then(|n| if n < 126 { Ok(n) } else { Err(()) })
    {
        out.push(0x80 | short);
    } else if let Ok(medium) = u16::try_from(payload.len()) {
        out.push(0x80 | 126);
        out.extend_from_slice(&medium.to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
    }
    out.extend_from_slice(&MASK);
    out.extend(
        payload
            .iter()
            .zip(MASK.iter().cycle())
            .map(|(byte, mask)| byte ^ mask),
    );
    out
}

/// The first whole frame a server sent: its payload and its length on the wire.
fn frame(data: &[u8]) -> Option<(Vec<u8>, usize)> {
    let short = usize::from(*data.get(1)? & 0x7f);
    let (length, start): (usize, usize) = match short {
        126 => (
            usize::from(u16::from_be_bytes(data.get(2..4)?.try_into().ok()?)),
            4,
        ),
        127 => (
            usize::try_from(u64::from_be_bytes(data.get(2..10)?.try_into().ok()?)).ok()?,
            10,
        ),
        short => (short, 2),
    };
    let end = start.checked_add(length)?;
    Some((data.get(start..end)?.to_vec(), end))
}

impl Surface for Chrome {
    fn launch(&self) -> Result<Option<String>> {
        if self.refused() {
            return Ok(None);
        }
        let version: serde_json::Value = serde_json::from_str(&self.http("GET", "/json/version")?)?;
        // …/devtools/browser/<uuid>: a new one with every launch.
        let address = version["webSocketDebuggerUrl"]
            .as_str()
            .context("Chrome did not name its launch")?;
        Ok(address.rsplit('/').next().map(str::to_owned))
    }

    fn open(&self, url: &str) -> Result<Id> {
        // Chrome unescapes the query once: a `%` of the address itself survives only escaped.
        let url: String = url
            .bytes()
            .map(|byte| match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    char::from(byte).to_string()
                }
                _ => format!("%{byte:02X}"),
            })
            .collect();
        let tab: serde_json::Value =
            serde_json::from_str(&self.http("PUT", &format!("/json/new?{url}"))?)?;
        tab["id"].as_str().context("Chrome opened no tab")?.parse()
    }

    fn look(&self, id: &Id) -> (Page, usize) {
        let Id::Tab(id) = id else {
            return (Page::Unknown, 0);
        };
        let pages = match self.pages() {
            Ok(pages) => pages,
            Err(_) if self.refused() => return (Page::Gone, 0),
            Err(_) => return (Page::Unknown, 0),
        };
        let Some(page) = pages.iter().find(|page| page["id"] == id.as_str()) else {
            return (Page::Gone, 0);
        };
        if blank(page["url"].as_str().unwrap_or_default()) {
            return (Page::Clean, 1);
        }
        let page = match self.evaluate(id, UNSAVED_JS).as_deref() {
            Ok("clean") => Page::Clean,
            Ok("frame") => Page::Frame,
            Ok(_) => Page::Unsaved,
            Err(_) => Page::Unknown,
        };
        (page, 1)
    }

    fn discard(&self, id: &Id) {
        if let Id::Tab(id) = id {
            let _ = self.evaluate(id, DISCARD_JS);
        }
    }

    fn close(&self, id: &Id) {
        let Id::Tab(id) = id else {
            return;
        };
        let _ = self.http("GET", &format!("/json/close/{id}"));
    }

    fn windows(&self) -> Result<Vec<Open>> {
        Ok(self
            .pages()?
            .iter()
            .filter_map(|page| {
                Some(Open {
                    id: page["id"].as_str()?.parse().ok()?,
                    url: page["url"].as_str().unwrap_or_default().to_owned(),
                })
            })
            .collect())
    }
}

fn surface(app: App) -> Box<dyn Surface> {
    match app {
        App::Safari => Box::new(Safari),
        App::Chrome => Box::new(Chrome { port: CHROME_PORT }),
    }
}

fn journal(lease: &Lease, reason: &str) {
    let ended = Ended {
        window: lease.window.clone(),
        app: lease.app,
        launch: lease.launch.clone(),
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

/// Written whole: others read the file at any moment. Only the holder writes it
/// while it lives (`extend` and `release` leave it a request), a sweep after.
fn save(lease: &Lease) -> Result<()> {
    let path = lease_path(&lease.window);
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&temporary, serde_json::to_vec(lease)?)?;
    std::fs::rename(&temporary, &path)?;
    Ok(())
}

fn forget(window: &Id) {
    let _ = std::fs::remove_file(lease_path(window));
    let _ = std::fs::remove_file(release_path(window));
    let _ = std::fs::remove_file(extend_path(window));
}

/// End a lease: close its window unless that would lose a form, and write why
/// it ended. An error text means the window and the lease stay.
fn finish(
    surface: &dyn Surface,
    lease: &mut Lease,
    reason: &str,
    discard: bool,
) -> std::result::Result<(), &'static str> {
    let reason = match surface.launch() {
        // Overloaded is not closed.
        Err(_) => return Err("the browser does not answer"),
        Ok(None) => "browser closed",
        // The number may name a window of the owner's by now.
        Ok(Some(_)) if lease.launch.is_empty() => "launch unknown",
        // The ids of another launch name other windows now.
        Ok(Some(launch)) if launch != lease.launch => "browser restarted",
        Ok(Some(_)) => {
            if discard {
                surface.discard(&lease.window);
            }
            let (page, tabs) = surface.look(&lease.window);
            if tabs > 1 && !lease.shared {
                lease.shared = true;
                let _ = save(lease);
            }
            if lease.shared && !discard && tabs == 1 {
                journal(lease, HANDED_OVER);
                forget(&lease.window);
                return Ok(());
            }
            let close = match page {
                Page::Unsaved => return Err("unsaved form"),
                Page::Unknown if !discard => return Err("the page does not answer"),
                Page::Tabs if !discard => return Err(OTHER_TABS),
                _ if tabs > 1 && !discard => return Err(OTHER_TABS),
                Page::Frame if !discard && reason != RELEASED => {
                    return Err("a frame of another site cannot be asked");
                }
                Page::Gone => false,
                _ => true,
            };
            if close && !close_window(surface, &lease.window) {
                return Err("the window did not close");
            }
            reason
        }
    };
    journal(lease, reason);
    forget(&lease.window);
    Ok(())
}

/// The end somebody asked for, not one that came by itself.
const RELEASED: &str = "released";
/// Why a window with more tabs than the lease opened stays.
const OTHER_TABS: &str = "it has other tabs: close yours in the window";
/// The end of a lease whose window went on with a tab of somebody else.
const HANDED_OVER: &str = "left to its other tab";

/// The end of a lease in words: the window may be open still.
fn farewell(window: &Id) -> &'static str {
    let last = ended().into_iter().rev().find(|end| end.window == *window);
    if last.is_some_and(|end| end.reason == HANDED_OVER) {
        "the lease is over, but the window stays open: it had other tabs and one is left. If that tab is yours, close it yourself"
    } else {
        "closed"
    }
}

/// Write down why the window outlives its lease.
fn keep(lease: &mut Lease, why: &str) -> Result<()> {
    lease.kept = Some(why.to_owned());
    save(lease)
}

/// The journal of ended leases, oldest first.
fn ended() -> Vec<Ended> {
    std::fs::read_to_string(root().join("journal.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Close what leases left behind: windows whose holder died without closing
/// them, and windows of ended leases that are still open.
pub fn sweep() -> usize {
    sweep_app(App::Safari, &Safari) + sweep_app(App::Chrome, &Chrome { port: CHROME_PORT })
}

fn sweep_app(app: App, surface: &dyn Surface) -> usize {
    let mut swept = 0;
    for mut lease in leases().into_iter().filter(|lease| lease.app == app) {
        if alive(lease.pid) {
            continue;
        }
        match finish(surface, &mut lease, "holder died", false) {
            Ok(()) => swept += 1,
            Err(why) if lease.kept.as_deref() != Some(why) => {
                let _ = keep(&mut lease, why);
            }
            Err(_) => {}
        }
    }
    let Ok(Some(launch)) = surface.launch() else {
        return swept;
    };
    let past: Vec<Id> = ended()
        .into_iter()
        .filter(|ended| ended.app == app && ended.launch == launch)
        .filter(|ended| ended.reason != HANDED_OVER)
        .map(|ended| ended.window)
        .collect();
    let leased: Vec<Id> = leases().into_iter().map(|lease| lease.window).collect();
    for open in surface.windows().unwrap_or_default() {
        // An open that failed halfway left its marked window and no lease.
        let abandoned = marked_by(&open.url).is_some_and(|pid| !alive(pid));
        if (past.contains(&open.id) || abandoned)
            && !leased.contains(&open.id)
            && surface.page(&open.id) == Page::Clean
            && close_window(surface, &open.id)
        {
            swept += 1;
        }
    }
    swept
}

/// `citrus browser hold`: wait for the browser's lane, then hold one window.
pub fn hold(
    app: App,
    label: Option<&str>,
    minutes: u64,
    url: Option<&str>,
    priority: i32,
) -> Result<i32> {
    if !cfg!(target_os = "macos") {
        bail!("the browser lanes are Safari and Chrome on the Mac");
    }
    let minutes = minutes.clamp(1, MAX_MINUTES);
    let url = checked_url(url.unwrap_or("about:blank"))?;
    if app == App::Chrome && surface(app).launch()?.is_none() {
        bail!("the signed-in Chrome does not answer on port {CHROME_PORT}");
    }
    sweep();
    let exe = std::env::current_exe().context("this Citrus executable")?;
    let label = label.map_or_else(|| format!("browser {url}"), str::to_owned);
    let command = vec![
        exe.display().to_string(),
        "browser".into(),
        "session".into(),
        "--app".into(),
        app.name().into(),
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
        lane: app.lane(),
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

/// Why a lease ends now (none: it goes on).
fn reason_to_end(
    signal: bool,
    released: bool,
    owner_alive: bool,
    now: f64,
    until: f64,
) -> Option<&'static str> {
    if signal {
        Some("signal")
    } else if released {
        Some(RELEASED)
    } else if !owner_alive {
        Some("owner gone")
    } else if now >= until {
        Some("time")
    } else {
        None
    }
}

/// The lane's command: open the window, hold it, close it.
pub fn session(app: App, minutes: u64, owner: i64, url: &str, label: &str) -> Result<i32> {
    let url = checked_url(url)?;
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only stores into an atomic.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
    hold_window(&*surface(app), app, minutes, owner, url, label)
}

fn hold_window(
    surface: &dyn Surface,
    app: App,
    minutes: u64,
    owner: i64,
    url: &str,
    label: &str,
) -> Result<i32> {
    std::fs::create_dir_all(root())?;
    let window = surface.open(url)?;
    let since = crate::lanes::now();
    // Without its launch the lease could never tell its window again.
    let launch = patiently(surface.patience(), || {
        surface.launch()?.context("the browser is not running")
    });
    let launch = match launch {
        Ok(launch) => launch,
        Err(error) if close_window(surface, &window) => return Err(error),
        Err(error) => {
            bail!("{error}: not holding browser window {window}, which may still be open")
        }
    };
    let mut lease = Lease {
        window: window.clone(),
        app,
        launch,
        label: label.to_owned(),
        pid: i64::from(std::process::id()),
        owner,
        since,
        until: since + minutes as f64 * 60.0,
        url: url.to_owned(),
        cwd: std::env::current_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default(),
        kept: None,
        shared: false,
    };
    save(&lease)?;
    let sent = patiently(surface.patience(), || {
        // In another launch the number names another window, the owner's maybe.
        if surface.launch()?.as_ref() != Some(&lease.launch) {
            bail!("the browser was closed or started again");
        }
        surface.go(&window, url)
    });
    if let Err(error) = sent {
        // Closed now, or by a later sweep: the lease names it.
        if let Err(why) = finish(surface, &mut lease, "not opened", false) {
            keep(&mut lease, why)?;
            bail!(
                "{error}; browser window {window} stays open ({why}), the next sweep tries again"
            );
        }
        return Err(error);
    }
    // The time that was asked for begins with the page.
    let since = crate::lanes::now();
    lease.since = since;
    lease.until = since + minutes as f64 * 60.0;
    save(&lease)?;
    println!(
        "ready browser window {window}; give back with `citrus browser release {window}` (ends in {minutes} min)"
    );
    let _ = std::io::stdout().flush();
    let mut again = 0.0;
    loop {
        if let Ok(until) = std::fs::read_to_string(extend_path(&window)) {
            if let Ok(until) = until.parse::<f64>() {
                lease.until = until.min(since + MAX_MINUTES as f64 * 60.0);
                save(&lease)?;
            }
            // Gone means heard: `extend` waits for it.
            let _ = std::fs::remove_file(extend_path(&window));
        }
        let asked = std::fs::read_to_string(release_path(&window)).ok();
        let signal = SIGNAL.load(Ordering::SeqCst) != 0;
        let now = crate::lanes::now();
        let reason = reason_to_end(signal, asked.is_some(), alive(owner), now, lease.until);
        match reason {
            Some(reason) if signal || asked.is_some() || now >= again => {
                let discard = asked.as_deref() == Some(DISCARD);
                match finish(surface, &mut lease, reason, discard) {
                    Ok(()) => {
                        println!("browser window {window} ({reason}): {}", farewell(&window));
                        return Ok(0);
                    }
                    Err(why) => {
                        if lease.kept.as_deref() != Some(why) {
                            keep(&mut lease, why)?;
                            println!(
                                "browser window {window} stays open after its lease ({reason}): {why}"
                            );
                        }
                        let _ = std::fs::remove_file(release_path(&window));
                        // The next sweep takes it from here.
                        if signal {
                            return Ok(1);
                        }
                        again = now + 30.0;
                    }
                }
            }
            None if lease.kept.is_some() => {
                lease.kept = None;
                save(&lease)?;
            }
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// What a release request says when an unsaved form may be lost.
const DISCARD: &str = "discard";

/// The named leases, or the ones of this agent session.
fn chosen(windows: &[Id], all: bool) -> Vec<Lease> {
    let me = owner();
    leases()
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
        .collect()
}

/// `citrus browser release [WINDOW…] [--all]`: end leases (by default the
/// ones this agent session holds) and say whether the windows are closed.
pub fn release(windows: &[Id], all: bool, discard: bool) -> Result<i32> {
    sweep();
    let chosen = chosen(windows, all);
    if chosen.is_empty() {
        println!("no browser lease to release");
        return Ok(1);
    }
    let mut code = 0;
    for mut lease in chosen {
        let window = &lease.window.clone();
        let left = if alive(lease.pid) {
            std::fs::write(release_path(window), if discard { DISCARD } else { "" })?;
            let end = Instant::now() + Duration::from_secs(60);
            loop {
                std::thread::sleep(Duration::from_millis(200));
                if !lease_path(window).exists() {
                    break None;
                }
                if !release_path(window).exists() || Instant::now() >= end {
                    break leases()
                        .into_iter()
                        .find(|lease| lease.window == *window)
                        .map(|lease| lease.kept.unwrap_or_else(|| "no answer yet".into()));
                }
            }
        } else {
            let left = finish(&*surface(lease.app), &mut lease, RELEASED, discard).err();
            if let Some(why) = left {
                keep(&mut lease, why)?;
            }
            left.map(str::to_owned)
        };
        if let Some(why) = left {
            println!(
                "browser window {window} is still open: {why}. Finish there (send or cancel the form, close your tab) and release again, or `citrus browser release {window} --discard` closes the whole window and loses what is in it"
            );
            code = 1;
        } else {
            println!(
                "released browser window {window} ({}, held {:.0} s): {}",
                lease.label,
                crate::lanes::now() - lease.since,
                farewell(window)
            );
        }
    }
    Ok(code)
}

/// `citrus browser extend [WINDOW…] --minutes N`: N minutes from now, at most
/// [`MAX_MINUTES`] from the start (the lane ends a longer lease).
pub fn extend(windows: &[Id], minutes: u64) -> Result<i32> {
    let minutes = minutes.clamp(1, MAX_MINUTES);
    let chosen: Vec<Lease> = chosen(windows, false)
        .into_iter()
        .filter(|lease| alive(lease.pid))
        .collect();
    if chosen.is_empty() {
        println!("no browser lease to extend");
        return Ok(1);
    }
    let mut code = 0;
    for lease in chosen {
        let window = &lease.window;
        let asked = crate::lanes::now() + minutes as f64 * 60.0;
        let temporary = root().join(format!("{window}.extend{}", std::process::id()));
        std::fs::write(&temporary, asked.to_string())?;
        std::fs::rename(&temporary, extend_path(window))?;
        // The holder may be closing the window right now: only its answer counts.
        let end = Instant::now() + Duration::from_secs(90);
        while extend_path(window).exists()
            && lease_path(window).exists()
            && alive(lease.pid)
            && Instant::now() < end
        {
            std::thread::sleep(Duration::from_millis(200));
        }
        let heard = !extend_path(window).exists();
        let now = leases().into_iter().find(|now| now.window == *window);
        if let Some(now) = now.filter(|_| heard) {
            let left = ((now.until - crate::lanes::now()) / 60.0).round();
            println!("browser window {window} ends in {left:.0} min");
            if left + 1.0 < minutes as f64 {
                println!(
                    "that is the most: a lease lasts {} hours, then take a new one",
                    MAX_MINUTES / 60
                );
            }
        } else {
            let _ = std::fs::remove_file(extend_path(window));
            println!("browser window {window} was not extended: its lease is over");
            code = 1;
        }
    }
    Ok(code)
}

// ---------------------------------------------------------- hidden Chromes

/// A headless Chrome an agent's script started.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Hidden {
    pub pid: i64,
    pub start: String,
    /// The agent sessions above it, the nearest first (none: nobody saw).
    pub owners: Vec<i64>,
    /// One of them still runs.
    pub owned: bool,
}

struct Proc {
    pid: i64,
    parent: i64,
    start: String,
    command: String,
}

/// Rows of `ps -Axo pid=,ppid=,lstart=,command=`.
fn processes(text: &str) -> Vec<Proc> {
    text.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            let parent = words.next()?.parse().ok()?;
            let start = words.by_ref().take(5).collect::<Vec<_>>().join(" ");
            Some(Proc {
                pid,
                parent,
                start,
                command: words.collect::<Vec<_>>().join(" "),
            })
        })
        .collect()
}

/// The browser process itself, not its helpers nor a script that names it.
fn headless_chrome(command: &str) -> bool {
    let program = command.split(" --").next().unwrap_or(command);
    let named = [
        "/Google Chrome",
        "/Google Chrome for Testing",
        "/Chromium",
        "/chrome-headless-shell",
        "/headless_shell",
    ]
    .iter()
    .any(|name| program.ends_with(name));
    named
        && !command.contains(" --type=")
        && (command.contains(" --headless") || program.ends_with("headless-shell"))
}

fn agent(command: &str) -> bool {
    let program = command.split_whitespace().next().unwrap_or(command);
    let base = program.rsplit('/').next().unwrap_or(program);
    base == "claude" || base.starts_with("codex")
}

/// Every headless Chrome with the sessions above it, and those an earlier look
/// saw there (`known`, by pid and start): an orphan's parent is launchd. A
/// session may start another (`claude -p`): the browser is left alone while any
/// of them runs.
fn hidden_in(
    table: &[Proc],
    known: &[(i64, String, Vec<i64>)],
    alive: &dyn Fn(i64) -> bool,
) -> Vec<Hidden> {
    table
        .iter()
        .filter(|proc| headless_chrome(&proc.command))
        .map(|proc| {
            let mut above = proc.parent;
            let mut owners = Vec::new();
            for _ in 0..32 {
                let Some(next) = table.iter().find(|other| other.pid == above) else {
                    break;
                };
                if agent(&next.command) {
                    owners.push(next.pid);
                }
                above = next.parent;
            }
            let before = known
                .iter()
                .filter(|(pid, start, _)| *pid == proc.pid && *start == proc.start)
                .flat_map(|(_, _, owners)| owners);
            for owner in before {
                if !owners.contains(owner) {
                    owners.push(*owner);
                }
            }
            Hidden {
                pid: proc.pid,
                start: proc.start.clone(),
                owned: owners.iter().any(|owner| alive(*owner)),
                owners,
            }
        })
        .collect()
}

/// The headless Chromes now; those whose agent session is gone are stopped. One
/// that nobody saw starting is only shown.
fn sweep_hidden() -> (Vec<Hidden>, usize) {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-Axo", "pid=,ppid=,lstart=,command="])
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .output()
    else {
        return (Vec::new(), 0);
    };
    let table = processes(&String::from_utf8_lossy(&output.stdout));
    let path = root().join("hidden.json");
    let known: Vec<(i64, String, Vec<i64>)> = std::fs::read(&path)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default();
    let found = hidden_in(&table, &known, &alive);
    let seen: Vec<(i64, &str, &[i64])> = found
        .iter()
        .filter(|one| !one.owners.is_empty())
        .map(|one| (one.pid, one.start.as_str(), one.owners.as_slice()))
        .collect();
    let _ = std::fs::create_dir_all(root());
    if let Ok(text) = serde_json::to_vec(&seen) {
        let _ = std::fs::write(&path, text);
    }
    let (gone, left): (Vec<Hidden>, Vec<Hidden>) = found
        .into_iter()
        .partition(|one| !one.owners.is_empty() && !one.owned);
    for one in &gone {
        // SAFETY: a signal to the headless browser of a session that is gone.
        unsafe { libc::kill(one.pid as libc::pid_t, libc::SIGTERM) };
    }
    (left, gone.len())
}

// ---------------------------------------------------------------- status

/// Scheme and host: the rest of an address may carry a sign-in.
fn place(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.split(':').next().unwrap_or_default().to_owned();
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or(host);
    format!("{scheme}://{host}")
}

/// The open windows of one browser: leased, left by an ended lease, or outside.
fn windows_of(app: App, surface: &dyn Surface, leases: &[Lease]) -> serde_json::Value {
    let (launch, open) = match surface.launch().map(|launch| (launch, surface.windows())) {
        Ok((None, _)) => {
            return serde_json::json!({"running": false, "windows": [], "outside": 0});
        }
        Ok((Some(launch), Ok(open))) => (launch, open),
        Ok((_, Err(error))) => {
            return serde_json::json!({
                "running": true, "error": error.to_string(), "windows": [], "outside": 0,
            });
        }
        Err(error) => {
            return serde_json::json!({
                "running": true, "error": error.to_string(), "windows": [], "outside": 0,
            });
        }
    };
    let past = ended();
    let mut outside = 0;
    let windows: Vec<serde_json::Value> = open
        .iter()
        .map(|open| {
            let lease = leases
                .iter()
                .find(|lease| lease.app == app && lease.window == open.id);
            let past = past.iter().rev().find(|past| {
                past.app == app
                    && past.launch == launch
                    && past.window == open.id
                    && past.reason != HANDED_OVER
            });
            let (state, label) = match (lease, past) {
                (Some(lease), _) => ("leased", lease.label.as_str()),
                (None, Some(past)) => ("left", past.label.as_str()),
                (None, None) => ("outside", ""),
            };
            outside += usize::from(state == "outside");
            serde_json::json!({
                "id": open.id, "place": place(&open.url), "state": state, "label": label,
            })
        })
        .collect();
    serde_json::json!({"running": true, "windows": windows, "outside": outside})
}

/// Memory of the browsers (MiB, compressed and swapped pages included): the
/// pages of WebKit and the whole signed-in Chrome.
fn memory() -> serde_json::Value {
    let output = Command::new("/bin/ps")
        .args(["-Axo", "pid=,command="])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let port = format!("--remote-debugging-port={CHROME_PORT}");
    let (mut webkit, mut chrome) = (0_u64, 0_u64);
    for line in output.lines() {
        let Some((pid, command)) = line.trim().split_once(' ') else {
            continue;
        };
        let Ok(pid) = pid.parse::<i32>() else {
            continue;
        };
        if command.starts_with("/System/Library/Frameworks/WebKit.framework/")
            || command.ends_with("/Safari.app/Contents/MacOS/Safari")
        {
            webkit += crate::admission::footprint(pid);
        } else if command.contains(&port)
            && !command.contains(" --type=")
            && command
                .split(" --")
                .next()
                .is_some_and(|program| program.ends_with("/Google Chrome"))
        {
            chrome += crate::admission::tree_footprint(pid).0;
        }
    }
    serde_json::json!({"safari_mib": webkit >> 20, "chrome_mib": chrome})
}

/// Leases now, every open window and whose it is, the memory they take, and
/// the journal of the last `seconds`.
pub fn status(seconds: f64) -> serde_json::Value {
    let swept = sweep();
    let (hidden, stopped) = sweep_hidden();
    let since = crate::lanes::now() - seconds;
    let ended: Vec<Ended> = ended()
        .into_iter()
        .filter(|line| line.since >= since)
        .collect();
    let held: f64 = ended.iter().map(|line| line.held_seconds).sum();
    let leases = leases();
    let safari = windows_of(App::Safari, &Safari, &leases);
    let chrome = windows_of(App::Chrome, &Chrome { port: CHROME_PORT }, &leases);
    let outside = safari["outside"].as_u64().unwrap_or(0) + chrome["outside"].as_u64().unwrap_or(0);
    serde_json::json!({
        "capacity": CAPACITY,
        "chrome_capacity": CHROME_CAPACITY,
        "kept": leases.iter().filter(|lease| lease.kept.is_some()).count(),
        "leases": leases,
        "swept": swept,
        "safari": safari,
        "chrome": chrome,
        "outside": outside,
        "outside_limit": OUTSIDE_LIMIT,
        "hidden": hidden,
        "hidden_stopped": stopped,
        "memory": memory(),
        "ended": ended.len(),
        "held_seconds": held,
        "recent": ended.iter().rev().take(10).collect::<Vec<_>>(),
    })
}

// ---------------------------------------------------------------- hook

/// `~/.config/citrus/browser-only`: agents open windows only through a lease.
/// Without the file the hook writes the violation down and lets it pass.
pub fn enforced() -> bool {
    std::env::var_os("HOME").is_some_and(|home| {
        PathBuf::from(home)
            .join(".config/citrus/browser-only")
            .exists()
    })
}

/// Text that opens a window or a tab when something runs it.
fn opens(text: &str) -> Option<&'static str> {
    let safari = text.contains("Safari");
    if safari && text.contains("make new document") {
        return Some("a Safari window");
    }
    if safari && text.contains("make new tab") {
        return Some("a Safari tab");
    }
    // Only the shared Chrome: a script's own headless one is counted instead.
    if text.contains(&CHROME_PORT.to_string())
        && (text.contains("/json/new") || text.contains("Target.createTarget"))
    {
        return Some("a tab of the signed-in Chrome");
    }
    None
}

/// A command of an agent that opens a browser window past the lease, itself or
/// in the script it runs.
pub fn unmanaged(command: &str, cwd: &std::path::Path) -> Option<&'static str> {
    let text = crate::lanes::without_written_text(command);
    if text.contains("citrus browser hold") {
        return None;
    }
    let mut dir = cwd.to_owned();
    // Quoted text (a commit message, a pattern of grep) starts nothing here.
    for call in crate::lanes::calls(&text) {
        let base = call.base();
        // What these get, in quotes or a here-document, is a program.
        if (base.starts_with("python") || matches!(base, "osascript" | "node" | "curl"))
            && let Some(what) = opens(&text)
        {
            return Some(what);
        }
        if base == "cd" && !call.arg(1).is_empty() {
            dir.push(expand(call.arg(1)));
        }
        if base == "open" && opens_page(&text) {
            return Some("a browser window");
        }
        // A script runs as the command itself or under its interpreter; to
        // `wc`, `cp` or `bash -n` it is a file.
        let script = |word: &&String| {
            [".py", ".js", ".mjs", ".sh", ".scpt", ".applescript"]
                .iter()
                .any(|end| word.ends_with(end))
        };
        let interpreter = base.starts_with("python") || matches!(base, "node" | "osascript");
        let script = if call.syntax_only {
            None
        } else if interpreter {
            let words = call.words.iter().skip(1).take(4);
            words.take_while(|word| *word != "-m").find(script)
        } else {
            call.words.first().filter(script)
        };
        if let Some(script) = script {
            let path = dir.join(expand(script));
            if std::fs::metadata(&path).is_ok_and(|meta| meta.len() <= 256 * 1024)
                && let Ok(text) = std::fs::read_to_string(&path)
                && !text.contains("citrus browser")
                && let Some(what) = opens(&text)
            {
                return Some(what);
            }
        }
    }
    None
}

/// Whether an `open` in this command line shows a page: an address, a local
/// page or the browser itself. Read with its quotes: the address mostly has them.
fn opens_page(text: &str) -> bool {
    commands(text).iter().any(|words| {
        // Past assignments and wrappers (`nohup`, `timeout 5`, `nice -n 5`).
        let wrapper = |word: &String| {
            matches!(
                word.rsplit('/').next().unwrap_or(word),
                "env"
                    | "exec"
                    | "time"
                    | "nice"
                    | "nohup"
                    | "caffeinate"
                    | "command"
                    | "sudo"
                    | "timeout"
                    | "gtimeout"
            ) || word.starts_with(|c: char| c == '-' || c.is_ascii_digit())
                || word.contains('=') && !word.starts_with('/')
        };
        let first = words.iter().position(|word| !wrapper(word));
        let open = |at: &usize| words[*at] == "open" || words[*at].ends_with("/open");
        let Some(at) = first.filter(open) else {
            // The script of `bash -c '…'`.
            let script = words.iter().position(|word| word == "-c");
            let script = script.and_then(|at| words.get(at + 1));
            return script.is_some_and(|script| opens_page(script));
        };
        words[at + 1..].iter().any(|word| {
            word.starts_with("http://")
                || word.starts_with("https://")
                || word.ends_with(".html")
                || word.ends_with(".htm")
                || matches!(
                    word.rsplit('/')
                        .next()
                        .unwrap_or(word)
                        .trim_end_matches(".app"),
                    "Safari" | "Google Chrome"
                )
        })
    })
}

/// The commands of a shell line as words without their quotes: a quoted text
/// stays one word.
fn commands(text: &str) -> Vec<Vec<String>> {
    let mut all = vec![Vec::new()];
    let mut word: Option<String> = None;
    let mut quote = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), c) if c == open => quote = None,
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None | Some('"'), '\\') => word.get_or_insert_default().extend(chars.next()),
            (None, c) if c.is_whitespace() || ";|&()`{}".contains(c) => {
                if let (Some(word), Some(last)) = (word.take(), all.last_mut()) {
                    last.push(word);
                }
                if c == '\n' || !c.is_whitespace() {
                    all.push(Vec::new());
                }
            }
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    if let (Some(word), Some(last)) = (word, all.last_mut()) {
        last.push(word);
    }
    all
}

fn expand(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

pub fn refusal(what: &str) -> String {
    format!(
        "{what} opens only through a Citrus lease, which closes it afterwards. Run in the background:\n  citrus browser hold --url <page> --minutes 30 --label \"<task>\"            # Safari\n  citrus browser hold --app chrome --url <page> --minutes 30 --label \"<task>\"  # Chrome signed in to Google and Yandex\nIt prints `ready browser window <id>`; work in that window, then `citrus browser release`. More time: `citrus browser extend --minutes 30`. A script that asks for its own lease (it names `citrus browser`) runs as it is."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_safari_is_waited_for_and_a_failed_look_is_no_answer() {
        let _alone = alone();
        let mark = format!("{MARK}1-2");
        let open = |url: &str| Open {
            id: Id::Window(7),
            url: url.into(),
        };
        let wait = |looks: Vec<Result<Vec<Open>>>, patience| {
            let mut looks = looks.into_iter();
            let seen = appeared(
                &mark,
                || looks.next().unwrap_or_else(|| Ok(Vec::new())),
                patience,
                Duration::from_millis(1),
            );
            (seen.map_err(|error| error.to_string()), looks.len())
        };
        let long = Duration::from_secs(60);
        let late = vec![
            Err(anyhow::anyhow!("ps did not answer")),
            Ok(vec![open("https://www.threads.com/")]),
            Err(anyhow::anyhow!("osascript: AppleEvent timed out. (-1712)")),
            Ok(vec![open("https://www.threads.com/"), open(&mark)]),
        ];
        assert_eq!(wait(late, long).0.unwrap(), Id::Window(7));
        // Nobody waits for a Safari that has quit.
        let quit = vec![Err(anyhow::anyhow!(NOT_RUNNING)), Ok(vec![open(&mark)])];
        assert_eq!(wait(quit, long), (Err(NOT_RUNNING.into()), 1));
        let (never, _) = wait(Vec::new(), Duration::from_millis(5));
        assert!(never.unwrap_err().contains("did not appear"));
    }
    use std::cell::RefCell;

    /// A browser in memory: what each window would lose, and whether closing works.
    #[derive(Default)]
    struct Fake {
        launch: RefCell<String>,
        pages: RefCell<Vec<(i64, Page)>>,
        stuck: bool,
        stubborn: bool,
        /// How many times it does not answer `go`.
        silent: RefCell<usize>,
        /// It is started again while it is silent.
        restarts: bool,
        /// Tabs in each window (less than one: one).
        tabs: RefCell<usize>,
        closed: RefCell<Vec<i64>>,
    }

    impl Fake {
        fn with(pages: &[(i64, Page)]) -> Self {
            Self {
                launch: RefCell::new("one".into()),
                pages: RefCell::new(pages.to_vec()),
                ..Self::default()
            }
        }
    }

    fn number(id: &Id) -> i64 {
        match id {
            Id::Window(id) => *id,
            Id::Tab(_) => 0,
        }
    }

    impl Surface for Fake {
        fn launch(&self) -> Result<Option<String>> {
            match self.launch.borrow().as_str() {
                "busy" => bail!("no answer"),
                "" => Ok(None),
                launch => Ok(Some(launch.to_owned())),
            }
        }
        fn open(&self, _url: &str) -> Result<Id> {
            self.pages
                .borrow()
                .last()
                .map(|(id, _)| Id::Window(*id))
                .context("no window")
        }
        fn go(&self, _id: &Id, _url: &str) -> Result<()> {
            let left = *self.silent.borrow();
            if left > 0 {
                *self.silent.borrow_mut() = left - 1;
                if self.restarts {
                    *self.launch.borrow_mut() = "two".into();
                }
                bail!("osascript: AppleEvent timed out. (-1712)");
            }
            Ok(())
        }
        fn patience(&self) -> Duration {
            Duration::from_millis(50)
        }
        fn look(&self, id: &Id) -> (Page, usize) {
            let page = self
                .pages
                .borrow()
                .iter()
                .find(|(open, _)| *open == number(id))
                .map_or(Page::Gone, |(_, page)| *page);
            match page {
                Page::Gone => (page, 0),
                Page::Tabs => (page, 2),
                _ => (page, (*self.tabs.borrow()).max(1)),
            }
        }
        fn discard(&self, _id: &Id) {
            if !self.stubborn {
                self.pages.borrow_mut()[0].1 = Page::Clean;
            }
        }
        fn close(&self, id: &Id) {
            if !self.stuck {
                self.pages
                    .borrow_mut()
                    .retain(|(open, _)| *open != number(id));
                self.closed.borrow_mut().push(number(id));
            }
        }
        fn windows(&self) -> Result<Vec<Open>> {
            Ok(self
                .pages
                .borrow()
                .iter()
                .map(|(id, _)| Open {
                    id: Id::Window(*id),
                    url: "https://example.com/a?token=1".into(),
                })
                .collect())
        }
    }

    /// The tests share one directory of leases and one signal flag.
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = ONE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::lanes::tests::isolate();
        let _ = std::fs::remove_dir_all(root());
        std::fs::create_dir_all(root()).unwrap();
        SIGNAL.store(0, Ordering::SeqCst);
        guard
    }

    fn dead() -> i64 {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        child.wait().unwrap();
        i64::from(child.id())
    }

    fn me() -> i64 {
        i64::from(std::process::id())
    }

    fn lease(window: i64, pid: i64) -> Lease {
        Lease {
            window: Id::Window(window),
            launch: "one".into(),
            label: "task".into(),
            pid,
            owner: me(),
            since: crate::lanes::now(),
            ..Lease::default()
        }
    }

    fn reasons() -> Vec<String> {
        ended().into_iter().map(|line| line.reason).collect()
    }

    #[test]
    fn a_window_closes_on_release_on_time_on_a_signal_and_with_its_session() {
        for (window, reason) in [
            (1, "released"),
            (2, "time"),
            (3, "signal"),
            (4, "owner gone"),
        ] {
            let _alone = alone();
            let browser = Fake::with(&[(90, Page::Clean), (window, Page::Clean)]);
            let mut minutes = 30;
            let mut owner = me();
            match reason {
                "released" => std::fs::write(release_path(&Id::Window(window)), "").unwrap(),
                "time" => minutes = 0,
                "signal" => SIGNAL.store(libc::SIGTERM, Ordering::SeqCst),
                _ => owner = dead(),
            }
            let code =
                hold_window(&browser, App::Safari, minutes, owner, "about:blank", "t").unwrap();
            assert_eq!(code, 0, "{reason}");
            assert_eq!(*browser.closed.borrow(), [window], "only its own window");
            assert_eq!(reasons(), [reason]);
            assert!(leases().is_empty());
            SIGNAL.store(0, Ordering::SeqCst);
        }
    }

    #[test]
    fn the_window_of_a_killed_holder_is_swept() {
        let _alone = alone();
        let browser = Fake::with(&[(5, Page::Clean), (6, Page::Clean), (7, Page::Clean)]);
        save(&lease(5, dead())).unwrap();
        save(&lease(6, me())).unwrap();
        assert_eq!(sweep_app(App::Safari, &browser), 1);
        assert_eq!(
            *browser.closed.borrow(),
            [5],
            "a live lease and a window of others stay"
        );
        assert_eq!(reasons(), ["holder died"]);
        assert_eq!(leases().len(), 1);
    }

    #[test]
    fn an_unsaved_form_outlives_its_lease() {
        for page in [Page::Unsaved, Page::Unknown, Page::Frame, Page::Tabs] {
            let _alone = alone();
            let browser = Fake::with(&[(8, page)]);
            save(&lease(8, dead())).unwrap();
            assert_eq!(sweep_app(App::Safari, &browser), 0);
            assert!(browser.closed.borrow().is_empty());
            assert!(leases()[0].kept.is_some());
            assert!(reasons().is_empty(), "the lease is not over");
            // Its form is sent: the next sweep closes the window.
            browser.pages.borrow_mut()[0].1 = Page::Clean;
            assert_eq!(sweep_app(App::Safari, &browser), 1);
            assert!(leases().is_empty());
        }
        let _alone = alone();
        let mut browser = Fake::with(&[(8, Page::Unsaved)]);
        browser.stubborn = true;
        let mut held = lease(8, me());
        save(&held).unwrap();
        assert_eq!(
            finish(&browser, &mut held, "released", false),
            Err("unsaved form")
        );
        assert_eq!(
            finish(&browser, &mut held, RELEASED, true),
            Err("unsaved form"),
            "a page that still objects after a discard would open a dialog"
        );
        browser.stubborn = false;
        assert_eq!(finish(&browser, &mut held, RELEASED, true), Ok(()));
    }

    #[test]
    fn a_window_with_a_tab_of_somebody_else_is_never_closed_by_a_plain_release() {
        let _alone = alone();
        let browser = Fake::with(&[(8, Page::Tabs)]);
        let mut held = lease(8, dead());
        for reason in ["time", "owner gone", "signal", "holder died", RELEASED] {
            assert_eq!(finish(&browser, &mut held, reason, false), Err(OTHER_TABS));
        }
        assert!(held.shared && leases()[0].shared, "written down at once");
        // One tab is closed; the other may be the owner's.
        browser.pages.borrow_mut()[0].1 = Page::Clean;
        assert_eq!(sweep_app(App::Safari, &browser), 1);
        assert_eq!(reasons(), [HANDED_OVER]);
        assert!(leases().is_empty());
        assert_eq!(sweep_app(App::Safari, &browser), 0);
        assert!(browser.closed.borrow().is_empty());
        let browser = Fake::with(&[(9, Page::Tabs)]);
        let mut held = lease(9, me());
        held.shared = true;
        browser.pages.borrow_mut()[0].1 = Page::Clean;
        assert_eq!(finish(&browser, &mut held, RELEASED, true), Ok(()));
        assert_eq!(*browser.closed.borrow(), [9], "a discard closes it all");
    }

    #[test]
    fn a_form_or_a_silent_page_does_not_hide_the_other_tab() {
        for page in [Page::Unsaved, Page::Unknown] {
            let _alone = alone();
            let browser = Fake::with(&[(8, page)]);
            *browser.tabs.borrow_mut() = 2;
            let mut held = lease(8, me());
            assert!(finish(&browser, &mut held, RELEASED, false).is_err());
            // The form is sent and its tab closed: the owner's is left.
            browser.pages.borrow_mut()[0].1 = Page::Clean;
            *browser.tabs.borrow_mut() = 1;
            assert_eq!(finish(&browser, &mut held, RELEASED, false), Ok(()));
            assert!(browser.closed.borrow().is_empty());
            assert_eq!(reasons(), [HANDED_OVER]);
            assert!(farewell(&Id::Window(8)).contains("stays open"));
        }
    }

    #[test]
    fn a_frame_that_cannot_be_asked_closes_on_release() {
        let _alone = alone();
        let browser = Fake::with(&[(8, Page::Frame)]);
        let mut held = lease(8, me());
        for reason in ["time", "owner gone", "signal", "holder died"] {
            assert!(
                finish(&browser, &mut held, reason, false).is_err(),
                "{reason}"
            );
        }
        assert_eq!(finish(&browser, &mut held, RELEASED, false), Ok(()));
        assert_eq!(*browser.closed.borrow(), [8]);
    }

    #[test]
    fn a_marked_window_names_the_process_that_opened_it() {
        assert_eq!(
            marked_by("about:blank#citrus-4711-1798200000000"),
            Some(4711)
        );
        assert_eq!(marked_by("about:blank"), None);
        assert_eq!(marked_by("https://x.com/#citrus-4711-1"), None);
    }

    #[test]
    fn a_window_that_was_not_sent_to_its_page_is_not_lost() {
        let _alone = alone();
        let hold =
            |browser: &Fake| hold_window(browser, App::Safari, 0, me(), "https://x.com/", "t");
        // One slow answer: asked again.
        let slow = Fake {
            silent: RefCell::new(1),
            ..Fake::with(&[(8, Page::Clean)])
        };
        assert_eq!(hold(&slow).unwrap(), 0);
        assert_eq!(*slow.silent.borrow(), 0);
        // None at all: the window is closed with its lease.
        let silent = Fake {
            silent: RefCell::new(usize::MAX),
            ..Fake::with(&[(9, Page::Clean)])
        };
        let error = hold(&silent).unwrap_err().to_string();
        assert!(error.contains("-1712"), "{error}");
        assert_eq!(*silent.closed.borrow(), [9]);
        assert!(leases().is_empty());
        // Another Safari by now: its window 9 is not ours.
        let again = Fake {
            silent: RefCell::new(5),
            restarts: true,
            ..Fake::with(&[(9, Page::Clean)])
        };
        let error = hold(&again).unwrap_err().to_string();
        assert!(error.contains("started again"), "{error}");
        assert_eq!(*again.silent.borrow(), 4, "asked once");
        assert!(again.closed.borrow().is_empty());
        assert!(leases().is_empty());
        assert_eq!(reasons().last().unwrap(), "browser restarted");
        // Nor closed: its lease stays and names it for the next sweep.
        let stuck = Fake {
            silent: RefCell::new(usize::MAX),
            stuck: true,
            ..Fake::with(&[(10, Page::Clean)])
        };
        let error = hold(&stuck).unwrap_err().to_string();
        assert!(error.contains("next sweep"), "{error}");
        let left = leases();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].window, Id::Window(10));
        assert!(left[0].kept.is_some());
    }

    #[test]
    fn a_browser_that_does_not_answer_ends_no_lease() {
        let _alone = alone();
        let browser = Fake::with(&[(8, Page::Clean)]);
        save(&lease(8, dead())).unwrap();
        *browser.launch.borrow_mut() = "busy".into();
        assert_eq!(sweep_app(App::Safari, &browser), 0);
        assert_eq!(leases().len(), 1);
        assert!(hold_window(&browser, App::Safari, 1, me(), "about:blank", "t").is_err());
        *browser.launch.borrow_mut() = String::new();
        assert_eq!(sweep_app(App::Safari, &browser), 1);
        assert_eq!(reasons(), ["browser closed"]);
    }

    #[test]
    fn a_lease_without_a_launch_closes_nothing() {
        let _alone = alone();
        let browser = Fake::with(&[(8, Page::Clean)]);
        let old = Lease {
            launch: String::new(),
            ..lease(8, dead())
        };
        save(&old).unwrap();
        assert_eq!(sweep_app(App::Safari, &browser), 1);
        assert!(browser.closed.borrow().is_empty());
        assert_eq!(reasons(), ["launch unknown"]);
    }

    #[test]
    fn an_extension_is_heard_by_the_holder_and_never_revives_a_lease() {
        let _alone = alone();
        let browser = Fake::with(&[(8, Page::Unsaved)]);
        let id = Id::Window(8);
        // At its end already; the form keeps the window, the request moves the end.
        std::thread::scope(|scope| {
            let asks = scope.spawn(|| {
                while leases().first().is_none_or(|lease| lease.kept.is_none()) {
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(extend(&[Id::Window(8)], 5).unwrap(), 0);
                let held = leases().remove(0);
                SIGNAL.store(libc::SIGTERM, Ordering::SeqCst);
                held
            });
            assert_eq!(
                hold_window(&browser, App::Safari, 0, me(), "about:blank", "t").unwrap(),
                1
            );
            let held = asks.join().unwrap();
            assert!(held.until > held.since + 240.0);
        });
        SIGNAL.store(0, Ordering::SeqCst);
        forget(&id);
        assert_eq!(extend(&[id], 5).unwrap(), 1);
        assert!(leases().is_empty());
    }

    #[test]
    fn a_window_that_did_not_close_is_not_called_closed() {
        let _alone = alone();
        let mut browser = Fake::with(&[(9, Page::Clean)]);
        browser.stuck = true;
        let mut held = lease(9, me());
        save(&held).unwrap();
        assert!(finish(&browser, &mut held, "released", false).is_err());
        assert!(reasons().is_empty());
        assert_eq!(leases().len(), 1);
    }

    #[test]
    fn a_window_left_by_an_ended_lease_is_swept_only_in_the_same_launch() {
        let _alone = alone();
        let browser = Fake::with(&[(10, Page::Clean), (11, Page::Clean)]);
        journal(&lease(10, me()), "released");
        let shown = windows_of(App::Safari, &browser, &leases());
        assert_eq!(shown["windows"][0]["state"], "left");
        assert_eq!(shown["windows"][1]["state"], "outside");
        assert_eq!(shown["outside"], 1);
        *browser.launch.borrow_mut() = "two".into();
        assert_eq!(
            sweep_app(App::Safari, &browser),
            0,
            "10 is another window now"
        );
        *browser.launch.borrow_mut() = "one".into();
        assert_eq!(sweep_app(App::Safari, &browser), 1);
        assert_eq!(*browser.closed.borrow(), [10]);
    }

    #[test]
    fn a_lease_of_another_launch_ends_without_closing_anything() {
        let _alone = alone();
        let browser = Fake::with(&[(12, Page::Clean)]);
        *browser.launch.borrow_mut() = "two".into();
        save(&lease(12, dead())).unwrap();
        assert_eq!(sweep_app(App::Safari, &browser), 1);
        assert!(browser.closed.borrow().is_empty());
        assert_eq!(reasons(), ["browser restarted"]);
    }

    #[test]
    fn a_status_shows_no_address_beyond_the_host() {
        assert_eq!(place("https://user:pw@x.com/a?b=c#d"), "https://x.com");
        assert_eq!(place("https://x.com#tgWebAppData=1"), "https://x.com");
        assert_eq!(place("file:///Users/me/secret.html"), "file://");
        assert_eq!(place("about:blank"), "about");
        assert_eq!(place(""), "");
    }

    #[test]
    fn one_tab_that_objects_keeps_the_whole_window() {
        assert_eq!(
            window_page("https://a\tclean\nhttps://b\tclean\n"),
            Page::Tabs
        );
        assert_eq!(
            window_page("https://a\t?\nhttps://b\tunsaved\n"),
            Page::Unsaved
        );
        assert_eq!(
            window_page("https://a\tclean\nhttps://b\t?\n"),
            Page::Unknown
        );
        assert_eq!(
            window_page("favorites://\t?\nmissing value\t?\n"),
            Page::Tabs
        );
        assert_eq!(window_page("favorites://\t?\n"), Page::Clean);
        assert_eq!(window_page("https://a\tframe\n"), Page::Frame);
        assert_eq!(
            window_page("https://a\tframe\nhttps://b\tclean\n"),
            Page::Tabs
        );
        assert_eq!(window_page("about:blank#citrus-4711-1\t?\n"), Page::Clean);
        assert_eq!(window_page(""), Page::Gone, "closed, but still in the list");
    }

    #[test]
    fn safari_rows_become_windows() {
        let rows = "7\tmissing value\n7\thttps://a\n8\tfavorites://\n";
        let open = safari_windows(rows);
        assert_eq!(open.len(), 2);
        assert_eq!(open[0].url, "https://a");
        assert_eq!(open[1].id, Id::Window(8));
    }

    #[test]
    fn ids_of_both_browsers_are_told_apart_and_stay_file_names() {
        let tab = "0123456789ABCDEF0123456789ABCDEF";
        assert_eq!(tab.parse::<Id>().unwrap(), Id::Tab(tab.into()));
        assert_eq!("3945".parse::<Id>().unwrap(), Id::Window(3945));
        assert!("../x".parse::<Id>().is_err());
        let old = r#"{"window":5,"label":"l","pid":1,"owner":2,"since":1.0,"url":"u","cwd":"/"}"#;
        let old: Lease = serde_json::from_str(old).unwrap();
        assert_eq!((old.window, old.app), (Id::Window(5), App::Safari));
    }

    #[test]
    fn frames_carry_every_length() {
        for length in [0, 5, 125, 126, 70000] {
            let payload = vec![b'x'; length];
            let sent = text_frame(&payload);
            // The same frame unmasked, as a server sends it.
            let head = sent.len() - length - 4;
            let mut back = sent[..head].to_vec();
            back[1] &= 0x7f;
            back.extend_from_slice(&payload);
            assert_eq!(frame(&back).unwrap(), (payload, back.len()));
            assert!(frame(&back[..back.len() - 1]).is_none());
        }
    }

    /// A Chrome of one tab that answers over HTTP and its WebSocket.
    fn chrome(answer: &'static str) -> Chrome {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let tab = "0123456789ABCDEF0123456789ABCDEF";
            let mut open = true;
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let Ok((head, _)) = http_head(&mut stream) else {
                    continue;
                };
                let body = if head.contains("/devtools/page/") {
                    let _ =
                        stream.write_all(b"HTTP/1.1 101 Switching\r\nUpgrade: websocket\r\n\r\n");
                    let text =
                        serde_json::json!({"id": 1, "result": {"result": {"value": answer}}});
                    let text = text.to_string();
                    let mut reply = vec![0x81, u8::try_from(text.len()).unwrap()];
                    reply.extend_from_slice(text.as_bytes());
                    let _ = stream.write_all(&reply);
                    // Until the caller has read it and hung up.
                    let _ = stream.read(&mut [0_u8; 4096]);
                    let _ = stream.read(&mut [0_u8; 4096]);
                    continue;
                } else if head.contains("/json/close/") {
                    open = false;
                    "Target is closing".to_owned()
                } else if head.contains("/json/version") {
                    r#"{"webSocketDebuggerUrl":"ws://x/devtools/browser/launch-1"}"#.to_owned()
                } else if head.starts_with("PUT /json/new?https%3A%2F%2Fa%2F%2520%D1%8B") {
                    format!(r#"{{"id":"{tab}"}}"#)
                } else if open {
                    format!(
                        r#"[{{"id":"{tab}","type":"page","url":"https://a/"}},{{"id":"w","type":"worker","url":""}}]"#
                    )
                } else {
                    "[]".to_owned()
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length:{}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Chrome { port }
    }

    #[test]
    fn a_chrome_tab_is_opened_asked_and_closed() {
        let browser = chrome("clean");
        assert_eq!(browser.launch().unwrap().as_deref(), Some("launch-1"));
        let id = browser.open("https://a/%20ы").unwrap();
        assert_eq!(browser.windows().unwrap().len(), 1, "a worker is no tab");
        assert_eq!(browser.page(&id), Page::Clean);
        assert!(close_window(&browser, &id));
        assert_eq!(browser.page(&id), Page::Gone);
        let browser = chrome("unsaved");
        assert_eq!(browser.page(&id), Page::Unsaved);
        // Nothing listens there: Chrome is not running.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        assert_eq!(Chrome { port }.page(&id), Page::Gone);
        assert_eq!(Chrome { port }.launch().unwrap(), None);
    }

    #[test]
    fn a_headless_chrome_belongs_to_the_session_that_started_it() {
        let start = "Fri Dec 25 14:00:00 2026";
        let chrome = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        let rows = format!(
            "10 1 {start} /Users/me/.local/bin/claude --resume x\n\
             11 10 {start} python3 shot.py --headless\n\
             12 11 {start} {chrome} --headless=new --user-data-dir=/tmp/a\n\
             13 12 {start} {chrome} Helper --type=renderer --headless\n\
             14 1 {start} {chrome} --headless=new --user-data-dir=/tmp/b\n\
             15 1 {start} {chrome} --headless=new --user-data-dir=/tmp/c\n\
             16 1 {start} {chrome} --remote-debugging-port=9333\n"
        );
        let table = processes(&rows);
        let known = [
            (14, start.to_owned(), vec![99, 98]),
            // The pid is reused: another process than the one seen.
            (15, "Thu Dec 24 01:00:00 2026".to_owned(), vec![99]),
        ];
        let found = hidden_in(&table, &known, &|pid| pid == 10);
        let short: Vec<_> = found
            .iter()
            .map(|one| (one.pid, one.owners.clone(), one.owned))
            .collect();
        assert_eq!(
            short,
            [
                (12, vec![10], true),
                (14, vec![99, 98], false),
                (15, vec![], false)
            ]
        );
    }

    #[test]
    fn a_window_past_the_lease_is_found_in_the_command_and_in_its_script() {
        let dir = tempfile::tempdir().unwrap();
        let find = |command: &str| unmanaged(command, dir.path());
        std::fs::write(
            dir.path().join("neww.py"),
            "osa('tell application \"Safari\" to make new document')",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("lease.py"),
            "run(['citrus browser hold'])\nosa('tell application \"Safari\" to make new document')",
        )
        .unwrap();
        for command in [
            "osascript -e 'tell application \"Safari\" to make new document'",
            "curl -X PUT 'http://127.0.0.1:9333/json/new?about:blank'",
            "open -a Safari https://x.com",
            "sleep 1; open https://x.com",
            "python3 -I neww.py",
            "cd . && python3 ./neww.py",
            "bash -c 'open https://x.com'",
            "open page.html",
            "open \"https://x.com\"",
            "open -a \"Safari\" 'https://x.com'",
            "open -na 'Google Chrome'",
            "nohup /usr/bin/open 'https://x.com'",
            "bash -c 'open \"https://x.com\"'",
            "bash neww.py",
            "bash -n lease.py; python3 neww.py",
            "citrus browser status; osascript -e 'tell application \"Safari\" to make new tab'",
        ] {
            assert!(find(command).is_some(), "{command}");
        }
        for command in [
            "grep -rn 'make new document' Safari.md",
            "osascript -e 'tell application \"Safari\" to get id of windows'",
            "curl http://127.0.0.1:9333/json/list",
            "curl -X PUT http://127.0.0.1:9371/json/new",
            "open ~/Downloads/report.pdf",
            "git commit -m \"see; open https://x.com\"",
            "python3 -m py_compile neww.py",
            "grep -n Safari neww.py",
            "cat neww.py",
            "wc -l neww.py",
            "cp neww.py other.py",
            "ruff check neww.py",
            "head neww.py",
            "chmod +x neww.py",
            "open report.pdf; grep open \"https://x.com\"",
            "bash -n neww.py",
            "open report.pdf; echo \"open https://x.com\"",
            "python3 -I lease.py",
            "python3 -I missing.py",
            "citrus browser hold --url https://x.com",
        ] {
            assert_eq!(find(command), None, "{command}");
        }
    }

    #[test]
    fn urls_cannot_break_out_of_the_applescript_string() {
        assert!(checked_url("https://www.threads.net/@x").is_ok());
        assert!(checked_url("about:blank").is_ok());
        assert!(checked_url("https://x\" & do shell script \"id").is_err());
        assert!(checked_url("a\\b").is_err());
        assert!(checked_url("a\nb").is_err());
    }

    #[test]
    fn a_launch_of_safari_is_its_pid_and_start() {
        let rows = "\
  744 Tue Dec 22 19:43:00 2026 /System/Cryptexes/App/usr/libexec/com.apple.Safari.History\n\
22186 Tue Dec 22  9:57:00 2026 /System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app/Contents/MacOS/Safari\n";
        assert_eq!(
            safari_launch(rows).as_deref(),
            Some("22186 Tue Dec 22 9:57:00 2026")
        );
        assert_eq!(
            safari_launch("1 Tue Dec 22 19:43:00 2026 /sbin/launchd\n"),
            None
        );
    }

    #[test]
    fn the_journal_line_says_who_and_how_long() {
        let _alone = alone();
        let mut held = lease(7, me());
        held.since -= 60.0;
        journal(&held, "released");
        let line = &ended()[0];
        assert_eq!((line.owner, line.window.clone()), (me(), Id::Window(7)));
        assert!((60.0..70.0).contains(&line.held_seconds));
    }
}
