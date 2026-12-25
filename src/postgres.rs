//! `citrus postgres -- COMMAND…`: COMMAND beside a throwaway PostgreSQL.
//!
//! Checks that need a database used to start a Postgres container each. This
//! runs the machine's own server instead: `initdb` in a temporary directory,
//! durability off (`fsync`, `synchronous_commit`, `full_page_writes`), a free
//! port on 127.0.0.1 and the socket in that directory. COMMAND gets `PGHOST`,
//! `PGPORT`, `PGUSER`, `PGDATABASE`, `CITRUS_POSTGRES_URL` and the server's
//! `bin` first on `PATH` (its `psql` matches the server); when it exits the
//! server stops and the directory is removed. Locale `C` unless asked: sort
//! order is then the same on macOS and Linux.
//!
//! The server stays in Citrus's process group, so a cancelled check takes it
//! down with everything else; a directory left by a killed run is swept by
//! the next one (its owner is gone).

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PREFIX: &str = "citrus-pg-";
const OWNER: &str = "owner";
const READY_TIMEOUT: Duration = Duration::from_secs(60);

pub struct Request<'a> {
    pub version: Option<u32>,
    pub user: &'a str,
    pub databases: &'a [String],
    pub locale: &'a str,
    pub settings: &'a [String],
    pub command: &'a [String],
}

/// The major version an `initdb --version` / `postgres --version` line names.
pub fn major(version_line: &str) -> Option<u32> {
    let number = version_line
        .split_whitespace()
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))?;
    number
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// Where a packaged server of `version` lives: Homebrew (both prefixes),
/// Debian/Ubuntu and PGDG RPMs.
fn packaged(version: u32) -> Vec<PathBuf> {
    [
        format!("/opt/homebrew/opt/postgresql@{version}/bin"),
        format!("/usr/local/opt/postgresql@{version}/bin"),
        format!("/usr/lib/postgresql/{version}/bin"),
        format!("/usr/pgsql-{version}/bin"),
    ]
    .into_iter()
    .map(PathBuf::from)
    .collect()
}

/// Directories to look for `initdb` in, best first: CITRUS_POSTGRES_BIN, the
/// packaged locations (of `version`, or newest first), then PATH.
pub fn candidates(version: Option<u32>, explicit: Option<&Path>, path: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = explicit {
        dirs.push(dir.to_path_buf());
    }
    match version {
        Some(version) => dirs.extend(packaged(version)),
        None => (13..=30)
            .rev()
            .for_each(|version| dirs.extend(packaged(version))),
    }
    dirs.extend(std::env::split_paths(path));
    dirs
}

fn version_of(dir: &Path) -> Option<u32> {
    let initdb = dir.join("initdb");
    if !initdb.is_file() || !dir.join("postgres").is_file() {
        return None;
    }
    let output = Command::new(&initdb).arg("--version").output().ok()?;
    major(&String::from_utf8_lossy(&output.stdout))
}

