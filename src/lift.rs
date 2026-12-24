//! Normal macOS priority for the lane commands that matter most.
//!
//! What a LaunchAgent without `ProcessType` starts (a tmux server with agent
//! sessions) runs under a `utility` QoS clamp: base priority 20, not 31. The
//! clamp passes to every descendant and nothing inside lifts it: neither
//! `posix_spawn` with another process type, nor a thread's QoS, nor
//! `setpriority`. On a busy Mac one such process got 17% of a core where a
//! launchd job with `ProcessType` `Interactive` got all of it (24.12).
//!
//! So with `CITRUS_LANE_NORMAL_PRIORITY=1` a lowered `citrus lane run` of
//! priority `owner-build` or `release` lets such a job start its command:
//!
//! - The job is this binary ([`command`]). It connects to a socket in a private
//!   directory and gets the command there: arguments, environment, limits and,
//!   as descriptors, the directory and the streams. The property list has only
//!   the path of the binary and of that directory.
//! - The command leads a process group, as always, and its pid is the entry's
//!   `child`: the memory ceiling, the time limit and the stop of an orphan look
//!   from there down and see what they always saw.
//! - The job tells how the command ended. If this process goes first (SIGKILL),
//!   the job stops the group and takes itself out of launchd.
//! - Until the whole order is delivered nothing has started, so any failure up
//!   to there starts the command the usual way. After it, never again.
//! - Under an old script that holds a lane's legacy lock the command stays this
//!   process's child: a nested `citrus lane run` looks for the script above it.

// The types of the system calls differ between Linux and macOS.
#![allow(clippy::unnecessary_cast)]

use std::ffi::OsString;
use std::fs::{File, Permissions};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};

/// The first argument of the job: not a command for people.
pub const COMMAND: &str = "__lane-command";
const SWITCH: &str = "CITRUS_LANE_NORMAL_PRIORITY";
/// The binary may be replaced between the two starts.
const PROTOCOL: &str = "1";
/// For the tests: a job that never comes.
const STUCK: &str = "stuck";
const LABEL: &str = "local.citrus.lane.";
/// Then the pid of the lane, `-` and random letters.
const DIRECTORY: &str = "citrus-lane-";
const DIRECTORIES: &str = "/tmp";
const SOCKET: &str = "s";
const PLIST: &str = "job.plist";
const LAUNCHCTL: &str = "/bin/launchctl";
/// How long launchd may take to start the job.
const START: Duration = Duration::from_secs(15);
/// How long one message may take.
const ANSWER: Duration = Duration::from_secs(30);
/// How long a cancelled lane waits to hear that its command started.
const LAST_WORD: Duration = Duration::from_secs(5);
/// Descriptors one message can carry on every system.
const MOST_FDS: usize = 200;

/// `QOS_CLASS_UTILITY` and `QOS_CLASS_DEFAULT` of `sys/qos.h`.
const UTILITY: i32 = 0x11;
const NORMAL: i32 = 0x15;

/// Processor time of commands that were not this process's children.
static ELSEWHERE_MICROS: AtomicU64 = AtomicU64::new(0);

pub fn cpu_elsewhere() -> f64 {
    ELSEWHERE_MICROS.load(Ordering::SeqCst) as f64 / 1e6
}

/// The QoS class of this thread; the main one has the clamp of its process.
#[cfg(target_os = "macos")]
fn qos() -> i32 {
    unsafe extern "C" {
        fn qos_class_self() -> libc::c_uint;
    }
    // SAFETY: a plain query without arguments.
    unsafe { qos_class_self() as i32 }
}

