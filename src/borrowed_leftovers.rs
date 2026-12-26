//! Processes a job left behind, and what the service account runs.
//!
//! 22.12: a test on the MacBook failed before it stopped its own group. The
//! loop it had started in another group lost its parent, and two of them took
//! two cores for four days: neither the job's group nor its tree led to them.
//! The sandbox does. A process cannot leave it, so whatever may write to a
//! job's directory and not to the service's own data is of that job, and the
//! jobs of the other slots are not.
use super::*;
use std::ffi::{CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt;

unsafe extern "C" {
    fn sandbox_check(pid: i32, operation: *const c_char, kind: i32, ...) -> i32;
    fn proc_listpids(kind: u32, info: u32, buffer: *mut c_void, size: i32) -> i32;
    fn proc_name(pid: i32, buffer: *mut c_void, size: u32) -> i32;
    fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut c_void, size: i32) -> i32;
    fn mach_timebase_info(info: *mut [u32; 2]) -> i32;
}

/// `SANDBOX_FILTER_PATH | SANDBOX_CHECK_NO_REPORT`.
const PATH: i32 = 1 | 0x4000_0000;

/// `path` must exist: about a missing one, or a process that is gone, the
/// answer is "no".
fn allowed(pid: i32, operation: &std::ffi::CStr, path: &Path) -> Option<bool> {
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: both strings outlive the call, which only reads them.
    match unsafe { sandbox_check(pid, operation.as_ptr(), PATH, path.as_ptr()) } {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

/// The processes of this account but the broker itself.
fn account() -> Vec<i32> {
    const PROC_UID_ONLY: u32 = 4;
    let mut pids = vec![0i32; 8192];
    // SAFETY: at most the buffer's size is written.
    let bytes = unsafe {
        proc_listpids(
            PROC_UID_ONLY,
            libc::geteuid(),
            pids.as_mut_ptr().cast(),
            (pids.len() * 4) as i32,
        )
    };
    pids.truncate(bytes.max(0) as usize / 4);
    let own = std::process::id() as i32;
    pids.retain(|&pid| pid > 1 && pid != own);
    pids
}

/// Whether "no" about `data` says anything: the broker, in no sandbox, may
/// write there. Were it out of reach, everything here would look like a job's.
fn trusted(data: &Path) -> bool {
    let own = std::process::id() as i32;
    let trusted = allowed(own, c"file-write-data", data) == Some(true);
    if !trusted {
        log("leftovers not looked for: the service's data is out of reach");
    }
    trusted
}

/// Kills until a look finds none: one may start another meanwhile.
fn sweep(ours: impl Fn(i32) -> bool) -> Vec<String> {
    let mut names = Vec::new();
    for _ in 0..100 {
        let found: Vec<i32> = account().into_iter().filter(|&pid| ours(pid)).collect();
        if found.is_empty() {
            break;
        }
        for pid in found {
            let name = name(pid);
            // SAFETY: a process of this account that `ours` has just named.
            if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
                names.push(name);
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    names
}

fn tell(what: &str, names: &[String]) {
    if !names.is_empty() {
        let first = &names[..names.len().min(5)];
        log(&format!("{what}: {} ({})", names.len(), first.join(", ")));
    }
}

/// Ends what is left of a job when it is dropped: after a green, a red, a
/// stopped one and an error alike. Declare it after the job's directories: it
/// must go before them.
pub(super) struct Job {
    work: std::path::PathBuf,
    data: std::path::PathBuf,
}

impl Job {
    pub(super) fn new(work: &Path, data: &Path) -> Result<Self> {
        Ok(Self {
            work: work.canonicalize()?,
            data: data.canonicalize()?,
        })
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // The job may have removed its own directory.
        let _ = fs::create_dir(&self.work);
        if !trusted(&self.data) {
            return;
        }
        let write = c"file-write-data";
        let names = sweep(|pid| {
            // Again at the end: a process that ended meanwhile is told "no".
            allowed(pid, write, &self.work) == Some(true)
                && allowed(pid, write, &self.data) == Some(false)
                && allowed(pid, write, &self.work) == Some(true)
        });
        tell("ended what a job left behind", &names);
    }
}

/// Before the first job: those of a broker that was killed. Its directories
/// are gone, but only a job of ours may look at `cache`
/// and at nothing in it or beside it.
pub(super) fn of_an_earlier_broker(data: &Path) -> Result<()> {
    let data = data.canonicalize()?;
    let (cache, beside) = (data.join("cache"), data.join(".config"));
    // No job is taken without this file.
    let below = cache.join(".mounted");
    ensure!(below.is_file() && beside.is_dir(), "service directories");
    if !trusted(&data) {
        return Ok(());
    }
    let look = c"file-read-metadata";
    let names = sweep(|pid| {
        allowed(pid, look, &cache) == Some(true)
            && allowed(pid, look, &below) == Some(false)
            && allowed(pid, look, &beside) == Some(false)
            && allowed(pid, c"file-write-data", &data) == Some(false)
            && allowed(pid, look, &cache) == Some(true)
    });
    tell("ended jobs of an earlier broker", &names);
    Ok(())
}

fn name(pid: i32) -> String {
    let mut buffer = [0u8; 64];
    // SAFETY: at most the buffer's size is written.
    let length = unsafe { proc_name(pid, buffer.as_mut_ptr().cast(), 64) }.clamp(0, 64);
    String::from_utf8_lossy(&buffer[..length as usize])
        .chars()
        .filter(|c| !c.is_control())
        .take(32)
        .collect()
}

/// Processor seconds of a process and its start (Unix time).
fn used(pid: i32) -> Option<(f64, u64)> {
    const PROC_PIDTASKALLINFO: i32 = 2;
    // proc_bsdinfo (136 bytes, the start at 120), then proc_taskinfo (96
    // bytes: virtual, resident, user and system time, ...).
    let mut info = [0u64; 29];
    let mut base = [0u32; 2];
    // SAFETY: both calls write at most the sizes given.
    unsafe {
        if proc_pidinfo(pid, PROC_PIDTASKALLINFO, 0, info.as_mut_ptr().cast(), 232) != 232
            || mach_timebase_info(&mut base) != 0
        {
            return None;
        }
    }
    let ticks = (info[19] + info[20]) as f64;
    let seconds = ticks * f64::from(base[0]) / f64::from(base[1]) / 1e9;
    Some((seconds, info[15]))
}

/// The busiest processes of the service account since the last look. Only this
/// account is ever listed, never the owner's: name, age and share of one core,
/// no arguments and no paths.
#[derive(Default)]
pub(super) struct Busy {
    at: Option<Instant>,
    before: BTreeMap<(i32, u64), f64>,
}

impl Busy {
    pub(super) fn look(&mut self) -> serde_json::Value {
        let now = Instant::now();
        let passed = self.at.replace(now).map(|at| (now - at).as_secs_f64());
        let unix = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        let mut seen = BTreeMap::new();
        let mut top = Vec::new();
        for pid in account() {
            let Some((cpu, started)) = used(pid) else {
                continue;
            };
            seen.insert((pid, started), cpu);
            if let Some((passed, before)) = passed.zip(self.before.get(&(pid, started))) {
                let percent = (cpu - before) / passed.max(0.001) * 100.0;
                if percent >= 5.0 {
                    top.push((percent, name(pid), unix.saturating_sub(started)));
                }
            }
        }
        self.before = seen;
        top.sort_by(|a, b| b.0.total_cmp(&a.0));
        top.truncate(8);
        top.into_iter()
            .map(|(percent, name, age)| serde_json::json!({"name": name, "age_seconds": age, "cpu_percent": percent.round()}))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Place {
        _base: tempfile::TempDir,
        data: std::path::PathBuf,
    }

    impl Place {
        fn new() -> Self {
            let base = tempfile::tempdir().unwrap();
            let data = base.path().canonicalize().unwrap().join("data");
            for dir in ["cache/one", "cache/two", "cache/input", ".config"] {
                fs::create_dir_all(data.join(dir)).unwrap();
            }
            fs::write(data.join("cache/.mounted"), "").unwrap();
            Self { _base: base, data }
        }

        fn work(&self, name: &str) -> std::path::PathBuf {
            self.data.join("cache").join(name)
        }

        /// A job under the sandbox of the native checks.
        fn job(&self, name: &str, script: &str) -> Command {
            let other = self.data.with_file_name("other");
            let mut command = Command::new("/usr/bin/sandbox-exec");
            for (key, path) in [
                ("ROOT", other.clone()),
                ("DATA", self.data.clone()),
                ("TOOLS", other.clone()),
                ("WORK", self.work(name)),
                ("INPUT", self.work("input")),
                ("WORKER", other),
            ] {
                command.arg("-D").arg(format!("{key}={}", path.display()));
            }
            command
                .args(["-p", include_str!("../scripts/borrowed/native.sb")])
                .args(["/bin/bash", "-c", script])
                .current_dir(self.work(name))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            command
        }

        /// What `job` wrote about the loop it left.
        fn left(&self, name: &str) -> i32 {
            for _ in 0..200 {
                if let Ok(text) = fs::read_to_string(self.work(name).join("pid"))
                    && let Ok(pid) = text.trim().parse()
                {
                    return pid;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("the job started no loop");
        }
    }

    /// The case of 22.12: a loop in a group and a session of its own, its
    /// parent gone. It ends by itself after half a minute, whatever the test does.
    const LEAVES: &str = "/usr/bin/perl -MPOSIX -e 'exit if fork; POSIX::setsid(); chdir \"/\"; \
        open F, \">\", \"$ARGV[0]/pid\"; print F $$; close F; \
        exec \"/bin/sh\", \"-c\", \"e=\\$((SECONDS+30)); while [ \\$SECONDS -lt \\$e ]; do :; done\"' \"$PWD\"; \
        while [ ! -s pid ]; do sleep 0.05; done; ";

    fn alive(pid: i32) -> bool {
        // SAFETY: signal 0 only asks.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn gone(pid: i32) -> bool {
        (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            !alive(pid)
        })
    }

    #[test]
    fn nothing_of_a_job_outlives_it() {
        let place = Place::new();
        // No sandbox starts within one (a check on the MacBook itself).
        if !place.job("one", "exit 0").status().unwrap().success() {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "no sandbox");
            return;
        }
        // A neighbour's loop and a process outside any sandbox stay.
        let mut neighbour = place
            .job("two", &format!("{LEAVES} exit 0"))
            .spawn()
            .unwrap();
        assert!(neighbour.wait().unwrap().success());
        let other = place.left("two");
        let mut outside = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        for (end, code) in [
            ("exit 0", Some(0)),
            ("exit 101", Some(101)),
            ("sleep 60", None),
        ] {
            let _ = fs::remove_file(place.work("one").join("pid"));
            let job = Job::new(&place.work("one"), &place.data).unwrap();
            let child = place
                .job("one", &format!("{LEAVES} {end}"))
                .spawn()
                .unwrap();
            let left = place.left("one");
            let (_beat, beats) = std::sync::mpsc::channel();
            // The stopped one: the budget is withdrawn at once.
            let status = watch(child, 4, &beats, |_| code.map(|_| 4)).unwrap();
            assert_eq!(status.and_then(|status| status.code()), code);
            assert!(alive(left), "{end}: the case is not the one of 22.12");
            if code == Some(0) {
                // A job may write to its directory, and so remove it.
                fs::remove_dir_all(place.work("one")).unwrap();
            }
            drop(job);
            assert!(gone(left), "{end}: left behind");
            assert!(alive(other), "{end}: a neighbour's process was ended");
            assert!(outside.try_wait().unwrap().is_none(), "{end}: outside");
        }
        // The service's data out of reach: nothing is ended by mistake.
        let away = place.data.with_file_name("away");
        let job = Job::new(&place.work("two"), &place.data).unwrap();
        fs::rename(&place.data, &away).unwrap();
        drop(job);
        fs::rename(&away, &place.data).unwrap();
        assert!(alive(other), "ended without the service's data");
        // The broker was killed, its directories swept: the next one ends it.
        fs::remove_dir_all(place.work("two")).unwrap();
        of_an_earlier_broker(&place.data).unwrap();
        assert!(gone(other));
        assert!(outside.try_wait().unwrap().is_none());
        outside.kill().unwrap();
        outside.wait().unwrap();
    }

    #[test]
    fn the_busy_ones_are_named_without_arguments() {
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                "e=$((SECONDS+20)); while [ $SECONDS -lt $e ]; do :; done",
                "secret-argument",
            ])
            .spawn()
            .unwrap();
        let mut busy = Busy::default();
        assert_eq!(busy.look(), serde_json::json!([]));
        std::thread::sleep(Duration::from_secs(2));
        let own = used(child.id() as i32);
        let top = busy.look();
        child.kill().unwrap();
        child.wait().unwrap();
        // A sandbox may hide the processes (a check on the MacBook itself).
        let Some((cpu, started)) = own.filter(|_| !account().is_empty()) else {
            assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "no processes");
            return;
        };
        assert!(cpu > 0.2, "{cpu}");
        let age = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - started;
        assert!(age < 60, "{age}");
        let top = top.as_array().unwrap();
        assert!(!top.is_empty() && top.len() <= 8);
        for one in top {
            assert_eq!(one.as_object().unwrap().len(), 3);
        }
        assert!(!format!("{top:?}").contains("secret"));
    }
}