/// The `bin` directory of a server of `version` (any when None).
fn find_bin(version: Option<u32>) -> Result<(PathBuf, u32)> {
    let explicit = std::env::var_os("CITRUS_POSTGRES_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in candidates(version, explicit.as_deref(), &path) {
        if let Some(found) = version_of(&dir)
            && version.is_none_or(|wanted| wanted == found)
        {
            return Ok((dir, found));
        }
    }
    match version {
        Some(version) => bail!(
            "no PostgreSQL {version} server here (initdb and postgres): install it \
             (macOS: brew install postgresql@{version}; Debian: apt install postgresql-{version}) \
             or set CITRUS_POSTGRES_BIN"
        ),
        None => bail!(
            "no PostgreSQL server here (initdb and postgres): install one or set CITRUS_POSTGRES_BIN"
        ),
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    let result = unsafe { libc::kill(pid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The postmaster's pid from its data directory (first line of postmaster.pid).
fn postmaster_pid(data: &Path) -> Option<i32> {
    let text = std::fs::read_to_string(data.join("postmaster.pid")).ok()?;
    text.lines().next()?.trim().parse().ok()
}

/// Immediate shutdown (SIGQUIT), then SIGKILL after `grace`.
fn stop_pid(pid: i32, grace: Duration) {
    // SAFETY: plain signals to a pid this run started (or a dead run's server).
    unsafe { libc::kill(pid, libc::SIGQUIT) };
    let start = Instant::now();
    while alive(pid) && start.elapsed() < grace {
        std::thread::sleep(Duration::from_millis(50));
    }
    if alive(pid) {
        // SAFETY: as above.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
}

/// Removes directories of earlier runs whose Citrus is gone, stopping their
/// server first. Returns how many were swept.
pub fn sweep(base: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(base) else {
        return 0;
    };
    let mut swept = 0;
    for entry in entries.flatten() {
        let dir = entry.path();
        let named = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(PREFIX));
        if !named || !dir.is_dir() {
            continue;
        }
        let owner = std::fs::read_to_string(dir.join(OWNER))
            .ok()
            .and_then(|text| text.trim().parse::<i32>().ok());
        // No owner file yet: a run that is just starting.
        let Some(owner) = owner else { continue };
        if alive(owner) {
            continue;
        }
        if let Some(pid) = postmaster_pid(&dir.join("data")) {
            stop_pid(pid, Duration::from_secs(5));
        }
        if std::fs::remove_dir_all(&dir).is_ok() {
            swept += 1;
        }
    }
    swept
}

/// `NAME=VALUE` server settings, checked.
pub fn settings(raw: &[String]) -> Result<Vec<(String, String)>> {
    raw.iter()
        .map(|item| {
            let (name, value) = item
                .split_once('=')
                .with_context(|| format!("--set {item}: expected NAME=VALUE"))?;
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
            {
                bail!("--set {item}: not a setting name");
            }
            Ok((name.to_owned(), value.to_owned()))
        })
        .collect()
}

pub fn url(user: &str, port: u16, database: &str) -> String {
    format!("postgres://{user}@127.0.0.1:{port}/{database}?sslmode=disable")
}

fn tail(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(15)..].join("\n")
}

struct Server {
    child: Child,
    port: u16,
}

impl Server {
    /// Immediate shutdown; our own child stays a zombie (alive for kill 0)
    /// until reaped, so this waits on it rather than on the pid.
    fn stop(mut self) {
        let pid = self.child.id() as i32;
        // SAFETY: a signal to the server this run started.
        unsafe { libc::kill(pid, libc::SIGQUIT) };
        let start = Instant::now();
        while matches!(self.child.try_wait(), Ok(None)) {
            if start.elapsed() > Duration::from_secs(10) {
                let _ = self.child.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.wait();
    }
}

fn start(bin: &Path, root: &Path, seed: &str, extra: &[(String, String)]) -> Result<Server> {
    let data = root.join("data");
    let log = root.join("postgres.log");
    for attempt in 0..5 {
        let port = crate::ports::block(&format!("{seed}-{attempt}"), 1)? as u16;
        let mut command = Command::new(bin.join("postgres"));
        command
            .arg("-D")
            .arg(&data)
            .arg("-p")
            .arg(port.to_string())
            .arg("-k")
            .arg(root)
            .args(["-c", "listen_addresses=127.0.0.1"])
            .args(["-c", "fsync=off"])
            .args(["-c", "synchronous_commit=off"])
            .args(["-c", "full_page_writes=off"])
            .args(["-c", "max_connections=200"])
            .args(["-c", "unix_socket_permissions=0700"]);
        for (name, value) in extra {
            command.arg("-c").arg(format!("{name}={value}"));
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(std::fs::File::create(&log)?)
            .stderr(std::fs::File::options().append(true).open(&log)?)
            .spawn()
            .with_context(|| format!("start {}", bin.join("postgres").display()))?;
        let mut server = Server { child, port };
        let started = Instant::now();
        loop {
            if let Some(status) = server.child.try_wait()? {
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                // Another process took the port between the check and the bind.
                if text.contains("could not bind")
                    || text.contains("could not create any TCP/IP sockets")
                {
                    break;
                }
                bail!("PostgreSQL exited ({status}):\n{}", tail(&log));
            }
            // By the socket in its own directory: at the port a server of
            // another run may answer that took it first (MacBook 25.12: three
            // checks in ten seconds, one found the database of another).
            let ready = Command::new(bin.join("pg_isready"))
                .arg("-q")
                .arg("-h")
                .arg(root)
                .args(["-p", &port.to_string()])
                .status()
                .is_ok_and(|status| status.success());
            if ready {
                return Ok(server);
            }
            if started.elapsed() > READY_TIMEOUT {
                server.stop();
                bail!(
                    "PostgreSQL not ready after {READY_TIMEOUT:?}:\n{}",
                    tail(&log)
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = server.child.wait();
    }
    bail!(
        "no free port for PostgreSQL after 5 attempts:\n{}",
        tail(&log)
    )
}

extern "C" fn note_signal(_: libc::c_int) {}

/// While COMMAND runs, SIGINT/SIGTERM/SIGHUP reach it (and the server) through
/// the process group; Citrus survives them to stop the server and clean up.
/// A handler, not SIG_IGN: handlers reset on exec, so COMMAND keeps defaults.
fn survive_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: installing an empty async-signal-safe handler.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = note_signal as *const () as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
}

pub fn run(request: &Request) -> Result<i32> {
    let Some((program, args)) = request.command.split_first() else {
        bail!("citrus postgres -- COMMAND…: no command");
    };
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        bail!("PostgreSQL does not run as root: run citrus postgres as an ordinary user");
    }
    let extra = settings(request.settings)?;
    let (bin, version) = find_bin(request.version)?;
    let base = std::env::temp_dir();
    let swept = sweep(&base);
    if swept > 0 {
        eprintln!("citrus postgres: removed {swept} directories of runs that are gone");
    }
    let root = tempfile::Builder::new().prefix(PREFIX).tempdir_in(&base)?;
    std::fs::write(root.path().join(OWNER), std::process::id().to_string())?;
    let data = root.path().join("data");
    let initdb = Command::new(bin.join("initdb"))
        .arg("-D")
        .arg(&data)
        .args(["-U", request.user, "-E", "UTF8", "-A", "trust", "--no-sync"])
        .arg(format!("--locale={}", request.locale))
        .env(
            "LC_ALL",
            if request.locale == "C" {
                "C"
            } else {
                request.locale
            },
        )
        .output()
        .context("run initdb")?;
    if !initdb.status.success() {
        bail!(
            "initdb failed:\n{}{}",
            String::from_utf8_lossy(&initdb.stdout),
            String::from_utf8_lossy(&initdb.stderr)
        );
    }
    let seed = format!(
        "{}-{}",
        std::env::var("CITRUS_POOL_RUN").unwrap_or_default(),
        std::process::id()
    );
    let server = start(&bin, root.path(), &seed, &extra)?;
    let port = server.port;
    let result = (|| -> Result<i32> {
        for database in request.databases.iter().filter(|name| *name != "postgres") {
            let created = Command::new(bin.join("createdb"))
                .args([
                    "-h",
                    "127.0.0.1",
                    "-p",
                    &port.to_string(),
                    "-U",
                    request.user,
                ])
                .arg(database)
                .output()?;
            if !created.status.success() {
                bail!(
                    "createdb {database}: {}",
                    String::from_utf8_lossy(&created.stderr).trim()
                );
            }
        }
        let database = request.databases.first().map_or("postgres", String::as_str);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path =
            std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&path)))?;
        eprintln!(
            "citrus postgres: PostgreSQL {version} on 127.0.0.1:{port} ({}), database {database}",
            bin.display()
        );
        survive_signals();
        let status = Command::new(program)
            .args(args)
            .env("PGHOST", "127.0.0.1")
            .env("PGPORT", port.to_string())
            .env("PGUSER", request.user)
            .env("PGDATABASE", database)
            .env("CITRUS_POSTGRES_URL", url(request.user, port, database))
            .env("CITRUS_POSTGRES_BIN", &bin)
            .env("PATH", path)
            .status()
            .with_context(|| format!("run {program}"))?;
        use std::os::unix::process::ExitStatusExt;
        Ok(status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
    })();
    server.stop();
    root.close().context("remove the PostgreSQL directory")?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn major_from_version_lines() {
        assert_eq!(major("initdb (PostgreSQL) 17.12 (Homebrew)"), Some(17));
        assert_eq!(
            major("postgres (PostgreSQL) 18.6 (Debian 18.6-1.pgdg13+1)"),
            Some(18)
        );
        assert_eq!(major("initdb (PostgreSQL) 19beta1"), Some(19));
        assert_eq!(major("no version"), None);
    }

    #[test]
    fn candidates_prefer_explicit_then_version_then_path() {
        let dirs = candidates(Some(18), Some(Path::new("/x/bin")), "/usr/bin:/bin");
        assert_eq!(dirs[0], PathBuf::from("/x/bin"));
        assert_eq!(
            dirs[1],
            PathBuf::from("/opt/homebrew/opt/postgresql@18/bin")
        );
        assert!(dirs.contains(&PathBuf::from("/usr/lib/postgresql/18/bin")));
        assert_eq!(dirs.last(), Some(&PathBuf::from("/bin")));
        let any = candidates(None, None, "");
        // Newest first when no version is asked for.
        let first = any
            .iter()
            .position(|dir| dir.ends_with("postgresql@30/bin"));
        let later = any
            .iter()
            .position(|dir| dir.ends_with("postgresql@13/bin"));
        assert!(first < later);
    }

    #[test]
    fn settings_are_name_value() {
        assert_eq!(
            settings(&[
                "work_mem=64MB".into(),
                "auto_explain.log_min_duration=0".into()
            ])
            .unwrap(),
            vec![
                ("work_mem".into(), "64MB".into()),
                ("auto_explain.log_min_duration".into(), "0".into())
            ]
        );
        assert!(settings(&["work_mem".into()]).is_err());
        assert!(settings(&["a b=1".into()]).is_err());
    }

    #[test]
    fn url_names_user_port_and_database() {
        assert_eq!(
            url("garvis", 21010, "garvis_test"),
            "postgres://garvis@127.0.0.1:21010/garvis_test?sslmode=disable"
        );
    }

    #[test]
    fn sweep_removes_only_directories_of_dead_owners() {
        let base = tempfile::tempdir().unwrap();
        let dead = base.path().join(format!("{PREFIX}dead"));
        let live = base.path().join(format!("{PREFIX}live"));
        let starting = base.path().join(format!("{PREFIX}starting"));
        let other = base.path().join("unrelated");
        for dir in [&dead, &live, &starting, &other] {
            std::fs::create_dir_all(dir.join("data")).unwrap();
        }
        // A pid far above any pid_max: no such process.
        std::fs::write(dead.join(OWNER), "999999999").unwrap();
        std::fs::write(live.join(OWNER), std::process::id().to_string()).unwrap();
        std::fs::write(other.join(OWNER), "999999999").unwrap();
        assert_eq!(sweep(base.path()), 1);
        assert!(!dead.exists());
        assert!(live.exists() && starting.exists() && other.exists());
    }
}
