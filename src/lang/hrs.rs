//! Check bodies in hrust: `std::hrust::run("checks/x.hrs", 10m)?` runs a
//! `.hrs` program (a Rust subset, <https://github.com/deknowny/hrust>) in
//! hrust's sandboxed VM, embedded here as a library. The program is the
//! check's logic; Citrus is its host and gives it, as the module `ci`:
//!
//! | function | what it does |
//! |---|---|
//! | `ci::run(argv: Vec<String>, timeout_s: i64) -> Result<String, String>` | run a program in the checkout with the check's env; `Ok(stdout)` on exit 0, else `Err` with the status and the output's tail |
//! | `ci::exec(argv: Vec<String>, timeout_s: i64) -> Result<Vec<String>, String>` | the same, never failing on the status: `[code, stdout, stderr]` |
//! | `ci::read(path: &str) -> Result<String, String>` | a file of the checkout (relative path; nothing outside it) |
//! | `ci::files(glob: &str) -> Result<Vec<String>, String>` | the checkout's files (tracked and untracked, not ignored) matching a glob |
//! | `ci::var(name: &str) -> Result<String, String>` | a variable of the check (its `env`, the profile's), not the machine's environment |
//! | `ci::status(level: &str, message: &str) -> Result<(), String>` | report: `ok`, `warn` or `fail`; any `fail` fails the check |
//!
//! Permissions: `std::fs` inside the checkout only (`--allow-fs=ROOT`);
//! no network, and no environment except `ci::var`. Native process use
//! requires a leading `// citrus-allow-run: program,other-program` declaration;
//! it gets the check's working directory and environment plus PATH. The
//! host functions `ci::run` and `ci::exec` are available independently. Budget: the wall time given to
//! `std::hrust::run` (fuel unlimited, 1 GiB of memory). The program's stdout
//! and stderr go to the check's log; it fails the check by a non-zero exit
//! (`panic!`, `process::exit`, `main` returning `Err`) or a `fail` status.

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hrust::engine::{Engine, HostType, HostValue};

/// A path inside `root` (relative, no way out through `..` or links).
pub(super) fn inside(root: &Path, path: &str) -> Result<PathBuf, String> {
    if Path::new(path).is_absolute() {
        return Err(format!(
            "{path}: an absolute path; give one relative to the checkout"
        ));
    }
    let base = root
        .canonicalize()
        .map_err(|error| format!("{}: {error}", root.display()))?;
    let full = base
        .join(path)
        .canonicalize()
        .map_err(|error| format!("{path}: {error}"))?;
    if !full.starts_with(&base) {
        return Err(format!("{path}: outside the checkout"));
    }
    Ok(full)
}

fn drain(
    mut from: impl Read + Send + 'static,
) -> std::sync::mpsc::Receiver<Result<String, String>> {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = (&mut from)
            .take((16 << 20) + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())
            .and_then(|_| {
                if bytes.len() > (16 << 20) {
                    let _ = std::io::copy(&mut from, &mut std::io::sink());
                    Err("command output exceeded 16 MiB per stream".to_owned())
                } else {
                    Ok(String::from_utf8_lossy(&bytes).into_owned())
                }
            });
        let _ = send.send(result);
    });
    receive
}

/// Run `argv` in `root` with `env`: (exit code, stdout, stderr), or why it
/// could not run or finish within `timeout`.
fn exec(
    root: &Path,
    env: &[(String, String)],
    argv: &[String],
    timeout: Duration,
) -> Result<(i32, String, String), String> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| "an empty command".to_owned())?;
    let label = argv.join(" ");
    eprintln!("── {label}");
    let mut child = Command::new(program)
        .args(args)
        .envs(env.iter().cloned())
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| format!("cannot run {program}: {error}"))?;
    let stdout = drain(child.stdout.take().expect("piped stdout"));
    let stderr = drain(child.stderr.take().expect("piped stderr"));
    let started = Instant::now();
    let timed_out = || format!("`{label}` did not finish in {}s", timeout.as_secs());
    let result = (|| {
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() >= timeout => return Err(timed_out()),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => return Err(format!("waiting for `{label}`: {error}")),
            }
        };
        let take = |output: std::sync::mpsc::Receiver<_>| {
            output
                .recv_timeout(timeout.saturating_sub(started.elapsed()))
                .map_err(|_| timed_out())?
        };
        Ok((status.code().unwrap_or(-1), take(stdout)?, take(stderr)?))
    })();
    if result.is_err() {
        // SAFETY: the command was started in its own process group.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
        let _ = child.wait();
    }
    result
}