#[cfg(not(target_os = "macos"))]
fn qos() -> i32 {
    NORMAL
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Starter {
    Launchd,
    /// The tests' way: the same job as a plain child, on any system. The
    /// protocol it is told may be a wrong one.
    Own(&'static str),
}

/// Who starts the command, if not this process. `background` was asked for by
/// someone (`taskpolicy -b`), only `utility` is the session's accident.
fn starter(switch: Option<&str>, priority: &str, qos: i32) -> Option<Starter> {
    if !matches!(priority, "owner-build" | "release") {
        return None;
    }
    match switch? {
        "1" if cfg!(target_os = "macos") && qos == UTILITY => Some(Starter::Launchd),
        "test-own" if cfg!(debug_assertions) => Some(Starter::Own(PROTOCOL)),
        "test-refused" if cfg!(debug_assertions) => Some(Starter::Own("0")),
        "test-stuck" if cfg!(debug_assertions) => Some(Starter::Own(STUCK)),
        _ => None,
    }
}

/// The command of a lane, whoever started it.
#[derive(Debug)]
pub enum Running {
    Direct(Child),
    Lifted(Lifted),
}

impl Running {
    pub fn id(&self) -> u32 {
        match self {
            Running::Direct(child) => child.id(),
            Running::Lifted(lifted) => lifted.leader.unsigned_abs(),
        }
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self {
            Running::Direct(child) => child.try_wait(),
            Running::Lifted(lifted) => Ok(lifted.look(0)),
        }
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        match self {
            Running::Direct(child) => child.wait(),
            Running::Lifted(lifted) => loop {
                if let Some(status) = lifted.look(-1) {
                    return Ok(status);
                }
            },
        }
    }
}

/// Start the command, at normal priority if that is asked for and missing.
/// `command` has to lead its own process group; `cancelled` is not 0 once a
/// signal came. None: it came before the command said that it started.
/// `below`: what it runs looks for this process among its ancestors, so it is
/// not given to launchd.
pub fn spawn(
    command: &mut Command,
    lane: &str,
    priority: i32,
    below: bool,
    cancelled: &AtomicI32,
) -> io::Result<Option<Running>> {
    let switch = std::env::var(SWITCH).ok();
    let priority = crate::lanes::priority_name(priority);
    if let Some(starter) = starter(switch.as_deref(), priority, qos()) {
        match lift(command, starter, below, cancelled) {
            // A signal from now on is passed to the command.
            Ok(Ok(lifted)) => return Ok(Some(Running::Lifted(lifted))),
            _ if cancelled.load(Ordering::SeqCst) != 0 => return Ok(None),
            Ok(Err(error)) => return Err(error),
            Err(why) => {
                eprintln!(
                    "citrus lane {lane}: the command keeps the session's low priority: {why:#}"
                );
            }
        }
    }
    command.spawn().map(|child| Some(Running::Direct(child)))
}

/// The outer error: nothing was started. The inner one: the command could not
/// be started, or nobody knows whether it was; it must not be tried again.
fn lift(
    command: &Command,
    starter: Starter,
    below: bool,
    cancelled: &AtomicI32,
) -> Result<io::Result<Lifted>> {
    ensure!(!below, "it holds the lock of an old script");
    ensure!(
        !crate::lanes::under_legacy_lock(),
        "a script above holds the lock of a lane"
    );
    let order = Order::of(command);
    ensure!(order.extra.len() <= MOST_FDS, "too many open descriptors");
    let here = File::open(".").context("open the working directory")?;
    let exe = std::env::current_exe().context("find this binary")?;
    // Not $TMPDIR: the path of a socket has at most 103 bytes.
    let dir = tempfile::Builder::new()
        .prefix(&format!("{DIRECTORY}{}-", std::process::id()))
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(DIRECTORIES)
        .context("make a directory in /tmp")?;
    let listener = UnixListener::bind(dir.path().join(SOCKET)).context("open a socket")?;
    listener.set_nonblocking(true)?;
    let mut job = Job::start(starter, &exe, dir.path())?;
    let mut socket = accept(&listener, &mut job, cancelled)?;
    drop(listener);
    drop(dir);
    let hello = answer(&mut socket, cancelled, Some(ANSWER)).context("no word from the job")?;
    ensure!(
        hello.kind == HELLO && (hello.value >= NORMAL || starter != Starter::Launchd),
        "the job runs at low priority too"
    );
    let mut fds = vec![here.as_raw_fd(), 0, 1, 2];
    fds.extend(&order.extra);
    send_fds(&socket, &fds).context("pass the streams to the job")?;
    // A message cut short is refused at the other end: not started either.
    let text = serde_json::to_vec(&order)?;
    let mut message = u32::try_from(text.len())?.to_le_bytes().to_vec();
    message.extend(text);
    socket
        .write_all(&message)
        .context("pass the command to the job")?;
    // However long it takes: a job that dies closes the socket. The order is
    // out: after a signal the command may run already, and then the caller has
    // to end it before it gives the lane away.
    let word = answer(&mut socket, cancelled, None)
        .or_else(|_| answer(&mut socket, &AtomicI32::new(0), Some(LAST_WORD)));
    Ok(match word {
        Ok(frame) if frame.kind == STARTED => Ok(Lifted {
            leader: frame.value,
            socket,
            status: None,
            job: Some(job),
        }),
        Ok(frame) if frame.kind == FAILED => Err(io::Error::from_raw_os_error(frame.value)),
        Ok(frame) if frame.kind == REFUSED => {
            bail!(
                "the job could not take over: {}",
                io::Error::from_raw_os_error(frame.value)
            )
        }
        _ => Err(io::Error::other(
            "the launchd job ended without a word about the command",
        )),
    })
}

/// A command started by a [`Job`].
#[derive(Debug)]
pub struct Lifted {
    leader: i32,
    socket: UnixStream,
    status: Option<ExitStatus>,
    job: Option<Job>,
}

impl Lifted {
    fn look(&mut self, timeout: i32) -> Option<ExitStatus> {
        if self.status.is_none() && readable(&self.socket, timeout) {
            let status = match Frame::read(&mut self.socket) {
                Ok(frame) if frame.kind == ENDED => {
                    if matches!(self.job, Some(Job::Launchd(_))) {
                        ELSEWHERE_MICROS.fetch_add(frame.micros, Ordering::SeqCst);
                    }
                    ExitStatus::from_raw(frame.value)
                }
                // Nobody can tell its exit code any more.
                _ => {
                    eprintln!("citrus lane: the launchd job of the command is gone; stopped");
                    end_group(self.leader, || {});
                    ExitStatus::from_raw(libc::SIGKILL)
                }
            };
            self.status = Some(status);
            self.job = None;
        }
        self.status
    }
}

impl Drop for Lifted {
    fn drop(&mut self) {
        if self.status.is_none() {
            end_group(self.leader, || {});
        }
    }
}

/// SIGTERM to a process group, SIGKILL to what is left of it after 5 s.
fn end_group(leader: i32, mut reap: impl FnMut()) {
    if leader <= 1 {
        return;
    }
    // SAFETY: plain signal delivery to the group of a command of ours.
    let send = |signal| unsafe { libc::kill(-leader, signal) } == 0;
    send(libc::SIGTERM);
    for _ in 0..50 {
        reap();
        if !send(0) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    send(libc::SIGKILL);
}

// ---------------------------------------------------------------- launchd

/// The process that starts the command; dropped, it goes.
#[derive(Debug)]
enum Job {
    Launchd(String),
    Own(Child),
}

impl Job {
    fn start(starter: Starter, exe: &Path, dir: &Path) -> Result<Job> {
        if let Starter::Own(protocol) = starter {
            let child = Command::new(exe)
                .args([COMMAND, protocol])
                .arg(dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()?;
            return Ok(Job::Own(child));
        }
        sweep();
        let label = format!(
            "{LABEL}{}-{:.0}",
            std::process::id(),
            crate::lanes::now() * 1000.0
        );
        let exe = exe.to_str().context("the path of this binary")?;
        let dir = dir.to_str().context("the path of the directory")?;
        let path = Path::new(dir).join(PLIST);
        // launchd refuses a list others can write.
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?
            .write_all(plist(&label, &[exe, COMMAND, PROTOCOL, dir, &label]).as_bytes())?;
        // Named before the call: one that only seemed to fail is taken out too.
        let job = Job::Launchd(label);
        launchctl(&["bootstrap", &domain(), &path.to_string_lossy()])?;
        Ok(job)
    }

    /// Already gone, as far as this process can see.
    fn ended(&mut self) -> bool {
        match self {
            Job::Launchd(_) => false,
            Job::Own(child) => !matches!(child.try_wait(), Ok(None)),
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        match self {
            Job::Launchd(label) => bootout(label),
            Job::Own(child) => {
                if let Ok(None) = child.try_wait() {
                    // SAFETY: a signal to a child that is not reaped yet.
                    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
                }
                let _ = child.wait();
            }
        }
    }
}

fn domain() -> String {
    // SAFETY: getuid has no preconditions.
    format!("gui/{}", unsafe { libc::getuid() })
}

fn bootout(label: &str) {
    let _ = launchctl(&["bootout", &format!("{}/{label}", domain())]);
}

/// What launchctl printed, if it was content and took no longer than [`START`].
fn launchctl(args: &[&str]) -> Result<String> {
    // A file: a pipe nobody reads yet would stop a long list. A job has to be
    // ended on a full disk too.
    let mut printed = tempfile::tempfile().ok();
    let stdout = match &printed {
        Some(file) => file.try_clone()?.into(),
        None => Stdio::null(),
    };
    let mut child = Command::new(LAUNCHCTL)
        .args(args)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(Stdio::null())
        .spawn()
        .context("run launchctl")?;
    let since = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "launchctl {}: {status}", args[0]);
            let mut text = Vec::new();
            if let Some(printed) = &mut printed {
                printed.rewind()?;
                printed.read_to_end(&mut text)?;
            }
            return Ok(String::from_utf8_lossy(&text).into_owned());
        }
        if since.elapsed() > START {
            let _ = child.kill();
            let _ = child.wait();
            bail!("launchctl {} hangs", args[0]);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Jobs whose both ends were killed stay in launchd's list, not running, and
/// the directory of a lane killed before its job came stays too.
fn sweep() {
    sweep_directories(Path::new(DIRECTORIES), crate::lanes::alive);
    let Ok(list) = launchctl(&["list"]) else {
        return;
    };
    for label in left_over(&list, crate::lanes::alive) {
        bootout(&label);
    }
}

/// Only this user's, of a lane that is gone, and only the files of a lane.
fn sweep_directories(root: &Path, alive: impl Fn(i64) -> bool) {
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: getuid has no preconditions.
    let user = unsafe { libc::getuid() };
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let owner = name.to_str().and_then(|name| {
            name.strip_prefix(DIRECTORY)?
                .split_once('-')?
                .0
                .parse()
                .ok()
        });
        // Not through a link: `DirEntry::metadata` looks at the entry itself.
        if owner.is_some_and(|pid| !alive(pid))
            && entry
                .metadata()
                .is_ok_and(|found| found.is_dir() && found.uid() == user)
        {
            remove_directory(&entry.path());
        }
    }
}

fn remove_directory(dir: &Path) {
    for name in [SOCKET, PLIST] {
        let _ = std::fs::remove_file(dir.join(name));
    }
    let _ = std::fs::remove_dir(dir);
}

/// From `launchctl list` (pid, status, label): our jobs that do not run and
/// whose lane process is gone.
fn left_over(list: &str, alive: impl Fn(i64) -> bool) -> Vec<String> {
    list.lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let (pid, _, label) = (words.next()?, words.next()?, words.next()?);
            let (owner, _) = label.strip_prefix(LABEL)?.split_once('-')?;
            (pid == "-" && !alive(owner.parse().ok()?)).then(|| label.to_owned())
        })
        .collect()
}

/// `ExitTimeOut`: the job takes over 5 s to end a group that ignores SIGTERM.
fn plist(label: &str, args: &[&str]) -> String {
    let string = |text: &str| {
        let text = text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        format!("<string>{text}</string>")
    };
    let args: String = args.iter().map(|arg| string(arg)).collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n\
         <key>Label</key>{}\n\
         <key>ProgramArguments</key><array>{args}</array>\n\
         <key>ProcessType</key><string>Interactive</string>\n\
         <key>RunAtLoad</key><true/>\n\
         <key>ExitTimeOut</key><integer>30</integer>\n\
         </dict></plist>\n",
        string(label)
    )
}

// ---------------------------------------------------------------- the job

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

/// `citrus __lane-command <protocol> <directory> [<label>]`.
pub fn command(mut args: impl Iterator<Item = OsString>) -> i32 {
    let (Some(protocol), Some(dir)) = (args.next(), args.next()) else {
        return 2;
    };
    if cfg!(debug_assertions) && protocol == STUCK {
        std::thread::sleep(START * 4);
        return 2;
    }
    let dir = PathBuf::from(dir);
    let socket = UnixStream::connect(dir.join(SOCKET));
    // The lane does this too, unless it was killed meanwhile.
    remove_directory(&dir);
    let served = match socket {
        Ok(socket) if protocol == PROTOCOL => serve(socket).is_ok(),
        _ => false,
    };
    // The lane is gone. Stopped by launchd, the job is on its way out already.
    if !STOP.load(Ordering::SeqCst)
        && let Some(label) = args.next()
    {
        bootout(&label.to_string_lossy());
    }
    i32::from(!served)
}

fn serve(mut socket: UnixStream) -> Result<()> {
    socket.set_read_timeout(Some(ANSWER))?;
    socket.set_write_timeout(Some(ANSWER))?;
    Frame::new(HELLO, qos()).write(&mut socket)?;
    // A job starts with 256 descriptors.
    let (_, hard) = limit(libc::RLIMIT_NOFILE as i32);
    set_limit(libc::RLIMIT_NOFILE as i32, hard.min(10_240), hard);
    let fds = receive_fds(&socket)?;
    let mut length = [0; 4];
    socket.read_exact(&mut length)?;
    let mut text = vec![0; u32::from_le_bytes(length) as usize];
    socket.read_exact(&mut text)?;
    let order: Order = serde_json::from_slice(&text)?;
    ensure!(
        fds.len() == order.extra.len() + 4,
        "descriptors are missing"
    );
    // SAFETY: the handler only stores to an atomic; exec resets it.
    unsafe {
        libc::signal(libc::SIGTERM, on_stop as *const () as libc::sighandler_t);
    }
    let ready = above(socket.as_raw_fd(), order.free()).and_then(|moved| {
        socket = UnixStream::from(moved);
        order.enter(fds)
    });
    if let Err(error) = ready {
        Frame::new(REFUSED, errno(&error)).write(&mut socket)?;
        return Ok(());
    }
    let started = order.command().spawn();
    // The streams are the command's: whoever reads them must see their end.
    order.let_go();
    let mut child = match started {
        Ok(child) => child,
        Err(error) => {
            Frame::new(FAILED, errno(&error)).write(&mut socket)?;
            return Ok(());
        }
    };
    let leader = child.id() as i32;
    let mut gone = Frame::new(STARTED, leader).write(&mut socket).is_err();
    loop {
        if let Some(status) = child.try_wait()? {
            Frame {
                kind: ENDED,
                value: status.into_raw(),
                micros: (crate::lanes::children_cpu() * 1e6) as u64,
            }
            .write(&mut socket)?;
            break;
        }
        if gone || STOP.load(Ordering::SeqCst) {
            end_group(leader, || {
                let _ = child.try_wait();
            });
            let _ = child.wait();
            return Ok(());
        }
        // The lane says nothing more: only its end can be read.
        gone = readable(&socket, 50);
    }
    // The lane takes the job out of launchd, or is gone.
    loop {
        if STOP.load(Ordering::SeqCst) || readable(&socket, 200) {
            return Ok(());
        }
    }
}

fn errno(error: &io::Error) -> i32 {
    error.raw_os_error().unwrap_or(libc::EINVAL)
}

/// What the command gets from the process that asked for it, besides the
/// directory and the streams.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Order {
    /// The program and its arguments: bytes, not always UTF-8.
    argv: Vec<Vec<u8>>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    /// Descriptors after stderr that a child inherits (the jobserver of make).
    extra: Vec<RawFd>,
    umask: u32,
    nice: i32,
    /// Resource, soft limit, hard limit.
    limits: Vec<(i32, u64, u64)>,
}

