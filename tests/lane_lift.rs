//! `CITRUS_LANE_NORMAL_PRIORITY`: a command that another process starts for the
//! lane behaves as one the lane starts itself. On every system with the job as
//! a plain child, on macOS with the real launchd too.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const SWITCH: &str = "CITRUS_LANE_NORMAL_PRIORITY";
const SECRET: &str = "sesame-4711";

/// `citrus lane run` at owner-build priority in `dir`; `lift` is the switch.
fn lane(dir: &Path, lift: Option<&str>) -> Command {
    let citrus = env!("CARGO_BIN_EXE_citrus");
    // What an agent session under a plain LaunchAgent looks like.
    let mut command = if cfg!(target_os = "macos") {
        let mut command = Command::new("/usr/sbin/taskpolicy");
        command.args(["-c", "utility", citrus]);
        command
    } else {
        Command::new(citrus)
    };
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("CITRUS_") {
            command.env_remove(&key);
        }
    }
    command
        .env("CITRUS_POOL", "")
        .env("CITRUS_BUDGET", "/nonexistent/citrus-test-budget.json")
        .env("CITRUS_LANES_DIR", dir.join("lanes"))
        .env("LIFT_SECRET", SECRET)
        .current_dir(dir)
        .args(["--text", "lane", "run", "lift-test"])
        .args(["--priority", "owner-build", "--"]);
    if let Some(lift) = lift {
        command.env(SWITCH, lift);
    }
    command
}

fn run(mut command: Command, input: &str) -> (Output, u32) {
    use std::io::Write as _;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    // A command that never reads may be gone already.
    let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
    (child.wait_with_output().unwrap(), pid)
}

fn text(output: &Output) -> (Option<i32>, String, String) {
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn wait_until(what: &str, ready: &dyn Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks for existence.
    unsafe { libc::kill(pid, 0) == 0 }
}

fn pids(path: &Path) -> Vec<i32> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect()
}

/// Everything a command can see and say is the same with and without `lift`.
fn same_as_direct(lift: &str, left: &dyn Fn(u32) -> bool) {
    let dir = tempfile::tempdir().unwrap();
    let both = |args: &[&str], input: &str| {
        let output = |lift| {
            let mut command = lane(dir.path(), lift);
            command.args(args);
            let (output, pid) = run(command, input);
            assert!(!left(pid), "something is left of {args:?}");
            text(&output)
        };
        let direct = output(None);
        assert_eq!(output(Some(lift)), direct, "{args:?}");
        direct
    };

    let show =
        r#"read -r line; pwd; umask; ulimit -n; printf '[%s]' "$line" "$LIFT_SECRET" "$@"; exit 7"#;
    let odd = "two  words\n\"$HOME\" \\ й";
    let (code, said, _) = both(&["sh", "-c", show, "sh", odd, "", "-x"], "from stdin\n");
    assert_eq!(code, Some(7));
    assert!(
        said.ends_with(&format!("[from stdin][{SECRET}][{odd}][][-x]")),
        "{said}"
    );

    // The whole environment, but for the switch and the number of the entry.
    let env = "env | grep -v -e CITRUS_LANE_ID= -e CITRUS_LANE_NORMAL_PRIORITY= | sort";
    let (_, said, _) = both(&["sh", "-c", env], "");
    assert!(said.contains("CITRUS_LANE=lift-test\n"), "{said}");

    // Both streams in one file: in the order they were written.
    let order = "exec 2>&1; for i in 1 2 3; do echo out $i; echo err $i >&2; done";
    let (_, said, _) = both(&["sh", "-c", order], "");
    assert_eq!(said, "out 1\nerr 1\nout 2\nerr 2\nout 3\nerr 3\n");

    // Death by a signal, and a command that does not exist.
    assert_eq!(both(&["sh", "-c", "kill -9 $$"], "").0, Some(137));
    let (_, _, said) = both(&["/nonexistent/tool", "x"], "");
    assert!(
        said.contains("run /nonexistent/tool: No such file"),
        "{said}"
    );

    // The processor time reaches the history as well.
    let burn = "i=0; while [ $i -lt 500000 ]; do i=$((i+1)); done";
    both(&["sh", "-c", burn], "");
    let history = fs::read_to_string(dir.path().join("lanes/history.jsonl")).unwrap();
    let last: serde_json::Value = serde_json::from_str(history.lines().last().unwrap()).unwrap();
    assert!(last["cpu_seconds"].as_f64().unwrap() > 0.05, "{last}");
}