/// Stream a long-running command into the check log, keeping its output out of the VM.
fn run_logged(
    root: &Path,
    env: &[(String, String)],
    argv: &[String],
    timeout: Duration,
    stdout_to_stderr: bool,
) -> Result<(), String> {
    let (program, args) = argv
        .split_first()
        .ok_or_else(|| "an empty command".to_owned())?;
    let label = argv.join(" ");
    eprintln!("── {label}");
    let mut command = Command::new(program);
    command
        .args(args)
        .envs(env.iter().cloned())
        .current_dir(root)
        .stdin(Stdio::null());
    if stdout_to_stderr {
        use std::os::fd::AsFd;
        command.stdout(Stdio::from(
            std::io::stderr()
                .as_fd()
                .try_clone_to_owned()
                .map_err(|error| error.to_string())?,
        ));
    }
    // Keep the command in the check's process group so cancellation reaches it.
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot run {program}: {error}"))?;
    let start = Instant::now();
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("`{label}` exited with {status}")),
            Ok(None) if start.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(None) => break format!("`{label}` did not finish in {}s", timeout.as_secs()),
            Err(error) => break format!("waiting for `{label}`: {error}"),
        }
    };
    // SAFETY: child is an owned process and has not been reaped. Give lane
    // launchers a chance to forward termination and release their lease.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let grace = Instant::now() + Duration::from_secs(2);
    while Instant::now() < grace {
        match child.try_wait() {
            Ok(Some(_)) => return Err(result),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(result)
}

/// The last `lines` lines of `text`.
fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

fn strings(value: &HostValue) -> Vec<String> {
    match value {
        HostValue::Strs(items) => items.clone(),
        _ => Vec::new(),
    }
}

fn text(value: &HostValue) -> String {
    match value {
        HostValue::Str(text) => text.clone(),
        _ => String::new(),
    }
}

fn seconds(value: &HostValue) -> Duration {
    match value {
        HostValue::Int(seconds) => Duration::from_secs((*seconds).max(1) as u64),
        _ => Duration::from_secs(1),
    }
}

/// The engine of one check: permissions, budget and the `ci` functions.
/// `failed` collects the messages of `ci::status("fail", ..)`.
pub fn engine(
    root: &Path,
    env: &[(String, String)],
    budget: Duration,
    failed: Arc<Mutex<Vec<String>>>,
    stdout_to_stderr: bool,
) -> Result<Engine, String> {
    let base = root
        .canonicalize()
        .map_err(|error| format!("{}: {error}", root.display()))?;
    let mut perms = hrust::perms::Permissions::default();
    perms.parse_flag(&format!("--allow-fs={}", base.display()))?;
    let mut engine = Engine::new();
    engine
        .permissions(perms)
        .fuel(u64::MAX)
        .memory(1 << 30)
        .timeout(budget);
    let started = Instant::now();
    let remaining =
        move |value: &HostValue| seconds(value).min(budget.saturating_sub(started.elapsed()));
    let env: Arc<Vec<(String, String)>> = Arc::new(env.to_vec());

    let (r, e) = (base.clone(), env.clone());
    engine.register_fn(
        "ci::run_logged",
        &[HostType::Strs, HostType::Int],
        HostType::Unit,
        move |args| {
            run_logged(
                &r,
                &e,
                &strings(&args[0]),
                remaining(&args[1]),
                stdout_to_stderr,
            )?;
            Ok(HostValue::Unit)
        },
    );
    engine.register_fn("ci::run_priority", &[], HostType::Str, move |_| {
        Ok(HostValue::Str(
            std::env::var("CITRUS_RUN_PRIORITY").unwrap_or_else(|_| "0".to_owned()),
        ))
    });

    let (r, e) = (base.clone(), env.clone());
    engine.register_fn(
        "ci::run",
        &[HostType::Strs, HostType::Int],
        HostType::Str,
        move |args| {
            let argv = strings(&args[0]);
            let (code, stdout, stderr) = exec(&r, &e, &argv, remaining(&args[1]))?;
            if code == 0 {
                Ok(HostValue::Str(stdout))
            } else {
                let output = tail(&format!("{stdout}{stderr}"), 20);
                Err(format!("`{}` exited with {code}\n{output}", argv.join(" ")))
            }
        },
    );
    let (r, e) = (base.clone(), env.clone());
    engine.register_fn(
        "ci::exec",
        &[HostType::Strs, HostType::Int],
        HostType::Strs,
        move |args| {
            let (code, stdout, stderr) = exec(&r, &e, &strings(&args[0]), remaining(&args[1]))?;
            Ok(HostValue::Strs(vec![code.to_string(), stdout, stderr]))
        },
    );
    let (r, e) = (base.clone(), env.clone());
    engine.register_fn(
        "ci::exec_env",
        &[HostType::Strs, HostType::Strs, HostType::Int],
        HostType::Strs,
        move |args| {
            let mut env = e.as_ref().clone();
            for entry in strings(&args[1]) {
                let (key, value) = entry.split_once('=').ok_or("expected KEY=value")?;
                if key.is_empty() || entry.contains('\0') {
                    return Err("invalid command environment entry".to_owned());
                }
                env.push((key.to_owned(), value.to_owned()));
            }
            let (code, stdout, stderr) = exec(&r, &env, &strings(&args[0]), remaining(&args[2]))?;
            Ok(HostValue::Strs(vec![code.to_string(), stdout, stderr]))
        },
    );
    let r = base.clone();
    engine.register_fn("ci::read", &[HostType::Str], HostType::Str, move |args| {
        let path = text(&args[0]);
        let full = inside(&r, &path)?;
        std::fs::read_to_string(&full)
            .map(HostValue::Str)
            .map_err(|error| format!("{path}: {error}"))
    });
    let r = base.clone();
    engine.register_fn("ci::files", &[HostType::Str], HostType::Strs, move |args| {
        let pattern = text(&args[0]);
        let globs = crate::manifest::GlobList::new(std::slice::from_ref(&pattern))
            .map_err(|error| format!("{pattern}: {error:#}"))?;
        let listed = crate::repo::git()
            .args(["ls-files", "-co", "--exclude-standard"])
            .current_dir(&r)
            .output()
            .map_err(|error| format!("git ls-files: {error}"))?;
        Ok(HostValue::Strs(
            String::from_utf8_lossy(&listed.stdout)
                .lines()
                .filter(|path| globs.matches(path))
                .map(str::to_owned)
                .collect(),
        ))
    });
    let e = env.clone();
    engine.register_fn("ci::var", &[HostType::Str], HostType::Str, move |args| {
        let name = text(&args[0]);
        e.iter()
            .rev()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| HostValue::Str(value.clone()))
            .ok_or_else(|| format!("the check has no variable {name}"))
    });
    engine.register_fn(
        "ci::status",
        &[HostType::Str, HostType::Str],
        HostType::Unit,
        move |args| {
            let (level, message) = (text(&args[0]), text(&args[1]));
            match level.as_str() {
                "ok" | "warn" => {}
                "fail" => failed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(message.clone()),
                other => return Err(format!("status level {other}: use ok, warn or fail")),
            }
            println!("{level}: {message}");
            Ok(HostValue::Unit)
        },
    );
    Ok(engine)
}