impl Order {
    fn of(command: &Command) -> Order {
        let mut env: std::collections::BTreeMap<OsString, OsString> = std::env::vars_os().collect();
        for (key, value) in command.get_envs() {
            match value {
                Some(value) => env.insert(key.to_owned(), value.to_owned()),
                None => env.remove(key),
            };
        }
        let extra = (3..1024)
            .filter(|fd| {
                // SAFETY: a query of a descriptor's flags; a closed one is an error.
                let flags = unsafe { libc::fcntl(*fd, libc::F_GETFD) };
                flags >= 0 && flags & libc::FD_CLOEXEC == 0
            })
            .collect();
        // SAFETY: the mask can only be read by setting it; it is put back.
        let umask = unsafe {
            let umask = libc::umask(0o077);
            libc::umask(umask);
            umask
        };
        Order {
            argv: std::iter::once(command.get_program())
                .chain(command.get_args())
                .map(|word| word.as_bytes().to_vec())
                .collect(),
            env: env
                .into_iter()
                .map(|(key, value)| (key.into_vec(), value.into_vec()))
                .collect(),
            extra,
            umask: umask as u32,
            // SAFETY: a plain query of this process.
            nice: unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) },
            limits: [
                libc::RLIMIT_CPU as i32,
                libc::RLIMIT_FSIZE as i32,
                libc::RLIMIT_DATA as i32,
                libc::RLIMIT_STACK as i32,
                libc::RLIMIT_CORE as i32,
                libc::RLIMIT_AS as i32,
                libc::RLIMIT_MEMLOCK as i32,
                libc::RLIMIT_NPROC as i32,
                libc::RLIMIT_NOFILE as i32,
            ]
            .into_iter()
            .map(|resource| {
                let (soft, hard) = limit(resource);
                (resource, soft, hard)
            })
            .collect(),
        }
    }

    /// A number above every descriptor the command gets.
    fn free(&self) -> RawFd {
        self.extra.iter().copied().max().unwrap_or(2).max(63) + 1
    }

    /// Put this process where the command has to start: directory, streams at
    /// their numbers, mask, niceness and limits.
    fn enter(&self, received: Vec<OwnedFd>) -> io::Result<()> {
        // Out of the way first: a received number may be another one's place.
        let fds = received
            .iter()
            .map(|fd| above(fd.as_raw_fd(), self.free()))
            .collect::<io::Result<Vec<OwnedFd>>>()?;
        drop(received);
        // SAFETY: descriptors this function owns; the places are not in use by
        // this process, which has opened nothing else.
        unsafe {
            if libc::fchdir(fds[0].as_raw_fd()) != 0 {
                return Err(io::Error::last_os_error());
            }
            for (fd, place) in fds[1..].iter().zip([0, 1, 2].iter().chain(&self.extra)) {
                if libc::dup2(fd.as_raw_fd(), *place) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            libc::umask(self.umask as libc::mode_t);
            if self.nice != 0 {
                libc::setpriority(libc::PRIO_PROCESS, 0, self.nice);
            }
        }
        for (resource, soft, hard) in &self.limits {
            let (_, highest) = limit(*resource);
            let hard = *hard.min(&highest);
            set_limit(*resource, *soft.min(&hard), hard);
        }
        Ok(())
    }

    fn command(&self) -> Command {
        let text = |bytes: &Vec<u8>| OsString::from_vec(bytes.clone());
        let mut command = Command::new(text(&self.argv[0]));
        command
            .args(self.argv[1..].iter().map(text))
            .env_clear()
            .envs(self.env.iter().map(|(key, value)| (text(key), text(value))))
            .process_group(0);
        command
    }

    /// Close this process's copies of what [`Order::enter`] placed.
    fn let_go(&self) {
        let null = File::options().read(true).write(true).open("/dev/null");
        for place in [0, 1, 2].iter().chain(&self.extra) {
            // SAFETY: descriptors placed by `enter`, owned by nothing else.
            unsafe {
                match &null {
                    Ok(null) if *place <= 2 => libc::dup2(null.as_raw_fd(), *place),
                    _ => libc::close(*place),
                };
            }
        }
    }
}