/// A command with a worker that ignores SIGTERM. Its output is not a pipe of
/// the test: a survivor would keep that open.
fn stubborn(dir: &Path, lift: Option<&str>) -> (Child, Vec<i32>) {
    let started = dir.join("started");
    let _ = fs::remove_file(&started);
    let script = "sh -c 'trap \"\" TERM; exec sleep 120' & echo $$ $! > new; mv new started; wait";
    let child = lane(dir, lift)
        .args(["sh", "-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the command never started", &|| started.exists());
    // The worker has to get to its trap.
    std::thread::sleep(Duration::from_millis(500));
    (child, pids(&started))
}

fn stops_with_the_lane(lift: &str, left: &dyn Fn(u32) -> bool) {
    let dir = tempfile::tempdir().unwrap();
    // Cancelled: the command gets the signal and says how it ended.
    let script = "trap 'exit 9' TERM; echo $$ > new; mv new trapped; while :; do sleep 0.1; done";
    let mut child = lane(dir.path(), Some(lift))
        .args(["sh", "-c", script])
        .spawn()
        .unwrap();
    let trapped = dir.path().join("trapped");
    wait_until("the command never started", &|| trapped.exists());
    // SAFETY: a signal to this test's own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(child.wait().unwrap().code(), Some(9));
    assert!(pids(&trapped).iter().all(|pid| !alive(*pid)));
    assert!(!left(child.id()));

    // Killed: nobody is there to stop the command but the job.
    let (mut child, group) = stubborn(dir.path(), Some(lift));
    assert_eq!(group.len(), 2);
    assert!(group.iter().all(|pid| alive(*pid)));
    child.kill().unwrap();
    child.wait().unwrap();
    wait_until("the command outlived its lane", &|| {
        !group.iter().any(|pid| alive(*pid))
    });
    wait_until("the job outlived its lane", &|| !left(child.id()));
}

/// Past the lane's limit the whole group is gone before the lane is free, also
/// a worker that ignores SIGTERM after its leader ended.
fn stops_at_the_limit(lift: Option<&str>, left: &dyn Fn(u32) -> bool) {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("lanes")).unwrap();
    fs::write(
        dir.path().join("lanes/policy.json"),
        r#"{"lift-test": {"name": "lift-test", "capacity": 1, "ttl": 3}}"#,
    )
    .unwrap();
    let (mut child, group) = stubborn(dir.path(), lift);
    assert_eq!(group.len(), 2);
    assert_eq!(child.wait().unwrap().code(), Some(124));
    // SIGKILL is sent; the system may need a moment to bury the worker.
    std::thread::sleep(Duration::from_secs(1));
    assert!(!group.iter().any(|pid| alive(*pid)), "a worker is left");
    assert!(!left(child.id()));
}

#[test]
fn a_command_past_the_limit_ends_with_its_workers() {
    stops_at_the_limit(None, &|_| false);
}

#[test]
fn a_command_started_by_another_process_ends_at_the_limit() {
    stops_at_the_limit(Some("test-own"), &|_| false);
}

#[test]
fn a_lane_cancelled_before_its_job_comes_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = lane(dir.path(), Some("test-stuck"))
        .args(["touch", "ran"])
        .spawn()
        .unwrap();
    let queue = dir.path().join("lanes/lift-test.json");
    wait_until("the lane never took its turn", &|| {
        serde_json::from_str::<serde_json::Value>(&fs::read_to_string(&queue).unwrap_or_default())
            .is_ok_and(|entries| entries[0]["started"].is_f64())
    });
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: a signal to this test's own child.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(!dir.path().join("ran").exists());
    let history = fs::read_to_string(dir.path().join("lanes/history.jsonl")).unwrap();
    assert!(history.contains("\"outcome\":\"cancelled\""), "{history}");
}

/// A nested lane looks for the holder of an old lock among its ancestors.
#[test]
fn a_command_under_an_old_lock_stays_below_its_holder() {
    let dir = tempfile::tempdir().unwrap();
    let lock = dir.path().join("old.lock");
    fs::create_dir(dir.path().join("lanes")).unwrap();
    fs::write(
        dir.path().join("lanes/policy.json"),
        serde_json::json!({"other": {"name": "other", "capacity": 1, "legacy_lock": lock}})
            .to_string(),
    )
    .unwrap();
    let mut inner = lane(dir.path(), Some("test-own"));
    inner.args(["sh", "-c", "echo ran"]);
    // Its command line is that of a script under `lockf <lock>`.
    let mut outer = Command::new("sh");
    outer
        .args(["-c", "shift 2; \"$@\"; exit $?", "sh", "lockf"])
        .arg(&lock)
        .arg(inner.get_program())
        .args(inner.get_args())
        .current_dir(dir.path());
    for (key, value) in inner.get_envs() {
        match value {
            Some(value) => outer.env(key, value),
            None => outer.env_remove(key),
        };
    }
    let (code, said, error) = text(&run(outer, "").0);
    assert_eq!((code, said.as_str()), (Some(0), "ran\n"), "{error}");
    assert!(error.contains("a script above holds the lock"), "{error}");
}