pub(super) fn register_runtime(engine: &mut Engine, base: &Path, budget: Duration) {
    let started = Instant::now();
    let remaining =
        move |arg: &HostValue| seconds(arg).min(budget.saturating_sub(started.elapsed()));
    for name in [
        "ci::wait_tcp",
        "ci::wait_http",
        "ci::wait_file",
        "ci::check_links",
    ] {
        let root = base.to_path_buf();
        let types: &[HostType] = if name == "ci::check_links" {
            &[HostType::Str]
        } else {
            &[HostType::Str, HostType::Int]
        };
        engine.register_fn(name, types, HostType::Unit, move |args| {
            use crate::model::{Step, Work};
            let target = text(&args[0]);
            let timeout = args
                .get(1)
                .map(|arg| remaining(arg).as_secs())
                .unwrap_or_default();
            let work = match name {
                "ci::wait_tcp" => Work::WaitTcp {
                    address: target,
                    timeout,
                },
                "ci::wait_http" => Work::WaitHttp {
                    url: target,
                    timeout,
                },
                "ci::wait_file" => Work::WaitFile {
                    path: target,
                    timeout,
                },
                _ => Work::LinksCheck { pattern: target },
            };
            let step = Step {
                label: work.label(),
                work,
                span: super::Span::default(),
            };
            match crate::model::execute(&step, &root, true) {
                Ok(0) => Ok(HostValue::Unit),
                Ok(code) => Err(format!("{} exited with {code}", step.label)),
                Err(error) => Err(error.to_string()),
            }
        });
    }
    engine.register_fn("ci::platform", &[], HostType::Str, |_| {
        Ok(HostValue::Str(format!(
            "{}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )))
    });
}

/// Run the check body `script` (relative to `root`) within `budget`: Ok, or
/// why the check fails. The program's output goes to this process's stdout
/// and stderr (the check's log).
pub fn run(
    root: &Path,
    env: &[(String, String)],
    script: &str,
    budget: Duration,
) -> Result<(), String> {
    run_program(root, env, script, budget, None, false)
}

pub fn run_body(
    root: &Path,
    env: &[(String, String)],
    script: &str,
    budget: Duration,
    args: &[(String, String)],
    stderr: bool,
) -> Result<(), String> {
    run_program(root, env, script, budget, Some(args), stderr)
}

fn native_run_grant(source: &str) -> Option<String> {
    let programs = source
        .lines()
        .map(str::trim)
        .take_while(|line| line.is_empty() || line.starts_with("//"))
        .filter_map(|line| line.strip_prefix("// citrus-allow-run:"))
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|program| !program.is_empty())
        .collect::<Vec<_>>();
    (!programs.is_empty()).then(|| format!("--allow-run={}", programs.join(",")))
}

fn run_program(
    root: &Path,
    env: &[(String, String)],
    script: &str,
    budget: Duration,
    args: Option<&[(String, String)]>,
    stderr: bool,
) -> Result<(), String> {
    let full = inside(root, script)?;
    let source = std::fs::read_to_string(&full).map_err(|error| format!("{script}: {error}"))?;
    let (root, env, script) = (root.to_path_buf(), env.to_vec(), script.to_owned());
    let args = args.map(<[_]>::to_vec);
    // The VM runs on a thread with a large stack, as the hrust CLI does.
    std::thread::Builder::new()
        .name("hrust".into())
        .stack_size(256 << 20)
        .spawn(move || {
            let failed = Arc::new(Mutex::new(Vec::new()));
            let mut engine = engine(&root, &env, budget, failed.clone(), stderr)?;
            if let Some(args) = args {
                register_args(&mut engine, args);
                register_runtime(&mut engine, &root, budget);
            }
            let base = root.canonicalize().map_err(|error| error.to_string())?;
            if let Some(grant) = native_run_grant(&source) {
                let mut perms = hrust::perms::Permissions::default();
                perms.parse_flag(&format!("--allow-fs={}", base.display()))?;
                perms.parse_flag(&grant)?;
                let mut child_env = env.clone();
                if let Some(path) = std::env::var("PATH")
                    .ok()
                    .filter(|_| !child_env.iter().any(|(name, _)| name == "PATH"))
                {
                    child_env.push(("PATH".to_string(), path));
                }
                engine
                    .permissions(perms)
                    .process_context(base.clone(), child_env);
            }
            // `mod name;` files come from the checkout only
            let read = |path: &Path| {
                inside(&base, &path.to_string_lossy())
                    .ok()
                    .and_then(|full| std::fs::read_to_string(full).ok())
            };
            let compiled = engine
                .compile_with(&source, &script, &read)
                .map_err(|diag| diag.render(&script))?;
            let outcome = engine.run(&compiled, &[]);
            let stdout = String::from_utf8_lossy(&outcome.stdout);
            if stderr {
                eprint!("{stdout}");
            } else {
                print!("{stdout}");
            }
            eprint!("{}", outcome.stderr);
            if outcome.code != 0 {
                let last = outcome
                    .stderr
                    .lines()
                    .rev()
                    .find(|line| !line.trim().is_empty() && !line.starts_with("note: "))
                    .unwrap_or("")
                    .to_owned();
                return Err(format!("{script} exited with {}: {last}", outcome.code));
            }
            let failed = failed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            if failed.is_empty() {
                Ok(())
            } else {
                Err(format!("{script}: {}", failed.join("; ")))
            }
        })
        .map_err(|error| format!("cannot start the hrust thread: {error}"))?
        .join()
        .unwrap_or_else(|_| Err("the hrust thread panicked".to_owned()))
}

pub(super) fn register_args(engine: &mut Engine, args: Vec<(String, String)>) {
    engine.register_fn("ci::arg", &[HostType::Str], HostType::Str, move |values| {
        let name = text(&values[0]);
        args.iter()
            .find(|(key, _)| key == &name)
            .map(|(_, value)| HostValue::Str(value.clone()))
            .ok_or_else(|| format!("no runtime argument {name}"))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checkout() -> crate::tempfile::TempDir {
        let dir = crate::tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("checks")).unwrap();
        std::fs::write(dir.path().join("README.md"), "# demo\n[a](docs/a.md)\n").unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/a.md"), "TODO: write\n").unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(init.success());
        dir
    }

    fn script(dir: &crate::tempfile::TempDir, text: &str) -> Result<(), String> {
        std::fs::write(dir.path().join("checks/x.hrs"), text).unwrap();
        run(
            dir.path(),
            &[("STAGE".to_owned(), "test".to_owned())],
            "checks/x.hrs",
            Duration::from_secs(30),
        )
    }

    #[test]
    fn a_body_passes_and_fails_by_its_exit() {
        let dir = checkout();
        assert_eq!(script(&dir, "fn main() { println!(\"fine\"); }"), Ok(()));
        let failed = script(&dir, "fn main() { panic!(\"broken thing\"); }").unwrap_err();
        assert!(failed.contains("exited with 101"), "{failed}");
        let failed = script(&dir, "fn main() { std::process::exit(3); }").unwrap_err();
        assert!(failed.contains("exited with 3"), "{failed}");
    }

    #[test]
    fn native_commands_require_a_body_grant_and_get_the_checkout_context() {
        let dir = checkout();
        let body = r#"
use std::process::{Command, Stdio};

fn main() -> Result<(), std::io::Error> {
    let mut command = Command::new("sh");
    command.args(["-c", "test -f README.md && printf '%s' \"$STAGE\""])
        .stdout(Stdio::piped());
    let mut child = command.spawn()?;
    let result = child.wait_with_output()?;
    child.close()?;
    assert!(result.status.success());
    assert_eq!(String::from_utf8_lossy(&result.stdout), "test");

    let mut denied = Command::new("git");
    assert!(denied.spawn().is_err());
    Ok(())
}
"#;
        let failure = script(&dir, body).unwrap_err();
        assert!(failure.contains("requires --allow-run"), "{failure}");
        assert_eq!(
            script(&dir, &format!("// citrus-allow-run: sh\n{body}")),
            Ok(())
        );
    }

    #[test]
    fn compile_errors_name_the_line() {
        let dir = checkout();
        let failed = script(&dir, "fn main() {\n    let x: i64 = \"no\";\n}").unwrap_err();
        assert!(failed.contains("checks/x.hrs:2"), "{failed}");
    }

    #[test]
    fn status_fail_fails_the_check() {
        let dir = checkout();
        let ok = "fn main() { ci::status(\"ok\", \"all good\").unwrap(); ci::status(\"warn\", \"hmm\").unwrap(); }";
        assert_eq!(script(&dir, ok), Ok(()));
        let failed = script(
            &dir,
            "fn main() { ci::status(\"fail\", \"one\").unwrap(); ci::status(\"fail\", \"two\").unwrap(); }",
        )
        .unwrap_err();
        assert!(failed.ends_with("one; two"), "{failed}");
        let bad = script(&dir, "fn main() { ci::status(\"maybe\", \"x\").unwrap(); }").unwrap_err();
        assert!(bad.contains("status level maybe"), "{bad}");
    }

    #[test]
    fn files_are_read_inside_the_checkout_only() {
        let dir = checkout();
        let body = r#"
fn main() {
    let text = ci::read("docs/a.md").unwrap();
    assert!(text.starts_with("TODO"));
    assert!(ci::read("../outside.txt").is_err());
    assert!(ci::read("/etc/hosts").is_err());
    assert!(ci::read("docs/missing.md").is_err());
    let md = ci::files("**/*.md").unwrap();
    assert_eq!(md.len(), 2);
    let direct = std::fs::read_to_string("/etc/hosts");
    assert!(direct.is_err());
}
"#;
        assert_eq!(script(&dir, body), Ok(()));
    }

    #[test]
    fn network_processes_and_environment_are_not_granted() {
        let dir = checkout();
        for (body, flag) in [
            (
                "use std::net::TcpStream;\nfn main() { let _ = TcpStream::connect(\"127.0.0.1:1\"); }",
                "--allow-net",
            ),
            (
                "use std::process::Command;\nfn main() { let _ = Command::new(\"true\").status(); }",
                "--allow-run",
            ),
            (
                "fn main() { let _ = std::env::var(\"HOME\"); }",
                "--allow-env",
            ),
        ] {
            let failed = script(&dir, body).unwrap_err();
            assert!(failed.contains("H013") && failed.contains(flag), "{failed}");
        }
    }

    #[test]
    fn logged_commands_keep_exit_and_environment_without_capturing_output() {
        let dir = checkout();
        let body = include_str!("../../tests/fixtures/hrust/logged-command.hrs");
        assert_eq!(script(&dir, body), Ok(()));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("stage")).unwrap(),
            "test"
        );
    }

    #[test]
    fn commands_run_with_a_timeout_and_captured_output() {
        let dir = checkout();
        let body = r#"
fn main() {
    let out = ci::run(vec![String::from("sh"), String::from("-c"), String::from("echo hi; echo $STAGE")], 10).unwrap();
    assert_eq!(out, "hi\ntest\n");
    let err = ci::run(vec![String::from("sh"), String::from("-c"), String::from("echo why >&2; exit 4")], 10).unwrap_err();
    assert!(err.contains("exited with 4"));
    assert!(err.contains("why"));
    let all = ci::exec(vec![String::from("sh"), String::from("-c"), String::from("echo o; echo e >&2; exit 2")], 10).unwrap();
    assert_eq!(all, vec![String::from("2"), String::from("o\n"), String::from("e\n")]);
    let slow = ci::run(vec![String::from("sleep"), String::from("5")], 1).unwrap_err();
    assert!(slow.contains("did not finish in 1s"));
    assert!(ci::run(vec![String::from("no-such-program-x")], 5).is_err());
    assert_eq!(ci::var("STAGE").unwrap(), "test");
    assert!(ci::var("HOME").is_err());
}
"#;
        assert_eq!(script(&dir, body), Ok(()));
    }

    #[test]
    fn the_budget_stops_a_body() {
        let dir = checkout();
        std::fs::write(
            dir.path().join("checks/x.hrs"),
            "fn main() { let mut i: u64 = 0; loop { i = i.wrapping_add(1); } }",
        )
        .unwrap();
        let started = Instant::now();
        let failed = run(dir.path(), &[], "checks/x.hrs", Duration::from_secs(1)).unwrap_err();
        assert!(failed.contains("exited with 105"), "{failed}");
        assert!(failed.contains("time limit exceeded"), "{failed}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn module_files_come_from_the_checkout() {
        let dir = checkout();
        std::fs::write(
            dir.path().join("checks/util.hrs"),
            "pub fn double(x: i64) -> i64 { x * 2 }\n",
        )
        .unwrap();
        assert_eq!(
            script(
                &dir,
                "mod util;\nfn main() { assert_eq!(util::double(21), 42); }"
            ),
            Ok(())
        );
    }
}