fn limit(resource: i32) -> (u64, u64) {
    let mut limit = libc::rlimit {
        rlim_cur: libc::RLIM_INFINITY,
        rlim_max: libc::RLIM_INFINITY,
    };
    // SAFETY: getrlimit fills the struct it is given.
    unsafe { libc::getrlimit(resource as _, &raw mut limit) };
    (limit.rlim_cur as u64, limit.rlim_max as u64)
}

/// As far as the system lets it: a limit is no reason not to run.
fn set_limit(resource: i32, soft: u64, hard: u64) {
    let limit = libc::rlimit {
        rlim_cur: soft as _,
        rlim_max: hard as _,
    };
    // SAFETY: setrlimit reads the struct it is given.
    unsafe { libc::setrlimit(resource as _, &raw const limit) };
}

// ---------------------------------------------------------------- messages

const HELLO: u8 = b'H';
const STARTED: u8 = b'P';
const FAILED: u8 = b'E';
const REFUSED: u8 = b'R';
const ENDED: u8 = b'X';

/// What the job says: its QoS class, the command's pid, an errno or the
/// command's wait status with its processor time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Frame {
    kind: u8,
    value: i32,
    micros: u64,
}

impl Frame {
    fn new(kind: u8, value: i32) -> Frame {
        Frame {
            kind,
            value,
            micros: 0,
        }
    }