#[test]
fn a_command_started_by_another_process_is_the_same() {
    same_as_direct("test-own", &|_| false);
}

#[test]
fn a_command_started_by_another_process_ends_with_its_lane() {
    stops_with_the_lane("test-own", &|_| false);
}

#[test]
fn a_job_that_fails_leaves_the_command_to_the_lane_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut command = lane(dir.path(), Some("test-refused"));
    command.args(["sh", "-c", "echo ran >> runs; exit 3"]);
    let (code, _, said) = text(&run(command, "").0);
    assert_eq!(code, Some(3), "{said}");
    assert_eq!(said.lines().count(), 1, "{said}");
    assert!(said.contains("keeps the session's low priority"), "{said}");
    let runs = fs::read_to_string(dir.path().join("runs")).unwrap();
    assert_eq!(runs, "ran\n");
}

#[cfg(target_os = "macos")]
mod launchd {
    use super::*;

    fn launchctl(args: &[&str]) -> Option<String> {
        let output = Command::new("/bin/launchctl").args(args).output().unwrap();
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn domain() -> String {
        // SAFETY: getuid has no preconditions.
        format!("gui/{}", unsafe { libc::getuid() })
    }

    /// The label of the job of the lane process `pid`, while launchd has it.
    fn job(pid: u32) -> Option<String> {
        launchctl(&["list"])?
            .split_whitespace()
            .find(|word| word.starts_with(&format!("local.citrus.lane.{pid}-")))
            .map(str::to_owned)
    }

    fn no_session() -> bool {
        let missing = launchctl(&["print", &domain()]).is_none();
        // Not a silent pass where these tests are the only proof.
        assert!(
            !missing || std::env::var_os("GITHUB_ACTIONS").is_none(),
            "no gui domain of launchd on this runner"
        );
        if missing {
            eprintln!("skipped: no gui domain of launchd here");
        }
        missing
    }

    #[test]
    fn a_command_started_by_launchd_is_the_same() {
        if !no_session() {
            same_as_direct("1", &|pid| job(pid).is_some());
        }
    }

    #[test]
    fn a_command_started_by_launchd_ends_with_its_lane() {
        if !no_session() {
            stops_with_the_lane("1", &|pid| job(pid).is_some());
        }
    }

    #[test]
    fn a_command_started_by_launchd_ends_at_the_limit() {
        if !no_session() {
            stops_at_the_limit(Some("1"), &|pid| job(pid).is_some());
        }
    }

    #[test]
    fn launchd_gives_the_normal_priority_and_sees_no_environment() {
        if no_session() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let priority = |lift| {
            let mut command = lane(dir.path(), lift);
            command.args(["sh", "-c", "ps -o pri= -p $$"]);
            let (code, said, error) = text(&run(command, "").0);
            assert_eq!((code, error.as_str()), (Some(0), ""));
            said.trim().parse::<i32>().unwrap()
        };
        let (low, normal) = (priority(None), priority(Some("1")));
        assert!(low <= 20 && normal > 20, "{low} {normal}");

        let (mut child, group) = stubborn(dir.path(), Some("1"));
        let label = job(child.id()).expect("no job of the lane");
        let shown = launchctl(&["print", &format!("{}/{label}", domain())]).unwrap();
        assert!(!shown.contains(SECRET), "{shown}");
        assert!(!shown.contains("sleep 120"), "{shown}");
        child.kill().unwrap();
        child.wait().unwrap();
        wait_until("the job outlived its lane", &|| {
            job(child.id()).is_none() && !group.iter().any(|pid| alive(*pid))
        });
    }

    #[test]
    fn the_memory_ceiling_sees_a_command_started_by_launchd() {
        if no_session() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut command = lane(dir.path(), Some("1"));
        command.env("CITRUS_LANE_MEMORY_MIB", "200").args([
            "sh",
            "-c",
            "perl -e 'my $x = \"a\" x (300<<20); sleep 60' & wait",
        ]);
        let (code, _, said) = text(&run(command, "").0);
        assert_eq!(code, Some(137), "{said}");
        assert!(
            said.contains("over its own CITRUS_LANE_MEMORY_MIB=200"),
            "{said}"
        );
    }
}
