//! The pool against a real Postgres. The Citrus pool check starts a disposable
//! native server and sets CITRUS_TEST_POOL to its database URL.

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

use serde_json::Value;

/// The citrus under test, without the environment of a Citrus that runs these
/// tests: a pool agent sets CITRUS_PROTOCOL, CITRUS_BIN, CITRUS_AGENT_POOL…
fn citrus_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_citrus"));
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        // A shared target directory would take the fixtures' own builds.
        if (name.starts_with("CITRUS_") && name != "CITRUS_TEST_POOL") || name == "CARGO_TARGET_DIR"
        {
            command.env_remove(&key);
        }
    }
    command
}

/// The tests share one database and its queue: one at a time.
static POOL: std::sync::Mutex<()> = std::sync::Mutex::new(());

mod support;

const CONFIG: &str = r#"#![citrus(2)]
#![private("secret.txt")]
#![prepare(cmd!("sh prep.sh"))]

/// The machine's own secret.txt arrived, the requester's did not, and
/// #![prepare] ran in the tree first.
#[paths("src/**")]
check prepared {
    run!("grep -q machine prepared.txt")?;
    run!("test -n $CITRUS_POOL_RUN")?;
}

/// Sees the requester's uncommitted change.
#[paths("src/**")]
check seen {
    run!("grep -q changed src/a.txt")?;
    run!("test -f src/new.txt")?;
}

#[paths("other/**")]
check broken {
    run!("sh -c 'echo building; echo AssertionError: broken thing; exit 1'")?;
}

/// Only an agent labelled `special` takes it.
#[paths("src/**")]
#[meta(requires = ["special"])]
check special {
    run!("true")?;
}
"#;

fn git(dir: &Path, args: &[&str]) {
    if args.first() == Some(&"add") {
        support::prepare_config(dir);
    }
    assert!(
        Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success(),
        "git {args:?}"
    );
}

fn citrus(dir: &Path, pool: &str, cache: &Path, args: &[&str]) -> Command {
    if args
        .first()
        .is_some_and(|arg| matches!(*arg, "agent" | "run"))
        && std::env::var("CITRUS_POOL_RUN").is_ok_and(|run| run.starts_with("borrow-"))
    {
        eprintln!(
            "CITRUS_STAGE pool fixture {}: {}",
            std::thread::current().name().unwrap_or("unnamed"),
            args[0]
        );
    }
    let mut command = citrus_command();
    command
        .args(args)
        .current_dir(dir)
        .env("CITRUS_POOL", pool)
        .env("CITRUS_POOL_EXECUTOR", "self")
        .env("CITRUS_AGENT_CACHE", cache)
        .env(
            "CITRUS_AGENT_FILES",
            cache
                .ancestors()
                .find(|dir| dir.join("files").is_dir())
                .map_or_else(|| cache.join("files"), |dir| dir.join("files")),
        )
        .env("CITRUS_AGENT", "test")
        // Neither this machine's lanes nor its memory: 23.12 a busy Mac held
        // the fixtures' agents back and the suite hung for twenty minutes.
        .env("CITRUS_LANES_DIR", cache.join("lanes"))
        .env("GITHUB_ACTIONS", "true")
        .env("RUNNER_ENVIRONMENT", "github-hosted")
        .env_remove("CODEX_THREAD_ID")
        .env_remove("CLAUDECODE");
    command
}

/// An agent that ends with its test: left behind by a failed one, it took the
/// checks of the next test (23.12: one failure showed as two).
struct Agent(Child);