    fn write(self, socket: &mut UnixStream) -> io::Result<()> {
        let mut bytes = vec![self.kind];
        bytes.extend(self.value.to_le_bytes());
        bytes.extend(self.micros.to_le_bytes());
        socket.write_all(&bytes)
    }

    fn read(socket: &mut UnixStream) -> io::Result<Frame> {
        let (mut kind, mut value, mut micros) = ([0; 1], [0; 4], [0; 8]);
        socket.read_exact(&mut kind)?;
        socket.read_exact(&mut value)?;
        socket.read_exact(&mut micros)?;
        Ok(Frame {
            kind: kind[0],
            value: i32::from_le_bytes(value),
            micros: u64::from_le_bytes(micros),
        })
    }
}

fn accept(listener: &UnixListener, job: &mut Job, cancelled: &AtomicI32) -> Result<UnixStream> {
    let since = Instant::now();
    loop {
        match listener.accept() {
            Ok((socket, _)) => {
                // Taken over from the listener on macOS.
                socket.set_nonblocking(false)?;
                socket.set_read_timeout(Some(ANSWER))?;
                socket.set_write_timeout(Some(ANSWER))?;
                return Ok(socket);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(error) => return Err(error).context("wait for the job"),
        }
        ensure!(cancelled.load(Ordering::SeqCst) == 0, "cancelled");
        ensure!(!job.ended(), "the job ended at once");
        ensure!(
            since.elapsed() < START,
            "the job did not start in {} s",
            START.as_secs()
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The job's next word; a signal or `limit` ends the wait.
fn answer(
    socket: &mut UnixStream,
    cancelled: &AtomicI32,
    limit: Option<Duration>,
) -> Result<Frame> {
    let since = Instant::now();
    while !readable(socket, 100) {
        ensure!(cancelled.load(Ordering::SeqCst) == 0, "cancelled");
        ensure!(
            limit.is_none_or(|limit| since.elapsed() < limit),
            "the job says nothing"
        );
    }
    Ok(Frame::read(socket)?)
}

/// Whether there is something to read, or the other end is gone, within
/// `timeout` milliseconds (-1: however long it takes, or until a signal).
fn readable(socket: &UnixStream, timeout: i32) -> bool {
    let mut look = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one descriptor that outlives the call.
    unsafe { libc::poll(&raw mut look, 1, timeout) > 0 }
}

/// A copy of `fd` at a number of at least `least`.
fn above(fd: RawFd, least: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: a new descriptor nobody else owns, checked before it is taken.
    unsafe {
        let copy = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, least);
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(OwnedFd::from_raw_fd(copy))
    }
}

/// One byte with descriptors attached. The control buffer is of `u64`s: a
/// header has to be aligned.
fn send_fds(socket: &UnixStream, fds: &[RawFd]) -> io::Result<()> {
    let bytes = std::mem::size_of_val(fds);
    let mut mark = *b"F";
    let mut part = libc::iovec {
        iov_base: mark.as_mut_ptr().cast(),
        iov_len: mark.len(),
    };
    // SAFETY: the buffer has CMSG_SPACE bytes for one header with `bytes` of
    // data, and everything the message points to outlives the call.
    unsafe {
        let space = libc::CMSG_SPACE(bytes as u32) as usize;
        let mut control = vec![0_u64; space.div_ceil(8)];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(bytes as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(header), bytes);
        loop {
            if libc::sendmsg(socket.as_raw_fd(), &raw const message, 0) == 1 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

fn receive_fds(socket: &UnixStream) -> io::Result<Vec<OwnedFd>> {
    let mut mark = [0_u8];
    let mut part = libc::iovec {
        iov_base: mark.as_mut_ptr().cast(),
        iov_len: mark.len(),
    };
    let mut fds = Vec::new();
    // SAFETY: as in `send_fds`; the system writes at most `msg_controllen`
    // bytes, and every descriptor in them is new and this process's own.
    let cut = unsafe {
        let space = libc::CMSG_SPACE((4 * (MOST_FDS + 4)) as u32) as usize;
        let mut control = vec![0_u64; space.div_ceil(8)];
        let mut message: libc::msghdr = std::mem::zeroed();
        message.msg_iov = &raw mut part;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = space as _;
        loop {
            match libc::recvmsg(socket.as_raw_fd(), &raw mut message, 0) {
                1 => break,
                0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        if !header.is_null()
            && (*header).cmsg_level == libc::SOL_SOCKET
            && (*header).cmsg_type == libc::SCM_RIGHTS
        {
            let bytes = (*header).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
            let data = libc::CMSG_DATA(header).cast::<RawFd>();
            for index in 0..bytes / size_of::<RawFd>() {
                let fd = data.add(index).read_unaligned();
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                fds.push(OwnedFd::from_raw_fd(fd));
            }
        }
        message.msg_flags & libc::MSG_CTRUNC != 0
    };
    if cut {
        return Err(io::Error::from_raw_os_error(libc::EMFILE));
    }
    Ok(fds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_lowered_build_of_the_owner_or_a_release_is_lifted() {
        let mac = cfg!(target_os = "macos").then_some(Starter::Launchd);
        assert_eq!(starter(Some("1"), "owner-build", UTILITY), mac);
        assert_eq!(starter(Some("1"), "release", UTILITY), mac);
        for priority in ["merge-queue", "integrate", "agent-check"] {
            assert_eq!(starter(Some("1"), priority, UTILITY), None);
        }
        // Normal already, or put into the background on purpose.
        assert_eq!(starter(Some("1"), "release", NORMAL), None);
        assert_eq!(starter(Some("1"), "release", 0x09), None);
        for off in [None, Some(""), Some("0")] {
            assert_eq!(starter(off, "release", UTILITY), None);
        }
    }

    #[test]
    fn the_property_list_escapes_paths() {
        let text = plist("a", &["/x & <y>/citrus", COMMAND]);
        assert!(
            text.contains("<string>/x &amp; &lt;y&gt;/citrus</string>"),
            "{text}"
        );
        assert!(
            text.contains("<key>Label</key><string>a</string>"),
            "{text}"
        );
    }

    #[test]
    fn only_dead_jobs_of_dead_lanes_are_swept() {
        let list = "PID\tStatus\tLabel\n\
            -\t0\tlocal.citrus.lane.10-1\n\
            -\t-9\tlocal.citrus.lane.11-1\n\
            77\t0\tlocal.citrus.lane.10-2\n\
            -\t0\tlocal.citrus.other\n\
            -\t0\tcom.example.agent\n";
        assert_eq!(
            left_over(list, |pid| pid == 11),
            ["local.citrus.lane.10-1".to_owned()]
        );
    }

    #[test]
    fn only_directories_of_dead_lanes_are_swept() {
        let root = tempfile::tempdir().unwrap();
        for name in [
            "citrus-lane-10-a",
            "citrus-lane-11-a",
            "citrus-lane-x",
            "other-10-a",
        ] {
            std::fs::create_dir(root.path().join(name)).unwrap();
            std::fs::write(root.path().join(name).join(PLIST), "").unwrap();
        }
        // Somebody's own files stay, and a link is not followed.
        std::fs::create_dir(root.path().join("citrus-lane-12-a")).unwrap();
        std::fs::write(root.path().join("citrus-lane-12-a/notes"), "").unwrap();
        std::os::unix::fs::symlink("other-10-a", root.path().join("citrus-lane-13-a")).unwrap();
        sweep_directories(root.path(), |pid| pid == 11);
        let left = |name: &str| root.path().join(name).exists();
        assert!(!left("citrus-lane-10-a"));
        assert!(left("citrus-lane-11-a") && left("citrus-lane-x"));
        assert!(left("citrus-lane-12-a/notes"));
        assert!(left(&format!("other-10-a/{PLIST}")) && left("citrus-lane-13-a"));
    }

    #[test]
    fn an_order_keeps_every_byte() {
        let odd = OsString::from_vec(vec![b'a', 0xff, b'\n', b' ']);
        let mut command = Command::new("tool");
        command
            .arg(&odd)
            .arg("")
            .env("CITRUS_LIFT_TEST", &odd)
            .env_remove("PATH");
        let order = Order::of(&command);
        let sent = serde_json::to_vec(&order).unwrap();
        let order: Order = serde_json::from_slice(&sent).unwrap();
        let again = order.command();
        assert_eq!(again.get_program(), "tool");
        assert_eq!(
            again.get_args().collect::<Vec<_>>(),
            [odd.as_os_str(), "".as_ref()]
        );
        let env: std::collections::BTreeMap<_, _> = again.get_envs().collect();
        assert_eq!(
            env[std::ffi::OsStr::new("CITRUS_LIFT_TEST")],
            Some(odd.as_os_str())
        );
        assert!(!env.contains_key(std::ffi::OsStr::new("PATH")));
    }

    #[test]
    fn frames_and_descriptors_cross_a_socket() {
        let (mut here, mut there) = UnixStream::pair().unwrap();
        let frame = Frame {
            kind: ENDED,
            value: -9,
            micros: u64::MAX - 1,
        };
        frame.write(&mut here).unwrap();
        assert!(readable(&there, 0));
        assert_eq!(Frame::read(&mut there).unwrap(), frame);
        assert!(!readable(&there, 0));

        let mut files: Vec<File> = (0..3).map(|_| tempfile::tempfile().unwrap()).collect();
        let fds: Vec<RawFd> = files.iter().map(|file| file.as_raw_fd()).collect();
        send_fds(&here, &fds).unwrap();
        let received = receive_fds(&there).unwrap();
        assert_eq!(received.len(), 3);
        for (index, fd) in received.into_iter().enumerate() {
            File::from(fd).write_all(&[index as u8 + 1]).unwrap();
        }
        // The same open files: what was written there moved the place here.
        for (index, file) in files.iter_mut().enumerate() {
            assert_eq!(file.stream_position().unwrap(), 1);
            file.rewind().unwrap();
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, [index as u8 + 1]);
        }
        drop(here);
        assert!(readable(&there, 0));
        assert!(Frame::read(&mut there).is_err());
    }
}