impl std::ops::Deref for Agent {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for Agent {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn agent(dir: &Path, pool: &str, cache: &Path, name: &str, labels: &str) -> Agent {
    agent_with(dir, pool, cache, name, labels, &[])
}

fn agent_with(
    dir: &Path,
    pool: &str,
    cache: &Path,
    name: &str,
    labels: &str,
    env: &[(&str, &str)],
) -> Agent {
    agent_idle(dir, pool, cache, name, labels, env, "4")
}

fn agent_idle(
    dir: &Path,
    pool: &str,
    cache: &Path,
    name: &str,
    labels: &str,
    env: &[(&str, &str)],
    idle_seconds: &str,
) -> Agent {
    let child = citrus(
        dir,
        pool,
        cache,
        &[
            "agent",
            "--name",
            name,
            "--slots",
            "2",
            "--fixed",
            "--labels",
            labels,
            "--idle-exit",
            idle_seconds,
        ],
    )
    .envs(env.iter().copied())
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
    let child = Agent(child);
    wait_for_agent(pool, name);
    child
}

fn wait_for_agent(pool: &str, name: &str) {
    // In the pool before the test goes on: a run sent to the pool stays here when no live agent
    // fits a check, so an agent still starting would take nothing.
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(30) {
        let overview = citrus_command()
            .args(["pool", "--json"])
            .env("CITRUS_POOL", pool)
            .output()
            .unwrap();
        let ready = serde_json::from_slice::<Value>(&overview.stdout)
            .ok()
            .and_then(|value| value["pool"]["agents"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .any(|row| {
                row["name"] == name
                    && row["state"] != "gone"
                    && row["seen_seconds"].as_f64().is_some_and(|seen| seen < 10.0)
            });
        if ready {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "not JSON: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn result<'a>(run: &'a Value, name: &str) -> &'a Value {
    run["targets"]
        .as_array()
        .unwrap_or_else(|| panic!("no targets in {run}"))
        .iter()
        .find(|target| target["target"] == name)
        .unwrap_or_else(|| panic!("no {name} in {run}"))
}

#[test]
fn checks_run_on_the_agents_that_fit_them() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A clean pool: this test owns the database.
    let reset = citrus_command()
        .args(["pool", "--json"])
        .env("CITRUS_POOL", &pool)
        .output()
        .unwrap();
    assert!(
        reset.status.success(),
        "{}",
        String::from_utf8_lossy(&reset.stderr)
    );

    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let origin = work.path().join("origin.git");
    let cache = work.path().join("agents");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(project.join("other")).unwrap();
    fs::write(project.join("citrus.ci"), CONFIG).unwrap();
    fs::write(project.join("src/a.txt"), "one\n").unwrap();
    fs::write(project.join("other/x"), "x\n").unwrap();
    fs::write(project.join("prep.sh"), "cp secret.txt prepared.txt\n").unwrap();
    fs::write(project.join(".gitignore"), "secret.txt\nprepared.txt\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(
        work.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);

    // The requester's secret stays here; agents bring their own.
    fs::write(project.join("secret.txt"), "requester\n").unwrap();
    git(
        &project,
        &["rm", "-q", "--cached", "--ignore-unmatch", "secret.txt"],
    );
    let files = work.path().join("files/origin");
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("secret.txt"), "machine\n").unwrap();
    // Uncommitted and untracked changes travel with the run.
    fs::write(project.join("src/a.txt"), "changed\n").unwrap();
    fs::write(project.join("src/new.txt"), "new\n").unwrap();
    fs::write(project.join("other/x"), "y\n").unwrap();

    let mut agents = [
        agent(&project, &pool, &cache.join("one"), "one", "plain"),
        agent(&project, &pool, &cache.join("two"), "two", "special"),
    ];
    let output = citrus(&project, &pool, &cache, &["run", "--remote", "--json"])
        .output()
        .unwrap();
    let run = json(&output);
    // `run` returns at once; wait for the result.
    let id = run["run"]["id"].as_str().unwrap().to_owned();
    let output = citrus(&project, &pool, &cache, &["wait", &id, "--json"])
        .output()
        .unwrap();
    let run = json(&output);
    let log = citrus(
        &project,
        &pool,
        &cache,
        &[
            "log",
            run["run"]["id"].as_str().unwrap_or("last"),
            "--full",
            "--text",
        ],
    )
    .output()
    .unwrap();
    let shown = || format!("{run}\n{}", String::from_utf8_lossy(&log.stdout));
    assert_eq!(output.status.code(), Some(1), "{}", shown());
    assert_eq!(result(&run, "seen")["result"], "passed", "{}", shown());
    assert_eq!(result(&run, "special")["result"], "passed", "{}", shown());
    assert_eq!(result(&run, "prepared")["result"], "passed", "{}", shown());
    assert_eq!(result(&run, "broken")["result"], "failed", "{}", shown());
    assert!(
        result(&run, "broken")["first_error"]
            .as_str()
            .unwrap_or_default()
            .contains("broken thing"),
        "{}",
        shown()
    );

    // The snapshot ref is gone from the remote once the run is over.
    let refs = Command::new("git")
        .args(["ls-remote", origin.to_str().unwrap(), "refs/citrus/*"])
        .output()
        .unwrap();
    assert!(
        refs.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&refs.stdout)
    );

    let overview = json(
        &citrus_command()
            .args(["pool", "--json"])
            .env("CITRUS_POOL", &pool)
            .output()
            .unwrap(),
    );
    let names: Vec<&str> = overview["pool"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|agent| agent["name"].as_str())
        .collect();
    assert!(
        names.contains(&"one") && names.contains(&"two"),
        "{overview}"
    );
    for agent in &mut agents {
        assert!(agent.wait().unwrap().success());
    }
}

/// The run's checks run inside its `#![image]` on an agent with Docker of the
/// same platform (CI: Linux).
#[test]
#[ignore = "legacy Docker runner fixture outside native CI"]
fn checks_run_inside_the_declared_image() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let platform = Command::new("docker")
        .args(["info", "--format", "{{.OSType}}/{{.Architecture}}"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned());
    let host = match std::env::consts::ARCH {
        "x86_64" => "linux/x86_64",
        _ => "linux/aarch64",
    };
    assert_eq!(std::env::consts::OS, "linux");
    let platform = platform.map(|p| p.replace("amd64", "x86_64").replace("arm64", "aarch64"));
    assert_eq!(
        platform.as_deref(),
        Some(host),
        "requires native Linux Docker"
    );
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let origin = work.path().join("origin.git");
    let cache = work.path().join("agent");
    fs::create_dir_all(project.join("ci")).unwrap();
    fs::write(
        project.join("citrus.ci"),
        r#"#![citrus(2)]
#![image(dockerfile = "ci/Dockerfile")]

#[paths("src/**")]
check inside {
    run!("test -f /made-by-the-image")?;
}
"#,
    )
    .unwrap();
    fs::write(
        project.join("ci/Dockerfile"),
        "FROM ubuntu:24.04\nRUN apt-get update -qq && apt-get install -y -qq --no-install-recommends git >/dev/null && touch /made-by-the-image\n",
    )
    .unwrap();
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("src/a.txt"), "one\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(
        work.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);
    fs::write(project.join("src/a.txt"), "two\n").unwrap();
    let mut worker = agent(&project, &pool, &cache, "boxed", "plain");
    let output = citrus(&project, &pool, &cache, &["run", "--remote", "--json"])
        .output()
        .unwrap();
    let run = json(&output);
    let id = run["run"]["id"].as_str().unwrap_or_default().to_owned();
    let log = citrus(&project, &pool, &cache, &["log", &id, "--full", "--text"])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&log.stdout);
    assert_eq!(output.status.code(), Some(0), "{run}\n{log}");
    assert_eq!(result(&run, "inside")["result"], "passed", "{run}\n{log}");
    assert!(worker.wait().unwrap().success());
}

/// A stopped agent hands its checks back; another agent finishes them.
#[test]
fn a_stopped_agent_hands_its_checks_back() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let origin = work.path().join("origin.git");
    let cache = work.path().join("agents");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("citrus.ci"),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck slow {\n    run!(\"sleep 4\")?;\n}\n",
    )
    .unwrap();
    fs::write(project.join("src/a.txt"), "one\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(
        work.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);
    fs::write(project.join("src/a.txt"), "two\n").unwrap();

    let mut first = agent(&project, &pool, &cache.join("first"), "first", "plain");
    let requester = citrus(&project, &pool, &cache, &["run", "--remote", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until the first agent runs the check, then stop it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let overview = json(
            &citrus_command()
                .args(["pool", "--json"])
                .env("CITRUS_POOL", &pool)
                .output()
                .unwrap(),
        );
        let running = overview["pool"]["running"].as_array().unwrap();
        if running.iter().any(|row| row[2] == "first") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the first agent never took the check"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    // SAFETY: plain signal delivery to a child this test started.
    unsafe { libc::kill(first.id() as libc::pid_t, libc::SIGTERM) };
    assert!(first.wait().unwrap().success());
    let mut second = agent(&project, &pool, &cache.join("second"), "second", "plain");
    let output = requester.wait_with_output().unwrap();
    let run = json(&output);
    assert_eq!(output.status.code(), Some(0), "{run}");
    assert_eq!(result(&run, "slow")["result"], "passed", "{run}");
    let id = run["run"]["id"].as_str().unwrap();
    let log = citrus(&project, &pool, &cache, &["log", id, "--full", "--text"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("first stopped: slow back in the queue"),
        "{}",
        String::from_utf8_lossy(&log.stdout)
    );
    assert!(second.wait().unwrap().success());
}

/// The local worker of a pool run dies; `citrus wait` follows the pool run again.
#[test]
fn a_lost_worker_follows_the_pool_run_again() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let origin = work.path().join("origin.git");
    let cache = work.path().join("agents");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("citrus.ci"),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck slow {\n    run!(\"sleep 3\")?;\n}\n",
    )
    .unwrap();
    fs::write(project.join("src/a.txt"), "one\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(
        work.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);
    fs::write(project.join("src/a.txt"), "two\n").unwrap();

    let mut worker = agent(&project, &pool, &cache.join("one"), "steady", "plain");
    let started = json(
        &citrus(
            &project,
            &pool,
            &cache,
            &["run", "--remote", "--detach", "--json"],
        )
        .output()
        .unwrap(),
    );
    let id = started["run"]["id"].as_str().unwrap().to_owned();
    let pid = started["run"]["pid"].as_i64().unwrap();
    // Let it queue the check, then kill the local worker and its group.
    std::thread::sleep(std::time::Duration::from_secs(2));
    // SAFETY: plain signal delivery to the worker this test started.
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
    std::thread::sleep(std::time::Duration::from_millis(300));
    let output = citrus(&project, &pool, &cache, &["wait", &id, "--json"])
        .output()
        .unwrap();
    let run = json(&output);
    assert_eq!(output.status.code(), Some(0), "{run}");
    assert_eq!(result(&run, "slow")["result"], "passed", "{run}");
    assert!(worker.wait().unwrap().success());
}

/// An agent killed outright comes back under its name and runs its checks again.
#[test]
fn a_killed_agent_takes_its_checks_back_when_it_restarts() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let origin = work.path().join("origin.git");
    let cache = work.path().join("agents");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("citrus.ci"),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck slow {\n    run!(\"sleep 4\")?;\n}\n",
    )
    .unwrap();
    fs::write(project.join("src/a.txt"), "one\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(
        work.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);
    fs::write(project.join("src/a.txt"), "two\n").unwrap();

    let mut first = agent(&project, &pool, &cache.join("first"), "first", "plain");
    let requester = citrus(&project, &pool, &cache, &["run", "--remote", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait until the first agent runs the check, then stop it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let overview = json(
            &citrus_command()
                .args(["pool", "--json"])
                .env("CITRUS_POOL", &pool)
                .output()
                .unwrap(),
        );
        let running = overview["pool"]["running"].as_array().unwrap();
        if running.iter().any(|row| row[2] == "first") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the first agent never took the check"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    // SAFETY: plain signal delivery to a child this test started.
    unsafe { libc::kill(first.id() as libc::pid_t, libc::SIGKILL) };
    let _ = first.wait();
    let mut second = agent(&project, &pool, &cache.join("first"), "first", "plain");
    let output = requester.wait_with_output().unwrap();
    let run = json(&output);
    assert_eq!(output.status.code(), Some(0), "{run}");
    assert_eq!(result(&run, "slow")["result"], "passed", "{run}");
    assert!(second.wait().unwrap().success());
}

/// A long check holds only its own slot: the other check of its batch is
/// reported, and its slot freed, while the long one still runs.
#[test]
fn a_long_check_does_not_hold_the_agent() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let origin = work.path().join("origin.git");
    let cache = work.path().join("agents");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("citrus.ci"),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck slow {\n    run!(\"sleep 15\")?;\n}\n\n\
         #[paths(\"src/**\")]\ncheck fast {\n    run!(\"true\")?;\n}\n",
    )
    .unwrap();
    fs::write(project.join("src/a.txt"), "one\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(
        work.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);
    fs::write(project.join("src/a.txt"), "two\n").unwrap();

    let mut agent = agent(&project, &pool, &cache.join("one"), "one", "plain");
    let requester = citrus(&project, &pool, &cache, &["run", "--remote", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let running = || -> Vec<String> {
        let overview = json(
            &citrus_command()
                .args(["pool", "--json"])
                .env("CITRUS_POOL", &pool)
                .output()
                .unwrap(),
        );
        overview["pool"]["running"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row[1].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    // Both checks are claimed together; the fast one ends long before the
    // slow one and leaves the running list on its own.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut seen_slow = false;
    loop {
        let now = running();
        seen_slow |= now.iter().any(|check| check == "slow");
        if seen_slow && now == ["slow"] {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let _ = agent.kill();
            let output = requester.wait_with_output().unwrap();
            panic!(
                "the fast check was not reported while the slow one ran: {now:?}\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let output = requester.wait_with_output().unwrap();
    let run = json(&output);
    assert_eq!(output.status.code(), Some(0), "{run}");
    assert_eq!(result(&run, "slow")["result"], "passed", "{run}");
    assert_eq!(result(&run, "fast")["result"], "passed", "{run}");
    assert!(agent.wait().unwrap().success());
}

/// Both slots are in long checks; a check known to take seconds does not wait for them.
#[test]
#[cfg(target_os = "macos")]
fn a_quick_check_has_a_place_beside_the_slots() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let cache = work.path().join("agents");
    // The long checks end when the test says so, not by a clock a busy Mac outruns.
    let done = work.path().join("done");
    let long = format!(
        "sh -c 'while ! test -e {}; do sleep 0.2; done'",
        done.display()
    );
    let project = project_with(
        work.path(),
        &format!(
            "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck longa {{\n    run!(\"{long}\")?;\n}}\n\n\
             #[paths(\"src/**\")]\ncheck longb {{\n    run!(\"{long}\")?;\n}}\n\n\
             #[paths(\"src/**\")]\ncheck short {{\n    run!(\"true\")?;\n}}\n"
        ),
    );
    let mut agent = agent(&project, &pool, &cache.join("one"), "one", "plain");
    // The pool learns that `short` is short.
    let first = citrus(
        &project,
        &pool,
        &cache,
        &["run", "short", "--remote", "--force", "--json"],
    )
    .output()
    .unwrap();
    assert_eq!(first.status.code(), Some(0), "{}", json(&first));
    let started = std::time::Instant::now();
    let long = citrus(
        &project,
        &pool,
        &cache,
        &["run", "longa", "longb", "--remote", "--force", "--json"],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let running = || -> usize {
        json(
            &citrus_command()
                .args(["pool", "--json"])
                .env("CITRUS_POOL", &pool)
                .output()
                .unwrap(),
        )["pool"]["running"]
            .as_array()
            .unwrap()
            .len()
    };
    while running() < 2 {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(120),
            "the long checks did not start"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let mut second = citrus(
        &project,
        &pool,
        &cache,
        &["run", "short", "--remote", "--force", "--json"],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let asked = std::time::Instant::now();
    while second.try_wait().unwrap().is_none()
        && asked.elapsed() < std::time::Duration::from_secs(120)
    {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    let beside = second.try_wait().unwrap().is_some();
    let still = running();
    fs::write(&done, "").unwrap();
    let second = second.wait_with_output().unwrap();
    assert!(
        beside,
        "the short check waited for a slot: {}",
        json(&second)
    );
    assert_eq!(second.status.code(), Some(0), "{}", json(&second));
    assert_eq!(still, 2, "the long checks still ran");
    let output = long.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", json(&output));
    assert!(agent.wait().unwrap().success());
}

/// A run whose check no live agent can take (a fork's macOS build beside a Linux pool) stays
/// here and says why, instead of waiting in the pool for an agent that is not there; the queue
/// and release gates ask for `--remote` whenever the pool has any agent.
#[test]
fn a_check_no_agent_fits_runs_here() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let origin = work.path().join("origin.git");
    let cache = work.path().join("agents");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(
        project.join("citrus.ci"),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\n#[meta(requires = [\"nowhere\"])]\ncheck mac_only {\n    \
         run!(\"touch ran-here.txt\")?;\n}\n",
    )
    .unwrap();
    fs::write(project.join("src/a.txt"), "one\n").unwrap();
    fs::write(project.join(".gitignore"), "ran-here.txt\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(
        work.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);
    fs::write(project.join("src/a.txt"), "two\n").unwrap();

    let mut agent = agent(&project, &pool, &cache.join("one"), "one", "plain");
    let output = citrus(&project, &pool, &cache, &["run", "--remote", "--json"])
        .output()
        .unwrap();
    let run = json(&output);
    let id = run["run"]["id"].as_str().unwrap().to_owned();
    let waited = citrus(&project, &pool, &cache, &["wait", &id, "--json"])
        .output()
        .unwrap();
    let run = json(&waited);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(waited.status.code(), Some(0), "{run}\n{stderr}");
    assert_eq!(run["run"]["mode"], "local", "{run}");
    assert_eq!(result(&run, "mac-only")["result"], "passed", "{run}");
    assert!(project.join("ran-here.txt").exists(), "{run}");
    assert!(
        stderr.contains("no agent in the pool can take mac-only"),
        "{stderr}"
    );
    assert!(agent.wait().unwrap().success());
}

#[test]
fn delivery_checks_only_fall_back_for_agents_that_cannot_accept_work() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let peer = if cfg!(target_os = "linux") {
        "macos"
    } else {
        "linux"
    };
    let configuration = format!(
        r#"#![citrus(2)]

#[paths("src/**")]
#[meta(requires = ["admission-fixture"])]
check lint {{
    run!("citrus lane run admission-test -- true")?;
}}

#[paths("peer/**")]
#[meta(requires = ["{peer}", "admission-fixture"])]
check peer {{
    run!("true")?;
}}

#[paths("nobody/**")]
#[meta(requires = ["no-such-label"])]
check nobody {{
    run!("true")?;
}}
"#,
    );
    let project = project_with(work.path(), &configuration);
    let cache = work.path().join("agents");
    let lanes = work.path().join("lanes");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(
            Path::new(env!("CARGO_BIN_EXE_citrus"))
                .parent()
                .unwrap()
                .to_path_buf(),
        )
        .chain(std::env::split_paths(&path)),
    )
    .unwrap();
    let command = |args: &[&str]| {
        let mut command = citrus(&project, &pool, &cache, args);
        command
            .env("CITRUS_STATE", &pool)
            .env("PATH", &path)
            .env("CITRUS_LANES_DIR", &lanes);
        command
    };
    assert!(
        command(&["pool", "--json"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let mut client = postgres::Client::connect(&pool, postgres::NoTls).unwrap();
    client
        .execute(
            "insert into citrus.agents (name, state, labels)
             values ('admission-fixture', 'draining', array[$1::text, 'admission-fixture'])
             on conflict (name) do update set
                 state = 'draining', labels = excluded.labels, running = 0, seen = now()",
            &[&peer],
        )
        .unwrap();
    let delivery = |args: &[&str]| {
        command(args)
            .env("CITRUS_PREFER_POOL", "1")
            .output()
            .unwrap()
    };
    let local = delivery(&["run", "--detach", "--force", "--json"]);
    let run = json(&local);
    assert!(local.status.success(), "{run}");
    let local_id = run["run"]["id"].as_str().unwrap();
    if run["run"]["mode"] != "local" {
        let _ = command(&["cancel", local_id]).output();
    }
    assert_eq!(run["run"]["mode"], "local", "{run}");
    assert!(
        String::from_utf8_lossy(&local.stderr).contains("are draining: running here"),
        "{local:?}"
    );
    let result_output = command(&["wait", local_id, "--json"]).output().unwrap();
    let run = json(&result_output);
    assert!(result_output.status.success(), "{run}");
    assert_eq!(result(&run, "lint")["result"], "passed", "{run}");
    assert!(
        fs::read_to_string(lanes.join("history.jsonl"))
            .unwrap()
            .contains("admission-test")
    );

    // On the drained machine itself a check waits too, also one named on the command line:
    // it would undo the drain. `--local`, and work already started here, go on.
    let host = Command::new("hostname").output().unwrap().stdout;
    let host = String::from_utf8(host).unwrap();
    let host = host.trim().split('.').next().unwrap().to_owned();
    let place = |client: &mut postgres::Client, host: &str| {
        client
            .execute(
                "update citrus.agents set seen = now(), drain_until = now() + interval '1 hour',
                     drain_reason = 'a call', resources = jsonb_build_object('host', $1::text)
                 where name = 'admission-fixture'",
                &[&host],
            )
            .unwrap();
    };
    let mode = |client: &mut postgres::Client, args: &[&str], env: &[(&str, &str)]| {
        client
            .execute(
                "update citrus.agents set seen = now() where name = 'admission-fixture'",
                &[],
            )
            .unwrap();
        let args = [&["run", "--detach", "--force", "--json"][..], args].concat();
        let output = command(&args).envs(env.iter().copied()).output().unwrap();
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        if !output.status.success() {
            // With `--json` the reason is on stdout.
            let reason = String::from_utf8_lossy(&output.stdout).into_owned();
            return ("refused".to_owned(), said + &reason);
        }
        let run = json(&output);
        let id = run["run"]["id"].as_str().unwrap();
        let _ = command(&["cancel", id]).output();
        (run["run"]["mode"].as_str().unwrap().to_owned(), said)
    };
    place(&mut client, "another-machine");
    assert_eq!(mode(&mut client, &["lint"], &[]).0, "local");
    place(&mut client, &host);
    for args in [&["lint"][..], &[]] {
        let (mode, said) = mode(&mut client, args, &[]);
        assert_eq!(mode, "remote", "{said}");
        assert!(said.contains("closed for checks (drained until"), "{said}");
        assert!(
            said.contains("a call): the run waits for the pool"),
            "{said}"
        );
    }
    assert_eq!(mode(&mut client, &["lint", "--local"], &[]).0, "local");
    let inside = mode(&mut client, &["lint"], &[("CITRUS_LANE", "heavy")]);
    assert_eq!(inside.0, "local", "{}", inside.1);
    let (refused, said) = mode(&mut client, &["lint", "nobody"], &[]);
    assert_eq!(refused, "refused", "{said}");
    assert!(
        said.contains("no agent in the pool can take nobody:"),
        "{said}"
    );
    place(&mut client, "another-machine");

    // The merge queue's own checks wait for the drained machine instead.
    let queue = command(&["run", "--detach", "--force", "--json"])
        .env("CITRUS_PREFER_POOL", "1")
        .env("CITRUS_WAIT_DRAINED", "1")
        .output()
        .unwrap();
    let run = json(&queue);
    assert_eq!(run["run"]["mode"], "remote", "{run}");
    assert!(
        String::from_utf8_lossy(&queue.stderr)
            .contains("are draining: the merge queue waits for them"),
        "{queue:?}"
    );
    let queue_id = run["run"]["id"].as_str().unwrap();

    // With no other agent the queue is paused by the drain, and a pause set by hand
    // outlives it.
    client
        .execute(
            "update citrus.agents set state = 'gone' where name <> 'admission-fixture'",
            &[],
        )
        .unwrap();
    let paused = |state: &str| {
        client
            .execute(
                "update citrus.agents set state = $1, seen = now() where name = 'admission-fixture'",
                &[&state],
            )
            .unwrap();
        let said = command(&["queue", "--json"]).output().unwrap();
        json(&said)["paused"].as_str().map(str::to_owned)
    };
    let mut paused = paused;
    assert!(paused("draining").unwrap().contains("the pool is closed"));
    assert_eq!(paused("ready"), None);
    assert!(
        command(&["queue", "pause", "by", "hand"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(paused("draining").as_deref(), Some("by hand"));
    assert_eq!(paused("ready").as_deref(), Some("by hand"));
    assert!(
        command(&["queue", "resume"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(paused("draining").is_some());

    // A drain names its term and reason; the next word about the agent replaces them.
    let said = |args: &[&str]| {
        let done = command(&[&["pool"][..], args].concat()).output().unwrap();
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
        let shown = json(&command(&["pool", "--json"]).output().unwrap());
        shown["pool"]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|agent| agent["name"] == "admission-fixture")
            .unwrap()["drain"]
            .clone()
    };
    let term = said(&[
        "drain",
        "admission-fixture",
        "--until",
        "+90",
        "--reason",
        "night",
    ]);
    assert_eq!(term["reason"], "night", "{term}");
    assert_eq!(term["overdue"], false, "{term}");
    assert!(term["until"].as_f64().unwrap() > 1.7e9, "{term}");
    assert_eq!(
        said(&["resume", "admission-fixture"]),
        serde_json::Value::Null
    );
    let plain = said(&["drain", "admission-fixture"]);
    assert_eq!(plain["until"], serde_json::Value::Null, "{plain}");
    assert_eq!(plain["reason"], "", "{plain}");

    let explicit = delivery(&["run", "--remote", "--detach", "--force", "--json"]);
    let run = json(&explicit);
    assert_eq!(run["run"]["mode"], "remote", "{run}");
    assert!(
        String::from_utf8_lossy(&explicit.stderr)
            .contains("are draining: waiting for the explicitly requested remote run"),
        "{explicit:?}"
    );
    let explicit_id = run["run"]["id"].as_str().unwrap();

    let unavailable = delivery(&["run", "peer", "--detach", "--force", "--json"]);
    let run = json(&unavailable);
    assert_eq!(run["run"]["mode"], "remote", "{run}");
    assert!(
        String::from_utf8_lossy(&unavailable.stderr).contains(&format!(
            "are draining: waiting for the pool because peer needs {peer}"
        )),
        "{unavailable:?}"
    );
    let unavailable_id = run["run"]["id"].as_str().unwrap();

    client
        .execute(
            "update citrus.agents set state = 'ready', running = slots, seen = now()
             where name = 'admission-fixture'",
            &[],
        )
        .unwrap();
    let busy = delivery(&["run", "--detach", "--force", "--json"]);
    let run = json(&busy);
    assert_eq!(run["run"]["mode"], "remote", "{run}");
    assert!(!String::from_utf8_lossy(&busy.stderr).contains("running here"));
    let busy_id = run["run"]["id"].as_str().unwrap();

    for id in [queue_id, explicit_id, unavailable_id, busy_id] {
        let cancelled = command(&["cancel", id, "--json"]).output().unwrap();
        assert!(
            matches!(cancelled.status.code(), Some(0 | 3)),
            "{cancelled:?}"
        );
    }
    client
        .execute(
            "update citrus.agents set state = 'gone', running = 0 where name = 'admission-fixture'",
            &[],
        )
        .unwrap();
}

/// A published build is listed under the commit it reports; publishing it
/// again keeps the first one.
#[test]
fn a_published_build_is_held_by_commit_and_platform() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let fake = work.path().join("citrus");
    fs::write(
        &fake,
        format!("#!/bin/sh\necho 'citrus 0.3.0 ({commit})'\n"),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..2 {
        let output = citrus_command()
            .args(["pool", "publish", "--platform", "linux-x86_64"])
            .arg(&fake)
            .env("CITRUS_POOL", &pool)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let listed = json(
        &citrus_command()
            .args(["pool", "binaries", "--json"])
            .env("CITRUS_POOL", &pool)
            .output()
            .unwrap(),
    );
    let rows: Vec<&Value> = listed["binaries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["commit"] == commit)
        .collect();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["platform"], "linux-x86_64");
}

/// A named check runs in the pool, and what it generates (`#[outputs]`)
/// lands in the requester's tree.
#[test]
fn a_checks_outputs_come_back_from_the_pool() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = work.path().join("project");
    let origin = work.path().join("origin.git");
    let cache = work.path().join("agents");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(work.path().join("files")).unwrap();
    fs::write(
        project.join("citrus.ci"),
        r#"#![citrus(2)]

/// Generates metadata the requester keeps.
#[paths("src/**")]
#[outputs("gen/**")]
check generate {
    run!("sh -c 'mkdir -p gen && cat src/a.txt > gen/meta.json'")?;
}
"#,
    )
    .unwrap();
    fs::write(project.join("src/a.txt"), "{\"v\": 1}\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(
        work.path(),
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
    );
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);

    let mut agent = agent(&project, &pool, &cache.join("one"), "one", "plain");
    let output = citrus(
        &project,
        &pool,
        &cache,
        &["run", "--remote", "generate", "--json"],
    )
    .output()
    .unwrap();
    let run = json(&output);
    let id = run["run"]["id"].as_str().unwrap().to_owned();
    let output = citrus(&project, &pool, &cache, &["wait", &id, "--json"])
        .output()
        .unwrap();
    let run = json(&output);
    assert_eq!(result(&run, "generate")["result"], "passed", "{run}");
    assert_eq!(
        fs::read_to_string(project.join("gen/meta.json")).unwrap_or_default(),
        "{\"v\": 1}\n",
        "{run}"
    );
    assert!(agent.wait().unwrap().success());
}

/// A project of one commit with `config`, pushed to its own origin, and a
/// change on top: what the pool tests run.
fn project_with(work: &Path, config: &str) -> std::path::PathBuf {
    let project = work.join("project");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("citrus.ci"), config).unwrap();
    fs::write(project.join("src/a.txt"), "one\n").unwrap();
    git(&project, &["init", "-q", "-b", "main"]);
    git(&project, &["add", "-A"]);
    git(
        &project,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ],
    );
    git(work, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    let origin = work.join("origin.git");
    git(
        &project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&project, &["push", "-q", "-u", "origin", "main"]);
    fs::write(project.join("src/a.txt"), "two\n").unwrap();
    project
}

#[test]
fn aged_pool_work_takes_the_build_lock_for_one_batch() {
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let path = work.path().join("build.lock");
    let project = project_with(
        work.path(),
        &format!(
            r#"#![citrus(2)]
#![lane("mac-xcode", capacity = 1, legacy_lock = "{}")]
#[paths("src/**")]
check first {{ run!("sleep 3")?; }}
#[paths("src/**")]
check second {{ run!("sleep 3")?; }}
"#,
            path.display()
        ),
    );
    let build = fs::File::create(&path).unwrap();
    let try_build_lock = || {
        // SAFETY: the test owns this descriptor until the end of the test.
        unsafe { libc::flock(build.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }
    };
    assert_eq!(try_build_lock(), 0);
    let cache = work.path().join("cache");
    let mut agent = citrus(
        &project,
        &pool,
        &cache,
        &[
            "agent",
            "--name",
            "lock-handoff",
            "--fixed",
            "--slots",
            "1",
            "--pause-while-locked",
            path.to_str().unwrap(),
            "--lock-wait-seconds",
            "60",
        ],
    )
    .env("CITRUS_LANES_DIR", work.path().join("lanes"))
    // This fixture exercises the unclassified lock handoff used on hosted runners.
    .env("GITHUB_ACTIONS", "true")
    .env("RUNNER_ENVIRONMENT", "github-hosted")
    .spawn()
    .unwrap();
    let outcome = std::panic::catch_unwind(|| {
        wait_for_agent(&pool, "lock-handoff");
        let pool_status = || {
            json(
                &citrus(&project, &pool, &cache, &["pool", "--json"])
                    .output()
                    .unwrap(),
            )
        };
        let wait_until = |predicate: &dyn Fn() -> bool| {
            let start = Instant::now();
            while !predicate() {
                assert!(
                    start.elapsed() < Duration::from_secs(30),
                    "timed out: {}",
                    pool_status()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let agent_status = || {
            pool_status()["pool"]["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["name"] == "lock-handoff")
                .unwrap()["lock_status"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        wait_until(&|| agent_status().contains("paused while"));
        let lane_work = tempfile::tempdir().unwrap();
        let lane_project = project_with(
            lane_work.path(),
            &format!(
                r#"#![citrus(2)]
#![lane("handoff-test", capacity = 1, legacy_lock = "{}")]
#[paths("src/**")]
check needs_build_lock {{ run!("true")?; }}
"#,
                path.display()
            ),
        );
        let lane_status = citrus(
            &lane_project,
            &pool,
            &cache,
            &[
                "run",
                "--remote",
                "--detach",
                "--priority",
                "owner-build",
                "--json",
            ],
        )
        .env("CITRUS_LANES_DIR", lane_work.path().join("lanes"))
        .output()
        .unwrap();
        let lane_run = json(&lane_status);
        assert!(lane_status.status.success(), "{lane_run}");
        let lane_id = lane_run["run"]["id"].as_str().unwrap();
        wait_until(&|| pool_status()["pool"]["queued"].as_i64().unwrap() >= 1);
        let waiter_log = work.path().join("waiter.log");
        let mut waiter = citrus(&project, &pool, &cache, &["run", "--remote", "--json"])
            .stderr(fs::File::create(&waiter_log).unwrap())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        wait_until(&|| pool_status()["pool"]["queued"].as_i64().unwrap() >= 3);
        assert!(
            agent_status().contains("paused while"),
            "fresh checks must wait their configured threshold"
        );
        let logs = fs::read_to_string(&waiter_log).unwrap();
        let run_id = logs
            .split_whitespace()
            .find(|word| word.starts_with("r-"))
            .unwrap();
        let mut client = postgres::Client::connect(&pool, postgres::NoTls).unwrap();
        assert_eq!(client.execute(
            "update citrus.runs set created = now() - interval '61 seconds' where id in ($1, $2)",
            &[&run_id, &lane_id],
        ).unwrap(), 2);
        wait_until(&|| agent_status().contains("queued for flock"));
        let status = json(
            &citrus(&project, &pool, &cache, &["status", "--json"])
                .output()
                .unwrap(),
        );
        assert!(
            status["pool_locks"]
                .to_string()
                .contains("queued for flock")
        );
        let process = Command::new("ps")
            .args(["-o", "args=", "-p", &waiter.id().to_string()])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&process.stdout).contains("await-state run"));
        // SAFETY: the test owns this descriptor until the end of the test.
        assert_eq!(unsafe { libc::flock(build.as_raw_fd(), libc::LOCK_UN) }, 0);
        wait_until(&|| agent_status().starts_with("holding "));
        assert!(
            !agent_status().contains(lane_id),
            "the higher priority run needs the same build lock"
        );
        assert_eq!(
            try_build_lock(),
            -1,
            "the agent must hold the actual build lock"
        );
        wait_until(&|| try_build_lock() == 0);
        assert!(
            waiter.try_wait().unwrap().is_none(),
            "the build got a turn before the second check"
        );
        assert!(pool_status()["pool"]["queued"].as_i64().unwrap() >= 1);
        // The second build is holding the lock, so the remaining aged check can queue again.
        wait_until(&|| agent_status().contains("queued for flock"));
        // SAFETY: as above. Let the remaining check finish.
        assert_eq!(unsafe { libc::flock(build.as_raw_fd(), libc::LOCK_UN) }, 0);
        wait_until(&|| {
            let overview = pool_status();
            overview["pool"]["queued"] == 0
                && overview["pool"]["running"].as_array().unwrap().is_empty()
        });
        let output = waiter.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            fs::read_to_string(waiter_log).unwrap()
        );
        let run = json(&output);
        assert_eq!(result(&run, "first")["result"], "passed");
        assert_eq!(result(&run, "second")["result"], "passed");
    });
    let _ = agent.kill();
    let _ = agent.wait();
    if let Err(panic) = outcome {
        std::panic::resume_unwind(panic);
    }
}

/// One pool run of `project` with an agent of its own (`env` its environment),
/// to the end: its result and its log.
fn pool_run(
    project: &Path,
    pool: &str,
    cache: &Path,
    env: &[(&str, &str)],
) -> (Option<i32>, Value, String) {
    let mut agent = agent_with(project, pool, &cache.join("one"), "one", "plain", env);
    let output = citrus(
        project,
        pool,
        cache,
        &["run", "--remote", "--force", "--json"],
    )
    .output()
    .unwrap();
    let run = json(&output);
    let id = run["run"]["id"].as_str().unwrap().to_owned();
    let output = citrus(project, pool, cache, &["wait", &id, "--json"])
        .output()
        .unwrap();
    let run = json(&output);
    let log = citrus(project, pool, cache, &["log", &id, "--full", "--text"])
        .output()
        .unwrap();
    let _ = agent.wait();
    (
        output.status.code(),
        run,
        String::from_utf8_lossy(&log.stdout).into_owned(),
    )
}

/// Time a check waits for a lane is not running time: a check whose passes
/// take 2 s waits 12 s for a lane another command holds (a cold build ahead of
/// it), far past its hung limit (8 s at this scale, as 30 min is in earnest),
/// and passes. 01.12: four runs were stopped as hung while they waited.
#[test]
fn a_check_waiting_for_a_lane_is_not_hung() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let lanes = work.path().join("lanes");
    let project = project_with(
        work.path(),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck waits {\n    run!(\"citrus lane run tl --label waits -- sleep 2\")?;\n}\n",
    );
    let cache = work.path().join("agents");
    let env = [
        ("CITRUS_LANES_DIR", lanes.to_str().unwrap()),
        ("CITRUS_HUNG_SCALE", "0.002"),
    ];
    // Its usual time first: 2 s.
    let (code, run, log) = pool_run(&project, &pool, &cache, &env);
    assert_eq!(code, Some(0), "{run}\n{log}");
    // Another command holds the lane for 12 s.
    let mut holder = citrus_command()
        .args([
            "lane",
            "run",
            "tl",
            "--label",
            "cold-build",
            "--",
            "sleep",
            "12",
        ])
        .env("CITRUS_LANES_DIR", &lanes)
        .current_dir(work.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let started = std::time::Instant::now();
    let (code, run, log) = pool_run(&project, &pool, &cache, &env);
    let _ = holder.wait();
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(10),
        "the check did not wait for the lane: {log}"
    );
    assert_eq!(code, Some(0), "{run}\n{log}");
    assert_eq!(result(&run, "waits")["result"], "passed", "{run}\n{log}");
    assert!(!log.contains("hung"), "{log}");
}

/// A hung check is stopped (its commands too, in the lane they hold), its
/// batch tries once more, and the second hung fails it.
#[test]
fn a_hung_check_tries_once_more_then_fails() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let lanes = work.path().join("lanes");
    let tries = work.path().join("tries");
    let stuck = work.path().join("stuck");
    let project = project_with(
        work.path(),
        &format!(
            "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck stuck {{\n    run!(\"{citrus} lane run tl --label stuck -- sh -c 'echo $$ >> {tries}; if test -f {stuck}; then exec sleep 120; fi; sleep 2'\")?;\n}}\n",
            citrus = env!("CARGO_BIN_EXE_citrus"),
            tries = tries.display(),
            stuck = stuck.display()
        ),
    );
    let cache = work.path().join("agents");
    let env = [
        ("CITRUS_LANES_DIR", lanes.to_str().unwrap()),
        ("CITRUS_HUNG_SCALE", "0.002"),
    ];
    let (code, run, log) = pool_run(&project, &pool, &cache, &env);
    assert_eq!(code, Some(0), "{run}\n{log}");
    fs::write(&stuck, "").unwrap();
    let (code, run, log) = pool_run(&project, &pool, &cache, &env);
    assert_eq!(code, Some(1), "{run}\n{log}");
    assert_eq!(result(&run, "stuck")["result"], "failed", "{run}\n{log}");
    assert!(log.contains("back in the queue, once"), "{log}");
    assert!(log.contains("second try"), "{log}");
    let pids: Vec<i32> = fs::read_to_string(&tries)
        .unwrap()
        .lines()
        .map(|line| line.trim().parse().unwrap())
        .collect();
    // One pass, then exactly two tries.
    assert_eq!(pids.len(), 3, "{pids:?}\n{log}");
    // The stopped tries ended: the lane is not held by them.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    for pid in &pids[1..] {
        // SAFETY: signal 0 only asks whether the process exists.
        while unsafe { libc::kill(*pid, 0) } == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "try {pid} still runs after its batch was stopped"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
    }
}

/// The tree of slot `index` an agent with cache `cache` checks `project`'s runs in.
fn slot_dir(cache: &Path, index: usize) -> Option<std::path::PathBuf> {
    let repos = fs::read_dir(cache.join("slots")).ok()?;
    repos
        .flatten()
        .map(|repo| repo.path().join(index.to_string()))
        .find(|slot| slot.join("tree/.git").exists())
}

/// Waits until `lanes` shows a command labelled `label` waiting.
fn wait_in_lane(lanes: &Path, label: &str) -> Result<(), String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        let queue = fs::read_to_string(lanes.join("tl.json")).unwrap_or_default();
        let queued = serde_json::from_str::<Value>(&queue)
            .ok()
            .and_then(|entries| entries.as_array().cloned())
            .unwrap_or_default()
            .iter()
            .any(|entry| entry["label"] == label);
        if queued {
            return Ok(());
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("{label} never queued for the lane: {queue}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// A command holding the test lane `tl` for `seconds`.
fn lane_holder(lanes: &Path, dir: &Path, seconds: u32) -> Child {
    let child = citrus_command()
        .args(["lane", "run", "tl", "--label", "cold-build", "--"])
        .args(["sleep", &seconds.to_string()])
        .env("CITRUS_LANES_DIR", lanes)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(1));
    child
}

/// Someone checks out another commit in the slot's tree while the batch waits
/// for a lane (by hand, without the slot's lock): the check fails and says
/// so, it does not pass on someone else's sources (2026-12-01).
#[test]
fn a_tree_swapped_while_its_check_waits_for_a_lane_fails_the_check() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let lanes = work.path().join("lanes");
    let project = project_with(
        work.path(),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck waits {\n    run!(\"citrus lane run tl --label waits -- grep -q two src/a.txt\")?;\n}\n",
    );
    let cache = work.path().join("agents");
    let env = [("CITRUS_LANES_DIR", lanes.to_str().unwrap())];
    let mut holder = lane_holder(&lanes, work.path(), 10);
    let agent_cache = cache.join("one");
    let intruder = {
        let lanes = lanes.clone();
        let agent_cache = agent_cache.clone();
        std::thread::spawn(move || {
            wait_in_lane(&lanes, "waits").unwrap();
            let tree = slot_dir(&agent_cache, 0).expect("slot 0").join("tree");
            // The run's commit is the requester's change on top of main: back to main.
            git(&tree, &["checkout", "-q", "--force", "--detach", "HEAD~1"]);
        })
    };
    let (code, run, log) = pool_run(&project, &pool, &cache, &env);
    intruder.join().unwrap();
    let _ = holder.wait();
    assert_eq!(code, Some(1), "{run}\n{log}");
    assert_eq!(result(&run, "waits")["result"], "failed", "{run}\n{log}");
    assert!(log.contains("the slot's tree was swapped"), "{log}");
}

/// A batch waiting for a lane keeps its slot: the next run's batch takes the
/// other slot, and the first still checks its own sources.
#[test]
fn a_batch_waiting_for_a_lane_keeps_its_slot() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let lanes = work.path().join("lanes");
    let project = project_with(
        work.path(),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck waits {\n    run!(\"sh -c 'echo start >> ../events'\")?;\n    run!(\"citrus lane run tl --label waits -- sh -c 'echo end >> ../events'\")?;\n}\n",
    );
    let cache = work.path().join("agents");
    let agent_cache = cache.join("one");
    // The lane is taken first: an idle agent leaves after 4 s.
    let mut holder = lane_holder(&lanes, work.path(), 8);
    let mut agent = agent_with(
        &project,
        &pool,
        &agent_cache,
        "one",
        "plain",
        &[("CITRUS_LANES_DIR", lanes.to_str().unwrap())],
    );
    // The first run (src/a.txt "two") waits for the lane in its slot.
    let first = json(
        &citrus(
            &project,
            &pool,
            &cache,
            &["run", "--remote", "--force", "--detach", "--json"],
        )
        .output()
        .unwrap(),
    );
    let first = first["run"]["id"].as_str().unwrap().to_owned();
    if let Err(why) = wait_in_lane(&lanes, "waits") {
        let log = citrus(
            &project,
            &pool,
            &cache,
            &["log", &first, "--full", "--text"],
        )
        .output()
        .unwrap();
        panic!("{why}\n{}", String::from_utf8_lossy(&log.stdout));
    }
    // The next run, other sources, while the first still waits.
    fs::write(project.join("src/a.txt"), "three\n").unwrap();
    let second = json(
        &citrus(
            &project,
            &pool,
            &cache,
            &["run", "--remote", "--force", "--detach", "--json"],
        )
        .output()
        .unwrap(),
    );
    let second = second["run"]["id"].as_str().unwrap().to_owned();
    let mut runs = Vec::new();
    for id in [&first, &second] {
        let output = citrus(&project, &pool, &cache, &["wait", id, "--json"])
            .output()
            .unwrap();
        let log = citrus(&project, &pool, &cache, &["log", id, "--full", "--text"])
            .output()
            .unwrap();
        runs.push((
            output.status.code(),
            json(&output),
            String::from_utf8_lossy(&log.stdout).into_owned(),
        ));
    }
    let _ = holder.wait();
    let _ = agent.wait();
    for (code, run, log) in &runs {
        assert_eq!(*code, Some(0), "{run}\n{log}");
        assert!(!log.contains("swapped"), "{log}");
    }
    // In whichever slot a batch ran, no other batch started there before
    // it ended: its slot's events alternate, start then end.
    let mut batches = 0;
    for index in [0, 1] {
        let Some(slot) = slot_dir(&agent_cache, index) else {
            continue;
        };
        let events = fs::read_to_string(slot.join("events")).unwrap_or_default();
        let events: Vec<&str> = events.lines().collect();
        for pair in events.chunks(2) {
            assert_eq!(pair, ["start", "end"], "slot {index}: {events:?}");
        }
        batches += events.len() / 2;
    }
    assert_eq!(batches, 2);
}

/// A cancelled run's batch, waiting for a lane, gives its slot back.
#[test]
fn a_cancelled_run_gives_its_slot_back() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let lanes = work.path().join("lanes");
    let project = project_with(
        work.path(),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck waits {\n    run!(\"citrus lane run tl --label waits -- true\")?;\n}\n",
    );
    let cache = work.path().join("agents");
    let agent_cache = cache.join("one");
    // The lane is taken first: an idle agent leaves after 4 s.
    let mut holder = lane_holder(&lanes, work.path(), 30);
    let mut agent = agent_with(
        &project,
        &pool,
        &agent_cache,
        "one",
        "plain",
        &[("CITRUS_LANES_DIR", lanes.to_str().unwrap())],
    );
    let run = json(
        &citrus(
            &project,
            &pool,
            &cache,
            &["run", "--remote", "--force", "--detach", "--json"],
        )
        .output()
        .unwrap(),
    );
    let id = run["run"]["id"].as_str().unwrap().to_owned();
    if let Err(why) = wait_in_lane(&lanes, "waits") {
        let log = citrus(&project, &pool, &cache, &["log", &id, "--full", "--text"])
            .output()
            .unwrap();
        panic!("{why}\n{}", String::from_utf8_lossy(&log.stdout));
    }
    let slot = slot_dir(&agent_cache, 0).expect("slot 0");
    let lock = slot.with_extension("lock");
    let try_hold = || {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock)
            .unwrap();
        // SAFETY: flock on a descriptor this test owns.
        let status = unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&file),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        };
        status == 0
    };
    assert!(!try_hold(), "the waiting batch holds its slot");
    assert!(slot.join("holder").exists(), "and names itself");
    let output = citrus(&project, &pool, &cache, &["cancel", &id])
        .output()
        .unwrap();
    assert!(
        matches!(output.status.code(), Some(0 | 3)),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !try_hold() {
        assert!(
            std::time::Instant::now() < deadline,
            "the cancelled batch kept its slot"
        );
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert!(!slot.join("holder").exists());
    let _ = holder.kill();
    let _ = holder.wait();
    let _ = agent.wait();
}

/// 28.12: a cancel recorded here but not in the pool left the run open there, an agent built it,
/// and a second cancel did nothing.
#[test]
fn a_second_cancel_closes_a_run_left_open_in_the_pool() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = project_with(
        work.path(),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck waits {\n    run!(\"sleep 20\")?;\n}\n",
    );
    let cache = work.path().join("agents");
    // A run stays here when no live agent fits it.
    let taker = agent(&project, &pool, &cache.join("one"), "one", "plain");
    let run = json(
        &citrus(
            &project,
            &pool,
            &cache,
            &["run", "--remote", "--force", "--detach", "--json"],
        )
        .output()
        .unwrap(),
    );
    let id = run["run"]["id"].as_str().unwrap().to_owned();
    let mut client = postgres::Client::connect(&pool, postgres::NoTls).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while client
        .query_opt("select 1 from citrus.jobs where run = $1", &[&id])
        .unwrap()
        .is_none()
    {
        assert!(
            std::time::Instant::now() < deadline,
            "the run never reached the pool"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // Gone before the row is reopened: it must not take the check.
    drop(taker);
    let mut cancel = || {
        let shown = json(
            &citrus(&project, &pool, &cache, &["cancel", &id, "--json"])
                .output()
                .unwrap(),
        );
        assert_eq!(shown["run"]["state"], "cancelled", "{shown}");
        let row = client
            .query_one(
                "select r.state, j.state, j.result from citrus.runs r
                 join citrus.jobs j on j.run = r.id where r.id = $1",
                &[&id],
            )
            .unwrap();
        // What an interrupted cancel leaves behind.
        client
            .execute(
                "update citrus.runs set state = 'open', closed = null where id = $1",
                &[&id],
            )
            .unwrap();
        client
            .execute(
                "update citrus.jobs set state = 'queued', result = null, finished = null
                 where run = $1",
                &[&id],
            )
            .unwrap();
        let state: (String, String, Option<String>) = (row.get(0), row.get(1), row.get(2));
        state
    };
    // The check the agent had already taken keeps its own state.
    assert_eq!(cancel().0, "cancelled");
    assert_eq!(
        cancel(),
        ("cancelled".into(), "done".into(), Some("cancelled".into()))
    );
    client
        .execute("delete from citrus.runs where id = $1", &[&id])
        .unwrap();
}

/// 29.12: a release run was cancelled to drop its last queued check, and the checks that had
/// passed in it (37 minutes) were not proven: they ran again.
#[test]
fn a_cancel_keeps_the_proof_of_the_checks_that_passed() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = project_with(
        work.path(),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck quick {\n    run!(\"sleep 3\")?;\n}\n\n#[paths(\"src/**\")]\ncheck slow {\n    run!(\"sleep 60\")?;\n}\n",
    );
    let cache = work.path().join("agents");
    let start = |args: &[&str]| {
        let mut all = vec!["run", "--remote", "--detach", "--json"];
        all.extend(args);
        json(&citrus(&project, &pool, &cache, &all).output().unwrap())
    };
    let stop = |id: &str| {
        let shown = json(
            &citrus(&project, &pool, &cache, &["cancel", id, "--json"])
                .output()
                .unwrap(),
        );
        assert_eq!(shown["run"]["state"], "cancelled", "{shown}");
        shown
    };
    // `edit`: the sources change while the checks run.
    let round = |name: &str, edit: Option<&str>| {
        let agent = agent(&project, &pool, &cache.join(name), name, "plain");
        let run = start(&["--force"]);
        let id = run["run"]["id"].as_str().unwrap().to_owned();
        if let Some(text) = edit {
            fs::write(project.join("src/a.txt"), text).unwrap();
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
        loop {
            let shown = json(
                &citrus(&project, &pool, &cache, &["show", &id, "--json"])
                    .output()
                    .unwrap(),
            );
            if result(&shown, "quick")["result"] == "passed" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "quick never passed: {shown}"
            );
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        let shown = stop(&id);
        assert_eq!(result(&shown, "slow")["result"], "cancelled", "{shown}");
        drop(agent);
        id
    };
    let decision = |target: &str| {
        // An agent that fits, or the run falls back to this machine.
        let keeper = agent(&project, &pool, &cache.join("keeper"), "keeper", "plain");
        let run = start(&[target]);
        let row = result(&run, target).clone();
        if run["run"]["state"] != "passed" {
            stop(run["run"]["id"].as_str().unwrap());
        }
        drop(keeper);
        row
    };
    let id = round("one", None);
    let row = decision("quick");
    assert_eq!(row["result"], "reused", "{row}");
    assert_eq!(row["evidence_run"], id.as_str(), "{row}");
    assert_ne!(decision("slow")["result"], "reused", "it never finished");
    // What passed was the tree before the edit: the edited one is not proven,
    // and the old one still is.
    let before = fs::read_to_string(project.join("src/a.txt")).unwrap();
    round("two", Some("three\n"));
    assert_ne!(decision("quick")["result"], "reused");
    fs::write(project.join("src/a.txt"), before).unwrap();
    assert_eq!(decision("quick")["result"], "reused");
}

/// 29.12: three release checks passed in the pool on the whole commit, but were queued from a
/// sparse worktree: a full worktree of the same tree did not count them, and they ran again.
/// A pass inside the sparse worktree still proves nothing about the whole tree.
#[test]
fn a_pool_pass_from_a_sparse_worktree_proves_the_whole_tree() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = project_with(
        work.path(),
        "#![citrus(2)]\n\n#[paths(\"src/**\", \"deep/**\")]\ncheck both {\n    run!(\"sh -c 'test -f src/a.txt'\")?;\n}\n",
    );
    let cache = work.path().join("agents");
    fs::create_dir_all(project.join("deep/er")).unwrap();
    fs::write(project.join("deep/b.txt"), "b\n").unwrap();
    fs::write(project.join("deep/er/empty"), "").unwrap();
    fs::write(project.join("deep/tool.sh"), "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(
        project.join("deep/tool.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    git(&project, &["add", "-A"]);
    let who = ["-c", "user.name=t", "-c", "user.email=t@t"];
    git(
        &project,
        &[&who[..], &["commit", "-qm", "deep files"]].concat(),
    );
    git(&project, &["push", "-q", "origin", "main"]);
    let thin = work.path().join("thin");
    let thin_path = thin.to_str().unwrap();
    git(
        &project,
        &["worktree", "add", "-q", "-b", "thin", thin_path],
    );
    git(
        &thin,
        &["sparse-checkout", "set", "--no-cone", "/*", "!/deep/"],
    );
    assert!(!thin.join("deep").exists() && thin.join("src/a.txt").exists());

    let run = |dir: &Path, args: &[&str]| {
        let agent = agent(&project, &pool, &cache.join("one"), "one", "plain");
        let started = json(
            &citrus(
                dir,
                &pool,
                &cache,
                &[&["run", "both", "--json"][..], args].concat(),
            )
            .output()
            .unwrap(),
        );
        let id = started["run"]["id"].as_str().unwrap().to_owned();
        let output = citrus(dir, &pool, &cache, &["wait", &id, "--json"])
            .output()
            .unwrap();
        drop(agent);
        let shown = json(&output);
        let row = result(&shown, "both").clone();
        (row, shown)
    };
    // Checked by the pool from the sparse worktree: proven in the full one too.
    let (row, shown) = run(&thin, &["--remote"]);
    assert_eq!(row["result"], "passed", "{shown}");
    assert_eq!(shown["run"]["mode"], "remote", "{shown}");
    let (row, shown) = run(&project, &["--remote"]);
    assert_eq!(row["result"], "reused", "{shown}");

    // The same edit in both. Checked inside the sparse worktree, which has no deep/: proven
    // there, not in the full one.
    for dir in [&project, &thin] {
        fs::write(dir.join("src/a.txt"), "three\n").unwrap();
    }
    let (row, shown) = run(&thin, &["--local"]);
    assert_eq!(row["result"], "passed", "{shown}");
    let (row, shown) = run(&thin, &["--local"]);
    assert_eq!(row["result"], "reused", "{shown}");
    let (row, shown) = run(&project, &["--local"]);
    assert_eq!(row["result"], "passed", "{shown}");
}

/// 21.12: a run red by `rust.fmt` held two of Home's four places for two hours
/// with tests its own fix would start again. A heavy check stops once a cheap
/// one of its run failed over a file both read; one whose pass survives the fix
/// runs on, and the place is free for it.
#[test]
fn a_cheap_failure_stops_the_heavy_checks_its_fix_would_repeat() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let project = project_with(
        work.path(),
        r#"#![citrus(2)]
#![cache(true)]

#[paths("src/**")]
check format {
    run!("sh -c 'sleep 8; echo Diff in src/a.txt:1; exit 1'")?;
}

#[paths("src/**")]
check lost {
    run!("sleep 120")?;
}

#[paths("docs/**")]
check kept {
    run!("sleep 12")?;
}
"#,
    );
    fs::create_dir_all(project.join("docs")).unwrap();
    fs::write(project.join("docs/a.md"), "text\n").unwrap();
    let cache = work.path().join("agents");
    let mut agent = agent_with(&project, &pool, &cache.join("one"), "one", "plain", &[]);
    let started = std::time::Instant::now();
    let run = json(
        &citrus(
            &project,
            &pool,
            &cache,
            &["run", "--remote", "--force", "--detach", "--json"],
        )
        .output()
        .unwrap(),
    );
    let id = run["run"]["id"].as_str().unwrap().to_owned();
    let mut client = postgres::Client::connect(&pool, postgres::NoTls).unwrap();
    // How long the checks usually take: one cheap, two heavy.
    while client
        .execute(
            "insert into citrus.durations (repo, check_name, seconds)
             select r.repo, c.name, c.seconds from citrus.runs r,
                 (values ('format', 5::real), ('lost', 900::real), ('kept', 900::real)) c(name, seconds)
             where r.id = $1 on conflict (repo, check_name) do update set seconds = excluded.seconds",
            &[&id],
        )
        .unwrap()
        == 0
    {
        assert!(started.elapsed().as_secs() < 30, "the run never reached the pool");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let done = json(
        &citrus(&project, &pool, &cache, &["wait", &id, "--json"])
            .output()
            .unwrap(),
    );
    assert!(
        started.elapsed().as_secs() < 90,
        "the run waited for a result nobody can use"
    );
    assert_eq!(result(&done, "format")["result"], "failed", "{done}");
    assert_eq!(result(&done, "lost")["result"], "not_run", "{done}");
    assert_eq!(result(&done, "kept")["result"], "passed", "{done}");
    let _ = agent.wait();
}

/// `citrus pool hold` keeps matching checks back and says so; the end of the
/// hold lets them go. A check whose label no machine has is named, not counted
/// as ordinary waiting.
#[test]
fn held_checks_wait_until_the_hold_ends() {
    let Ok(pool) = std::env::var("CITRUS_TEST_POOL") else {
        eprintln!("CITRUS_TEST_POOL is not set: pool tests skipped");
        return;
    };
    let _serial = POOL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let work = tempfile::tempdir().unwrap();
    let cache = work.path().join("agents");
    let project = project_with(
        work.path(),
        "#![citrus(2)]\n\n#[paths(\"src/**\")]\ncheck kepta {\n    run!(\"sleep 2\")?;\n}\n\n\
         #[paths(\"src/**\")]\ncheck keptb {\n    run!(\"sleep 2\")?;\n}\n\n\
         #[paths(\"src/**\")]\ncheck other {\n    run!(\"true\")?;\n}\n",
    );
    let mut agent = agent_idle(
        &project,
        &pool,
        &cache.join("one"),
        "one",
        "plain",
        &[],
        "20",
    );
    let pool_command = |args: &[&str]| {
        let output = citrus_command()
            .arg("pool")
            .args(args)
            .current_dir(&project)
            .env("CITRUS_POOL", &pool)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let overview = || -> Value {
        serde_json::from_str::<Value>(&pool_command(&["--json"])).unwrap()["pool"].clone()
    };
    let opened = pool_command(&["hold", "kept%", "--minutes", "5", "--reason", "calls"]);
    let id = opened
        .split_whitespace()
        .find(|word| word.starts_with("h-"))
        .unwrap()
        .trim_end_matches(':')
        .to_owned();
    let run = citrus(
        &project,
        &pool,
        &cache,
        &["run", "--remote", "--force", "--json"],
    )
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let mut client = postgres::Client::connect(&pool, postgres::NoTls).unwrap();
    let mut states = || -> Vec<(String, String)> {
        client
            .query(
                "select check_name, state from citrus.jobs
                 where check_name in ('kepta', 'keptb', 'other') order by 1",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect()
    };
    let started = std::time::Instant::now();
    while !states().contains(&("other".into(), "done".into())) {
        assert!(started.elapsed().as_secs() < 120, "`other` is not held");
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    // The free agent asks several times more and still gets nothing.
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert_eq!(
        states(),
        [("kepta", "queued"), ("keptb", "queued"), ("other", "done")]
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
    );
    let shown = overview();
    assert_eq!(shown["held"], 2, "{shown}");
    assert_eq!(shown["holds"][0]["reason"], "calls", "{shown}");
    assert_eq!(shown["no_agent"], serde_json::json!([]), "{shown}");
    // One at a time: the narrower hold opens before the closed one ends.
    pool_command(&[
        "hold",
        "kept%",
        "--minutes",
        "5",
        "--reason",
        "disk",
        "--jobs",
        "1",
    ]);
    pool_command(&["unhold", &id]);
    let mut most = 0;
    while states().iter().any(|(_, state)| state != "done") {
        assert!(started.elapsed().as_secs() < 180, "{:?}", states());
        most = most.max(states().iter().filter(|(_, s)| s == "claimed").count());
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert_eq!(most, 1, "the held checks ran one at a time");
    let output = run.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", json(&output));
    let mut client = postgres::Client::connect(&pool, postgres::NoTls).unwrap();
    client
        .batch_execute(
            "update citrus.holds set until = now();
             insert into citrus.runs (id, repo, commit_sha, ref_name, version)
                 values ('parked', 'parked', 'head', 'ref', 'version');
             insert into citrus.jobs (run, check_name, requires)
                 values ('parked', 'lost', array['nowhere']);",
        )
        .unwrap();
    let shown = overview();
    client
        .batch_execute("delete from citrus.runs where id = 'parked'")
        .unwrap();
    assert_eq!(shown["holds"], serde_json::json!([]), "{shown}");
    assert_eq!(shown["no_agent"][0]["check"], "lost", "{shown}");
    assert!(agent.wait().unwrap().success());
}
