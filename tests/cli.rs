//! Behaviour of the real binary on throwaway Git repositories.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::Value;

mod support;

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
    // Never this machine's pool (~/.config/citrus/pool).
    command.env("CITRUS_POOL", "");
    // Nor its budget (~/.config/citrus/budget.json): its `notify` would tell
    // the real lead about the tests' work.
    command.env("CITRUS_BUDGET", "/nonexistent/citrus-test-budget.json");
    // State in a test database: each temporary repository gets its own schema.
    command.env("CITRUS_STATE", test_state());
    command
}

/// CITRUS_TEST_STATE, else the local test Postgres (docker run -p 55432:5432 postgres).
fn test_state() -> String {
    std::env::var("CITRUS_TEST_STATE").unwrap_or_else(|_| {
        "postgres://postgres:t@localhost:55432/postgres?sslmode=disable".to_owned()
    })
}

struct Project {
    dir: tempfile::TempDir,
}

const MAKEFILE: &str = "ok:\n\t@echo fine\nplain:\n\t@echo plain\nfail:\n\t@echo building; echo 'AssertionError: broken thing'; exit 1\nslow:\n\t@sleep 30\n";
const BASE: &str = r#"#![citrus(2)]

#[paths("src/*.txt")]
check ok {
    run!("make ok")?;
}

#[paths("other/*")]
check fail {
    run!("make fail")?;
}

#[paths("Makefile")]
#[cache(false)]
check plain {
    run!("make plain")?;
}

#[paths("Makefile")]
#[cache(false)]
check slow {
    run!("make slow")?;
}
"#;

impl Project {
    /// `config`: more of citrus.ci after the base checks.
    fn new(config: &str) -> Project {
        let project = Project {
            dir: tempfile::tempdir().unwrap(),
        };
        project.write("Makefile", MAKEFILE);
        project.write("citrus.ci", &format!("{BASE}\n{config}"));
        project.write("src/a.txt", "one\n");
        project.write("other/x", "x\n");
        project.write(".gitignore", ".scratch/\n");
        project.git(&["init", "-q", "-b", "main"]);
        project.git(&["add", "-A"]);
        project.git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "init",
        ]);
        project
    }

    /// A project whose `citrus.ci` is exactly `config` (language v2).
    fn v2(config: &str) -> Project {
        let project = Project::new("");
        project.write("citrus.ci", config);
        project.git(&["add", "-A"]);
        project.git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "v2",
        ]);
        project
    }

    fn hrs(source: &str) -> Project {
        let project = Project::new("");
        fs::remove_file(project.root().join("citrus.ci")).unwrap();
        project.write("citrus.hrs", source);
        project.commit("Hrust configuration");
        project
    }

    fn extend_hrs(&self, declarations: &str) {
        let path = self.root().join("citrus.hrs");
        let text = fs::read_to_string(&path).unwrap();
        let end = text.rfind("    Ok(())").unwrap();
        fs::write(
            path,
            format!("{}{declarations}{}", &text[..end], &text[end..]),
        )
        .unwrap();
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, path: &str, content: &str) {
        let file = self.root().join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, content).unwrap();
    }

    fn git(&self, args: &[&str]) {
        if args.first() == Some(&"add") {
            support::prepare_config(self.root());
        }
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(self.root())
                .status()
                .unwrap()
                .success()
        );
    }

    fn citrus(&self, args: &[&str]) -> Output {
        if args.first() != Some(&"migrate") {
            support::prepare_config(self.root());
        }
        citrus_command()
            // The machine's pool (~/.config/citrus/pool) is not the tests'.
            .env("CITRUS_POOL", "")
            .args(args)
            .current_dir(self.root())
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CLAUDECODE")
            .env("CITRUS_AGENT", "test")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> (Value, i32) {
        let output = self.citrus(&[args, &["--json"]].concat());
        let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
            panic!(
                "not JSON: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (value, output.status.code().unwrap_or(-1))
    }

    /// Append to citrus.ci (not committed).
    fn declare(&self, text: &str) {
        let current = fs::read_to_string(self.root().join("citrus.ci")).unwrap();
        self.write("citrus.ci", &format!("{current}\n{text}"));
    }

    fn commit(&self, message: &str) {
        self.git(&["add", "-A"]);
        self.git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            message,
        ]);
    }

    fn receipts(&self) -> PathBuf {
        self.root().join(".git/citrus/receipts")
    }
}

fn target<'a>(run: &'a Value, name: &str) -> &'a Value {
    run["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["target"] == name)
        .unwrap_or_else(|| panic!("no {name} in {run}"))
}

#[test]
fn declared_target_is_reused_until_its_inputs_change() {
    let project = Project::new("");
    let (first, code) = project.json(&["run", "ok"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(target(&first, "ok")["result"], "passed");
    let (second, _) = project.json(&["run", "ok"]);
    assert_eq!(target(&second, "ok")["result"], "reused");
    assert_eq!(target(&second, "ok")["reason"], "inputs_unchanged");
    assert_eq!(target(&second, "ok")["evidence_run"], first["run"]["id"]);

    project.write("other/x", "unrelated\n");
    assert_eq!(
        target(&project.json(&["run", "ok"]).0, "ok")["result"],
        "reused"
    );

    project.write("src/a.txt", "two\n");
    let (why, _) = project.json(&["why", "ok"]);
    assert_eq!(why["decision"]["reason"], "input_changed");
    assert_eq!(
        why["changed_since_last_pass"],
        serde_json::json!(["src/a.txt"])
    );
    let (third, _) = project.json(&["run", "ok"]);
    assert_eq!(target(&third, "ok")["result"], "passed");
}

#[test]
fn failure_reports_the_first_error_not_the_whole_log() {
    let project = Project::new("");
    let (run, code) = project.json(&["run", "fail"]);
    assert_eq!(code, 1);
    assert_eq!(run["run"]["state"], "failed");
    let row = target(&run, "fail");
    assert_eq!(row["result"], "failed");
    assert!(
        row["first_error"]
            .as_str()
            .unwrap()
            .contains("AssertionError: broken thing")
    );
    assert!(
        run["next"]
            .as_array()
            .unwrap()
            .iter()
            .any(|step| step.as_str().unwrap().starts_with("citrus log"))
    );
    let log = project.citrus(&["log", "last"]);
    assert!(String::from_utf8_lossy(&log.stdout).contains("AssertionError: broken thing"));
    assert!(
        project
            .receipts()
            .read_dir()
            .map(|mut dir| dir.next().is_none())
            .unwrap_or(true)
    );
}

#[test]
fn the_same_key_returns_the_same_run() {
    let project = Project::new("");
    let first = project.json(&["run", "ok", "--key", "task-1"]).0;
    project.write("src/a.txt", "changed\n");
    let second = project.json(&["run", "ok", "--key", "task-1"]).0;
    assert_eq!(first["run"]["id"], second["run"]["id"]);
}

#[test]
fn detached_runs_can_be_followed_cancelled_and_detected_as_lost() {
    let project = Project::new("");
    let (started, _) = project.json(&["run", "slow", "--detach"]);
    let id = started["run"]["id"].as_str().unwrap().to_owned();
    assert!(matches!(
        started["run"]["state"].as_str().unwrap(),
        "queued" | "running"
    ));
    let (joined, _) = project.json(&["run", "slow", "--detach"]);
    assert_eq!(
        joined["run"]["id"], started["run"]["id"],
        "asking again joins the running run"
    );
    let (status, _) = project.json(&["status"]);
    assert_eq!(status["next"][0], format!("citrus wait {id}"));
    let (cancelled, code) = project.json(&["cancel", &id]);
    assert_eq!(cancelled["run"]["state"], "cancelled");
    assert_eq!(code, 3);

    let (lost, _) = project.json(&["run", "slow", "--detach"]);
    let id = lost["run"]["id"].as_str().unwrap().to_owned();
    let pid = wait_for_pid(&project, &id);
    // SAFETY: test-only signal to the worker's process group.
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let (shown, _) = project.json(&["show", &id]);
        if shown["run"]["state"] == "unknown" {
            assert_eq!(target(&shown, "slow")["reason"], "process_lost");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "run never became unknown: {shown}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn wait_for_pid(project: &Project, id: &str) -> i64 {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(pid) = project.json(&["show", id]).0["run"]["pid"].as_i64() {
            return pid;
        }
        assert!(Instant::now() < deadline, "no worker pid");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn builtin_plan_selects_targets_owning_changed_paths() {
    let project = Project::new("");
    let (plan, _) = project.json(&["plan"]);
    assert_eq!(plan["targets"].as_array().unwrap().len(), 0);
    project.write("src/b.txt", "new\n");
    project.write("loose.md", "x");
    let (plan, _) = project.json(&["plan"]);
    assert_eq!(plan["plan"]["targets"], serde_json::json!(["ok"]));
    assert_eq!(plan["plan"]["unmapped"], serde_json::json!(["loose.md"]));
    let (status, _) = project.json(&["status"]);
    assert_eq!(status["targets"][0]["result"], "pending");
    assert_eq!(status["next"][0], "citrus run");
}

/// Two checks the runner `remote.sh` runs, both selected by a change in lib/.
const ALPHA_BETA: &str = r#"#![runner(cmd!("sh remote.sh"))]

#[paths("lib/**")]
group lib {
    check alpha {
        run!("make ok")?;
    }

    check beta {
        run!("make ok")?;
    }
}

"#;

#[test]
fn remote_runner_progress_is_recorded_per_target() {
    let project = Project::new(ALPHA_BETA);
    project.write(
        "remote.sh",
        "echo 'CITRUS_WAIT builder'\necho 'CITRUS_TARGET target=lib.alpha status=START'\necho 'CITRUS_TARGET target=lib.alpha status=PASS exit=0 seconds=3'\n\
         echo 'CITRUS_TARGET target=lib.beta status=START'\necho 'error: beta exploded'\necho 'CITRUS_TARGET target=lib.beta status=FAIL exit=2 seconds=4'\nexit 2\n",
    );
    project.commit("runner");
    project.write("lib/x", "changed\n");
    let (run, code) = project.json(&["run"]);
    assert_eq!(code, 1, "{run}");
    assert_eq!(run["run"]["mode"], "remote");
    assert_eq!(target(&run, "lib.alpha")["result"], "passed");
    assert_eq!(target(&run, "lib.beta")["result"], "failed");
    assert!(
        target(&run, "lib.beta")["first_error"]
            .as_str()
            .unwrap()
            .contains("beta exploded")
    );
    assert_eq!(target(&run, "lib.beta")["seconds"], 4);
    assert!(
        project.json(&["run", "lib.alpha", "--remote"]).0["error"]
            .as_str()
            .unwrap()
            .contains("drop the target names")
    );
}

#[test]
fn remote_details_are_read_from_the_linked_log() {
    let project = Project::new(ALPHA_BETA);
    project.write(
        ".scratch/detail.log",
        "CITRUS_TARGET target=lib.alpha status=START\nCITRUS_TARGET target=lib.alpha status=PASS exit=0\nCITRUS_TARGET target=lib.beta status=START\nerror: beta is broken in detail\nCITRUS_TARGET target=lib.beta status=FAIL exit=1\n",
    );
    project.write(
        "remote.sh",
        "echo 'ERROR remote gate failed'\necho 'CITRUS_LOG .scratch/detail.log'\nexit 2\n",
    );
    project.commit("runner");
    project.write("lib/x", "changed\n");
    let (run, code) = project.json(&["run"]);
    assert_eq!(code, 1, "{run}");
    assert_eq!(target(&run, "lib.alpha")["result"], "passed");
    assert!(
        target(&run, "lib.beta")["first_error"]
            .as_str()
            .unwrap()
            .contains("beta is broken in detail")
    );
    assert!(
        run["run"]["linked_log"]
            .as_str()
            .unwrap()
            .ends_with(".scratch/detail.log")
    );

    project.write(
        "remote.sh",
        "echo 'FAIL transport: descriptor mismatch for x'\nexit 2\n",
    );
    project.write("lib/x", "changed so the plan runs again\n");
    let (run, _) = project.json(&["run"]);
    assert_eq!(target(&run, "suite")["reason"], "suite_error");
    assert!(
        target(&run, "suite")["first_error"]
            .as_str()
            .unwrap()
            .contains("descriptor mismatch")
    );
}

/// The receipt fingerprint is a stable, documented format (docs/manifest.md):
/// this value was computed by an independent implementation of that spec.
#[test]
fn fingerprint_matches_the_documented_format() {
    let config = r#"#![toolchain(["rust-toolchain.toml", ".tool-versions"])]

"#;
    let project = Project::new(config);
    project.write("rust-toolchain.toml", "[toolchain]\nchannel = \"1\"\n");
    project.write("src/\u{e9}.txt", "unicode path\n");
    project.write("src/run.txt", "#!/bin/sh\n");
    let mut perms = fs::metadata(project.root().join("src/run.txt"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(project.root().join("src/run.txt"), perms).unwrap();
    assert_eq!(project.json(&["run", "ok"]).1, 0);
    let receipt = project
        .receipts()
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name();
    assert_eq!(
        receipt.to_string_lossy(),
        "ok-400096b708f41a065d8a51d3a379731e4504ee69d50adf1d9c9f993518257018.pass"
    );
    let (targets, _) = project.json(&["targets", "--fingerprints"]);
    let ok = targets["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["target"] == "ok")
        .unwrap();
    assert_eq!(
        ok["fingerprint"],
        "400096b708f41a065d8a51d3a379731e4504ee69d50adf1d9c9f993518257018"
    );
}

#[test]
fn stats_count_reuse_and_saved_time() {
    let project = Project::new("");
    project.json(&["run", "ok"]);
    project.json(&["run", "ok"]);
    project.json(&["run", "fail"]);
    let (stats, _) = project.json(&["stats"]);
    let outcomes = stats["stats"]["outcomes"].as_array().unwrap();
    let count = |result: &str| {
        outcomes
            .iter()
            .find(|row| row[0] == result)
            .map_or(0, |row| row[1].as_i64().unwrap())
    };
    assert_eq!(
        (count("passed"), count("reused"), count("failed")),
        (1, 1, 1),
        "{stats}"
    );
    assert!(stats["stats"]["saved_seconds"].as_i64().unwrap() >= 0);
    assert_eq!(stats["stats"]["runs_by_agent"][0][0], "test");
    let losses = &stats["stats"]["losses"];
    assert_eq!(losses["repeated"], 0, "reuse is not a repeat: {stats}");
    // The same inputs proved a second time are.
    project.json(&["run", "ok", "--force"]);
    let (stats, _) = project.json(&["stats"]);
    assert_eq!(stats["stats"]["losses"]["repeated"], 1, "{stats}");
    assert_eq!(stats["stats"]["losses"]["discarded"], 0, "{stats}");
}

#[test]
fn stats_of_an_empty_history_are_zero() {
    let project = Project::new("");
    let (stats, code) = project.json(&["stats"]);
    assert_eq!(code, 0, "{stats}");
    assert_eq!(
        stats["stats"]["merge_wait"],
        serde_json::json!({"landed": 0, "average": 0, "median": 0, "p90": 0, "worst": 0})
    );
    assert_eq!(
        stats["stats"]["losses"],
        serde_json::json!({"repeated": 0, "repeated_seconds": 0, "discarded": 0, "discarded_seconds": 0})
    );
}

#[test]
fn status_shows_resources_without_waiting_for_them() {
    let config = r#"#![runner(cmd!("true"), status = cmd!("sh res.sh"))]

"#;
    let project = Project::new(config);
    project.write("res.sh", "sleep 12\necho 'CITRUS_RESOURCE host=root@b1 state=busy operation=remote-test owner=agent-a elapsed_seconds=90'\necho 'other line'\n");
    let started = Instant::now();
    let (first, _) = project.json(&["status"]);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "status must not wait for the resource command"
    );
    assert_eq!(first["resources"]["refreshing"], true);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let (status, _) = project.json(&["status"]);
        if let Some(item) = status["resources"]["items"]
            .as_array()
            .and_then(|items| items.first())
        {
            assert_eq!(item["owner"], "agent-a");
            assert_eq!(status["resources"]["items"].as_array().unwrap().len(), 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "resources never refreshed: {status}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn status_warns_when_sources_change_under_a_running_run() {
    let project = Project::new("");
    let (started, _) = project.json(&["run", "slow", "--detach"]);
    let id = started["run"]["id"].as_str().unwrap().to_owned();
    assert!(
        project.json(&["status"]).0["warnings"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    project.write("src/a.txt", "edited mid-run\n");
    let (status, _) = project.json(&["status"]);
    assert!(
        status["warnings"][0].as_str().unwrap().contains(&id),
        "{status}"
    );
    project.json(&["cancel", &id]);
}

#[test]
fn doctor_reports_setup_problems() {
    let project = Project::new("");
    let (healthy, code) = project.json(&["doctor"]);
    assert_eq!(code, 0, "{healthy}");
    assert_eq!(healthy["ok"], true);

    project.declare(
        r#"#![logs("logs")]

#[paths("missing/*")]
check ghost {
    run!("make ok")?;
}

"#,
    );
    let (broken, code) = project.json(&["doctor"]);
    assert_eq!(code, 1);
    let failed: Vec<&str> = broken["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["status"] == "fail")
        .map(|finding| finding["check"].as_str().unwrap())
        .collect();
    assert!(failed.contains(&"check ghost"), "{broken}");
    assert!(failed.contains(&"logs"), "{broken}");
}

#[test]
fn bundled_examples_are_valid_configurations() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    for entry in fs::read_dir(&examples).unwrap() {
        let dir = entry.unwrap().path();
        // The example is the whole repository: its paths come from its files.
        let project = Project::new("");
        fs::remove_file(project.root().join("citrus.ci")).unwrap();
        copy_tree(&dir, project.root());
        project.commit("example");
        let (checked, code) = project.json(&["check"]);
        assert_eq!(code, 0, "{}: {checked}", dir.display());
        assert_eq!(
            checked["warnings"],
            serde_json::json!([]),
            "{}: {checked}",
            dir.display()
        );
    }
}

/// Check bodies in hrust (`std::hrust::run`): the bundled example's two
/// checks pass, then a broken link and a skill without a review date fail
/// them with the reason as the first error.
#[test]
fn hrust_check_bodies_pass_and_fail_with_the_reason() {
    let project = Project::new("");
    fs::remove_file(project.root().join("citrus.ci")).unwrap();
    copy_tree(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/hrust"),
        project.root(),
    );
    project.commit("example");
    let (run, code) = project.json(&["run", "links", "skills"]);
    assert_eq!(code, 0, "{run}");
    assert_eq!(target(&run, "links")["result"], "passed", "{run}");
    assert_eq!(target(&run, "skills")["result"], "passed", "{run}");

    project.write("docs/guide.md", "See [the missing page](missing.md).\n");
    project.write("skills/release/SKILL.md", "---\nname: release\n---\n");
    project.commit("broken");
    let (run, code) = project.json(&["run", "links", "skills"]);
    assert_eq!(code, 1, "{run}");
    let links = target(&run, "links");
    assert_eq!(links["result"], "failed", "{run}");
    assert!(
        links["first_error"]
            .as_str()
            .unwrap_or_default()
            .contains("docs/guide.md: broken link to missing.md"),
        "{run}"
    );
    let skills = target(&run, "skills");
    assert_eq!(skills["result"], "failed", "{run}");
    assert!(
        skills["first_error"]
            .as_str()
            .unwrap_or_default()
            .contains("no `reviewed:` date"),
        "{run}"
    );
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_tree(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}

/// A bare "origin" next to the project, with the project's main pushed to it.
fn with_origin(project: &Project) -> PathBuf {
    let origin = project.root().with_extension("origin.git");
    assert!(
        Command::new("git")
            .args(["init", "-q", "--bare", "-b", "main"])
            .arg(&origin)
            .status()
            .unwrap()
            .success()
    );
    project.git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    project.git(&["push", "-q", "-u", "origin", "main"]);
    origin
}

/// Commit `path` on origin/main from a separate clone.
fn commit_upstream(origin: &Path, path: &str, content: &str) {
    let clone = origin.with_extension(format!("clone-{}", path.replace('/', "-")));
    let _ = fs::remove_dir_all(&clone);
    assert!(
        Command::new("git")
            .args(["clone", "-q"])
            .arg(origin)
            .arg(&clone)
            .status()
            .unwrap()
            .success()
    );
    let file = clone.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, content).unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&clone)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=u",
        "-c",
        "user.email=u@u",
        "commit",
        "-qm",
        "upstream",
    ]);
    git(&["push", "-q", "origin", "HEAD:main"]);
}

// Changes under web/ select `web`; it is not cached, so a pass is carried by integrate.
const WEB: &str = r#"#[paths("web/**")]
#[cache(false)]
check web {
    run!("make plain")?;
}

"#;

#[test]
fn integrate_keeps_checks_the_incoming_changes_do_not_touch() {
    let project = Project::new(WEB);
    let origin = with_origin(&project);
    project.git(&["checkout", "-q", "-b", "feature"]);
    project.write("web/page.txt", "feature\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "feature",
    ]);
    assert_eq!(target(&project.json(&["run"]).0, "web")["result"], "passed");

    commit_upstream(&origin, "other/y", "unrelated\n");
    let (merged, code) = project.json(&["integrate", "--no-run"]);
    assert_eq!(code, 0, "{merged}");
    assert_eq!(merged["integration"]["outcome"], "merged");
    assert_eq!(
        merged["integration"]["carried"],
        serde_json::json!(["web"]),
        "{merged}"
    );
    let (status, _) = project.json(&["status"]);
    assert_eq!(status["targets"][0]["reason"], "carried_over", "{status}");

    commit_upstream(&origin, "web/other.txt", "touches web\n");
    let (merged, _) = project.json(&["integrate", "--no-run"]);
    assert_eq!(
        merged["integration"]["reselected"],
        serde_json::json!(["web"]),
        "{merged}"
    );
    assert_eq!(merged["integration"]["carried"], serde_json::json!([]));

    let (pushed, code) = project.json(&["integrate", "--push"]);
    assert_eq!(code, 0, "{pushed}");
    assert_eq!(pushed["pushed"], true);
    let remote_head = Command::new("git")
        .args(["rev-parse", "main"])
        .current_dir(&origin)
        .output()
        .unwrap()
        .stdout;
    let local_head = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(project.root())
        .output()
        .unwrap()
        .stdout;
    assert_eq!(remote_head, local_head);
}

#[test]
fn integrate_reports_conflicts_and_needs_a_clean_tree() {
    let project = Project::new("");
    let origin = with_origin(&project);
    project.write("src/a.txt", "local\n");
    assert!(
        project.json(&["integrate"]).0["error"]
            .as_str()
            .unwrap()
            .contains("commit or stash")
    );
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "local",
    ]);
    commit_upstream(&origin, "src/a.txt", "upstream\n");
    let (conflict, code) = project.json(&["integrate"]);
    assert_eq!(code, 1);
    assert_eq!(conflict["integration"]["outcome"], "conflict");
    assert_eq!(
        conflict["integration"]["conflicts"],
        serde_json::json!(["src/a.txt"])
    );
}

#[test]
fn tasks_say_what_other_worktrees_do_and_need() {
    let project = Project::new("");
    let other = project.root().with_extension("second");
    project.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        "second",
        other.to_str().unwrap(),
    ]);
    let citrus = |args: &[&str]| {
        citrus_command()
            // The machine's pool (~/.config/citrus/pool) is not the tests'.
            .env("CITRUS_POOL", "")
            .args(args)
            .arg("--json")
            .current_dir(&other)
            .env("CITRUS_AGENT", "agent-b")
            .env_remove("CLAUDECODE")
            .env_remove("CODEX_THREAD_ID")
            .output()
            .unwrap()
    };
    assert!(
        citrus(&["task", "Schema change", "--scope", "migrations"])
            .status
            .success()
    );
    // A blocker names both the blocked action and what it needs.
    assert!(!citrus(&["task", "--blocked", "deploy"]).status.success());
    assert!(
        citrus(&["task", "--blocked", "deploy", "--needs", "owner approval"])
            .status
            .success()
    );
    let (tasks, _) = project.json(&["tasks", "--all", "--base", "main"]);
    let second = tasks["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["branch"] == "second")
        .unwrap()
        .clone();
    assert_eq!(second["title"], "Schema change", "{tasks}");
    // Asked of Git for all branches at once: each keeps its own distance.
    assert_eq!(
        (&second["ahead"], &second["behind"]),
        (&0.into(), &0.into())
    );
    let commit = |root: &Path, message: &str| {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@t"];
        let done = Command::new("git")
            .args(identity)
            .args(["commit", "-q", "--allow-empty", "-m", message])
            .current_dir(root)
            .status()
            .unwrap();
        assert!(done.success());
    };
    commit(&other, "one");
    commit(&other, "two");
    commit(project.root(), "base moves");
    let detached = project.root().with_extension("detached");
    let path = detached.to_str().unwrap();
    project.git(&["worktree", "add", "-q", "--detach", path, "second~1"]);
    let (tasks, _) = project.json(&["tasks", "--all", "--base", "main"]);
    let distance = |branch: &str| {
        let task = tasks["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|task| task["branch"] == branch)
            .unwrap();
        assert!(task["idle"].as_i64().unwrap() < 3600, "{task}");
        (task["ahead"].as_u64(), task["behind"].as_u64())
    };
    assert_eq!(distance("main"), (Some(0), Some(0)), "{tasks}");
    assert_eq!(distance("second"), (Some(2), Some(1)), "{tasks}");
    assert_eq!(distance("(detached)"), (Some(1), Some(1)), "{tasks}");
    assert_eq!(second["scope"], "migrations");
    assert_eq!(second["needs"], "owner approval");
    assert_eq!(second["agent"], "agent-b");
    let (status, _) = project.json(&["status"]);
    assert_eq!(status["tasks"][0]["blocked"], "deploy", "{status}");
    assert!(citrus(&["task", "--clear-blocker"]).status.success());
    let (status, _) = project.json(&["status"]);
    assert_eq!(status["tasks"][0]["blocked"], "", "{status}");
    assert_eq!(status["tasks"][0]["title"], "Schema change");
}

/// Dozens of agents ask about their cards at once: that must not compile the
/// project's checks, yet it follows the declared base and checks unit names.
#[test]
fn tracked_work_and_tasks_do_not_load_the_checks() {
    let project = Project::new("");
    project.git(&["checkout", "-q", "-b", "trunk"]);
    project.extend_hrs(
        "    ci::project_string(\"main\", \"trunk\")?;\n    ci::image(\"Missing.Dockerfile\", \"app\", \".\")?;\n",
    );
    let fails = |args: &[&str]| {
        let output = project.citrus(args);
        assert!(!output.status.success(), "{args:?}");
        // Without a terminal the error is JSON on stdout.
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    // The whole configuration does not compile.
    assert!(fails(&["status"]).contains("no file Missing.Dockerfile"));

    let (created, code) = project.json(&["work", "new", "Cheap", "--id", "cheap"]);
    assert_eq!(code, 0, "{created}");
    // `trunk` is the base: a claim from it links no branch.
    let (claimed, code) = project.json(&["work", "claim", "cheap", "--as", "agent-c"]);
    assert_eq!(code, 0, "{claimed}");
    assert_eq!(claimed["links"], serde_json::json!([]), "{claimed}");
    for args in [
        &["work", "report", "cheap", "half"][..],
        &["work", "link", "cheap", "--branch", "trunk"],
        &["work", "show", "cheap"],
        &["works", "--stuck"],
        &["work", "close", "cheap"],
    ] {
        let (answer, code) = project.json(args);
        assert_eq!(code, 0, "{args:?}: {answer}");
    }
    let (tasks, code) = project.json(&["tasks", "--all"]);
    assert_eq!((code, &tasks["base"]), (0, &"trunk".into()), "{tasks}");

    // A release unit is a name of the configuration: that one is loaded.
    let refused = fails(&["work", "new", "Unit", "--id", "unit", "--unit", "app"]);
    assert!(refused.contains("no file Missing.Dockerfile"), "{refused}");
}

/// Whoever compiles a configuration first spares every other worktree of the
/// clone, until the configuration changes.
#[test]
fn a_compiled_configuration_serves_the_release_list_of_every_worktree() {
    let project = release_project();
    project.extend_hrs(
        "    ci::image(\"Proof.Dockerfile\", \"app\", \".\")?;\n    let body = ci::check(\"body\")?;\n    ci::paths(body, vec![\"src/*.txt\".to_string()])?;\n    ci::body(body, \"body.hrs\", 5)?;\n",
    );
    project.write("body.hrs", "fn main() {}\n");
    project.write("Proof.Dockerfile", "FROM scratch AS app\n");
    project.commit("an image");
    let other = project.root().with_extension("other");
    let path = other.to_str().unwrap();
    project.git(&["worktree", "add", "-q", "-b", "other", path]);
    let queue_dir = tempfile::tempdir().unwrap();
    let list = |dir: &Path| citrus_at(dir, queue_dir.path(), &["release", "list"]);

    let (first, code) = list(project.root());
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["releases"][0]["unit"], "app", "{first}");
    assert!(
        first["releases"][0]["steps"][0]["name"].is_string(),
        "{first}"
    );
    // Without this file the configuration no longer compiles: nobody does.
    // Git still lists a file only deleted from the disk.
    let removed = Command::new("git")
        .args(["rm", "-q", "Proof.Dockerfile"])
        .current_dir(&other)
        .status()
        .unwrap();
    assert!(removed.success());
    assert_eq!(list(&other), (first.clone(), 0));

    // A sparse worktree without a check's body cannot compile it, and what it
    // keeps for the board must not replace the units.
    let sparse = project.root().with_extension("sparse");
    let path = sparse.to_str().unwrap();
    project.git(&["worktree", "add", "-q", "-b", "sparse", path]);
    fs::remove_file(sparse.join("body.hrs")).unwrap();
    assert_ne!(list(&sparse).1, 0);
    let (works, code) = citrus_at(&sparse, queue_dir.path(), &["works"]);
    assert_eq!(code, 0, "{works}");
    assert_eq!(list(&other), (first, 0));

    // A changed configuration is read again, and says what is wrong.
    let hrs = other.join("citrus.hrs");
    let text = fs::read_to_string(&hrs).unwrap();
    fs::write(&hrs, format!("{text}\n// changed\n")).unwrap();
    let (refused, code) = list(&other);
    assert_ne!(code, 0, "{refused}");
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("no file Proof.Dockerfile"),
        "{refused}"
    );
}

#[test]
fn tracked_work_carries_the_turn_from_claim_to_close() {
    let project = Project::new("");
    let (created, code) = project.json(&[
        "work",
        "new",
        "Weekly left",
        "--id",
        "weekly-left",
        "--card",
        "Q-436",
        "--about",
        "add the weekly counter",
    ]);
    assert_eq!(code, 0, "{created}");
    assert_eq!(created["task"]["id"], "t-weekly-left", "{created}");
    assert_eq!(created["task"]["step"], "open");
    assert_eq!(created["task"]["turn"], "lead");
    // Asking again returns the same task.
    let (again, code) = project.json(&["work", "new", "Weekly left", "--id", "weekly-left"]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["task"]["card"], "Q-436", "{again}");
    // A wrong turn, a title of two lines and an empty or wildcard reference are refused.
    assert_ne!(project.json(&["work", "new", "x", "--turn", "nobody"]).1, 0);
    assert_ne!(project.json(&["work", "new", "two\nlines"]).1, 0);
    assert_ne!(project.json(&["work", "show", ""]).1, 0);
    assert_ne!(project.json(&["work", "show", "t-%"]).1, 0);
    assert_ne!(project.json(&["work", "show", "t-_eekly-left"]).1, 0);

    let (claimed, code) =
        project.json(&["work", "claim", "Q-436", "--as", "lead2", "--lease", "1s"]);
    assert_eq!(code, 0, "{claimed}");
    assert_eq!(claimed["task"]["step"], "claimed", "{claimed}");
    assert_eq!(claimed["task"]["turn"], "lead2");
    assert_eq!(claimed["task"]["claimed_by"], "lead2");
    // Silent past its lease: the lead hears of it, with a non-zero exit when asked.
    std::thread::sleep(Duration::from_millis(2100));
    let (stuck, code) = project.json(&["works", "--stuck", "--exit-code"]);
    assert_eq!(code, 1, "{stuck}");
    let rows = stuck["stuck"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{stuck}");
    assert_eq!(rows[0]["kind"], "silent", "{stuck}");
    assert_eq!(rows[0]["to"], "lead");
    assert_eq!(rows[0]["card"], "Q-436");
    assert_eq!(project.json(&["works", "--stuck"]).1, 0);
    let (idle, _) = project.json(&["works", "--stuck", "--idle-after", "0s"]);
    assert!(
        idle["stuck"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["kind"] == "idle"),
        "{idle}"
    );

    // A note leaves lead2's work with lead2: it hands nothing on.
    let (reported, code) = project.json(&["work", "report", "t-weekly", "migration ready"]);
    assert_eq!(code, 0, "{reported}");
    assert_eq!(reported["task"]["turn"], "lead2", "{reported}");
    // Handed to the lead: a silent claimant is no longer news.
    let (reported, code) = project.json(&[
        "work",
        "report",
        "t-weekly",
        "handler next",
        "--turn",
        "lead",
    ]);
    assert_eq!(code, 0, "{reported}");
    assert_eq!(reported["task"]["turn"], "lead", "{reported}");
    assert_eq!(reported["task"]["claimed_by"], "lead2");
    std::thread::sleep(Duration::from_millis(1100));
    let (calm, code) = project.json(&["works", "--stuck", "--exit-code"]);
    assert_eq!(code, 0, "{calm}");
    // A prefix without `t-` finds it too.
    assert_eq!(
        project.json(&["work", "show", "weekly"]).0["task"]["id"],
        "t-weekly-left"
    );
    let (lead, _) = project.json(&["works", "--turn", "lead"]);
    assert_eq!(lead["works"][0]["id"], "t-weekly-left", "{lead}");
    let (linked, code) =
        project.json(&["work", "link", "t-weekly-left", "--branch", "claude-weekly"]);
    assert_eq!(code, 0, "{linked}");
    assert!(
        linked["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["kind"] == "branch" && link["value"] == "claude-weekly"),
        "{linked}"
    );
    // Not released: verify needs --force.
    let (early, code) = project.json(&["work", "verify", "t-weekly-left", "hub shows it"]);
    assert_ne!(code, 0, "{early}");
    assert!(
        early["error"].as_str().unwrap().contains("--force"),
        "{early}"
    );
    let (verified, code) =
        project.json(&["work", "verify", "t-weekly-left", "hub shows it", "--force"]);
    assert_eq!(code, 0, "{verified}");
    assert_eq!(verified["task"]["step"], "verified", "{verified}");
    let (closed, code) = project.json(&["work", "close", "t-weekly-left", "shipped"]);
    assert_eq!(code, 0, "{closed}");
    assert_eq!(closed["task"]["step"], "closed");
    let events: Vec<&str> = closed["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["text"].as_str().unwrap())
        .collect();
    assert_eq!(events[0], "add the weekly counter", "{closed}");
    assert!(
        events.iter().any(|text| text.contains("(forced)")),
        "{closed}"
    );
    // A closed task takes no more reports, links, claims or closes.
    for args in [
        &["work", "report", "t-weekly-left", "late"][..],
        &["work", "link", "t-weekly-left", "--branch", "x"],
        &["work", "claim", "t-weekly-left", "--as", "lead"],
        &["work", "close", "t-weekly-left"],
    ] {
        let (refused, code) = project.json(args);
        assert_ne!(code, 0, "{args:?}: {refused}");
        assert!(
            refused["error"].as_str().unwrap().contains("closed"),
            "{refused}"
        );
    }
    let (open, _) = project.json(&["works"]);
    assert!(open["works"].as_array().unwrap().is_empty(), "{open}");
    let (all, _) = project.json(&["works", "--all"]);
    assert_eq!(all["works"].as_array().unwrap().len(), 1, "{all}");
}

/// A usage command whose pack resets in `days`: a wall-clock reset would leave no room
/// for the work in the last hours before it, once a week.
fn usage(left: u32, days: u64) -> [String; 3] {
    let reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + days * 86_400;
    [
        "sh".to_owned(),
        "-c".to_owned(),
        format!("echo '{{\"left\": {left}, \"reset\": {reset}}}'"),
    ]
}

#[test]
fn budget_proposes_approved_work_and_records_the_leads_answer() {
    let project = Project::new("");
    let sent = project.root().join("sent.txt");
    let config = project.root().join("budget.json");
    fs::write(
        &config,
        serde_json::json!({
            "packs": [
                {"name": "b", "usage": usage(40, 3), "reserve": 3,
                 "background_per_hour": 0.01,
                 "reset": {"weekday": "sun", "time": "07:00", "zone": "UTC"},
                 "env": {"CITRUS_TEST_NO_SUCH_VARIABLE": "x"}},
                {"name": "a", "usage": usage(60, 2), "reserve": 1,
                 "background_per_hour": 0.01,
                 "reset": {"weekday": "tue", "time": "17:00", "zone": "UTC"}}
            ],
            "agent": {"program": "citrus-test-no-such-agent", "arg": "-p"},
            "notify": ["sh", "-c", format!("cat >> {}", sent.display())],
        })
        .to_string(),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    let (created, code) = project.json(&[
        "work",
        "new",
        "Ship it",
        "--id",
        "ship",
        "--approve",
        "--priority",
        "owner",
        "--kind",
        "text",
        "--estimate",
        "4",
    ]);
    assert_eq!(code, 0, "{created}");
    assert!(created["task"]["approved"].is_i64(), "{created}");
    assert_eq!(created["task"]["priority"], "owner");
    assert_eq!(
        project.json(&["work", "new", "Polish", "--id", "polish"]).1,
        0
    );
    assert_ne!(
        project
            .json(&["work", "plan", "polish", "--priority", "urgent"])
            .1,
        0
    );
    let (planned, code) = project.json(&[
        "work",
        "plan",
        "polish",
        "--approve",
        "--priority",
        "later",
        "--kind",
        "text",
    ]);
    assert_eq!(code, 0, "{planned}");
    assert_eq!(planned["task"]["priority"], "later", "{planned}");
    // Not approved: never proposed.
    assert_eq!(project.json(&["work", "new", "Idea", "--id", "idea"]).1, 0);

    let (dry, code) = project.json(&["budget", "tick", "--dry-run", "--config", config]);
    assert_eq!(code, 0, "{dry}");
    let packs = dry["budget"]["packs"].as_array().unwrap();
    assert_eq!(packs.len(), 2, "{dry}");
    assert!(packs.iter().all(|pack| pack["decision"] == "take"), "{dry}");
    let proposed: Vec<&str> = dry["budget"]["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|proposal| proposal["task"].as_str().unwrap())
        .collect();
    assert_eq!(proposed, ["t-ship", "t-polish"], "{dry}");
    assert!(!sent.exists(), "a dry run sends nothing");

    let (ticked, code) = project.json(&["budget", "tick", "--config", config]);
    assert_eq!(code, 0, "{ticked}");
    let ids: Vec<String> = ticked["sent"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pair| pair[0].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), 2, "{ticked}");
    let message = fs::read_to_string(&sent).unwrap();
    assert!(
        message.contains(&ids[0]) && message.contains("forecast"),
        "{message}"
    );
    // The same proposals are not sent again.
    let (again, _) = project.json(&["budget", "tick", "--config", config]);
    assert!(again["sent"].as_array().unwrap().is_empty(), "{again}");
    assert_eq!(again["open"].as_array().unwrap().len(), 2, "{again}");

    // The lead accepts one for lead2 and rejects the other.
    let ship = &ids[0];
    let polish = &ids[1];
    assert_ne!(
        project.json(&["budget", "accept", ship, "--as", "agent"]).1,
        0
    );
    assert_eq!(
        project
            .citrus(&["budget", "accept", ship, "--as", "lead2"])
            .status
            .code(),
        Some(0)
    );
    let (task, _) = project.json(&["work", "show", "ship"]);
    assert_eq!(task["task"]["turn"], "lead2", "{task}");
    assert!(!task["task"]["pack"].as_str().unwrap().is_empty(), "{task}");
    assert_ne!(
        project.json(&["budget", "accept", ship]).1,
        0,
        "decided already"
    );
    let rejected = project.citrus(&[
        "budget",
        "edit",
        polish,
        "--reject",
        "--estimate",
        "9",
        "not today",
    ]);
    assert_eq!(
        rejected.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    let (task, _) = project.json(&["work", "show", "polish"]);
    assert_eq!(task["task"]["estimate"], 9.0, "{task}");
    // Both answered: the next tick proposes neither.
    let (after, _) = project.json(&["budget", "tick", "--dry-run", "--config", config]);
    assert!(
        after["budget"]["proposals"].as_array().unwrap().is_empty(),
        "{after}"
    );

    // A run's cost is recorded from the agent's JSON result.
    let result = project.root().join("result.json");
    fs::write(
        &result,
        r#"{"type":"result","total_cost_usd":2.5,"usage":{"input_tokens":7,"output_tokens":3}}"#,
    )
    .unwrap();
    assert_eq!(
        project
            .json(&[
                "budget", "record", "r-1", "--task", "ship", "--pack", "a", "--pid", "999999"
            ])
            .1,
        0
    );
    let (ended, code) = project.json(&[
        "budget",
        "record",
        "r-1",
        "--result",
        result.to_str().unwrap(),
        "--exit",
        "0",
    ]);
    assert_eq!(code, 0, "{ended}");
    assert_eq!(ended["run"]["usd"], 2.5, "{ended}");
    let (shown, code) = project.json(&["budget", "--config", config]);
    assert_eq!(code, 0, "{shown}");
    assert!(
        shown["budget"]["errors"].as_array().unwrap().is_empty(),
        "{shown}"
    );
}

/// What the budget leaves alone: a task whose agent someone stopped (it is
/// not the budget's pause: that agent is resumed by whoever stopped it, not
/// replaced), a task its claimant reported done, a closed one. A proposal
/// whose task closed meanwhile is withdrawn, and rejecting it never fails.
#[test]
fn budget_leaves_held_done_and_closed_work_alone() {
    let project = Project::new("");
    let marker = format!("citrus-budget-held-agent-{}", std::process::id());
    let config = project.root().join("budget.json");
    fs::write(
        &config,
        serde_json::json!({
            "packs": [
                {"name": "a", "usage": usage(60, 2), "reserve": 1,
                 "background_per_hour": 0.01,
                 "reset": {"weekday": "tue", "time": "17:00", "zone": "UTC"}}
            ],
            "agent": {"program": "sh", "arg": marker},
            "max_proposals": 5,
        })
        .to_string(),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    for id in ["held", "done", "fresh", "gone"] {
        let (created, code) = project.json(&[
            "work",
            "new",
            id,
            "--id",
            id,
            "--approve",
            "--priority",
            "owner",
            "--kind",
            "text",
            "--estimate",
            "1",
        ]);
        assert_eq!(code, 0, "{created}");
    }
    for id in ["held", "done"] {
        assert_eq!(project.json(&["work", "claim", id, "--as", "lead2"]).1, 0);
    }
    // Its claimant is done: the lead closes it or hands it on, the budget
    // starts no new agent for it.
    let (reported, code) = project.json(&["work", "report", "done", "summary written", "--done"]);
    assert_eq!(code, 0, "{reported}");
    // An agent of `held`, stopped by hand (not a budget pause).
    /// Killed however the test ends: a stopped process never ends itself.
    struct Agent(std::process::Child);
    impl Drop for Agent {
        fn drop(&mut self) {
            drop(self.0.kill());
            drop(self.0.wait());
        }
    }
    let agent = Agent(
        Command::new("sh")
            .args(["-c", "sleep 120; :", &marker])
            // Its `sleep` outlives a killed `sh`: not on the tests' pipes.
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = agent.0.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-STOP", &pid])
            .status()
            .unwrap()
            .success()
    );
    let (recorded, code) = project.json(&[
        "budget", "record", "r-held", "--task", "held", "--pack", "a", "--pid", &pid,
    ]);
    let proposed = |value: &Value, key: &str| -> Vec<String> {
        value["budget"][key]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["task"].as_str().unwrap().to_owned())
            .collect()
    };
    let (ticked, tick_code) = project.json(&["budget", "tick", "--config", config]);
    assert_eq!(code, 0, "{recorded}");
    assert_eq!(tick_code, 0, "{ticked}");
    let mut candidates = proposed(&ticked, "candidates");
    candidates.sort();
    assert_eq!(candidates, ["t-fresh", "t-gone"], "{ticked}");
    let mut taken = proposed(&ticked, "proposals");
    taken.sort();
    assert_eq!(taken, ["t-fresh", "t-gone"], "{ticked}");
    let id_of = |task: &str| -> String {
        ticked["sent"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pair| pair[1]["task"] == task)
            .map(|pair| pair[0].as_str().unwrap().to_owned())
            .unwrap_or_else(|| panic!("no proposal for {task}: {ticked}"))
    };
    let gone = id_of("t-gone");
    let fresh = id_of("t-fresh");

    // Closed after it was proposed: rejecting the proposal is fine, and the
    // closed task gets no event for it.
    assert_eq!(
        project
            .json(&["work", "close", "gone", "merged elsewhere"])
            .1,
        0
    );
    let rejected = project.citrus(&[
        "budget", "edit", &gone, "--reject", "--as", "lead2", "closed",
    ]);
    assert_eq!(
        rejected.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    let (shown, _) = project.json(&["work", "show", "gone"]);
    let last = shown["events"].as_array().unwrap().last().unwrap();
    assert_eq!(last["step"], "closed", "{shown}");

    // Closed with its proposal open: the next tick withdraws it, and the
    // lead's late answer still does not fail.
    assert_eq!(
        project.json(&["work", "close", "fresh", "done by hand"]).1,
        0
    );
    let (again, code) = project.json(&["budget", "tick", "--config", config]);
    assert_eq!(code, 0, "{again}");
    assert!(again["open"].as_array().unwrap().is_empty(), "{again}");
    assert!(
        again["budget"]["proposals"].as_array().unwrap().is_empty(),
        "{again}"
    );
    let late = project.citrus(&["budget", "edit", &fresh, "--reject", "late"]);
    assert_eq!(
        late.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&late.stderr)
    );
    drop(agent);
}

/// A stopped agent (SIGSTOP, `ps` state T) holds no machine slot: another
/// task takes it, while the stopped agent's own task is still not proposed.
/// Continued, the agent holds its slot again.
#[test]
fn a_stopped_agent_holds_no_slot() {
    let project = Project::new("");
    let marker = format!("citrus-budget-slot-agent-{}", std::process::id());
    let config = project.root().join("budget.json");
    fs::write(
        &config,
        serde_json::json!({
            "packs": [
                {"name": "a", "usage": usage(60, 2), "reserve": 1,
                 "background_per_hour": 0.01,
                 "reset": {"weekday": "tue", "time": "17:00", "zone": "UTC"}}
            ],
            "limits": [{"name": "builds", "kinds": ["server"], "max": 1}],
            "agent": {"program": "sh", "arg": marker},
            "max_proposals": 5,
        })
        .to_string(),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    for id in ["held", "next"] {
        let (created, code) = project.json(&[
            "work",
            "new",
            id,
            "--id",
            id,
            "--approve",
            "--priority",
            "owner",
            "--kind",
            "server",
            "--estimate",
            "1",
        ]);
        assert_eq!(code, 0, "{created}");
    }
    assert_eq!(
        project.json(&["work", "claim", "held", "--as", "lead2"]).1,
        0
    );
    /// Killed however the test ends: a stopped process never ends itself.
    struct Agent(std::process::Child);
    impl Drop for Agent {
        fn drop(&mut self) {
            drop(self.0.kill());
            drop(self.0.wait());
        }
    }
    let agent = Agent(
        Command::new("sh")
            .args(["-c", "sleep 120; :", &marker])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let pid = agent.0.id().to_string();
    let (recorded, code) = project.json(&[
        "budget", "record", "r-held", "--task", "held", "--pack", "a", "--pid", &pid,
    ]);
    assert_eq!(code, 0, "{recorded}");
    let signal = |name: &str| {
        assert!(
            Command::new("kill")
                .args([name, &pid])
                .status()
                .unwrap()
                .success()
        );
    };
    let tasks = |value: &Value, key: &str| -> Vec<String> {
        value["budget"][key]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["task"].as_str().unwrap().to_owned())
            .collect()
    };
    let tick = || {
        let (ticked, code) = project.json(&["budget", "tick", "--dry-run", "--config", config]);
        assert_eq!(code, 0, "{ticked}");
        ticked
    };

    // Running: its slot is held, nothing else of its kind is proposed.
    let running = tick();
    assert_eq!(running["budget"]["limits"][0][1], 1, "{running}");
    assert_eq!(tasks(&running, "candidates"), ["t-next"], "{running}");
    assert!(tasks(&running, "proposals").is_empty(), "{running}");

    // Stopped: the slot is free for `next`; `held` keeps its agent.
    signal("-STOP");
    let stopped = tick();
    assert_eq!(
        stopped["budget"]["running"][0]["stopped"], true,
        "{stopped}"
    );
    assert_eq!(stopped["budget"]["limits"][0][1], 0, "{stopped}");
    assert_eq!(tasks(&stopped, "candidates"), ["t-next"], "{stopped}");
    assert_eq!(tasks(&stopped, "proposals"), ["t-next"], "{stopped}");

    // Continued: it holds its slot again.
    signal("-CONT");
    let continued = tick();
    assert_eq!(
        continued["budget"]["running"][0]["stopped"], false,
        "{continued}"
    );
    assert_eq!(continued["budget"]["limits"][0][1], 1, "{continued}");
    assert!(tasks(&continued, "proposals").is_empty(), "{continued}");
    drop(agent);
}

#[test]
fn idle_work_waiting_for_the_owner_does_not_nag_the_lead() {
    let project = Project::new("");
    for (id, turn) in [("for-owner", "owner"), ("for-lead", "lead")] {
        let (opened, code) = project.json(&["work", "new", id, "--id", id, "--turn", turn]);
        assert_eq!(code, 0, "{opened}");
    }
    // The clock is stored to whole seconds and idle uses a strict threshold.
    std::thread::sleep(std::time::Duration::from_secs(1));
    let (result, code) = project.json(&["works", "--stuck", "--idle-after", "0"]);
    assert_eq!(code, 0, "{result}");
    let stuck = result["stuck"].as_array().unwrap();
    assert_eq!(stuck.len(), 1, "{result}");
    assert_eq!(stuck[0]["task"], "t-for-lead");
    assert_eq!(stuck[0]["kind"], "idle");
}

/// Deferred and waiting work is out of the open work: not in `works`, the
/// budget's candidates or `works --stuck`; `--deferred`, `--waiting` and
/// `--all` show it. It comes back by `undefer`, `wait --clear`, its
/// `--until`, or when what it waits for closes or merges, and then the lead
/// (or its claimant) is told through the budget's `notify`.
#[test]
fn the_tick_closes_landed_work_its_agent_finished_and_wakes_what_waits_for_it() {
    let project = Project::new("");
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let sent = project.root().join("sent.txt");
    let config = project.root().join("budget.json");
    fs::write(
        &config,
        serde_json::json!({
            "packs": [
                {"name": "a", "usage": usage(60, 2), "reserve": 1,
                 "background_per_hour": 0.01,
                 "reset": {"weekday": "tue", "time": "17:00", "zone": "UTC"}}
            ],
            "agent": {"program": "citrus-test-no-such-agent", "arg": "-p"},
            "notify": ["sh", "-c", format!("cat >> {}", sent.display())],
        })
        .to_string(),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    let branch = branch_with(&project, "qdone", "src/qdone.txt", "done\n");
    let at = |args: &[&str]| citrus_at(&branch, queue_dir.path(), args);
    for (id, title) in [
        ("landed", "Landed"),
        ("unreported", "Unreported"),
        ("next", "Next"),
    ] {
        assert_eq!(at(&["work", "new", title, "--id", id]).1, 0);
    }
    assert_eq!(at(&["work", "claim", "landed", "--as", "agent-d"]).1, 0);
    assert_eq!(at(&["work", "wait", "next", "--after", "landed"]).1, 0);
    let (merged, code) = at(&["queue", "add", "--task", "landed", "--wait"]);
    assert_eq!(code, 0, "{merged}");
    assert_eq!(merged["queue"]["state"], "merged", "{merged}");
    let (reported, code) = at(&["work", "report", "landed", "fixed", "--done"]);
    assert_eq!(code, 0, "{reported}");
    // Landed too, but nobody said its part is done: it stays for the lead.
    let other = branch_with(&project, "qopen", "src/qopen.txt", "open\n");
    let (merged, code) = citrus_at(
        &other,
        queue_dir.path(),
        &["queue", "add", "--task", "unreported", "--wait"],
    );
    assert_eq!(code, 0, "{merged}");

    let (tick, code) = project.json(&["budget", "tick", "--config", config]);
    assert_eq!(code, 0, "{tick}");
    let (landed, _) = project.json(&["work", "show", "landed"]);
    assert_eq!(landed["task"]["step"], "closed", "{landed}");
    let last = landed["events"].as_array().unwrap().last().unwrap();
    assert_eq!(last["agent"], "citrus", "{landed}");
    assert!(
        last["text"]
            .as_str()
            .unwrap()
            .starts_with("closed by Citrus: landed, no release due, reported done"),
        "{landed}"
    );
    let (unreported, _) = project.json(&["work", "show", "unreported"]);
    assert_eq!(unreported["task"]["step"], "merged", "{unreported}");
    let (next, _) = project.json(&["work", "show", "next"]);
    assert!(next["hold"].is_null(), "{next}");
    let told = fs::read_to_string(&sent).unwrap_or_default();
    assert!(told.contains("закрыта сама: t-landed — Landed"), "{told}");
    assert!(told.contains("можно начинать: t-next"), "{told}");
    assert!(!told.contains("t-unreported"), "{told}");
}

#[test]
fn held_work_leaves_the_open_work_and_comes_back() {
    let project = Project::new("");
    let sent = project.root().join("sent.txt");
    let config = project.root().join("budget.json");
    fs::write(
        &config,
        serde_json::json!({
            "packs": [
                {"name": "a", "usage": usage(60, 2), "reserve": 1,
                 "background_per_hour": 0.01,
                 "reset": {"weekday": "tue", "time": "17:00", "zone": "UTC"}}
            ],
            "agent": {"program": "citrus-test-no-such-agent", "arg": "-p"},
            "max_proposals": 10,
            "notify": ["sh", "-c", format!("cat >> {}", sent.display())],
        })
        .to_string(),
    )
    .unwrap();
    let config = config.to_str().unwrap();
    for id in ["android", "later", "base", "other", "after", "free"] {
        let (created, code) = project.json(&[
            "work",
            "new",
            id,
            "--id",
            id,
            "--approve",
            "--priority",
            "owner",
            "--kind",
            "text",
            "--estimate",
            "1",
        ]);
        assert_eq!(code, 0, "{created}");
    }
    let ids = |value: &Value, key: &str| -> Vec<String> {
        let mut ids: Vec<String> = value[key]
            .as_array()
            .unwrap_or_else(|| panic!("no {key}: {value}"))
            .iter()
            .map(|item| {
                item["id"]
                    .as_str()
                    .or_else(|| item["task"].as_str())
                    .unwrap()
                    .to_owned()
            })
            .collect();
        ids.sort();
        ids.dedup();
        ids
    };
    let refused = |args: &[&str], why: &str| {
        let output = project.citrus(args);
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_ne!(output.status.code(), Some(0), "{args:?}: {said}");
        assert!(said.contains(why), "{args:?}: {said}");
    };

    // defer: why, and when it comes back.
    refused(&["work", "defer", "android", "позже"], "--because apple");
    refused(
        &["work", "defer", "android", "позже", "--because", "queue"],
        "invalid value 'queue'",
    );
    refused(
        &[
            "work",
            "defer",
            "android",
            "Ждёт очередь пула",
            "--because",
            "external",
        ],
        "is ours, not an outside reason",
    );
    let (deferred, code) = project.json(&[
        "work",
        "defer",
        "android",
        "--because",
        "owner-answer",
        "OD-337:",
        "только",
        "iOS",
    ]);
    assert_eq!(code, 0, "{deferred}");
    assert!(deferred["task"]["deferred"].is_i64(), "{deferred}");
    assert_eq!(
        deferred["task"]["deferred_reason"],
        "owner-answer: OD-337: только iOS"
    );
    assert_eq!(deferred["hold"], "deferred", "{deferred}");
    refused(
        &[
            "work",
            "defer",
            "later",
            "x",
            "--because",
            "bank",
            "--until",
            "2001-01-01",
        ],
        "has passed",
    );
    refused(
        &[
            "work",
            "defer",
            "later",
            "x",
            "--because",
            "bank",
            "--until",
            "soon",
        ],
        "--until is a date",
    );
    let deferred_at = Instant::now();
    let (later, code) = project.json(&[
        "work",
        "defer",
        "later",
        "after the review",
        "--because",
        "apple",
        "--until",
        "20s",
    ]);
    assert_eq!(code, 0, "{later}");
    assert!(later["task"]["deferred_until"].is_i64(), "{later}");

    // wait: for tasks that exist, never itself, never in a cycle.
    refused(
        &["work", "wait", "after", "--after", "no-such-task"],
        "no task no-such-task",
    );
    refused(
        &["work", "wait", "after", "--after", "after"],
        "cannot wait for itself",
    );
    let (waiting, code) = project.json(&["work", "wait", "after", "--after", "base,other"]);
    assert_eq!(code, 0, "{waiting}");
    assert_eq!(waiting["task"]["after"], "t-base,t-other", "{waiting}");
    assert_eq!(
        waiting["waiting_for"],
        serde_json::json!(["t-base", "t-other"])
    );
    refused(
        &["work", "wait", "base", "--after", "after"],
        "cycle t-base → t-after → t-base",
    );
    assert_eq!(
        project.json(&["work", "wait", "free", "--after", "base"]).1,
        0
    );
    assert_eq!(project.json(&["work", "wait", "free", "--clear"]).1, 0);
    refused(&["work", "wait", "free", "--clear"], "waits for nothing");
    assert_eq!(
        project.json(&["work", "claim", "after", "--as", "lead2"]).1,
        0
    );

    // Out of `works`, `--turn`, the budget and `--stuck`; in `--deferred`,
    // `--waiting` and `--all`.
    let (open, _) = project.json(&["works"]);
    assert_eq!(
        ids(&open, "works"),
        ["t-base", "t-free", "t-other"],
        "{open}"
    );
    let (turn, _) = project.json(&["works", "--turn", "lead2"]);
    assert!(ids(&turn, "works").is_empty(), "{turn}");
    let (shelf, _) = project.json(&["works", "--deferred"]);
    assert_eq!(ids(&shelf, "works"), ["t-android", "t-later"], "{shelf}");
    let text = project.citrus(&["works", "--deferred", "--text"]);
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains("deferred with no date: owner-answer: OD-337: только iOS"),
        "{text}"
    );
    let (waits, _) = project.json(&["works", "--waiting"]);
    assert_eq!(ids(&waits, "works"), ["t-after"], "{waits}");
    assert_eq!(waits["works"][0]["hold"], "waiting");
    assert_eq!(
        waits["works"][0]["waiting_for"],
        serde_json::json!(["t-base", "t-other"])
    );
    let (all, _) = project.json(&["works", "--all"]);
    assert_eq!(all["works"].as_array().unwrap().len(), 6, "{all}");
    let (dry, code) = project.json(&["budget", "tick", "--dry-run", "--config", config]);
    assert_eq!(code, 0, "{dry}");
    assert_eq!(
        ids(&dry["budget"], "candidates"),
        ["t-base", "t-free", "t-other"],
        "{dry}"
    );
    std::thread::sleep(Duration::from_millis(20200).saturating_sub(deferred_at.elapsed()));
    let (stuck, code) = project.json(&["works", "--stuck", "--idle-after", "1"]);
    assert_eq!(code, 0, "{stuck}");
    // `later`'s date came (20 s): it counts as open before anyone wakes it.
    assert_eq!(
        ids(&stuck, "stuck"),
        ["t-base", "t-free", "t-later", "t-other"],
        "{stuck}"
    );
    let (shown, _) = project.json(&["work", "show", "android"]);
    assert!(shown["stuck"].as_array().unwrap().is_empty(), "{shown}");

    // undefer: back at once.
    assert_eq!(project.json(&["work", "undefer", "android"]).1, 0);
    refused(&["work", "undefer", "android"], "is not deferred");
    let (open, _) = project.json(&["works"]);
    assert!(
        ids(&open, "works").contains(&"t-android".to_owned()),
        "{open}"
    );

    // The tick wakes what is due and tells the lead (or the claimant).
    assert_eq!(project.json(&["work", "close", "base", "done"]).1, 0);
    let (tick, code) = project.json(&["budget", "tick", "--config", config]);
    assert_eq!(code, 0, "{tick}");
    let told = fs::read_to_string(&sent).unwrap_or_default();
    assert!(
        told.contains("пора вернуться: t-later — later (отложено до ")
            && told.contains("after the review) → lead"),
        "{told}"
    );
    assert!(!told.contains("можно начинать"), "t-other is open: {told}");
    let (later, _) = project.json(&["work", "show", "later"]);
    assert!(later["task"]["deferred"].is_null(), "{later}");
    assert!(later["hold"].is_null(), "{later}");
    let last = later["events"].as_array().unwrap().last().unwrap();
    assert!(
        last["text"]
            .as_str()
            .unwrap()
            .starts_with("back from deferral"),
        "{later}"
    );
    assert_eq!(last["agent"], "citrus");

    // The last one it waits for closes: `works` on a machine with a
    // budget `notify` wakes it, once.
    assert_eq!(project.json(&["work", "close", "other", "done"]).1, 0);
    let works_with_budget = || {
        let output = citrus_command()
            .env("CITRUS_POOL", "")
            .env("CITRUS_BUDGET", config)
            .env("CITRUS_AGENT", "test")
            .args(["works", "--json"])
            .current_dir(project.root())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let open = works_with_budget();
    assert!(
        ids(&open, "works").contains(&"t-after".to_owned()),
        "{open}"
    );
    works_with_budget();
    let told = fs::read_to_string(&sent).unwrap();
    assert_eq!(
        told.matches("можно начинать: t-after — after (дождалась t-base, t-other) → lead2")
            .count(),
        1,
        "{told}"
    );
    let (after, _) = project.json(&["work", "show", "after"]);
    assert_eq!(after["task"]["after"], "", "{after}");
    assert_eq!(after["task"]["turn"], "lead2", "{after}");
    // A closed or merged task is nothing to wait for.
    refused(
        &["work", "wait", "free", "--after", "base"],
        "is closed already",
    );
}

#[test]
fn task_and_tasks_keep_describing_worktrees() {
    let project = Project::new("");
    // Words that name `work` commands are a title here, as before.
    let (described, code) = project.json(&["task", "new", "onboarding", "flow"]);
    assert_eq!(code, 0, "{described}");
    assert_eq!(
        described["task"]["title"], "new onboarding flow",
        "{described}"
    );
    let (claim, _) = project.json(&["task", "claim", "--scope", "web"]);
    assert_eq!(claim["task"]["title"], "claim", "{claim}");
    assert_eq!(claim["task"]["scope"], "web");
    project.json(&["work", "new", "Tracked elsewhere"]);
    let (tasks, _) = project.json(&["tasks"]);
    assert!(
        tasks.get("tracked").is_none() && tasks.get("works").is_none(),
        "{tasks}"
    );
    let output = project.citrus(&["tasks", "--text"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.starts_with("1 of 1 worktrees"), "{text}");
    assert!(!text.contains("Tracked elsewhere"), "{text}");
}

#[test]
fn agreements_keep_revisions_and_refuse_stale_updates() {
    let project = Project::new("");
    let agree = |revision: &str, terms: &str| {
        project.json(&[
            "agree",
            "release-owner",
            "--terms",
            terms,
            "--reopen",
            "the owner changes",
            "--evidence",
            "thread 42",
            "--revision",
            revision,
        ])
    };
    let (first, code) = agree("0", "Task A releases the backend");
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["agreement"]["revision"], 1);
    // The same content again changes nothing.
    assert_eq!(
        agree("0", "Task A releases the backend").0["agreement"]["revision"],
        1
    );
    // A change must name the revision it read.
    let (stale, code) = agree("0", "Task B releases the backend");
    assert_ne!(code, 0);
    assert!(
        stale["error"].as_str().unwrap().contains("--revision 1"),
        "{stale}"
    );
    assert_eq!(
        agree("1", "Task B releases the backend").0["agreement"]["revision"],
        2
    );
    let (tasks, _) = project.json(&["tasks"]);
    assert_eq!(
        tasks["agreements"][0]["terms"], "Task B releases the backend",
        "{tasks}"
    );
    assert!(
        project
            .json(&[
                "agree",
                "Bad Key",
                "--terms",
                "t",
                "--reopen",
                "r",
                "--evidence",
                "e"
            ])
            .0["error"]
            .is_string()
    );
}

#[test]
fn overview_lists_commands_and_the_project_catalog() {
    let config = r#"#![command("release", "make deploy", "ship it")]

"#;
    let project = Project::new(config);
    let (overview, code) = project.json(&[]);
    assert_eq!(code, 0, "{overview}");
    assert!(
        overview["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["command"] == "citrus integrate [--push]")
    );
    assert_eq!(overview["catalog"][0]["command"], "make deploy");
    assert_eq!(overview["catalog"][0]["group"], "release");
    let (targets, _) = project.json(&["targets"]);
    assert_eq!(targets["targets"].as_array().unwrap().len(), 4);
}

const RELEASES: &str = r#"
fn main() -> Result<(), String> {
    ci::project_string("main", "main")?;
    ci::free_version("sh free.sh")?;
    let ok = ci::check("ok")?;
    ci::paths(ok, vec!["src/*.txt".to_string()])?;
    ci::command(ok, "make ok")?;
    let fail = ci::check("fail")?;
    ci::paths(fail, vec!["other/*".to_string()])?;
    ci::command(fail, "make fail")?;
    ci::environment("prod", "null")?;
    let release = ci::release("app", "prod", "The test app.", "proven")?;
    ci::version(release, "1.0.0-app", vec![])?;
    let build = ci::step(release, "build", false)?;
    ci::step_command(build, "echo built {version}")?;
    let deploy = ci::step(release, "deploy", true)?;
    ci::step_command(deploy, "sh deploy.sh {version}")?;
    ci::recover_command(deploy, "echo recovered {version}")?;
    ci::rollback_production(release, true)?;
    ci::rollback_command(release, "echo rolled back to {version} from {previous}")?;
    Ok(())
}
"#;

fn release_project() -> Project {
    let project = Project::hrs(RELEASES);
    // The registry: 1.0.5-app is already published.
    project.write(
        "free.sh",
        "if [ \"$CITRUS_VERSION\" = 1.0.5-app ]; then echo RELEASE=1.0.6-app; else echo RELEASE=$CITRUS_VERSION; fi\n",
    );
    project.write("deploy.sh", "if [ -f .fail ]; then echo 'Error: cluster unreachable'; exit 1; fi\nif [ -f .slow ]; then sleep 30; fi\necho deployed $1\n");
    project.write(".gitignore", ".scratch/\n.fail\n.slow\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "releases",
    ]);
    project
}

fn step<'a>(release: &'a Value, name: &str) -> &'a Value {
    release["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == name)
        .unwrap_or_else(|| panic!("no step {name} in {release}"))
}

#[test]
fn release_runs_steps_with_versions_and_gates() {
    let project = release_project();
    let refused = project.json(&["release", "start", "app"]).0;
    assert!(
        refused["error"].as_str().unwrap().contains("--approve"),
        "{refused}"
    );

    let (first, code) = project.json(&["release", "start", "app", "--approve"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["release"]["state"], "passed");
    assert_eq!(first["release"]["version"], "1.0.0-app");
    assert_eq!(step(&first, "deploy")["state"], "passed");
    let (second, _) = project.json(&["release", "start", "app", "--approve"]);
    assert_eq!(second["release"]["version"], "1.0.1-app");
    assert_eq!(second["release"]["previous"], "1.0.0-app");

    let (back, code) = project.json(&["release", "rollback", "app", "--approve"]);
    assert_eq!(code, 0, "{back}");
    assert_eq!(back["release"]["kind"], "rollback");
    assert_eq!(back["release"]["version"], "1.0.0-app");
    let log = project.citrus(&[
        "release",
        "log",
        back["release"]["id"].as_str().unwrap(),
        "--full",
    ]);
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("rolled back to 1.0.0-app from 1.0.1-app")
    );

    // Checks gate: a change the plan selects must be proven first.
    project.git(&["checkout", "-q", "-b", "feature"]);
    project.write("src/a.txt", "changed\n");
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "change",
    ]);
    let gated = project.json(&["release", "start", "app", "--approve"]).0;
    assert!(
        gated["error"]
            .as_str()
            .unwrap()
            .contains("checks not proven"),
        "{gated}"
    );
    assert_eq!(project.json(&["run"]).1, 0);
    assert_eq!(
        project.json(&["release", "start", "app", "--approve"]).0["release"]["state"],
        "passed"
    );
    project.write("src/a.txt", "dirty\n");
    assert!(
        project.json(&["release", "start", "app", "--approve"]).0["error"]
            .as_str()
            .unwrap()
            .contains("commit")
    );
}

/// A detached worktree of `project` at `commit`.
fn worktree_at(project: &Project, name: &str, commit: &str) -> PathBuf {
    let dir = project.root().with_extension(name);
    let _ = fs::remove_dir_all(&dir);
    project.git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        dir.to_str().unwrap(),
        commit,
    ]);
    dir
}

/// 27.12: `release start` in the main checkout of the clone took the old commit it was left
/// at, reserved the next version and reached the apply.
#[test]
fn a_release_starts_only_from_a_worktree_that_contains_the_released_commit() {
    let project = release_project();
    let queue = tempfile::tempdir().unwrap();
    let start = |dir: &Path, more: &[&str]| {
        let args = [&["release", "start", "app", "--approve"], more].concat();
        citrus_at(dir, queue.path(), &args)
    };
    let refused = |dir: &Path, words: &[&str]| {
        let (value, code) = start(dir, &[]);
        assert_eq!(code, 2, "{value}");
        let error = value["error"].as_str().unwrap();
        for word in words {
            assert!(error.contains(word), "no {word:?} in {error}");
        }
    };
    project.write("notes.txt", "two\n");
    project.commit("two");
    project.write("notes.txt", "three\n");
    project.commit("three");
    let old = worktree_at(&project, "old", "main~1");
    let same = worktree_at(&project, "same", "main");

    // Nothing released yet: the main checkout is refused, a worktree is not.
    refused(project.root(), &["main checkout", "--allow-source"]);
    let (first, code) = start(&same, &[]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["release"]["version"], "1.0.0-app");
    let released = first["release"]["commit"].as_str().unwrap();
    let id = first["release"]["id"].as_str().unwrap();

    // Older, and aside: a commit of its own on the older one.
    refused(
        &old,
        &["does not contain", &released[..12], id, "1.0.0-app"],
    );
    let aside = worktree_at(&project, "aside", "main~1");
    fs::write(aside.join("aside.txt"), "aside\n").unwrap();
    for args in [
        &["add", "-A"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "aside",
        ],
    ] {
        let status = Command::new("git").args(args).current_dir(&aside).status();
        assert!(status.unwrap().success());
    }
    refused(&aside, &["does not contain", &released[..12]]);
    refused(project.root(), &["main checkout"]);
    let (plan, code) = citrus_at(
        &old,
        queue.path(),
        &["release", "start", "app", "--dry-run"],
    );
    assert_eq!(code, 0, "{plan}");
    let refusal = plan["dry_run"]["source_refused"].as_str().unwrap();
    assert!(refusal.contains("does not contain"), "{refusal}");

    // A refusal leaves no record and takes no version; the same commit and a newer one ship.
    let (again, code) = start(&same, &[]);
    assert_eq!(code, 0, "{again}");
    assert_eq!(again["release"]["version"], "1.0.1-app");
    project.write("notes.txt", "four\n");
    project.commit("four");
    let newer = worktree_at(&project, "newer", "main");
    let (next, code) = start(&newer, &[]);
    assert_eq!(code, 0, "{next}");
    assert_eq!(next["release"]["version"], "1.0.2-app");
    let (history, _) = project.json(&["release", "history", "app"]);
    assert_eq!(
        history["releases"].as_array().unwrap().len(),
        3,
        "{history}"
    );

    // On purpose, with a reason that stays in the record; a rollback asks nothing.
    let (meant, code) = start(&old, &["--allow-source", "the fix is on this line"]);
    assert_eq!(code, 0, "{meant}");
    assert_eq!(
        meant["release"]["note"], "source allowed: the fix is on this line",
        "{meant}"
    );
    let (back, code) = project.json(&["release", "rollback", "app", "--approve"]);
    assert_eq!(code, 0, "{back}");
}

/// The build a checkout pins may be older than this check: it is made before the handover.
#[test]
fn a_pinned_build_is_not_handed_a_release_of_the_main_checkout() {
    let project = release_project();
    let tree = worktree_at(&project, "pinned", "main");
    let bin = tempfile::tempdir().unwrap();
    let pinned = bin.path().join("citrus");
    fs::write(&pinned, "#!/bin/sh\necho pinned\n").unwrap();
    fs::set_permissions(&pinned, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let run = |dir: &Path, args: &[&str]| {
        let output = citrus_command()
            .args(args)
            .current_dir(dir)
            .env_remove("CITRUS_NO_PIN")
            .env("CITRUS_BIN", &pinned)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    for args in [
        &["release", "start", "app", "--approve"][..],
        &["apply", "prod", "--approve"],
    ] {
        let refused = run(project.root(), args);
        assert!(refused.contains("main checkout"), "{refused}");
        assert_eq!(run(&tree, args), "pinned");
    }
    assert_eq!(
        run(project.root(), &["release", "history", "app"]),
        "pinned"
    );
}

#[test]
fn an_apply_takes_only_a_source_that_contains_what_was_applied() {
    let project = apply_project();
    project.write("src/a.txt", "released\n");
    project.commit("released");
    let (first, code) = project.json(&["apply", "prod", "--approve", "--unchecked"]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["release"]["state"], "passed", "{first}");
    project.git(&["checkout", "-q", "-b", "aside", "HEAD~1"]);
    project.write("src/a.txt", "aside\n");
    project.commit("aside");
    let refused = project
        .json(&["apply", "prod", "--approve", "--unchecked"])
        .0;
    let error = refused["error"].as_str().unwrap();
    assert!(error.contains("does not contain"), "{error}");
    let (meant, code) = project.json(&[
        "apply",
        "prod",
        "--approve",
        "--unchecked",
        "--allow-source",
        "a hotfix",
    ]);
    assert_eq!(code, 0, "{meant}");
    let note = meant["release"]["note"].as_str().unwrap();
    assert!(note.contains("source allowed: a hotfix"), "{meant}");
}

#[test]
fn versions_belong_to_one_source_and_skip_taken_ones() {
    let project = release_project();
    let text = |args: &[&str]| {
        let output = project.citrus(&[args, &["--text"]].concat());
        (
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
            output.status.success(),
        )
    };
    let reserve = |start: &str, scope: &str| text(&["version", "reserve", start, "--scope", scope]);
    assert_eq!(reserve("1.0.0-app", "app-image").0, "1.0.0-app");
    // A retry of the same source gets its version back.
    assert_eq!(reserve("1.0.0-app", "app-image").0, "1.0.0-app");
    // Other images may use the same number; overlapping ones may not.
    assert_eq!(reserve("1.0.0-app", "docs-image").0, "1.0.0-app");
    assert_eq!(reserve("1.0.0-app", "web-image,app-image").0, "1.0.1-app");
    // free_version says what is published outside Citrus.
    assert_eq!(reserve("1.0.5-app", "app-image").0, "1.0.6-app");
    assert!(!reserve("one", "app-image").2);
    let head = || {
        let output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(project.root())
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    assert_eq!(text(&["version", "source", "1.0.0-app"]).0, head());
    assert!(text(&["version", "check", "1.0.0-app"]).2);

    project.write("src/a.txt", "changed\n");
    assert!(
        reserve("2.0.0", "app-image").1.contains("commit"),
        "a dirty source cannot hold a version"
    );
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "change",
    ]);
    let (_, error, ok) = text(&["version", "check", "1.0.0-app", "--scope", "app-image"]);
    assert!(!ok && error.contains("reserve a new version"), "{error}");
    assert!(
        text(&["version", "check", "9.9.9"]).2,
        "an unreserved version passes"
    );
    assert_eq!(reserve("1.0.0-app", "app-image").0, "1.0.2-app");
    let (list, _) = project.json(&["version", "list"]);
    assert_eq!(list["reservations"].as_array().unwrap().len(), 5, "{list}");

    // A release reserves its own version for its scope (the unit's name).
    // Reservations are ordered by whole seconds. Keep the two sources in different seconds.
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(project.json(&["run"]).1, 0);
    let (release, code) = project.json(&["release", "start", "app", "--approve"]);
    assert_eq!(code, 0, "{release}");
    assert_eq!(release["release"]["version"], "1.0.0-app");
    // The worker reserves it in its `version` step, after `start` returned.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while text(&["version", "source", "1.0.0-app"]).0 != head()
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_eq!(text(&["version", "source", "1.0.0-app"]).0, head());
}

#[test]
fn parallel_reservations_of_overlapping_images_get_distinct_versions() {
    let project = release_project();
    let children: Vec<_> = (0..8)
        .map(|i| {
            citrus_command()
                // The machine's pool (~/.config/citrus/pool) is not the tests'.
                .env("CITRUS_POOL", "")
                .args([
                    "version",
                    "reserve",
                    "3.0.0",
                    "--scope",
                    &format!("shared,own-{i}"),
                    "--text",
                ])
                .current_dir(project.root())
                .env("CITRUS_AGENT", "test")
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut versions: Vec<String> = children
        .into_iter()
        .map(|child| {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        })
        .collect();
    versions.sort();
    versions.dedup();
    assert_eq!(versions.len(), 8, "{versions:?}");
}

#[test]
fn a_check_whose_program_is_missing_fails_with_the_reason() {
    let project = Project::new(
        r#"#[paths("src/**")]
check gone {
    run!("no-such-program-citrus")?;
}

"#,
    );
    let (run, code) = project.json(&["run", "gone"]);
    assert_eq!(code, 1, "{run}");
    let target = &run["targets"][0];
    assert_eq!(target["result"], "failed", "{run}");
    assert!(
        target["first_error"]
            .as_str()
            .unwrap_or_default()
            .contains("cannot run no-such-program-citrus"),
        "{run}"
    );
}

#[test]
fn failed_release_resumes_from_the_failed_step() {
    let project = release_project();
    project.write(".fail", "");
    let (failed, code) = project.json(&["release", "start", "app", "--approve"]);
    assert_eq!(code, 1, "{failed}");
    assert_eq!(step(&failed, "build")["state"], "passed");
    assert!(
        step(&failed, "deploy")["first_error"]
            .as_str()
            .unwrap()
            .contains("cluster unreachable")
    );
    fs::remove_file(project.root().join(".fail")).unwrap();
    let id = failed["release"]["id"].as_str().unwrap().to_owned();
    let (resumed, code) = project.json(&["release", "resume", &id, "--approve"]);
    assert_eq!(code, 0, "{resumed}");
    assert_eq!(resumed["release"]["version"], "1.0.0-app");
    let log = String::from_utf8_lossy(&project.citrus(&["release", "log", &id, "--full"]).stdout)
        .into_owned();
    assert_eq!(
        log.lines()
            .filter(|line| *line == "built 1.0.0-app")
            .count(),
        1,
        "build must not repeat: {log}"
    );
}

#[test]
fn interrupted_release_keeps_the_environment_and_recovers() {
    let project = release_project();
    project.write(".slow", "");
    let (started, _) = project.json(&["release", "start", "app", "--approve", "--detach"]);
    let id = started["release"]["id"].as_str().unwrap().to_owned();
    // Wait until deploy runs, then kill the worker's whole process group.
    let deadline = Instant::now() + Duration::from_secs(60);
    let pid = loop {
        let (shown, _) = project.json(&["release", "show", &id]);
        if step(&shown, "deploy")["state"] == "running" {
            break shown["release"]["pid"].as_i64().unwrap();
        }
        assert!(Instant::now() < deadline, "deploy never started: {shown}");
        std::thread::sleep(Duration::from_millis(200));
    };
    // SAFETY: test-only signal to the release worker's process group.
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(300));
    let (shown, code) = project.json(&["release", "show", &id]);
    assert_eq!(shown["release"]["state"], "unknown", "{shown}");
    assert_eq!(code, 3);
    let blocked = project.json(&["release", "start", "app", "--approve"]).0;
    assert!(
        blocked["error"].as_str().unwrap().contains("is held by"),
        "{blocked}"
    );

    fs::remove_file(project.root().join(".slow")).unwrap();
    let (resumed, code) = project.json(&["release", "resume", &id, "--approve"]);
    assert_eq!(code, 0, "{resumed}");
    assert_eq!(step(&resumed, "deploy")["state"], "recovered");
    let log = String::from_utf8_lossy(&project.citrus(&["release", "log", &id, "--full"]).stdout)
        .into_owned();
    assert!(
        log.contains("recovered 1.0.0-app") && !log.contains("deployed 1.0.0-app"),
        "{log}"
    );

    // Abandon frees the environment of a release given up by hand.
    project.write(".slow", "");
    let (started, _) = project.json(&["release", "start", "app", "--approve", "--detach"]);
    let other = started["release"]["id"].as_str().unwrap().to_owned();
    let pid = project.json(&["release", "show", &other]).0["release"]["pid"]
        .as_i64()
        .unwrap();
    unsafe { libc::kill(-(pid as libc::pid_t), libc::SIGKILL) };
    std::thread::sleep(Duration::from_millis(300));
    let (abandoned, _) =
        project.json(&["release", "abandon", &other, "--reason", "checked by hand"]);
    assert_eq!(abandoned["release"]["state"], "abandoned", "{abandoned}");
    fs::remove_file(project.root().join(".slow")).unwrap();
    let (after, _) = project.json(&["release", "start", "app", "--approve"]);
    assert_eq!(after["release"]["state"], "passed", "{after}");
}

#[test]
fn integrate_runs_the_after_merge_hook() {
    let config = r#"
fn main() -> Result<(), String> {
    ci::after_merge("sh -c 'mkdir -p .scratch && echo $0 > .scratch/hook' {before}")?;
    Ok(())
}
"#;
    let project = Project::hrs(config);
    let origin = with_origin(&project);
    let before = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(project.root())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    commit_upstream(&origin, "docs/new.md", "x\n");
    let (merged, code) = project.json(&["integrate", "--no-run"]);
    assert_eq!(code, 0, "{merged}");
    assert_eq!(
        fs::read_to_string(project.root().join(".scratch/hook"))
            .unwrap()
            .trim(),
        before.trim()
    );

    project.write(
        "citrus.hrs",
        r#"fn main() -> Result<(), String> {
    ci::after_merge("false")?;
    Ok(())
}"#,
    );
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "failing hook",
    ]);
    commit_upstream(&origin, "docs/other.md", "y\n");
    let failed = project.json(&["integrate"]).0;
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("after_merge failed"),
        "{failed}"
    );
}

/// The pool tells a build by the `X.Y.Z (<commit>)` texts in its bytes
/// (`pool publish` of a cross build, `pool fetch` checking what it took):
/// there is one at least, and every one names the commit `--version` says.
#[test]
fn the_binary_carries_only_its_own_version() {
    let output = citrus_command()
        .arg("--version")
        .env("CITRUS_NO_PIN", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let Some(version) = text.strip_prefix("citrus ") else {
        panic!("{text}");
    };
    let commit = version.split(['(', ')']).nth(1).unwrap_or_default();
    if commit.len() != 40 {
        return; // not a clean build: no commit to look for
    }
    let bytes = fs::read(env!("CARGO_BIN_EXE_citrus")).unwrap();
    let hex = |c: &u8| c.is_ascii_hexdigit() && !c.is_ascii_uppercase();
    let found: Vec<String> = bytes
        .windows(42)
        .filter(|window| window[0] == b'(' && window[41] == b')' && window[1..41].iter().all(hex))
        .map(|window| String::from_utf8_lossy(&window[1..41]).into_owned())
        .collect();
    assert!(
        found.iter().any(|seen| seen == commit),
        "{version}: {found:?}"
    );
    assert!(
        found.iter().all(|seen| seen == commit),
        "{version}: {found:?}"
    );
}

#[test]
fn version_names_the_source_commit() {
    let output = citrus_command()
        // The machine's pool (~/.config/citrus/pool) is not the tests'.
        .env("CITRUS_POOL", "")
        .arg("--version")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let commit = text
        .trim()
        .rsplit_once(" (")
        .map(|(_, rest)| rest.trim_end_matches(')'))
        .unwrap_or_default();
    assert!(!commit.is_empty() && commit != "unknown", "{text}");
}

#[test]
fn logs_and_state_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let project = Project::new(
        r#"#![logs(".private/logs")]

"#,
    );
    project.write(".gitignore", ".scratch/\n.private/\n");
    project.json(&["run", "ok"]);
    for dir in [".private", ".private/logs", ".git/citrus"] {
        let mode = fs::metadata(project.root().join(dir))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "{dir}");
    }
}

const KUBECTL: &str = r#"#!/bin/sh
release=$(cat .citrus-release 2>/dev/null || echo 1.0.0)
ready=$(cat .citrus-ready 2>/dev/null || echo 1)
cat <<JSON
{"metadata": {"generation": 3, "annotations": {"example.com/release": "$release"}},
 "spec": {"replicas": 1, "template": {"spec": {"containers": [{"name": "api", "image": "registry.example/api@sha256:aaaa"}]}}},
 "status": {"observedGeneration": 3, "readyReplicas": $ready}}
JSON
"#;

#[test]
fn a_release_continues_from_what_the_environment_runs() {
    let project = Project::new("");
    project.declare(
        r#"#[inputs(["src/**"])]
artifact api_image;

#[kubernetes(kubectl = "./kubectl.sh", namespace = "shop")]
#[record(annotation = "example.com/release")]
#[deploy("api", api_image)]
environment prod;

#[environment(prod)]
#[checks(none)]
#[version(initial = "0.1.0")]
release api {
    step deploy(r: Release) {
        run!("true")?;
    }
}

"#,
    );
    project.write("kubectl.sh", KUBECTL);
    let mut perms = fs::metadata(project.root().join("kubectl.sh"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(project.root().join("kubectl.sh"), perms).unwrap();
    // Released by other means: Citrus has no history of it.
    project.write(".citrus-release", "1.4.2");
    project.write(".gitignore", ".scratch/\n.citrus-release\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "release",
    ]);
    let (plan, code) = project.json(&["release", "start", "api", "--dry-run"]);
    assert_eq!(code, 0, "{plan}");
    assert_eq!(plan["dry_run"]["previous"], "1.4.2", "{plan}");
    assert_eq!(plan["dry_run"]["next_version"], "1.4.3", "{plan}");
}

#[test]
fn diff_compares_what_runs_with_what_head_would_build() {
    let project = Project::new("");
    project.declare(
        r#"#[inputs(["src/**"])]
artifact api;

#[kubernetes(kubectl = "./kubectl.sh", namespace = "shop")]
#[record(annotation = "example.com/release", tag_prefix = "v")]
#[deploy("api", api)]
environment prod;

"#,
    );
    project.write("kubectl.sh", KUBECTL);
    let mut perms = fs::metadata(project.root().join("kubectl.sh"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(project.root().join("kubectl.sh"), perms).unwrap();
    project.write(".gitignore", ".scratch/\n.citrus-release\n.citrus-ready\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "deploy config",
    ]);
    project.git(&["tag", "v1.0.0"]);

    let (same, code) = project.json(&["diff", "prod"]);
    assert_eq!(code, 0, "{same}");
    assert_eq!(same["diff"]["found_by"], "tag v1.0.0");
    assert_eq!(same["diff"]["workloads"][0]["change"], "unchanged");
    assert_eq!(
        same["diff"]["workloads"][0]["running_digest"],
        "sha256:aaaa"
    );
    assert_eq!(same["diff"]["actions"], serde_json::json!([]));

    project.write("docs.md", "outside the artifact\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "docs",
    ]);
    assert_eq!(
        project.json(&["diff", "prod"]).0["diff"]["workloads"][0]["change"],
        "unchanged"
    );

    project.write("src/a.txt", "new behaviour\n");
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "change",
    ]);
    let (changed, _) = project.json(&["diff", "prod"]);
    assert_eq!(changed["diff"]["workloads"][0]["change"], "changed");
    assert_eq!(
        changed["diff"]["workloads"][0]["changed_inputs"],
        serde_json::json!(["src/a.txt"])
    );
    assert_eq!(changed["diff"]["actions"].as_array().unwrap().len(), 2);
    let (artifacts, _) = project.json(&["artifacts", "--at", "v1.0.0"]);
    assert_ne!(
        artifacts["artifacts"][0]["key"],
        changed["diff"]["workloads"][0]["desired_key"]
    );

    project.write(".citrus-release", "9.9.9");
    project.write(".citrus-ready", "0");
    let (unknown, _) = project.json(&["diff", "prod"]);
    assert_eq!(unknown["diff"]["workloads"][0]["change"], "unknown");
    assert!(
        unknown["diff"]["actions"][0]
            .as_str()
            .unwrap()
            .contains("not ready"),
        "{unknown}"
    );
}

#[test]
fn artifact_inputs_can_come_from_a_command() {
    let project = Project::new("");
    project.declare(
        r#"#[inputs(cmd!("sh -c 'echo src/a.txt; echo Makefile'"))]
artifact api;

#[kubernetes(kubectl = "./kubectl.sh")]
#[record(annotation = "example.com/release", tag_prefix = "v")]
#[deploy("api", api)]
environment prod;

"#,
    );
    project.write("kubectl.sh", KUBECTL);
    let mut perms = fs::metadata(project.root().join("kubectl.sh"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(project.root().join("kubectl.sh"), perms).unwrap();
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "config",
    ]);
    project.git(&["tag", "v1.0.0"]);
    project.write("other/x", "not an input\n");
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "other",
    ]);
    assert_eq!(
        project.json(&["diff", "prod"]).0["diff"]["workloads"][0]["change"],
        "unchanged"
    );
    project.write("Makefile", &MAKEFILE.replace("echo fine", "echo changed"));
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "make",
    ]);
    let (changed, _) = project.json(&["diff", "prod"]);
    assert_eq!(
        changed["diff"]["workloads"][0]["changed_inputs"],
        serde_json::json!(["Makefile"]),
        "{changed}"
    );
    let text = fs::read_to_string(project.root().join("citrus.ci")).unwrap();
    project.write(
        "citrus.ci",
        &text.replace(
            r#"#[inputs(cmd!("sh -c 'echo src/a.txt; echo Makefile'"))]"#,
            "#[inputs([])]",
        ),
    );
    let error = project.json(&["artifacts"]).0;
    assert!(
        error["error"].as_str().unwrap().contains("#[inputs("),
        "{error}"
    );
}

const FAKE_KUBECTL: &str = r#"#!/usr/bin/env python3
import fcntl, json, os, sys, time
# Rolls run side by side: one kubectl at a time reads and writes the state.
lock = open(".kube/lock", "w")
fcntl.flock(lock, fcntl.LOCK_EX)
state_path = ".kube/state.json"
state = json.load(open(state_path))
args = [a for a in sys.argv[1:]]
# drop global flags
while args and args[0].startswith("--"):
    args = args[2:]
open(".kube/calls", "a").write(" ".join(args) + "\n")
def save():
    json.dump(state, open(state_path, "w"))
verb = args[0]
if verb == "get" and args[1] == "deployment":
    d = state["deployments"][args[2]]
    print(json.dumps({"metadata": {"generation": 1, "annotations": d["annotations"]},
        "spec": {"replicas": 1, "template": {"spec": {"containers": [{"name": args[2], "image": d["image"]}]}}},
        "status": {"observedGeneration": 1, "readyReplicas": 1}}))
elif verb == "get" and args[1] == "cronjob" and "jsonpath={.spec.suspend}" in args:
    print("true" if state["cronjobs"][args[2]]["suspend"] else "false")
elif verb == "get" and args[1] == "cronjob":
    c = state["cronjobs"][args[2]]
    print(json.dumps({"metadata": {"annotations": c["annotations"]},
        "spec": {"jobTemplate": {"spec": {"template": {"spec": {"containers": [{"name": args[2], "image": c["image"]}]}}}}}}))
elif verb == "get" and args[1] == "lease":
    print(state["lease"])
elif verb == "patch":
    kind, name, patch = args[1], args[2], json.loads(args[args.index("-p") + 1])
    target = state["deployments" if kind == "deployment" else "cronjobs"][name]
    if "suspend" in patch.get("spec", {}):
        target["suspend"] = patch["spec"]["suspend"]
    target["annotations"].update(patch.get("metadata", {}).get("annotations", {}))
    spec = patch.get("spec", {})
    pod = spec.get("template", {}).get("spec") or spec.get("jobTemplate", {}).get("spec", {}).get("template", {}).get("spec")
    if pod:
        target["image"] = pod["containers"][0]["image"]
        if kind == "deployment":
            state["lease"] = name + "-new-" + target["image"][-6:]
    save()
elif verb == "rollout":
    if os.environ.get("FAKE_ROLLOUT_SECONDS"):
        fcntl.flock(lock, fcntl.LOCK_UN)
        open(".kube/rollouts", "a").write("start\n")
        time.sleep(float(os.environ["FAKE_ROLLOUT_SECONDS"]))
        open(".kube/rollouts", "a").write("end\n")
    sys.exit(1 if os.path.exists(".kube/fail-rollout") else 0)
elif verb == "create" and "--dry-run=client" in args:
    if "-k" in args:
        # kubectl prints several objects one after another, not a List.
        for item in json.load(open(os.path.join(args[args.index("-k") + 1], "all.json")))["items"]:
            print(json.dumps(item, indent=2))
    else:
        print(open(args[args.index("-f") + 1]).read())
elif verb == "apply":
    manifest = sys.stdin.read()
    try:
        parsed = json.loads(manifest)
    except ValueError:
        parsed = None
    if parsed and parsed.get("kind") == "List":
        state.setdefault("applied", []).append(parsed)
        for item in parsed["items"]:
            if item["kind"] == "Deployment":
                target = state["deployments"][item["metadata"]["name"]]
                target["image"] = item["spec"]["template"]["spec"]["containers"][0]["image"]
                # Like kubectl apply: what the applied set leaves out goes away.
                target["annotations"] = dict(item["metadata"].get("annotations", {}))
                state["lease"] = item["metadata"]["name"] + "-new-" + target["image"][-6:]
    else:
        state["jobs"].append(manifest)
    save()
elif verb == "wait":
    sys.exit(0 if state["jobs"] else 1)
elif verb == "annotate":
    kind, name = args[2].split("/")
    target = state["deployments" if kind == "deployment" else "cronjobs"][name]
    for pair in args[3:]:
        key, value = pair.split("=", 1)
        target["annotations"][key] = value
    save()
else:
    sys.exit("unsupported: " + " ".join(args))
"#;

fn apply_project() -> Project {
    let project = Project::new("");
    project.declare(
        r#"
/// The API image; builds are logged in .kube/builds.
#[inputs("src/**")]
#[build(provider = "command", run = cmd!("sh -c 'echo {{artifact}} >> .kube/builds; echo IMAGE=registry.example/{{artifact}}@sha256:{{key}}'"))]
artifact api;

/// The backup job's image.
#[inputs("other/**")]
#[build(provider = "command", run = cmd!("sh -c 'echo IMAGE=registry.example/{{artifact}}@sha256:{{key}}'"))]
artifact backup;

/// Database migrations, run as a Job.
#[inputs("migrations/**")]
#[build(provider = "command", run = cmd!("sh -c 'echo {{artifact}} >> .kube/builds; echo IMAGE=registry.example/{{artifact}}@sha256:{{key}}'"))]
artifact migrations;

#[kubernetes(kubectl = "./kubectl.py", namespace = "shop")]
#[record(annotation = "example.com/release", tag_prefix = "v")]
#[migrations(artifact = migrations, job = "job.yaml")]
#[deploy("api", api, fence = "api-lease", timeout = 10s, version_env = "APP_VERSION")]
#[deploy("backup", backup, kind = "cronjob", quiesce = true)]
environment prod;
"#,
    );
    project.write(
        "job.yaml",
        "kind: Job\nmetadata: {name: \"{name}\"}\nimage: \"{image}\"\n",
    );
    project.write("migrations/1.sql", "create table t ();\n");
    project.write("kubectl.py", FAKE_KUBECTL);
    let mut perms = fs::metadata(project.root().join("kubectl.py"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(project.root().join("kubectl.py"), perms).unwrap();
    project.write(".gitignore", ".scratch/\n.kube/\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "deploy config",
    ]);
    project.git(&["tag", "v1.0.0"]);
    let state = serde_json::json!({
        "deployments": {"api": {"image": "registry.example/api@sha256:old", "annotations": {"example.com/release": "1.0.0"}}},
        "cronjobs": {"backup": {"image": "registry.example/backup@sha256:old", "annotations": {}, "suspend": false}},
        "lease": "api-old", "jobs": []
    });
    project.write(".kube/state.json", &state.to_string());
    project
}

fn kube_state(project: &Project) -> Value {
    serde_json::from_str(&fs::read_to_string(project.root().join(".kube/state.json")).unwrap())
        .unwrap()
}

#[test]
fn apply_rolls_a_workload_from_its_manifest_with_the_built_image() {
    let project = apply_project();
    project.declare(
        r#"
/// The API image and its manifest.
#[inputs("src/**", "k8s/api.json")]
#[build(provider = "command", run = cmd!("sh -c 'echo IMAGE=registry.example/{{artifact}}@sha256:{{key}}'"))]
artifact web;

#[kubernetes(kubectl = "./kubectl.py", namespace = "shop")]
#[deploy("api", web, manifest = "k8s/api.json", version_env = "APP_VERSION")]
environment staging;
"#,
    );
    // kubectl reads YAML or JSON; the fake one reads JSON.
    project.write(
        "k8s/api.json",
        r#"{"kind": "List", "items": [
  {"kind": "Service", "metadata": {"name": "api"}},
  {"kind": "Deployment", "metadata": {"name": "api"}, "spec": {"template": {"spec": {"initContainers": [{"name": "prepare", "image": "placeholder"}], "containers": [
    {"name": "api", "image": "placeholder", "env": [{"name": "LIMIT", "value": "5"}]}]}}}}
]}"#,
    );
    project.write("src/a.txt", "v2\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "manifest",
    ]);
    let (applied, code) = project.json(&["apply", "staging", "--approve"]);
    assert_eq!(code, 0, "{applied}");
    let state = kube_state(&project);
    let api = &state["deployments"]["api"];
    assert!(
        api["image"]
            .as_str()
            .unwrap()
            .starts_with("registry.example/web@sha256:"),
        "{state}"
    );
    assert!(
        api["annotations"]["citrus.dev/commit"].is_string(),
        "{state}"
    );
    // The whole file was applied: its Service too, the spec's own variables kept.
    let items = &state["applied"][0]["items"];
    assert_eq!(items[0]["kind"], "Service", "{state}");
    let env = &items[1]["spec"]["template"]["spec"]["containers"][0]["env"];
    assert_eq!(env[0]["name"], "LIMIT", "{state}");
    assert_eq!(env[1]["name"], "APP_VERSION", "{state}");
    // An init container of the same image takes the build too.
    let init = &items[1]["spec"]["template"]["spec"]["initContainers"][0]["image"];
    assert!(
        init.as_str()
            .unwrap()
            .starts_with("registry.example/web@sha256:"),
        "{state}"
    );
}

#[test]
fn apply_applies_the_environment_manifests_keeping_what_does_not_roll() {
    let project = apply_project();
    project.declare(
        r#"
#[inputs("src/**")]
#[build(provider = "command", run = cmd!("sh -c 'echo IMAGE=registry.example/{{artifact}}@sha256:{{key}}'"))]
artifact web;

#[inputs("other/**")]
#[build(provider = "command", run = cmd!("sh -c 'echo IMAGE=registry.example/{{artifact}}@sha256:{{key}}'"))]
artifact work;

#[kubernetes(kubectl = "./kubectl.py", namespace = "shop")]
#[manifests("k8s")]
#[deploy("api", web)]
#[deploy("worker", work)]
environment gitops;
"#,
    );
    let deployment = |name: &str| {
        format!(
            r#"{{"kind": "Deployment", "metadata": {{"name": "{name}"}}, "spec": {{"template": {{"spec": {{"containers": [{{"name": "{name}", "image": "registry.example/{name}@sha256:stale-pin"}}]}}}}}}}}"#
        )
    };
    project.write(
        "k8s/all.json",
        &format!(
            r#"{{"kind": "List", "items": [{}, {}]}}"#,
            deployment("api"),
            deployment("worker")
        ),
    );
    project.write("other/w.txt", "1\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "gitops",
    ]);
    let mut state = kube_state(&project);
    state["deployments"]["worker"] =
        serde_json::json!({"image": "registry.example/work@sha256:running", "annotations": {}});
    project.write(".kube/state.json", &state.to_string());
    let (first, code) = project.json(&["apply", "gitops", "--approve"]);
    assert_eq!(code, 0, "{first}");

    // Only the API changes: the worker keeps the image it runs, not the pin.
    project.write("src/a.txt", "v9\n");
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "api only",
    ]);
    project.write(".kube/state.json", &{
        let mut state = kube_state(&project);
        state["applied"] = serde_json::json!([]);
        state.to_string()
    });
    let (applied, code) = project.json(&["apply", "gitops", "--approve"]);
    assert_eq!(code, 0, "{applied}");
    let state = kube_state(&project);
    let items = &state["applied"][0]["items"];
    let image = |index: usize| {
        items[index]["spec"]["template"]["spec"]["containers"][0]["image"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(
        image(0).starts_with("registry.example/web@sha256:"),
        "{state}"
    );
    // Both rolled in the first apply; each kept its records through the
    // other's apply of the whole set.
    for name in ["api", "worker"] {
        assert!(
            state["deployments"][name]["annotations"]["citrus.dev/commit"].is_string(),
            "{state}"
        );
    }
    let worker = image(1);
    assert!(
        worker.starts_with("registry.example/work@sha256:") && !worker.ends_with("stale-pin"),
        "{state}"
    );
}

#[test]
fn an_artifact_builds_alone_once_per_inputs() {
    let project = apply_project();
    project.write("src/a.txt", "v1\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "src",
    ]);
    let (built, code) = project.json(&["artifacts", "--build", "api"]);
    assert_eq!(code, 0, "{built}");
    assert!(
        built["reference"]
            .as_str()
            .unwrap()
            .starts_with("registry.example/api@sha256:"),
        "{built}"
    );
    let (again, _) = project.json(&["artifacts", "--build", "api"]);
    assert_eq!(again["reference"], built["reference"]);
    let builds = fs::read_to_string(project.root().join(".kube/builds")).unwrap();
    assert_eq!(builds.lines().count(), 1, "{builds}");
}

/// A release of migrations alone runs them, rolls nothing and records the
/// commit, so the next apply has nothing to do.
#[test]
fn apply_runs_migrations_that_changed_alone() {
    let project = apply_project();
    project.write("src/a.txt", "v2\n");
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "v2",
    ]);
    let (first, code) = project.json(&["apply", "prod", "--approve", "--unchecked"]);
    assert_eq!(code, 0, "{first}");
    let jobs = kube_state(&project)["jobs"].as_array().unwrap().len();

    project.write("migrations/3.sql", "alter table t;\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "migration",
    ]);
    let head = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(project.root())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let (applied, code) = project.json(&["apply", "prod", "--approve", "--unchecked"]);
    assert_eq!(code, 0, "{applied}");
    let steps: Vec<&str> = applied["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert!(steps.contains(&"migrate"), "{applied}");
    assert!(
        !steps.iter().any(|step| step.starts_with("roll:")),
        "{applied}"
    );
    let state = kube_state(&project);
    assert_eq!(state["jobs"].as_array().unwrap().len(), jobs + 1, "{state}");
    assert_eq!(
        state["deployments"]["api"]["annotations"]["citrus.dev/commit"],
        head.as_str()
    );
    assert_eq!(
        project
            .json(&["apply", "prod", "--approve", "--unchecked"])
            .0["state"],
        "unchanged"
    );
}

#[test]
fn apply_builds_by_key_rolls_by_digest_and_records_the_commit() {
    let project = apply_project();
    project.write("src/a.txt", "v2\n");
    project.write("migrations/2.sql", "alter table t;\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "feature",
    ]);
    let head = String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(project.root())
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();

    assert!(
        project.json(&["apply", "prod"]).0["error"]
            .as_str()
            .unwrap()
            .contains("--approve")
    );
    assert!(
        project
            .json(&["apply", "prod", "--approve", "--plan", "deadbeef"])
            .0["error"]
            .as_str()
            .unwrap()
            .contains("plan changed")
    );
    let plan = project.json(&["diff", "prod"]).0["diff"]["plan_hash"]
        .as_str()
        .unwrap()[..12]
        .to_owned();
    let (applied, code) = project.json(&["apply", "prod", "--approve", "--plan", &plan]);
    assert_eq!(code, 0, "{applied}");
    let steps: Vec<&str> = applied["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        steps,
        [
            "build:api",
            "build:migrations",
            // The unproven check runs while the images build; nothing
            // changes before it passed.
            "gate",
            "quiesce",
            "migrate",
            "roll:api",
            "resume",
            "verify"
        ],
        "{applied}"
    );

    let state = kube_state(&project);
    let api = &state["deployments"]["api"];
    assert!(
        api["image"]
            .as_str()
            .unwrap()
            .starts_with("registry.example/api@sha256:")
    );
    assert_eq!(api["annotations"]["citrus.dev/commit"], head.as_str());
    assert_eq!(state["cronjobs"]["backup"]["suspend"], false);
    assert!(
        state["jobs"][0]
            .as_str()
            .unwrap()
            .contains("registry.example/migrations@sha256:")
    );
    let calls = fs::read_to_string(project.root().join(".kube/calls")).unwrap();
    let suspend = calls.find(r#"{"spec":{"suspend":true}}"#).unwrap();
    let roll = calls.find("patch deployment api").unwrap();
    // The container learns its release (the name apply records).
    assert!(calls.contains(r#""name":"APP_VERSION""#), "{calls}");
    let resume = calls.find(r#"{"spec":{"suspend":false}}"#).unwrap();
    assert!(suspend < roll && roll < resume, "{calls}");

    let (diff, _) = project.json(&["diff", "prod"]);
    assert_eq!(diff["diff"]["found_by"], "annotation citrus.dev/commit");
    assert_eq!(diff["diff"]["workloads"][0]["change"], "unchanged");
    assert_eq!(
        project.json(&["apply", "prod", "--approve"]).0["state"],
        "unchanged"
    );

    // Back to earlier inputs: the image built from them is reused, not rebuilt.
    let builds = fs::read_to_string(project.root().join(".kube/builds"))
        .unwrap()
        .lines()
        .count();
    project.write("src/a.txt", "v3\n");
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "v3",
    ]);
    assert_eq!(project.json(&["apply", "prod", "--approve"]).1, 0);
    project.write("src/a.txt", "v2\n");
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "back to v2",
    ]);
    assert_eq!(project.json(&["apply", "prod", "--approve"]).1, 0);
    let after = fs::read_to_string(project.root().join(".kube/builds"))
        .unwrap()
        .lines()
        .count();
    assert_eq!(after, builds + 1, "only v3 was new");
}

#[test]
fn prepare_proves_and_builds_without_changing_the_environment_and_apply_reuses_both() {
    let project = apply_project();
    project.write("src/a.txt", "v2\n");
    project.write("migrations/2.sql", "alter table t;\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "feature",
    ]);
    let before = kube_state(&project);

    let (prepared, code) = project.json(&["apply", "prod", "--prepare"]);
    assert_eq!(code, 0, "{prepared}");
    assert_eq!(prepared["state"], "prepared", "{prepared}");
    let built: Vec<&str> = prepared["prepared"]["built"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    assert_eq!(built, ["api", "migrations"], "{prepared}");
    assert!(
        !prepared["prepared"]["checks"]
            .as_array()
            .unwrap()
            .is_empty(),
        "the shipped change needed a check: {prepared}"
    );
    // Nothing in the environment changed: no roll, no job, no suspended cronjob.
    assert_eq!(kube_state(&project), before);
    let calls = fs::read_to_string(project.root().join(".kube/calls")).unwrap_or_default();
    assert!(!calls.contains("patch"), "{calls}");
    let builds = fs::read_to_string(project.root().join(".kube/builds"))
        .unwrap()
        .lines()
        .count();

    // Prepared twice: everything is reused.
    let (again, _) = project.json(&["apply", "prod", "--prepare"]);
    assert!(
        again["prepared"]["built"].as_array().unwrap().is_empty(),
        "{again}"
    );
    assert!(
        again["prepared"]["checks"].as_array().unwrap().is_empty(),
        "{again}"
    );

    // The apply of the same commit builds nothing and has no gate left to wait for.
    let (applied, code) = project.json(&["apply", "prod", "--approve"]);
    assert_eq!(code, 0, "{applied}");
    let steps: Vec<&str> = applied["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert!(!steps.contains(&"gate"), "{applied}");
    assert_eq!(
        fs::read_to_string(project.root().join(".kube/builds"))
            .unwrap()
            .lines()
            .count(),
        builds,
        "the apply reused the prepared builds"
    );
    assert!(
        kube_state(&project)["deployments"]["api"]["image"]
            .as_str()
            .unwrap()
            .starts_with("registry.example/api@sha256:")
    );
    assert_eq!(
        project.json(&["apply", "prod", "--prepare"]).0["state"],
        "unchanged"
    );

    // A prepare builds from a commit.
    project.write("src/a.txt", "v3\n");
    let (dirty, code) = project.json(&["apply", "prod", "--prepare"]);
    assert_ne!(code, 0);
    assert!(
        dirty["error"].as_str().unwrap().contains("commit"),
        "{dirty}"
    );
}

#[test]
fn a_gate_proves_its_profiles_one_run_after_another() {
    let project = apply_project();
    project.declare(
        r#"
profile fast;
profile e2e;

#[profile(fast)]
#[paths("src/**")]
check fast_one {
    run!("sh -c 'sleep 1; echo fast-end >> .kube/order'")?;
}

#[profile(e2e)]
#[paths("src/**")]
check e2e_one {
    run!("sh -c 'echo e2e-start >> .kube/order'")?;
}

#[paths("src/**")]
check both {
    run!("sh -c 'echo ran >> .kube/both'")?;
}

#[gate(profiles = ["fast", "e2e"])]
#[kubernetes(kubectl = "./kubectl.py", namespace = "shop")]
#[record(annotation = "example.com/release", tag_prefix = "v")]
#[deploy("api", api)]
environment gated;
"#,
    );
    project.write("src/a.txt", "v2\n");
    project.commit("feature");
    let (prepared, code) = project.json(&["apply", "gated", "--prepare"]);
    assert_eq!(code, 0, "{prepared}");
    // The e2e run started after the fast one was over, not beside it.
    assert_eq!(
        fs::read_to_string(project.root().join(".kube/order")).unwrap(),
        "fast-end\ne2e-start\n"
    );
    // A check of both profiles ran once: the second run reused the first's pass.
    assert_eq!(
        fs::read_to_string(project.root().join(".kube/both"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let checks = prepared["prepared"]["checks"].as_array().unwrap();
    assert!(checks.iter().any(|name| name == "e2e-one"), "{prepared}");
}

/// Two images and a slow check of the same change, for `apply --prepare`.
fn prepare_side_by_side_project(check: &str) -> Project {
    let project = apply_project();
    project.declare(&format!(
        r#"
/// The web image.
#[inputs("src/**")]
#[build(provider = "command", run = cmd!("sh -c 'echo {{{{artifact}}}}-start >> .kube/order; sleep 1; echo {{{{artifact}}}}-end >> .kube/order; echo IMAGE=registry.example/{{{{artifact}}}}@sha256:{{{{key}}}}'"))]
artifact web;

/// The worker image.
#[inputs("src/**")]
#[build(provider = "command", run = cmd!("sh -c 'echo {{{{artifact}}}}-start >> .kube/order; sleep 1; echo {{{{artifact}}}}-end >> .kube/order; echo IMAGE=registry.example/{{{{artifact}}}}@sha256:{{{{key}}}}'"))]
artifact worker;

#[paths("src/**")]
check slow_gate {{
    run!("{check}")?;
}}

#[kubernetes(kubectl = "./kubectl.py", namespace = "shop")]
#[record(annotation = "example.com/release", tag_prefix = "v")]
#[deploy("web", web)]
#[deploy("worker", worker)]
environment pair;
"#
    ));
    let mut state = kube_state(&project);
    for workload in ["web", "worker"] {
        state["deployments"][workload] = serde_json::json!({"image": format!("registry.example/{workload}@sha256:old"), "annotations": {"example.com/release": "1.0.0"}});
    }
    project.write(".kube/state.json", &state.to_string());
    project.write("src/a.txt", "v2\n");
    project.commit("feature");
    project
}

#[test]
fn prepare_builds_its_images_side_by_side_while_the_checks_run() {
    let project = prepare_side_by_side_project("sh -c 'sleep 3; echo checks-end >> .kube/order'");
    let (prepared, code) = project.json(&["apply", "pair", "--prepare"]);
    assert_eq!(code, 0, "{prepared}");
    let order = fs::read_to_string(project.root().join(".kube/order")).unwrap();
    let lines: Vec<&str> = order.lines().collect();
    let at = |line: &str| lines.iter().position(|item| *item == line).unwrap();
    // Both builds started before either was over, and before the checks were.
    for start in ["web-start", "worker-start"] {
        for end in ["web-end", "worker-end", "checks-end"] {
            assert!(at(start) < at(end), "{order}");
        }
    }
    let mut built: Vec<&str> = prepared["prepared"]["built"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap())
        .collect();
    built.sort();
    assert_eq!(built, ["web", "worker"], "{prepared}");
    let checks = prepared["prepared"]["checks"].as_array().unwrap();
    assert!(checks.iter().any(|name| name == "slow-gate"), "{prepared}");
    let artifacts = prepared["prepared"]["artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 2, "{prepared}");
}

#[test]
fn prepare_fails_when_its_checks_fail_though_the_builds_ran() {
    let project = prepare_side_by_side_project("sh -c 'sleep 1; exit 1'");
    let (prepared, code) = project.json(&["apply", "pair", "--prepare"]);
    assert_ne!(code, 0, "{prepared}");
    // The builds that ran beside the checks finished (and stay cached by their key).
    let order = fs::read_to_string(project.root().join(".kube/order")).unwrap();
    assert!(
        order.contains("web-end") && order.contains("worker-end"),
        "{order}"
    );
    // Nothing in the environment changed.
    assert!(
        kube_state(&project)["deployments"]["web"]["image"]
            .as_str()
            .unwrap()
            .ends_with("@sha256:old")
    );
}

#[test]
fn local_runs_of_one_checkout_take_turns() {
    let project = Project::new(
        r#"
#[paths("one/*")]
check first {
    run!("sh -c 'echo first-start >> order; sleep 2; echo first-end >> order'")?;
}

#[paths("two/*")]
check second {
    run!("sh -c 'echo second-start >> order; echo second-end >> order'")?;
}
"#,
    );
    project.write(".gitignore", ".scratch/\norder\n");
    project.commit("ignore order");
    let (first, _) = project.json(&["run", "--local", "--detach", "first"]);
    std::thread::sleep(std::time::Duration::from_millis(500));
    let (second, _) = project.json(&["run", "--local", "--detach", "second"]);
    for run in [&first, &second] {
        let id = run["run"]["id"].as_str().unwrap();
        assert_eq!(project.json(&["wait", id]).1, 0, "{run}");
    }
    assert_eq!(
        fs::read_to_string(project.root().join("order")).unwrap(),
        "first-start\nfirst-end\nsecond-start\nsecond-end\n"
    );
}

#[test]
fn apply_rolls_its_workloads_side_by_side() {
    let project = apply_project();
    project.declare(
        r#"
/// The web image.
#[inputs("web/**")]
#[build(provider = "command", run = cmd!("sh -c 'echo IMAGE=registry.example/{{artifact}}@sha256:{{key}}'"))]
artifact web;

#[kubernetes(kubectl = "./kubectl.py", namespace = "shop")]
#[record(annotation = "example.com/release", tag_prefix = "v")]
#[deploy("api", api, timeout = 10s)]
#[deploy("web", web, timeout = 10s)]
#[checks(none)]
environment two;
"#,
    );
    let mut state = kube_state(&project);
    state["deployments"]["web"] = serde_json::json!({"image": "registry.example/web@sha256:old", "annotations": {"example.com/release": "1.0.0"}});
    project.write(".kube/state.json", &state.to_string());
    project.write("src/a.txt", "v2\n");
    project.write("web/index.html", "v2\n");
    project.commit("both change");
    // Without the environment of the Citrus running the tests: a pool
    // executor's CITRUS_BIN would answer instead of the build under test.
    let output = citrus_command()
        .args(["apply", "two", "--approve", "--json"])
        .current_dir(project.root())
        .env("FAKE_ROLLOUT_SECONDS", "1")
        .output()
        .unwrap();
    let applied: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{applied}");
    // Both rollouts were waited for at once.
    assert_eq!(
        fs::read_to_string(project.root().join(".kube/rollouts")).unwrap(),
        "start\nstart\nend\nend\n"
    );
    let state = kube_state(&project);
    for workload in ["api", "web"] {
        assert!(
            state["deployments"][workload]["image"]
                .as_str()
                .unwrap()
                .contains(&format!("registry.example/{workload}@sha256:")),
            "{state}"
        );
        assert_ne!(
            state["deployments"][workload]["image"],
            format!("registry.example/{workload}@sha256:old")
        );
    }
    assert_eq!(applied["release"]["state"], "passed", "{applied}");
}

#[test]
fn a_failed_apply_resumes_quiesced_work_and_frees_the_environment() {
    let project = apply_project();
    project.write("src/a.txt", "v2\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "feature",
    ]);
    project.write(".kube/fail-rollout", "");
    let (failed, code) = project.json(&["apply", "prod", "--approve"]);
    assert_eq!(code, 1, "{failed}");
    assert_eq!(step(&failed, "roll:api")["state"], "failed");
    assert_eq!(
        kube_state(&project)["cronjobs"]["backup"]["suspend"],
        false,
        "cronjob must not stay suspended"
    );
    fs::remove_file(project.root().join(".kube/fail-rollout")).unwrap();
    let id = failed["release"]["id"].as_str().unwrap().to_owned();
    let (resumed, code) = project.json(&["release", "resume", &id, "--approve"]);
    assert_eq!(code, 0, "{resumed}");
    assert_eq!(step(&resumed, "build:api")["state"], "passed");
}

/// A pull that fails `.kube/pull-failures` times (counting down), hangs while
/// `.kube/pull-hangs` exists, and logs each attempt beside kubectl's calls.
const FAKE_PULL: &str = r#"#!/bin/sh
echo "pull $1" >> .kube/calls
if [ -e .kube/pull-hangs ]; then sleep 30; fi
left=$(cat .kube/pull-failures 2>/dev/null || echo 0)
if [ "$left" -gt 0 ]; then
    echo $((left - 1)) > .kube/pull-failures
    echo "TLS handshake timeout" >&2
    exit 1
fi
"#;

/// `apply_project` with `#[prepull(…)]` and a feature commit to roll out.
fn prepull_project(prepull: &str) -> Project {
    let project = apply_project();
    let text = fs::read_to_string(project.root().join("citrus.ci")).unwrap();
    project.write(
        "citrus.ci",
        &text.replace(
            "environment prod;",
            &format!("{prepull}\nenvironment prod;"),
        ),
    );
    project.write("pull.sh", FAKE_PULL);
    let mut perms = fs::metadata(project.root().join("pull.sh"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(project.root().join("pull.sh"), perms).unwrap();
    project.write("src/a.txt", "v2\n");
    project.write("migrations/2.sql", "alter table t;\n");
    project.commit("feature with prepull");
    project
}

#[test]
fn apply_pulls_the_new_images_with_retries_before_anything_changes() {
    let project = prepull_project(
        r#"#[prepull(cmd!("./pull.sh {{image}}"), attempts = 3, timeout = 20s, pause = 0s)]"#,
    );
    project.write(".kube/pull-failures", "2");
    let (applied, code) = project.json(&["apply", "prod", "--approve"]);
    assert_eq!(code, 0, "{applied}");
    let steps: Vec<&str> = applied["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        steps,
        [
            "build:api",
            "build:migrations",
            "gate",
            "pull",
            "quiesce",
            "migrate",
            "roll:api",
            "resume",
            "verify"
        ],
        "{applied}"
    );
    let calls = fs::read_to_string(project.root().join(".kube/calls")).unwrap();
    let pulls: Vec<&str> = calls
        .lines()
        .filter(|line| line.starts_with("pull "))
        .collect();
    // Two failures, then the api image; then the migrations image at once.
    assert_eq!(pulls.len(), 4, "{calls}");
    assert!(
        pulls[..3]
            .iter()
            .all(|line| line.contains("registry.example/api@sha256:")),
        "{calls}"
    );
    assert!(
        pulls[3].contains("registry.example/migrations@sha256:"),
        "{calls}"
    );
    let last_pull = calls.rfind("pull ").unwrap();
    assert!(
        last_pull < calls.find(r#"{"spec":{"suspend":true}}"#).unwrap()
            && last_pull < calls.find("patch deployment api").unwrap(),
        "every pull comes before the first change: {calls}"
    );
    assert!(
        kube_state(&project)["deployments"]["api"]["image"]
            .as_str()
            .unwrap()
            .starts_with("registry.example/api@sha256:")
    );
}

#[test]
fn an_image_that_cannot_be_pulled_fails_the_apply_with_the_environment_untouched() {
    let project = prepull_project(
        r#"#[prepull(cmd!("./pull.sh {{image}}"), attempts = 2, timeout = 1s, pause = 0s)]"#,
    );
    // Each attempt hangs and is stopped after its second.
    project.write(".kube/pull-hangs", "");
    let begun = Instant::now();
    let (failed, code) = project.json(&["apply", "prod", "--approve"]);
    assert_eq!(code, 1, "{failed}");
    assert!(
        begun.elapsed() < Duration::from_secs(25),
        "attempts were not stopped"
    );
    assert_eq!(step(&failed, "pull")["state"], "failed", "{failed}");
    for later in ["quiesce", "migrate", "roll:api"] {
        assert_ne!(step(&failed, later)["state"], "passed", "{failed}");
    }
    let calls = fs::read_to_string(project.root().join(".kube/calls")).unwrap();
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("pull "))
            .count(),
        2,
        "{calls}"
    );
    let state = kube_state(&project);
    assert_eq!(
        state["deployments"]["api"]["image"], "registry.example/api@sha256:old",
        "the running workload keeps its image"
    );
    assert_eq!(state["cronjobs"]["backup"]["suspend"], false);
    assert_eq!(state["jobs"], serde_json::json!([]), "no migration ran");

    // The registry answers again: resume pulls and rolls out.
    fs::remove_file(project.root().join(".kube/pull-hangs")).unwrap();
    let id = failed["release"]["id"].as_str().unwrap().to_owned();
    let (resumed, code) = project.json(&["release", "resume", &id, "--approve"]);
    assert_eq!(code, 0, "{resumed}");
    assert_eq!(step(&resumed, "pull")["state"], "passed");
    assert_eq!(step(&resumed, "roll:api")["state"], "passed");
}

#[test]
fn a_prepull_command_must_name_the_image() {
    let project = prepull_project(r#"#[prepull(cmd!("./pull.sh"))]"#);
    let (checked, code) = project.json(&["migrate"]);
    assert_ne!(code, 0, "{checked}");
    assert!(checked.to_string().contains("{{image}}"), "{checked}");
}

#[test]
fn a_worker_that_dies_without_a_result_does_not_hang_wait() {
    // The worker of this release has no unit to run and exits at once.
    let project = release_project();
    project.write(
        "citrus.hrs",
        &RELEASES.replace(r#""The test app.", "proven""#, r#""The test app.", "none""#),
    );
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qam",
        "gate off",
    ]);
    let (started, _) = project.json(&["release", "start", "app", "--approve", "--detach"]);
    let id = started["release"]["id"].as_str().unwrap().to_owned();
    project.write("citrus.hrs", "fn main() {}");
    let begun = Instant::now();
    let (waited, _) = project.json(&["release", "wait", &id]);
    assert!(
        begun.elapsed() < Duration::from_secs(20),
        "wait hung: {waited}"
    );
}

#[test]
fn an_identical_image_is_recorded_without_touching_the_pod_template() {
    let project = apply_project();
    // A change in the artifact's inputs whose build yields the image already running.
    project.write("src/a.txt", "v2\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "feature",
    ]);
    let key = project.json(&["diff", "prod"]).0["diff"]["workloads"][0]["desired_key"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut state = kube_state(&project);
    state["deployments"]["api"]["image"] =
        Value::String(format!("registry.example/api@sha256:{key}"));
    project.write(".kube/state.json", &state.to_string());
    let (applied, code) = project.json(&["apply", "prod", "--approve", "--unchecked"]);
    assert_eq!(code, 0, "{applied}");
    let calls = fs::read_to_string(project.root().join(".kube/calls")).unwrap();
    let patch = calls
        .lines()
        .find(|line| line.starts_with("patch deployment api"))
        .unwrap();
    assert!(!patch.contains("template"), "{patch}");
}

fn ci_project(source: &str) -> Project {
    let project = Project::new("");
    project.write("citrus.ci", source);
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "citrus.ci",
    ]);
    project
}

const BODY_FIXTURE: &str = r#"
fn main() -> Result<(), String> {
    ci::project_string("main", "main")?;
    let a = ci::check("check-a")?;
    ci::paths(a, vec!["src/a.txt".to_string()])?;
    ci::body(a, "a.hrs", 5)?;
    let b = ci::check("check-b")?;
    ci::paths(b, vec!["src/b.txt".to_string()])?;
    ci::body(b, "b.hrs", 5)?;
    let prepare = ci::task("prepare")?;
    ci::argv(prepare, "command", vec!["mkdir".to_string(), "-p".to_string(), "out".to_string()], vec![])?;
    ci::argv(prepare, "command", vec!["cp".to_string(), "ready.txt".to_string(), "out/copied.txt".to_string()], vec![])?;
    Ok(())
}
"#;

fn body_project() -> Project {
    let project = Project::hrs(BODY_FIXTURE);
    for name in ["a", "b"] {
        project.write(
            &format!("{name}.hrs"),
            &format!(
                r#"
fn main() -> Result<(), String> {{
    let text = ci::read("src/{name}.txt")?;
    if text.contains("ok") {{
        Ok(())
    }} else {{
        Err("src/{name}.txt is not ok".to_string())
    }}
}}
"#
            ),
        );
    }
    project.commit("Hrust bodies");
    project
}

#[test]
fn hrust_checks_run_their_steps_and_are_reused() {
    let project = body_project();
    project.write("src/a.txt", "ok\n");
    project.write("src/b.txt", "bad\n");
    let (run, code) = project.json(&["run", "check-a", "check-b"]);
    assert_eq!(code, 1, "{run}");
    assert_eq!(target(&run, "check-a")["result"], "passed");
    assert!(
        target(&run, "check-b")["first_error"]
            .as_str()
            .unwrap()
            .contains("src/b.txt is not ok"),
        "{run}"
    );
    let (again, _) = project.json(&["run", "check-a"]);
    assert_eq!(target(&again, "check-a")["result"], "reused");

    // Changing what a check runs, here a function it calls, invalidates its earlier pass.
    let body = fs::read_to_string(project.root().join("a.hrs")).unwrap();
    project.write(
        "a.hrs",
        &body.replace("text.contains", "text.trim().contains"),
    );
    let (changed, _) = project.json(&["run", "check-a"]);
    assert_eq!(target(&changed, "check-a")["result"], "passed", "{changed}");

    let (checked, code) = project.json(&["check"]);
    assert_eq!(code, 0, "{checked}");
    assert_eq!(checked["checks"], 2);
    assert_eq!(checked["tasks"], 1);
}

#[test]
fn a_shell_brace_in_a_string_explains_interpolation() {
    let project = ci_project(
        "#![citrus(2)]\n#[paths(\"src/**\")]\ncheck x {\n    run!(\"sh -c 'a || { b; }'\")?;\n}\n",
    );
    let message = project.json(&["migrate"]).0["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(message.contains("write `{{`"), "{message}");
}

#[test]
fn shell_syntax_in_run_is_refused_where_it_is_written() {
    // `run!` starts a program: `&&` would be an operand of `mkdir`.
    let project = ci_project(
        "#![citrus(2)]\n#[paths(\"src/**\")]\ncheck x {\n    run!(\"mkdir -p a && cp -R b c\")?;\n}\n",
    );
    let message = project.json(&["migrate"]).0["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        message.contains("`&&` is shell syntax") && message.contains("sh -c"),
        "{message}"
    );
    // Wrapped in a shell, or only quoted, or a `find -exec` terminator: fine.
    let fine = ci_project(
        "#![citrus(2)]\n#[paths(\"src/**\")]\ncheck x {\n    run!(\"sh -c 'mkdir -p a && cp -R b c'\")?;\n    run!(\"grep -E 'a|b' f\")?;\n    run!(\"find . -exec echo x ;\")?;\n}\n",
    );
    let (answer, _) = fine.json(&["status"]);
    assert!(answer.get("error").is_none(), "{answer}");
}

#[test]
fn an_error_in_citrus_ci_points_at_the_line() {
    let project = ci_project(
        "#![citrus(2)]\n#[paths(\"src/**\")]\ncheck x {\n    run!(\"make x\")?;\n}\n#[pths(\"src/**\")]\ncheck y {\n    run!(\"make y\")?;\n}\n",
    );
    let (error, code) = project.json(&["migrate"]);
    assert_ne!(code, 0);
    let message = error["error"].as_str().unwrap();
    assert!(
        message.contains("citrus.ci:6:1") && message.contains("did you mean `#[paths]`?"),
        "{message}"
    );
}

#[test]
fn tasks_run_built_in_steps_without_a_shell() {
    let project = body_project();
    project.write("ready.txt", "hello\n");
    let (done, code) = project.json(&["do", "prepare"]);
    assert_eq!(code, 0, "{done}");
    assert_eq!(
        fs::read_to_string(project.root().join("out/copied.txt")).unwrap(),
        "hello\n"
    );
    fs::remove_file(project.root().join("ready.txt")).unwrap();
    let (failed, code) = project.json(&["do", "prepare"]);
    assert_eq!(code, 1);
    assert_eq!(failed["source"], "citrus.hrs:1");
    assert!(
        project.json(&["do", "prepar"]).0["error"]
            .as_str()
            .unwrap()
            .contains("did you mean prepare")
    );
}

#[test]
fn doctor_flags_a_leftover_toml_configuration() {
    let project = body_project();

    project.write("citrus.toml", "[run]\n");
    let (doctor, _) = project.json(&["doctor"]);
    let warn = doctor["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|finding| finding["check"] == "citrus.toml")
        .unwrap();
    assert_eq!(warn["status"], "warn", "{doctor}");
}

#[test]
fn an_edited_declaration_selects_its_check() {
    let source = r#"
fn main() -> Result<(), String> {
    ci::project_string("main", "main")?;
    let fail = ci::check("fail")?;
    ci::paths(fail, vec!["other/*".to_string()])?;
    ci::command(fail, "make fail")?;
    Ok(())
}
"#;
    let project = Project::hrs(source);
    project.git(&["checkout", "-q", "-b", "feature"]);
    project.write("citrus.hrs", &source.replace("make fail", "make plain"));
    project.commit("fail runs plain now");
    let (plan, _) = project.json(&["plan"]);
    assert_eq!(
        plan["plan"]["targets"],
        serde_json::json!(["fail"]),
        "{plan}"
    );
    assert_eq!(plan["plan"]["unmapped"], serde_json::json!([]), "{plan}");

    // A guide change has no impact on the declared check.
    project.extend_hrs(
        r#"    ci::guide_command("misc", "make deploy", "ship it")?;
"#,
    );
    project.commit("catalog");
    let (plan, _) = project.json(&["plan", "--base", "HEAD~1"]);
    assert_eq!(plan["plan"]["targets"], serde_json::json!([]), "{plan}");
    assert_eq!(plan["plan"]["mapped"][0][1], "config", "{plan}");
}

#[test]
fn project_tools_read_the_declared_checks() {
    let project = Project::new(
        r#"#![runner(cmd!("sh remote.sh"))]

#[paths("web/**")]
#[meta(linux = true, snapshot = ["assets"])]
check e2e {
    run!("make plain")?;
}

"#,
    );
    project.write("remote.sh", "mkdir -p .scratch && cp \"$CITRUS_CHECKS\" .scratch/checks.json\necho 'CITRUS_TARGET target=e2e status=PASS exit=0'\n");
    project.commit("runner");
    project.write("web/x", "x\n");
    let (run, code) = project.json(&["run", "--remote"]);
    assert_eq!(code, 0, "{run}");
    let checks: Value = serde_json::from_str(
        &fs::read_to_string(project.root().join(".scratch/checks.json")).unwrap(),
    )
    .unwrap();
    let e2e = checks["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|check| check["target"] == "e2e")
        .unwrap();
    assert_eq!(e2e["meta"]["linux"], true);
    assert_eq!(
        e2e["declaration"]["run"],
        serde_json::json!([["run", "make", "plain"]])
    );
    assert_eq!(checks["files"], serde_json::json!(["citrus.hrs"]));
    let (targets, _) = project.json(&["targets"]);
    assert!(
        targets["targets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["source"]
                .as_str()
                .is_some_and(|source| source.starts_with("citrus.hrs:"))),
        "{targets}"
    );
}

#[test]
fn an_artifact_ignores_dockerfile_stages_it_is_not_built_from() {
    let project = Project::new(
        r#"#[inputs(["Dockerfile"])]
#[dockerfile("Dockerfile", target = "api")]
artifact api;

"#,
    );
    let dockerfile = "ARG V=1\nFROM a AS build\nRUN make\nFROM b AS other\nRUN other\nFROM c AS api\nCOPY --from=build /x /x\n";
    project.write("Dockerfile", dockerfile);
    project.commit("dockerfile");
    let key = |project: &Project| project.json(&["artifacts"]).0["artifacts"][0]["key"].clone();
    let before = key(&project);
    project.write(
        "Dockerfile",
        &dockerfile.replace("RUN other", "RUN changed"),
    );
    project.commit("other stage");
    assert_eq!(
        key(&project),
        before,
        "another stage must not change the key"
    );
    project.write(
        "Dockerfile",
        &dockerfile.replace("RUN make", "RUN make all"),
    );
    project.commit("build stage");
    assert_ne!(
        key(&project),
        before,
        "a stage the target copies from must change the key"
    );
}

#[test]
fn release_steps_run_built_in_actions_with_a_version_given_by_hand() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    ci::environment("web", "null")?;
    let unit = ci::release("site", "web", "", "none")?;
    let step = ci::step(unit, "build", false)?;
    ci::step_command(step, "mkdir -p out")?;
    ci::step_command(step, "cp src/a.txt out/{version}.txt")?;
    ci::step_body(step, "verify-links.hrs", 5)?;
    Ok(())
}
"#,
    );
    project.write(
        "verify-links.hrs",
        r#"
fn main() -> Result<(), String> {
    let commit = ci::var("CITRUS_RELEASE_COMMIT")?;
    assert_eq!(commit, ci::arg("commit")?);
    assert!(!ci::var("CITRUS_BIN")?.is_empty());
    let text = ci::read("README.md")?;
    if text.contains("src/missing.txt") {
        ci::read("src/missing.txt")?;
    }
    Ok(())
}
"#,
    );
    project.write(".gitignore", ".scratch/\nout/\n");
    project.write("README.md", "[source](src/a.txt)\n");
    project.commit("site");
    let refused = project.json(&["release", "start", "site"]).0;
    assert!(
        refused["error"].as_str().unwrap().contains("--version"),
        "{refused}"
    );
    let (released, code) = project.json(&["release", "start", "site", "--version", "2.0.0"]);
    assert_eq!(code, 0, "{released}");
    assert_eq!(released["release"]["version"], "2.0.0", "{released}");
    assert!(project.root().join("out/2.0.0.txt").exists());

    project.write("README.md", "[gone](src/missing.txt)\n");
    project.commit("broken link");
    let (failed, code) = project.json(&["release", "start", "site", "--version", "2.0.1"]);
    assert_eq!(code, 1, "{failed}");
    assert!(
        step(&failed, "build")["first_error"]
            .as_str()
            .unwrap()
            .contains("src/missing.txt"),
        "{failed}"
    );
}

#[test]
fn a_cargo_closure_keeps_a_rust_check_reused_while_unrelated_crates_change() {
    let project = Project::new(
        r#"#[paths("crates/app/**")]
#[reads(std::paths::cargo("app"))]
check test_app {
    run!("make ok")?;
}

"#,
    );
    project.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    project.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\n[dependencies]\nlib = { path = \"../lib\" }\n",
    );
    project.write("crates/app/src/main.rs", "fn main() {}\n");
    project.write("crates/lib/Cargo.toml", "[package]\nname = \"lib\"\n");
    project.write("crates/lib/src/lib.rs", "\n");
    project.write("crates/other/Cargo.toml", "[package]\nname = \"other\"\n");
    project.write("crates/other/src/lib.rs", "\n");
    project.commit("crates");
    assert_eq!(
        target(&project.json(&["run", "test-app"]).0, "test-app")["result"],
        "passed"
    );
    project.write("crates/other/src/lib.rs", "// unrelated\n");
    let (again, _) = project.json(&["run", "test-app"]);
    assert_eq!(target(&again, "test-app")["result"], "reused", "{again}");
    project.write("crates/lib/src/lib.rs", "// a dependency changed\n");
    let (changed, _) = project.json(&["run", "test-app"]);
    assert_eq!(
        target(&changed, "test-app")["result"],
        "passed",
        "{changed}"
    );
}

#[test]
fn an_artifact_key_takes_only_the_lock_entries_its_crates_reach() {
    let project = Project::new(
        r#"#[inputs(std::paths::cargo("app") + ["Cargo.lock", "Dockerfile"])]
artifact app;

#[inputs(["Cargo.lock"])]
artifact whole;

"#,
    );
    let lock = |tool_dependencies: &str| {
        format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"serde\"]\n\n\
             [[package]]\nname = \"tool\"\nversion = \"0.1.0\"\ndependencies = [{tool_dependencies}]\n\n\
             [[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"extra\"\nversion = \"1.0.0\"\n"
        )
    };
    project.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    project.write("Dockerfile", "FROM scratch\n");
    project.write("crates/app/Cargo.toml", "[package]\nname = \"app\"\n");
    project.write("crates/app/src/main.rs", "fn main() {}\n");
    project.write("crates/tool/Cargo.toml", "[package]\nname = \"tool\"\n");
    project.write("crates/tool/src/main.rs", "fn main() {}\n");
    project.write("Cargo.lock", &lock("\"serde\""));
    project.commit("workspace");
    let keys = |project: &Project| {
        let (artifacts, _) = project.json(&["artifacts"]);
        artifacts["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["artifact"].as_str().unwrap().to_owned(),
                    row["key"].clone(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = keys(&project);

    // Another crate gains a (dev-)dependency and a source change: the lock and
    // that crate change, the app's image does not.
    project.write("Cargo.lock", &lock("\"serde\", \"extra\""));
    project.write(
        "crates/tool/Cargo.toml",
        "[package]\nname = \"tool\"\n[dev-dependencies]\nextra = \"1\"\n",
    );
    project.write("crates/tool/src/main.rs", "fn main() { /* tool */ }\n");
    project.commit("tool depends on extra");
    let after = keys(&project);
    assert_eq!(after["app"], before["app"], "{after:?}");
    assert_ne!(
        after["whole"], before["whole"],
        "no closure: the whole lock counts"
    );

    // A package the app reaches changes in the lock: its key changes.
    project.write(
        "Cargo.lock",
        &lock("\"serde\", \"extra\"").replace(
            "name = \"serde\"\nversion = \"1.0.0\"",
            "name = \"serde\"\nversion = \"1.0.1\"",
        ),
    );
    project.commit("serde bumped");
    assert_ne!(keys(&project)["app"], after["app"]);
    let (old, _) = project.json(&["artifacts", "--at", "HEAD~1"]);
    assert_eq!(old["artifacts"][0]["key"], after["app"], "{old}");
}

/// The lock entries an image is keyed by, as `cargo` writes them: every kind of
/// dependency a build can compile (normal, build, proc-macro, any target, an
/// optional one turned on by another package) is an edge of the lock graph, so
/// a new version of any package an image reaches changes its key, and a new
/// version of a package only another crate reaches does not. Two images built
/// in one Cargo run (`cargo_lock` of the other side) share their lock packages.
#[test]
fn an_image_key_follows_every_lock_package_its_build_reaches() {
    let project = Project::new(
        r#"#[inputs(std::paths::cargo("backend") + std::paths::cargo_lock("userbot") + ["Dockerfile"])]
artifact backend_image;

#[inputs(std::paths::cargo("userbot") + std::paths::cargo_lock("backend") + ["Dockerfile"])]
artifact userbot_image;

#[inputs(std::paths::cargo("backend") + ["Dockerfile"])]
artifact backend_alone;

"#,
    );
    project.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    project.write("Dockerfile", "FROM scratch\n");
    let member = |name: &str, manifest: &str| {
        project.write(
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{manifest}"),
        );
        project.write(&format!("crates/{name}/src/lib.rs"), "\n");
    };
    member(
        "backend",
        "[dependencies]\nshared = { path = \"../shared\" }\ntokio = \"1\"\nserde = \"1\"\n\
         [build-dependencies]\ncc = \"1\"\n[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
    );
    member(
        "userbot",
        "[dependencies]\nshared = { path = \"../shared\", features = [\"extra\"] }\ntokio = \"1\"\nonlyuser = \"1\"\n",
    );
    member(
        "shared",
        "[dependencies]\nzstd = { version = \"0.13\", optional = true }\n[features]\nextra = [\"dep:zstd\"]\n",
    );
    member("ffi", "[dev-dependencies]\ned25519 = \"2\"\n");
    // As cargo writes it: one entry per package, its dependencies whatever their kind.
    let registry = |name: &str, version: &str, deps: &[&str]| {
        let deps = if deps.is_empty() {
            String::new()
        } else {
            format!(
                "dependencies = [\n{}]\n",
                deps.iter()
                    .map(|dep| format!(" \"{dep}\",\n"))
                    .collect::<String>()
            )
        };
        format!(
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n\
             source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
             checksum = \"{name}-{version}\"\n{deps}"
        )
    };
    let path = |name: &str, deps: &[&str]| {
        format!(
            "\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\ndependencies = [\n{}]\n",
            deps.iter()
                .map(|dep| format!(" \"{dep}\",\n"))
                .collect::<String>()
        )
    };
    let lock = |bumped: &str| {
        let version = |name: &str, base: &str| {
            if name == bumped {
                format!("{base}9")
            } else {
                base.to_owned()
            }
        };
        let mut text = "version = 4\n".to_owned();
        text += &path("backend", &["cc", "libc", "serde", "shared", "tokio"]);
        text += &registry("cc", &version("cc", "1.0.0"), &[]);
        text += &registry("ed25519", &version("ed25519", "2.0.0"), &[]);
        text += &path("ffi", &["ed25519"]);
        text += &registry("libc", &version("libc", "0.2.0"), &[]);
        text += &registry("mio", &version("mio", "1.0.0"), &["libc"]);
        text += &registry("onlyuser", &version("onlyuser", "1.0.0"), &[]);
        text += &registry("proc-macro2", &version("proc-macro2", "1.0.0"), &[]);
        text += &registry("serde", &version("serde", "1.0.0"), &["serde_derive"]);
        text += &registry(
            "serde_derive",
            &version("serde_derive", "1.0.0"),
            &["proc-macro2"],
        );
        text += &path("shared", &["zstd"]);
        text += &registry("tokio", &version("tokio", "1.0.0"), &["libc", "mio"]);
        text += &path("userbot", &["onlyuser", "shared", "tokio"]);
        text += &registry("zstd", &version("zstd", "0.13.0"), &[]);
        text
    };
    project.write("Cargo.lock", &lock(""));
    project.commit("workspace");
    let keys = |project: &Project| {
        let (artifacts, _) = project.json(&["artifacts"]);
        artifacts["artifacts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["artifact"].as_str().unwrap().to_owned(),
                    row["key"].clone(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = keys(&project);
    let changed = |bumped: &str| {
        project.write("Cargo.lock", &lock(bumped));
        project.commit(bumped);
        let after = keys(&project);
        project.write("Cargo.lock", &lock(""));
        project.commit("back");
        assert_eq!(keys(&project), before, "the same lock, the same keys");
        after
            .iter()
            .filter(|(name, key)| before[*name] != **key)
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>()
    };
    let all = ["backend-alone", "backend-image", "userbot-image"];
    let both = ["backend-image", "userbot-image"];
    // Reached through tokio (a RustSec-style bump of a transitive package).
    assert_eq!(changed("mio"), all);
    // A build-dependency, a proc-macro behind serde, a cfg(unix) dependency.
    assert_eq!(changed("cc"), all);
    assert_eq!(changed("proc-macro2"), all);
    assert_eq!(changed("libc"), all);
    // Optional in `shared`, turned on by userbot's feature: in the lock it is
    // shared's dependency, so backend reaches it too.
    assert_eq!(changed("zstd"), all);
    // Only userbot reaches it: the image built alone keeps its key, the two
    // built in one Cargo run (features unified) both change.
    assert_eq!(changed("onlyuser"), both);
    // A (dev-)dependency of a crate neither image builds.
    assert_eq!(changed("ed25519"), Vec::<String>::new());
}

#[test]
fn tests_assert_which_artifacts_a_change_rebuilds() {
    let project = Project::hrs(
        r##"
fn main() -> Result<(), String> {
    ci::artifact("app-image", r#"{"inputs":["Dockerfile"]}"#)?;
    ci::artifact_paths_from("app-image", "cargo", vec!["app".to_string()])?;
    ci::artifact("tool-image", r#"{"inputs":["crates/tool/**","Cargo.lock"]}"#)?;
    let group = ci::group("rust")?;
    ci::paths(group, vec!["crates/**".to_string(), "Cargo.lock".to_string(), "Dockerfile".to_string()])?;
    ci::plan_test("artifact-paths", "artifacts.hrs")?;
    Ok(())
}
"##,
    );
    project.write("artifacts.hrs", r#"
fn main() -> Result<(), String> {
    let tool = ci::plan_of(vec!["crates/tool/Cargo.toml".to_string(), "crates/tool/src/main.rs".to_string()])?;
    assert_eq!(ci::plan_entries(tool, "artifacts")?, vec!["tool-image".to_string()]);
    let lib = ci::plan_of(vec!["crates/lib/src/lib.rs".to_string()])?;
    assert_eq!(ci::plan_entries(lib, "artifacts")?, vec!["app-image".to_string()]);
    let docker = ci::plan_of(vec!["Dockerfile".to_string()])?;
    assert_eq!(ci::plan_entries(docker, "artifacts")?, vec!["app-image".to_string()]);
    let lock = ci::plan_of(vec!["Cargo.lock".to_string()])?;
    assert_eq!(ci::plan_entries(lock, "artifacts")?, vec!["app-image".to_string(), "tool-image".to_string()]);
    Ok(())
}
"#);
    project.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    project.write("Dockerfile", "FROM scratch\n");
    project.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\n[dependencies]\nlib = { path = \"../lib\" }\n",
    );
    project.write("crates/app/src/main.rs", "fn main() {}\n");
    project.write("crates/lib/Cargo.toml", "[package]\nname = \"lib\"\n");
    project.write("crates/lib/src/lib.rs", "\n");
    project.write("crates/tool/Cargo.toml", "[package]\nname = \"tool\"\n");
    project.write("crates/tool/src/main.rs", "fn main() {}\n");
    project.write(
        "Cargo.lock",
        "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"lib\"]\n\n\
         [[package]]\nname = \"lib\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"tool\"\nversion = \"0.1.0\"\n",
    );
    project.commit("workspace");
    let (tested, code) = project.json(&["test"]);
    assert_eq!(code, 0, "{tested}");
}

#[test]
fn a_lock_change_selects_only_the_checks_whose_crates_reach_the_changed_package() {
    let project = Project::new(
        r#"#[paths(std::paths::cargo("app"))]
check test_app {
    run!("make ok")?;
}

#[paths(std::paths::cargo("tool"))]
check test_tool {
    run!("make ok")?;
}

"#,
    );
    let lock = |tool_dependencies: &str| {
        format!(
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"serde\"]\n\n\
             [[package]]\nname = \"tool\"\nversion = \"0.1.0\"\ndependencies = [{tool_dependencies}]\n\n\
             [[package]]\nname = \"serde\"\nversion = \"1.0.0\"\n\n[[package]]\nname = \"extra\"\nversion = \"1.0.0\"\n"
        )
    };
    project.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    project.write("crates/app/Cargo.toml", "[package]\nname = \"app\"\n");
    project.write("crates/app/src/main.rs", "fn main() {}\n");
    project.write("crates/tool/Cargo.toml", "[package]\nname = \"tool\"\n");
    project.write("crates/tool/src/main.rs", "fn main() {}\n");
    project.write("Cargo.lock", &lock("\"serde\""));
    project.commit("workspace");
    let (first, _) = project.json(&["run", "test-app", "test-tool"]);
    assert_eq!(target(&first, "test-app")["result"], "passed", "{first}");
    assert_eq!(target(&first, "test-tool")["result"], "passed", "{first}");

    // The tool gains a dependency: only its check has anything to prove.
    project.write("Cargo.lock", &lock("\"serde\", \"extra\""));
    project.commit("tool depends on extra");
    let (plan, _) = project.json(&["plan", "--base", "HEAD~1"]);
    assert_eq!(
        plan["plan"]["targets"],
        serde_json::json!(["test-tool"]),
        "{plan}"
    );
    let (again, _) = project.json(&["run", "test-app", "test-tool"]);
    assert_eq!(target(&again, "test-app")["result"], "reused", "{again}");
    assert_eq!(target(&again, "test-tool")["result"], "passed", "{again}");

    // A package both reach changes: both run again.
    project.write(
        "Cargo.lock",
        &lock("\"serde\", \"extra\"").replace(
            "name = \"serde\"\nversion = \"1.0.0\"",
            "name = \"serde\"\nversion = \"1.0.1\"",
        ),
    );
    project.commit("serde bumped");
    let (plan, _) = project.json(&["plan", "--base", "HEAD~1"]);
    assert_eq!(
        plan["plan"]["targets"],
        serde_json::json!(["test-app", "test-tool"]),
        "{plan}"
    );
}

#[test]
fn cargo_dependency_plans_cover_direct_transitive_shared_and_unknown() {
    let project = Project::new(
        r#"#[paths(std::paths::cargo("app"))]
check test_app {
    run!("make ok")?;
}

#[paths(std::paths::cargo("tool"))]
check test_tool {
    run!("make ok")?;
}

#[paths(std::paths::cargo("other"))]
check test_other {
    run!("make ok")?;
}

"#,
    );
    project.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    project.write(
        "crates/app/Cargo.toml",
        "[package]\nname = \"app\"\n[dependencies]\ndirect = \"1\"\nshared = \"1\"\n",
    );
    project.write(
        "crates/tool/Cargo.toml",
        "[package]\nname = \"tool\"\n[dependencies]\nshared = \"1\"\n",
    );
    project.write(
        "crates/other/Cargo.toml",
        "[package]\nname = \"other\"\n[dependencies]\nunused = \"1\"\n",
    );
    project.write(
        "crates/direct/Cargo.toml",
        "[package]\nname = \"direct\"\n[dependencies]\ntransitive = \"1\"\n",
    );
    for name in ["shared", "transitive", "unused"] {
        project.write(
            &format!("crates/{name}/Cargo.toml"),
            &format!("[package]\nname = \"{name}\"\n"),
        );
    }
    let lock = |direct: &str, transitive: &str, shared: &str, unused: &str| {
        format!(
            "version = 4\n\n\
             [[package]]\nname = \"app\"\nversion = \"0.1.0\"\ndependencies = [\"direct 1.0.0\", \"shared 1.0.0\"]\n\n\
             [[package]]\nname = \"tool\"\nversion = \"0.1.0\"\ndependencies = [\"shared 1.0.0\"]\n\n\
             [[package]]\nname = \"other\"\nversion = \"0.1.0\"\ndependencies = [\"unused 1.0.0\"]\n\n\
             [[package]]\nname = \"direct\"\nversion = \"{direct}\"\ndependencies = [\"transitive 1.0.0\"]\n\n\
             [[package]]\nname = \"transitive\"\nversion = \"{transitive}\"\n\n\
             [[package]]\nname = \"shared\"\nversion = \"{shared}\"\n\n\
             [[package]]\nname = \"unused\"\nversion = \"{unused}\"\n"
        )
    };
    project.write("Cargo.lock", &lock("1.0.0", "1.0.0", "1.0.0", "1.0.0"));
    project.commit("dependency fixture");

    let plan_for = |lock_text: &str, expected: &[&str], message: &str| {
        project.write("Cargo.lock", lock_text);
        project.commit(message);
        let (plan, code) = project.json(&["plan", "--base", "HEAD~1"]);
        assert_eq!(code, 0, "{plan}");
        assert_eq!(
            plan["plan"]["targets"],
            serde_json::json!(expected),
            "{plan}"
        );
    };

    plan_for(
        &lock("1.0.1", "1.0.0", "1.0.0", "1.0.0"),
        &["test-app"],
        "direct dependency changed",
    );
    plan_for(
        &lock("1.0.1", "1.0.1", "1.0.0", "1.0.0"),
        &["test-app"],
        "transitive dependency changed",
    );
    plan_for(
        &lock("1.0.1", "1.0.1", "1.0.1", "1.0.0"),
        &["test-app", "test-tool"],
        "shared dependency changed",
    );
    plan_for(
        "not a Cargo.lock file\n",
        &["test-app", "test-tool", "test-other"],
        "unknown dependency graph falls back conservatively",
    );
    plan_for(
        &lock("1.0.0", "1.0.0", "1.0.0", "1.0.0").replace(
            "direct 1.0.0\", \"shared 1.0.0",
            "direct 1.0.0\", \"shared 1.0.0\", \"missing 1.0.0",
        ),
        &["test-app", "test-tool", "test-other"],
        "incomplete dependency graph falls back conservatively",
    );
}

#[test]
fn checks_that_passed_quickly_run_locally_others_in_the_pool() {
    let project = Project::new(
        r#"#![runner(cmd!("sh remote.sh"))]

"#,
    );
    project.write(
        "remote.sh",
        "echo 'CITRUS_TARGET target=ok status=PASS exit=0 seconds=3'\n",
    );
    project.commit("pool");
    project.write("src/a.txt", "changed\n");
    let (first, _) = project.json(&["run"]);
    assert_eq!(
        first["run"]["mode"], "remote",
        "never passed: assumed heavy {first}"
    );
    project.write("src/a.txt", "changed again\n");
    let (second, _) = project.json(&["run"]);
    assert_eq!(second["run"]["mode"], "local", "{second}");
}

#[test]
fn a_pool_that_skips_a_planned_check_does_not_pass_it() {
    let project = Project::new(ALPHA_BETA);
    // The runner sees which checks to run, but runs only the first one.
    project.write(
        "remote.sh",
        "mkdir -p .scratch && cp \"$CITRUS_TARGETS\" .scratch/wanted\necho 'CITRUS_TARGET target=lib.alpha status=PASS exit=0'\n",
    );
    project.commit("runner");
    project.write("lib/x", "changed\n");
    let (run, code) = project.json(&["run"]);
    assert_eq!(code, 1, "{run}");
    assert_eq!(target(&run, "lib.alpha")["result"], "passed");
    assert_eq!(target(&run, "lib.beta")["result"], "not_run", "{run}");
    assert!(
        target(&run, "suite")["first_error"]
            .as_str()
            .unwrap()
            .contains("beta"),
        "{run}"
    );
    assert_eq!(
        fs::read_to_string(project.root().join(".scratch/wanted")).unwrap(),
        "lib.alpha\nlib.beta\n"
    );
}

#[test]
fn a_check_the_pool_passed_is_reused_by_its_inputs() {
    let project = Project::new(
        r#"#![runner(cmd!("sh remote.sh"))]

"#,
    );
    project.write(
        "remote.sh",
        "echo 'CITRUS_TARGET target=ok status=START'\necho 'CITRUS_TARGET target=ok status=PASS exit=0 seconds=40'\n",
    );
    project.commit("runner");
    project.write("src/a.txt", "changed\n");
    let (first, code) = project.json(&["run", "--remote"]);
    assert_eq!(code, 0, "{first}");
    // An unrelated file changes the snapshot but not the inputs of `ok`.
    project.write("notes.txt", "changed\n");
    let (again, _) = project.json(&["run", "--remote"]);
    assert_eq!(target(&again, "ok")["result"], "reused", "{again}");
}

#[test]
fn a_submodule_path_is_a_valid_input() {
    let project = Project::new(
        r#"#[paths("vendor/lib")]
check sub {
    run!("make ok")?;
}

"#,
    );
    project.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000,1111111111111111111111111111111111111111,vendor/lib",
    ]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "gitlink",
    ]);
    let (checked, _) = project.json(&["check"]);
    assert_eq!(checked["warnings"], serde_json::json!([]), "{checked}");
    let (doctor, _) = project.json(&["doctor"]);
    assert!(
        !doctor["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["check"] == "check sub" && f["status"] == "fail"),
        "{doctor}"
    );
}

#[test]
fn an_excluded_path_neither_selects_nor_invalidates_a_check() {
    let project = Project::new(
        r#"#[paths("lib/**", "!lib/vendor/**")]
check lib {
    run!("make ok")?;
}

"#,
    );
    project.write("lib/a.txt", "a\n");
    project.write("lib/vendor/b.txt", "b\n");
    project.commit("lib");
    assert_eq!(
        target(&project.json(&["run", "lib"]).0, "lib")["result"],
        "passed"
    );
    project.write("lib/vendor/b.txt", "changed\n");
    assert_eq!(
        target(&project.json(&["run", "lib"]).0, "lib")["result"],
        "reused"
    );
    let (plan, _) = project.json(&["plan", "--base", "HEAD"]);
    assert_eq!(
        plan["plan"]["unmapped"],
        serde_json::json!(["lib/vendor/b.txt"]),
        "{plan}"
    );
}

#[test]
fn profiles_and_covered_checks_shape_the_plan() {
    let project = Project::new(
        r#"#![main("main")]

profile fast;

profile e2e;

#[paths("lib/**")]
#[profile(fast)]
check unit {
    run!("make ok")?;
}

#[paths("lib/**")]
#[profile(e2e)]
check e2e_only {
    run!("make plain")?;
}

#[when(touched(e2e_only) && profile(e2e))]
check slow_only {
    run!("make ok")?;
}

#[paths("lib/**")]
check part {
    run!("make ok")?;
}

/// Runs `part` itself.
#[paths("lib/**")]
#[covers(part)]
check whole {
    run!("make ok")?;
}

"#,
    );
    project.git(&["checkout", "-q", "-b", "feature"]);
    project.write("lib/a.txt", "a\n");
    project.commit("lib");
    let targets =
        |args: &[&str]| project.json(&[&["plan"], args].concat()).0["plan"]["targets"].clone();
    assert_eq!(targets(&[]), serde_json::json!(["unit", "whole"]));
    assert_eq!(
        targets(&["--profile", "e2e"]),
        serde_json::json!(["e2e-only", "slow-only", "whole"])
    );
    let unknown = project.json(&["plan", "--profile", "nightly"]).0;
    assert!(
        unknown["error"]
            .as_str()
            .unwrap()
            .contains("no profile `nightly`"),
        "{unknown}"
    );
}

#[test]
fn groups_conditions_and_signals_choose_checks() {
    let project = Project::new(
        r#"#![main("main")]
#![signals(cmd!("sh signals.sh"))]
#![label("scope-mixed", touched(clyer) && touched(pipeline))]

/// Documentation: nothing to run.
#[paths("*.md")]
group docs {}

#[paths("clyer/**")]
group clyer {
    check bot {
        run!("make ok")?;
    }
}

#[paths("scripts/**")]
group pipeline {
    /// Only pipeline files changed.
    #[when(only(pipeline))]
    check contract_alone {
        run!("make ok")?;
    }

    /// Pipeline and other files, but no Clyer.
    #[when(!only(pipeline) && without(clyer))]
    check contract_main {
        run!("make plain")?;
    }

    /// Pipeline and Clyer files.
    #[when(!only(pipeline) && !without(clyer))]
    check contract {
        run!("make fail")?;
    }
}

#[paths("crates/**")]
#[when(signal("product:garvis"))]
check backend {
    run!("make ok")?;
}

#[when(selected(backend))]
check after_backend {
    run!("make ok")?;
}

"#,
    );
    // Paths under crates/ mean the garvis product unless they name clyer.
    project.write("signals.sh", "grep -q '^crates/' \"$CITRUS_PATHS\" && ! grep -q clyer \"$CITRUS_PATHS\" && echo 'SIGNAL product:garvis'; true\n");
    project.commit("plan");
    let plan_for = |files: &[(&str, &str)]| {
        project.git(&["checkout", "-q", "-B", "feature", "main"]);
        for (path, text) in files {
            project.write(path, text);
        }
        project.commit("change");
        let (plan, _) = project.json(&["plan"]);
        plan["plan"].clone()
    };
    let plan = plan_for(&[("scripts/run.sh", "x\n")]);
    assert_eq!(
        plan["targets"],
        serde_json::json!(["pipeline.contract-alone"]),
        "{plan}"
    );
    let plan = plan_for(&[("scripts/run.sh", "y\n"), ("README.md", "x\n")]);
    assert_eq!(
        plan["targets"],
        serde_json::json!(["pipeline.contract-main"]),
        "{plan}"
    );
    let (full, _) = project.json(&["plan"]);
    assert_eq!(
        full["run"]["pipeline.contract-main"],
        serde_json::json!([["run", "make", "plain"]]),
        "{full}"
    );
    assert_eq!(plan["unmapped"], serde_json::json!([]), "{plan}");
    let plan = plan_for(&[("scripts/run.sh", "z\n"), ("clyer/bot.rs", "x\n")]);
    assert_eq!(
        plan["targets"],
        serde_json::json!(["clyer.bot", "pipeline.contract"]),
        "{plan}"
    );
    assert_eq!(plan["labels"], serde_json::json!(["scope-mixed"]), "{plan}");
    let plan = plan_for(&[("crates/api/lib.rs", "x\n")]);
    assert_eq!(
        plan["targets"],
        serde_json::json!(["backend", "after-backend"]),
        "{plan}"
    );
    let plan = plan_for(&[("crates/clyer/lib.rs", "x\n")]);
    assert_eq!(plan["targets"], serde_json::json!([]), "{plan}");

    // The selected check is what runs.
    project.git(&["checkout", "-q", "-B", "feature", "main"]);
    project.write("scripts/run.sh", "w\n");
    project.write("README.md", "w\n");
    project.commit("change");
    let (run, _) = project.json(&["run"]);
    assert_eq!(
        target(&run, "pipeline.contract-main")["result"],
        "passed",
        "{run}"
    );

    // An explicit path list plans just those paths, with groups and signals.
    project.write("paths.txt", "clyer/bot.rs\nscripts/x.sh\n");
    let (listed, _) = project.json(&["plan", "--paths-file", "paths.txt"]);
    assert_eq!(
        listed["plan"]["groups"],
        serde_json::json!(["clyer", "pipeline"]),
        "{listed}"
    );
}

#[test]
fn a_signal_command_can_claim_paths_for_groups() {
    let project = Project::new(
        r#"#![signals(cmd!("sh classify.sh"))]

/// Removed code: only its removal appears in a diff.
#[paths("old/**", "!old/keep/**")]
group removed {
    check contracts {
        run!("make ok")?;
    }
}

"#,
    );
    project.write(
        "classify.sh",
        "grep '^gone/' \"$CITRUS_PATHS\" | sed 's/^/CLAIM /; s/$/ removed/'\n",
    );
    project.commit("classify");
    project.write("paths.txt", "gone/old.sh\n");
    let output = citrus_command()
        // The machine's pool (~/.config/citrus/pool) is not the tests'.
        .env("CITRUS_POOL", "")
        .args(["plan", "--paths-file", "paths.txt", "--json"])
        .current_dir(project.root())
        .env("CITRUS_AGENT", "test")
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        plan["plan"]["targets"],
        serde_json::json!(["removed.contracts"]),
        "{plan}"
    );
    assert_eq!(
        plan["plan"]["mapped"][0][1], "target:removed.contracts,group:removed",
        "{plan}"
    );
    project.write("paths.txt", "old/x\nold/keep/y\n");
    let output = citrus_command()
        // The machine's pool (~/.config/citrus/pool) is not the tests'.
        .env("CITRUS_POOL", "")
        .args(["plan", "--paths-file", "paths.txt", "--json"])
        .current_dir(project.root())
        .output()
        .unwrap();
    let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        plan["plan"]["unmapped"],
        serde_json::json!(["old/keep/y"]),
        "{plan}"
    );
}

#[test]
fn an_edited_ci_file_still_selects_the_checks_that_own_it() {
    let project = Project::new(
        r#"#![main("main")]

#[paths("citrus.ci")]
check config {
    run!("make ok")?;
}

"#,
    );
    project.git(&["checkout", "-q", "-b", "feature"]);
    project.declare("// a comment\n");
    project.commit("comment");
    let (plan, _) = project.json(&["plan"]);
    assert_eq!(
        plan["plan"]["targets"],
        serde_json::json!(["config"]),
        "{plan}"
    );
}

#[test]
fn only_hrust_can_be_loaded_as_project_configuration() {
    let project = Project::hrs("fn main() {}");
    project.write("citrus.ci", "#![citrus(2)]\n");
    let (checked, code) = project.json(&["check"]);
    assert_eq!(code, 0, "{checked}");
    assert_eq!(checked["ok"], true);

    fs::remove_file(project.root().join("citrus.hrs")).unwrap();
    let output = citrus_command()
        .args(["check", "--json"])
        .current_dir(project.root())
        .output()
        .unwrap();
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(2), "{answer}");
    assert!(
        answer["error"]
            .as_str()
            .unwrap()
            .contains("Run citrus migrate"),
        "{answer}"
    );
}

#[test]
fn a_comment_above_a_declaration_describes_it() {
    let project = Project::new(
        r#"/// Reads the logs back.
#[paths("logs/**")]
check logs {
    run!("make ok")?;
}

"#,
    );
    let (targets, _) = project.json(&["targets"]);
    let logs = targets["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["target"] == "logs")
        .unwrap();
    assert_eq!(logs["description"], "Reads the logs back.", "{targets}");
}

#[test]
fn names_refer_to_declarations() {
    let error = |config: &str| {
        let project = Project::new(config);
        project.json(&["migrate"]).0["error"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let missing = error(
        r#"profile e2e;

#[paths("src/**")]
#[profile(e3)]
check db {
    run!("make ok")?;
}

"#,
    );
    assert!(
        missing.contains("no profile named `e3`") && missing.contains("did you mean `e2e`?"),
        "{missing}"
    );
    let service = error(
        r#"#[paths("src/**")]
#[needs(database)]
check db {
    run!("make ok")?;
}
"#,
    );
    assert!(service.contains("no service named `database`"), "{service}");
    let check = error(
        r#"#[paths("src/**")]
#[covers(bd)]
check all {
    run!("make ok")?;
}

#[paths("src/**")]
check db {
    run!("make ok")?;
}
"#,
    );
    assert!(
        check.contains("no check named `bd`") && check.contains("did you mean `db`?"),
        "{check}"
    );

    // A service checks need is a resource the runner provides.
    let project = Project::new(
        r#"#[limit(2)]
service browser;

#[paths("web/**")]
#[needs(browser)]
check e2e {
    run!("make ok")?;
}

"#,
    );
    let (targets, _) = project.json(&["targets"]);
    let e2e = targets["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["target"] == "e2e")
        .unwrap();
    assert_eq!(
        e2e["resources"],
        serde_json::json!(["browser"]),
        "{targets}"
    );
}

#[test]
fn a_check_that_replaces_parts_runs_instead_of_several() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    ci::project_string("main", "main")?;
    let api = ci::group("api")?;
    ci::paths(api, vec!["api/**".to_string()])?;
    let users = ci::check("users")?;
    ci::in_group(users, api)?;
    ci::paths(users, vec!["api/users/**".to_string()])?;
    ci::command(users, "make ok")?;
    let orders = ci::check("orders")?;
    ci::in_group(orders, api)?;
    ci::paths(orders, vec!["api/orders/**".to_string()])?;
    ci::command(orders, "make ok")?;
    let all = ci::check("all")?;
    ci::in_group(all, api)?;
    ci::replaces(all, vec!["users".to_string(), "orders".to_string()])?;
    ci::command(all, "make ok")?;
    Ok(())
}
"#,
    );
    let plan_for = |paths: &str| {
        project.write("paths.txt", paths);
        project.json(&["plan", "--paths-file", "paths.txt"]).0["plan"]["targets"].clone()
    };
    assert_eq!(plan_for("api/users/a\n"), serde_json::json!(["api.users"]));
    assert_eq!(
        plan_for("api/users/a\napi/orders/b\n"),
        serde_json::json!(["api.all"])
    );
    assert_eq!(plan_for("api/shared.rs\n"), serde_json::json!(["api.all"]));
}

#[test]
fn selects_a_rust_test_for_its_fixture_with_a_full_suite_fallback() {
    const CONFIG: &str = r#"
fn main() -> Result<(), String> {
    let suite = ci::group("suite")?;
    ci::paths(suite, vec!["fixtures/**".to_string(), "cases.rs".to_string()])?;

    INDIVIDUAL_CHECKS

    let all = ci::check("all")?;
    ci::in_group(all, suite)?;
    REPLACEMENTS
    ci::command(all, ".scratch/cases --test-threads=1")?;
    Ok(())
}
"#;
    let project = Project::hrs(
        &CONFIG
            .replace("INDIVIDUAL_CHECKS", "")
            .replace("REPLACEMENTS", ""),
    );
    project.write(
        "cases.rs",
        r#"
fn verify(name: &str) {
    use std::{fs, io::Write};
    let mut trace = fs::OpenOptions::new().create(true).append(true)
        .open(".scratch/test-names").unwrap();
    writeln!(trace, "{name}").unwrap();
    let expected = read(name, "fixtures/shared.txt");
    let actual = read(name, &format!("fixtures/{name}.txt"));
    if name == "accounts" {
        assert_eq!(actual.trim(), account_policy(name).trim());
    }
    assert_eq!(actual.trim(), expected.trim());
}

// All runtime fixture reads in this binary are instrumented here.
fn read(test: &str, path: &str) -> String {
    use std::{fs, io::Write};
    let text = fs::read_to_string(path).unwrap();
    let mut trace = fs::OpenOptions::new().create(true).append(true)
        .open(".scratch/test-inputs").unwrap();
    writeln!(trace, "{test} {path}").unwrap();
    text
}

fn account_policy(test: &str) -> String { read(test, "fixtures/policy.txt") }

#[test]
fn accounts() { verify("accounts"); }

#[test]
fn orders() { verify("orders"); }
"#,
    );
    for name in ["accounts", "orders", "shared", "policy"] {
        project.write(&format!("fixtures/{name}.txt"), "valid\n");
    }
    project.commit("Rust tests and their dependencies");
    fs::create_dir(project.root().join(".scratch")).unwrap();
    let compiled = Command::new("rustc")
        .args(["--test", "cases.rs", "-o", ".scratch/cases"])
        .current_dir(project.root())
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );

    let run = |selection: &[&str], expected: &str, tests: &str, succeeds: bool| {
        let trace = project.root().join(".scratch/test-names");
        fs::write(&trace, "").unwrap();
        let args = [&["run", "--force"][..], selection].concat();
        let started = Instant::now();
        let (result, code) = project.json(&args);
        assert_eq!(code == 0, succeeds, "{result}");
        assert_eq!(
            target(&result, expected)["result"],
            if succeeds { "passed" } else { "failed" },
            "{result}"
        );
        assert_eq!(fs::read_to_string(trace).unwrap(), tests, "{result}");
        started.elapsed()
    };
    run(&["suite.all"], "suite.all", "accounts\norders\n", true);

    let observed = fs::read_to_string(project.root().join(".scratch/test-inputs")).unwrap();
    let inputs = |test: &str| {
        observed
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter(|(owner, _)| *owner == test)
            .map(|(_, path)| path)
            .collect::<std::collections::BTreeSet<_>>()
    };
    let accounts = inputs("accounts");
    let orders = inputs("orders");
    assert_eq!(
        accounts,
        [
            "fixtures/accounts.txt",
            "fixtures/policy.txt",
            "fixtures/shared.txt"
        ]
        .into()
    );
    assert_eq!(
        orders,
        ["fixtures/orders.txt", "fixtures/shared.txt"].into()
    );
    let mut checks = String::new();
    for (name, reads, other) in [
        ("accounts", &accounts, &orders),
        ("orders", &orders, &accounts),
    ] {
        let literals = |paths: Vec<&str>| {
            paths
                .into_iter()
                .map(|path| format!("{path:?}.to_string()"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let paths = literals(reads.difference(other).copied().collect());
        let reads = literals(reads.iter().copied().chain(["cases.rs"]).collect());
        checks.push_str(&format!(
            r#"
    let {name} = ci::check("{name}")?;
    ci::in_group({name}, suite)?;
    ci::paths({name}, vec![{paths}])?;
    ci::reads({name}, vec![{reads}])?;
    ci::command({name}, ".scratch/cases --exact {name}")?;
"#
        ));
    }
    let replacements = r#"ci::replaces(all, vec!["accounts".to_string(), "orders".to_string()])?;"#;
    project.write(
        "citrus.hrs",
        &CONFIG
            .replace("INDIVIDUAL_CHECKS", &checks)
            .replace("REPLACEMENTS", replacements),
    );
    project.commit("configure the recorded test dependencies");

    project.write("fixtures/policy.txt", "valid \n");
    project.commit("change a transitive fixture input");
    run(&["--base", "HEAD~1"], "suite.accounts", "accounts\n", true);
    run(&["suite.all"], "suite.all", "accounts\norders\n", true);

    project.write("fixtures/accounts.txt", " valid\n");
    project.commit("change only the accounts fixture");
    let selective = run(&["--base", "HEAD~1"], "suite.accounts", "accounts\n", true);
    let full = run(&["suite.all"], "suite.all", "accounts\norders\n", true);
    eprintln!("same accounts edit: 1 test in {selective:?}, 2 tests in {full:?}");

    project.write("fixtures/accounts.txt", "broken\n");
    project.commit("introduce an accounts regression");
    run(&["--base", "HEAD~1"], "suite.accounts", "accounts\n", false);
    run(&["suite.all"], "suite.all", "accounts\norders\n", false);

    project.write("fixtures/shared.txt", "valid \n");
    project.commit("change a dependency of both tests");
    run(
        &["--base", "HEAD~1"],
        "suite.all",
        "accounts\norders\n",
        false,
    );

    project.write(
        "fixtures/new.txt",
        "dependency without a per-test mapping\n",
    );
    project.commit("add an unclassified input within the suite");
    run(
        &["--base", "HEAD~1"],
        "suite.all",
        "accounts\norders\n",
        false,
    );
}

#[test]
fn a_service_starts_once_before_the_checks_that_need_it() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    let database = ci::service("database")?;
    ci::start(database, "sh -c 'echo started >> .scratch/db; touch .scratch/ready'")?;
    ci::ready(database, "test -f .scratch/ready")?;
    let group = ci::group("db")?;
    ci::paths(group, vec!["db/**".to_string()])?;
    ci::needs(group, database)?;
    let first = ci::check("one")?;
    ci::in_group(first, group)?;
    ci::command(first, "make ok")?;
    let second = ci::check("two")?;
    ci::in_group(second, group)?;
    ci::command(second, "make ok")?;
    Ok(())
}
"#,
    );
    project.write(".scratch/.keep", "");
    project.write("db/schema.sql", "x\n");
    let (run, code) = project.json(&["run", "db.one", "db.two"]);
    assert_eq!(code, 0, "{run}");
    assert_eq!(
        fs::read_to_string(project.root().join(".scratch/db")).unwrap(),
        "started\n"
    );
}

#[test]
fn conditions_and_paths_take_lists_of_globs() {
    let project = Project::new(
        r#"const TOOLS = ["scripts/tool.py", "scripts/test_tool.py"];

const CLYER = ["clyer/**"];

/// The tool's own tests.
#[paths(TOOLS)]
check tool {
    run!("make ok")?;
}

/// Everything else under scripts/; the tool is not part of it.
#[paths(["scripts/**"] - TOOLS)]
group infra {
    /// Without Clyer changes: the cheaper contract.
    #[when(without(CLYER))]
    check contract_main {
        run!("make ok")?;
    }

    /// With Clyer changes: the whole contract.
    #[when(!without(CLYER))]
    check contract {
        run!("make plain")?;
    }
}

#[when(only(CLYER + ["scripts/**"]) && touched(CLYER))]
check clyer_only {
    run!("make ok")?;
}

"#,
    );
    let plan_for = |paths: &str| {
        project.write("paths.txt", paths);
        project.json(&["plan", "--paths-file", "paths.txt"]).0["plan"]["targets"].clone()
    };
    assert_eq!(plan_for("scripts/tool.py\n"), serde_json::json!(["tool"]));
    assert_eq!(
        plan_for("scripts/run.sh\n"),
        serde_json::json!(["infra.contract-main"])
    );
    assert_eq!(
        plan_for("scripts/run.sh\nclyer/bot.rs\n"),
        serde_json::json!(["infra.contract", "clyer-only"])
    );
}

#[test]
fn a_path_a_check_names_is_that_checks_alone() {
    let project = Project::new(
        r#"#[paths("scripts/**")]
group infra {
    check contract {
        run!("make ok")?;
    }
}

/// The tool's own tests: editing the tool does not run the infra contract.
#[paths("scripts/tool.py")]
#[reads("scripts/lib.py")]
check tool {
    run!("make ok")?;
}

"#,
    );
    let plan_for = |paths: &str| {
        project.write("paths.txt", paths);
        project.json(&["plan", "--paths-file", "paths.txt"]).0["plan"]["targets"].clone()
    };
    assert_eq!(plan_for("scripts/tool.py\n"), serde_json::json!(["tool"]));
    assert_eq!(
        plan_for("scripts/lib.py\n"),
        serde_json::json!(["infra.contract"])
    );
    assert_eq!(
        plan_for("scripts/tool.py\nscripts/run.sh\n"),
        serde_json::json!(["infra.contract", "tool"])
    );
}

#[test]
fn a_check_outside_a_group_takes_a_component_name() {
    let project = Project::new(
        r#"#[paths("crates/**")]
group rust {
    check unit {
        run!("make ok")?;
    }
}

/// Named like a check of group rust, with none of its paths or attributes.
#[when(touched(["**/*.rs"]))]
#[reads(["**/*.rs"])]
check rust::fmt {
    run!("make ok")?;
}

#[when(touched(["**/*.md"]) && selected(rust::fmt))]
check docs::links {
    run!("make ok")?;
}

"#,
    );
    let plan_for = |paths: &str| {
        project.write("paths.txt", paths);
        project.json(&["plan", "--paths-file", "paths.txt"]).0["plan"]["targets"].clone()
    };
    assert_eq!(plan_for("tools/x.rs\n"), serde_json::json!(["rust.fmt"]));
    assert_eq!(
        plan_for("crates/a.rs\n"),
        serde_json::json!(["rust.unit", "rust.fmt"])
    );
    assert_eq!(
        plan_for("tools/x.rs\nREADME.md\n"),
        serde_json::json!(["rust.fmt", "docs.links"])
    );
}

#[test]
fn a_qualified_name_inside_a_group_keeps_the_group_paths() {
    let project = Project::new(
        r#"#[paths("crates/mt3s/**")]
group mt3s_rust {
    check mt3s::unit {
        run!("make ok")?;
    }

    #[covers(mt3s::unit)]
    check clippy {
        run!("make ok")?;
    }
}

#[when(selected(mt3s::unit) || selected(mt3s_rust::clippy))]
check after {
    run!("make ok")?;
}

"#,
    );
    project.write("paths.txt", "crates/mt3s/lib.rs\n");
    let (plan, code) = project.json(&["plan", "--paths-file", "paths.txt"]);
    assert_eq!(code, 0, "{plan}");
    assert_eq!(
        plan["plan"]["targets"],
        serde_json::json!(["mt3s-rust.clippy", "after"])
    );
    // The renamed check runs its own body.
    let (run, code) = project.json(&["run", "--local", "mt3s.unit"]);
    assert_eq!(code, 0, "{run}");
    assert_eq!(run["targets"][0]["result"], "passed", "{run}");
}

#[test]
fn a_check_runs_for_a_group_it_names_and_its_own_paths() {
    let project = Project::new(
        r#"/// Platform crates every product builds on.
#[paths("platform/**")]
group platform {}

#[paths("vpn/**")]
group vpn {
    #[paths(platform, "vpn/backend/**")]
    check backend {
        run!("make ok")?;
    }
}

#[paths("platform/README.md")]
check docs {
    run!("make ok")?;
}

/// Runs for the platform's paths only.
#[paths(platform)]
#[when(!touched(["vpn/**"]))]
check platform_only {
    run!("make ok")?;
}

"#,
    );
    let plan_for = |paths: &str| {
        project.write("paths.txt", paths);
        project.json(&["plan", "--paths-file", "paths.txt"]).0["plan"]["targets"].clone()
    };
    assert_eq!(
        plan_for("platform/lib.rs\n"),
        serde_json::json!(["vpn.backend", "platform-only"])
    );
    assert_eq!(
        plan_for("vpn/backend/main.rs\n"),
        serde_json::json!(["vpn.backend"])
    );
    assert_eq!(plan_for("vpn/web/page.tsx\n"), serde_json::json!([]));
    assert_eq!(
        plan_for("elsewhere.txt\n"),
        serde_json::json!([]),
        "a group it names is not a condition"
    );
    // A path another check names is not the group's.
    assert_eq!(
        plan_for("platform/README.md\n"),
        serde_json::json!(["docs"])
    );
    let unknown = Project::new(
        r#"#[paths(platfrm)]
check x {
    run!("make ok")?;
}

#[paths("src/**")]
group platform {}

"#,
    );
    let error = unknown.json(&["migrate"]).0["error"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        error.contains("no group or constant `platfrm`")
            && error.contains("did you mean `platform`?"),
        "{error}"
    );
}

#[test]
fn only_checks_with_known_inputs_are_reused() {
    let project = Project::new(
        r#"#![cache(false)]

#[paths("lib/**")]
#[cache(true)]
group lib {
    check unit {
        run!("make ok")?;
    }
}

/// Selected by a condition: nothing tells what it reads (its Makefile is
/// not all it reads), so even asked to it is not reused.
#[when(selected(lib::unit))]
#[cache(true)]
check after {
    run!("make ok")?;
}

#[paths(lib, "extra/**")]
#[cache(true)]
check named {
    run!("make ok")?;
}

/// Chosen by a condition, but it says what it reads: a group's paths.
#[when(selected(lib::unit))]
#[reads(lib)]
#[cache(true)]
check reader {
    run!("make ok")?;
}

"#,
    );
    let (targets, _) = project.json(&["targets"]);
    let row = |name: &str| {
        targets["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == name)
            .unwrap()
            .clone()
    };
    assert_eq!(row("lib.unit")["cache"], true, "{targets}");
    assert_eq!(row("after")["cache"], false, "{targets}");
    assert_eq!(
        row("ok")["cache"],
        false,
        "the project's default: {targets}"
    );
    assert_eq!(
        row("named")["extra_inputs"],
        serde_json::json!(["lib/**", "Makefile"]),
        "a group it names is an input: {targets}"
    );
    assert_eq!(row("reader")["cache"], true, "{targets}");
    assert_eq!(
        row("reader")["extra_inputs"],
        serde_json::json!(["lib/**", "Makefile"]),
        "a group it reads is an input: {targets}"
    );
}

#[test]
fn a_signal_command_can_give_a_path_to_one_check() {
    let project = Project::new(
        r#"#![signals(cmd!("sh classify.sh"))]

#[paths("web/**")]
group web {
    check build {
        run!("make ok")?;
    }
}

/// Only the audited part of the workspace file changed.
#[when(signal("audit-only"))]
check audit {
    run!("make ok")?;
}

"#,
    );
    project.write(
        "classify.sh",
        "grep -q '^web/workspace.yaml$' \"$CITRUS_PATHS\" && echo 'SIGNAL audit-only' && echo 'OWN web/workspace.yaml audit'; true\n",
    );
    project.commit("classify");
    project.write("paths.txt", "web/workspace.yaml\n");
    let (plan, _) = project.json(&["plan", "--paths-file", "paths.txt"]);
    assert_eq!(
        plan["plan"]["targets"],
        serde_json::json!(["audit"]),
        "{plan}"
    );
    assert_eq!(plan["plan"]["mapped"][0][1], "target:audit", "{plan}");
    project.write("paths.txt", "web/workspace.yaml\nweb/page.tsx\n");
    let (plan, _) = project.json(&["plan", "--paths-file", "paths.txt"]);
    assert_eq!(
        plan["plan"]["targets"],
        serde_json::json!(["web.build", "audit"]),
        "{plan}"
    );
}

#[test]
fn an_edited_check_still_needs_its_condition() {
    let project = Project::new(
        r#"#![main("main")]
#![signals(cmd!("true"))]

#[when(signal("release"))]
check gated {
    run!("make ok")?;
}

"#,
    );
    project.git(&["checkout", "-q", "-b", "feature"]);
    let text = fs::read_to_string(project.root().join("citrus.ci")).unwrap();
    project.write(
        "citrus.ci",
        &text.replace(
            r#"check gated {
    run!("make ok")?;
}

"#,
            r#"check gated {
    run!("make plain")?;
}

"#,
        ),
    );
    project.commit("edit gated");
    let (plan, _) = project.json(&["plan"]);
    assert_eq!(plan["plan"]["targets"], serde_json::json!([]), "{plan}");
    let (plan, _) = project.json(&["plan", "--base", "main"]);
    assert!(
        !plan["plan"]["targets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "gated"),
        "{plan}"
    );
}

#[test]
fn check_warns_about_missing_inputs_of_reused_checks_only() {
    let project = Project::new(
        r#"/// Removed code: only its removal appears in a diff.
#[paths("gone/**")]
group retired {}

#[paths("src/*.txt")]
#[reads("missing/**")]
check reused {
    run!("make ok")?;
}

"#,
    );
    let (checked, code) = project.json(&["check"]);
    assert_eq!(code, 0, "{checked}");
    let messages: Vec<&str> = checked["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|warning| warning["message"].as_str().unwrap())
        .collect();
    assert_eq!(
        messages,
        ["check reused reuses passes, but its input `missing/**` matches no file"],
        "{checked}"
    );
}

const COMPARE_CONTENT: &str = r#"
fn main() -> Result<(), String> {
    let found = ci::read("src/a.txt")?;
    if found.trim() != "one" {
        return Err("src/a.txt says ".to_string() + found.trim());
    }
    Ok(())
}
"#;
const CHECK_PROGRAM: &str = r#"
fn main() -> Result<(), String> {
    let out = ci::exec(vec!["sh".to_string(), "-c".to_string(), "echo ready; exit 3".to_string()], 5)?;
    assert_eq!(out[0], "3");
    assert!(out[1].contains("ready"));
    Ok(())
}
"#;

#[test]
fn hrust_checks_report_body_failures_and_invalidate_changed_bodies() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    let content = ci::check("content")?;
    ci::paths(content, vec!["src/**".to_string()])?;
    ci::body(content, "content.hrs", 5)?;
    let program = ci::check("program")?;
    ci::paths(program, vec!["src/**".to_string()])?;
    ci::body(program, "program.hrs", 5)?;
    Ok(())
}
"#,
    );
    project.write("content.hrs", COMPARE_CONTENT);
    project.write("program.hrs", CHECK_PROGRAM);
    project.commit("Hrust check bodies");
    let (first, code) = project.json(&["run"]);
    assert_eq!(code, 0, "{first}");
    // The same body and inputs: proven, not run again.
    let (second, _) = project.json(&["run"]);
    assert!(
        second["targets"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["result"] == "reused"),
        "{second}"
    );
    project.write("src/a.txt", "two\n");
    let (failed, code) = project.json(&["run", "content"]);
    assert_eq!(code, 1, "{failed}");
    let error = failed["targets"][0]["first_error"]
        .as_str()
        .unwrap_or_default();
    assert!(error.contains("src/a.txt says two"), "{failed}");
    let log = String::from_utf8_lossy(
        &project
            .citrus(&["log", failed["run"]["id"].as_str().unwrap(), "--full"])
            .stdout,
    )
    .into_owned();
    assert!(log.contains("content.hrs"), "{log}");
    // A changed body is a new check: its pass is not reused.
    project.write("src/a.txt", "one\n");
    project.write(
        "program.hrs",
        &CHECK_PROGRAM.replace("echo ready", "echo  ready"),
    );
    let (rerun, _) = project.json(&["run", "program"]);
    assert_eq!(rerun["targets"][0]["result"], "passed", "{rerun}");
}

#[test]
fn v2_checker_explains_mistakes_before_anything_runs() {
    let cases = [
        (
            "check c { let xs = [1]; for x in xs.iter() { } }",
            "no iterators or closures",
        ),
        ("check c { let xs = [1]; xs.push(2); }", "`let mut`"),
        (
            "const fn f() -> bool { std::fs::exists(\"x\") }",
            "not allowed in a constant or a `const fn`",
        ),
        ("check c { std::fs::read(\"x\"); }", "add `?`"),
        (
            "fn f() -> Result<int> { let x = std::env::var(\"X\")?; Ok(1) }",
            "ok_or",
        ),
        (
            "const SOURCE: list<glob> = [];\ncheck c { let x = SOURSE; }",
            "did you mean `SOURCE`",
        ),
        ("fn f(x: String) -> int { 1 }", "text is `str`"),
        ("check c { let x = 1; x = 2; }", "not mutable"),
        (
            "check c { let v = std::env::var(\"X\"); let s = match v { Some(x) => x }; }",
            "add `_ => …`",
        ),
        ("#[pths(\"x\")]\ncheck c { }", "did you mean `#[paths]`"),
    ];
    for (body, expected) in cases {
        let project = Project::v2(&format!("#![citrus(2)]\n{body}\n"));
        let output = project.citrus(&["migrate", "--text"]);
        let text = String::from_utf8_lossy(&output.stderr).into_owned()
            + &String::from_utf8_lossy(&output.stdout);
        assert!(!output.status.success(), "{body}: accepted");
        assert!(text.contains(expected), "{body}: {text}");
    }
}

#[test]
fn hrust_releases_pass_arguments_to_steps_and_recovery() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    ci::environment("prod", "null")?;
    let unit = ci::release("app", "prod", "", "none")?;
    ci::version(unit, "1.0.0-app", vec![])?;
    let build = ci::step(unit, "build", false)?;
    ci::step_body(build, "build.hrs", 5)?;
    let deploy = ci::step(unit, "deploy", true)?;
    ci::step_body(deploy, "deploy.hrs", 5)?;
    ci::recover_body(deploy, "reconcile.hrs", 5)?;
    Ok(())
}
"#,
    );
    project.write(
        "build.hrs",
        r#"
fn main() -> Result<(), String> {
    let version = ci::arg("version")?;
    let previous = ci::arg("previous")?;
    assert_eq!(version, "1.0.0-app");
    assert_eq!(previous, "");
    ci::run(vec!["echo".to_string(), "building 1.0.0-app after none".to_string()], 5)?;
    Ok(())
}
"#,
    );
    project.write(
        "deploy.hrs",
        r#"
fn main() -> Result<(), String> {
    let out = ci::exec(vec!["test".to_string(), "-f".to_string(), "deploy-ok".to_string()], 5)?;
    if out[0] != "0" {
        return Err("cluster unreachable".to_string());
    }
    Ok(())
}
"#,
    );
    project.write(
        "reconcile.hrs",
        r#"
fn main() -> Result<(), String> {
    assert_eq!(ci::arg("version")?, "1.0.0-app");
    ci::run(vec!["test".to_string(), "-f".to_string(), "deploy-ok".to_string()], 5)?;
    Ok(())
}
"#,
    );
    project.write(".gitignore", ".scratch/\ndeploy-ok\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "ignore",
    ]);
    let (failed, code) = project.json(&["release", "start", "app", "--approve"]);
    assert_eq!(code, 1, "{failed}");
    assert!(
        step(&failed, "deploy")["first_error"]
            .as_str()
            .unwrap_or_default()
            .contains("cluster unreachable"),
        "{failed}"
    );
    project.write("deploy-ok", "");
    let id = failed["release"]["id"].as_str().unwrap().to_owned();
    let (resumed, code) = project.json(&["release", "resume", &id, "--approve"]);
    assert_eq!(code, 0, "{resumed}");
    let log = String::from_utf8_lossy(&project.citrus(&["release", "log", &id, "--full"]).stdout)
        .into_owned();
    assert!(log.contains("building 1.0.0-app after none"), "{log}");
}

#[test]
fn hrust_commands_preserve_argv_without_shell_expansion() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    let check = ci::check("words")?;
    ci::paths(check, vec!["src/**".to_string()])?;
    ci::body(check, "words.hrs", 5)?;
    Ok(())
}
"#,
    );
    project.write("words.hrs", r#"
fn main() -> Result<(), String> {
    let argv = vec!["sh".to_string(), "-c".to_string(), "printf '%s|' \"$GREETING\" \"$@\"".to_string(),
        "sh".to_string(), "two words".to_string(), "xtwo wordsy".to_string(), "-a".to_string(),
        "-b".to_string(), "a b".to_string(), ">".to_string(), "*".to_string()];
    let out = ci::exec_env(argv, vec!["GREETING=hi".to_string()], 5)?;
    assert_eq!(out[0], "0");
    assert_eq!(out[1], "hi|two words|xtwo wordsy|-a|-b|a b|>|*|");
    Ok(())
}
"#);
    project.commit("Hrust argv");
    let (run, code) = project.json(&["run"]);
    assert_eq!(code, 0, "{run}");
}

#[test]
fn cargo_commands_declare_inferred_inputs() {
    let project = Project::v2(
        r#"#![citrus(2)]

/// The API crate's tests: no paths, Citrus reads them from Cargo.
check api {
    run!("cargo test --locked -p api -- --nocapture")?;
}
"#,
    );
    project.write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    project.write(
        "crates/api/Cargo.toml",
        "[package]\nname = \"api\"\n\n[dependencies]\ncore = { path = \"../core\" }\n",
    );
    project.write("crates/core/Cargo.toml", "[package]\nname = \"core\"\n");
    project.write("crates/web/Cargo.toml", "[package]\nname = \"web\"\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "crates",
    ]);
    let (targets, code) = project.json(&["targets"]);
    assert_eq!(code, 0, "{targets}");
    // Inferred inputs select the check and make its pass stale; they do not
    // become paths it owns.
    let inputs = format!(
        "{}{}",
        targets["targets"][0]["inputs"], targets["targets"][0]["extra_inputs"]
    );
    assert!(
        inputs.contains("crates/api/**") && inputs.contains("crates/core/**"),
        "{inputs}"
    );
    assert!(!inputs.contains("crates/web"), "{inputs}");
    assert_eq!(
        targets["targets"][0]["meta"]["understood"][0],
        "cargo test -p api"
    );

    // Existing projects receive a precise diagnostic when migrating an invalid alias.
    let invalid =
        ci_project("#![citrus(2)]\n#![tool(\"scripts/missing.sh\", cmd!(\"cargo test\"))]\n");
    let output = invalid.citrus(&["migrate", "--text"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("no file scripts/missing.sh"));
}

#[test]
fn tests_assert_what_a_change_would_run() {
    let project = Project::hrs(
        r##"
fn main() -> Result<(), String> {
    ci::signals("sh signals.sh")?;
    ci::label("scope-clyer", r#"{"signal":"scope:clyer"}"#)?;
    ci::profile("fast")?;
    let e2e = ci::profile("e2e")?;
    let pipeline = ci::group("pipeline")?;
    ci::paths(pipeline, vec!["scripts/**".to_string()])?;
    let contract = ci::check("contract")?;
    ci::in_group(contract, pipeline)?;
    ci::command(contract, "make ok")?;
    let extended = ci::check("e2e")?;
    ci::in_group(extended, pipeline)?;
    ci::in_profile(extended, e2e)?;
    ci::command(extended, "make ok")?;
    let docs = ci::group("docs")?;
    ci::paths(docs, vec!["docs/**".to_string()])?;
    ci::plan_test("a-script-runs-the-contract", "contract.hrs")?;
    ci::plan_test("the-e2e-profile-adds-its-check", "e2e.hrs")?;
    ci::plan_test("the-signal-command-sees-the-environment", "signal.hrs")?;
    ci::plan_test("an-unknown-path-is-unclaimed", "unknown.hrs")?;
    ci::plan_test("a-wrong-expectation-fails", "wrong.hrs")?;
    ci::plan_test("a-misspelled-check-fails", "misspelled.hrs")?;
    Ok(())
}
"##,
    );
    for (name, body) in [
        (
            "contract",
            r#"
    let plan = ci::plan_of(vec!["scripts/x.sh".to_string()])?;
    assert_eq!(ci::plan_entries(plan, "checks")?, vec!["pipeline.contract".to_string()]);
    assert!(ci::selects(plan, "pipeline.contract")?);
    assert_eq!(ci::owners(plan, "scripts/x.sh")?, vec!["pipeline.contract".to_string(), "pipeline.e2e".to_string()]);
    assert_eq!(ci::groups_of(plan, "scripts/x.sh")?, vec!["pipeline".to_string()]);
    assert_eq!(ci::plan_entries(plan, "unclaimed")?.len(), 0);
"#,
        ),
        (
            "e2e",
            r#"
    let plan = ci::plan_change(vec!["scripts/x.sh".to_string()], "e2e", vec![])?;
    assert_eq!(ci::plan_entries(plan, "checks")?, vec!["pipeline.contract".to_string(), "pipeline.e2e".to_string()]);
"#,
        ),
        (
            "signal",
            r#"
    let plan = ci::plan_change(vec!["docs/a.md".to_string()], "", vec!["SCOPE=clyer".to_string()])?;
    assert_eq!(ci::plan_entries(plan, "labels")?, vec!["scope-clyer".to_string()]);
    let plain = ci::plan_of(vec!["docs/a.md".to_string()])?;
    assert_eq!(ci::plan_entries(plain, "labels")?.len(), 0);
"#,
        ),
        (
            "unknown",
            r#"
    let plan = ci::plan_of(vec!["elsewhere/x".to_string()])?;
    assert_eq!(ci::plan_entries(plan, "checks")?.len(), 0);
    assert_eq!(ci::plan_entries(plan, "unclaimed")?, vec!["elsewhere/x".to_string()]);
"#,
        ),
        (
            "wrong",
            r#"
    let plan = ci::plan_of(vec!["docs/a.md".to_string()])?;
    assert!(ci::selects(plan, "pipeline.contract")?, "docs ran the contract");
"#,
        ),
        (
            "misspelled",
            r#"
    let plan = ci::plan_of(vec!["scripts/x.sh".to_string()])?;
    assert!(ci::selects(plan, "pipeline.contracts")?, "misspelled check");
"#,
        ),
    ] {
        project.write(
            &format!("{name}.hrs"),
            &format!("fn main() -> Result<(), String> {{{body}    Ok(())\n}}\n"),
        );
    }
    project.write(
        "signals.sh",
        "if [ \"$SCOPE\" = clyer ]; then echo 'SIGNAL scope:clyer'; fi\n",
    );
    project.commit("Hrust plan tests");
    let output = project.citrus(&["test", "--text"]);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(1), "{text}");
    for passing in [
        "a-script-runs-the-contract",
        "the-e2e-profile-adds-its-check",
        "the-signal-command-sees-the-environment",
        "an-unknown-path-is-unclaimed",
    ] {
        assert!(text.contains(&format!("test {passing} ... ok")), "{text}");
    }
    assert!(
        text.contains("test a-wrong-expectation-fails ... FAILED"),
        "{text}"
    );
    assert!(text.contains("docs ran the contract"), "{text}");
    assert!(
        text.contains("test a-misspelled-check-fails ... FAILED"),
        "{text}"
    );
    assert!(text.contains("misspelled check"), "{text}");
    assert!(text.contains("4 passed, 2 failed"), "{text}");
    let output = project.citrus(&["test", "unknown-path", "--text"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let output = project.citrus(&["test", "nothing-like-this"]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn deps_finds_files_the_compiler_read_outside_the_inputs() {
    let project = Project::v2(
        r#"#![citrus(2)]

check api {
    run!("cargo check -p api")?;
}
"#,
    );
    project.write(
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    project.write(
        "crates/api/Cargo.toml",
        "[package]\nname = \"api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    // A path Citrus cannot read when the file loads: only the compiler knows it.
    project.write(
        "crates/api/src/lib.rs",
        "pub const MESSAGE: &str = include_str!(concat!(\"../../../shared/\", \"msg.txt\"));\n",
    );
    project.write("shared/msg.txt", "hello\n");
    project.git(&["add", "-A"]);
    let target = project.root().join("target");
    let built = Command::new("cargo")
        .args(["check", "-q", "-p", "api"])
        .current_dir(project.root())
        .env("CARGO_TARGET_DIR", &target)
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let output = project.citrus(&["deps", "--text"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("✗ api reads shared/msg.txt (crate crates/api/src/lib.rs)"),
        "{text}"
    );
    project.write(
        "citrus.ci",
        "#![citrus(2)]\n\n#[reads(\"shared/**\")]\ncheck api {\n    run!(\"cargo check -p api\")?;\n}\n",
    );
    let output = project.citrus(&["deps", "--text"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(text.contains("1 checks understood as Cargo"), "{text}");
}

#[test]
fn a_reused_check_must_read_only_its_inputs() {
    let project = Project::v2(
        r#"#![citrus(2)]

#[paths("tools/check.py")]
#[cache]
check tool {
    run!("python3 -B tools/check.py")?;
}
"#,
    );
    project.write(
        "tools/check.py",
        // Built at run time: no word of the script names the file.
        "import pathlib\nassert (pathlib.Path('data') / 'limits.json').read_text().strip() == '{}'\n",
    );
    project.write("data/limits.json", "{}\n");
    project.git(&["add", "-A"]);
    let output = project.citrus(&["run", "tool", "--local", "--text"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("ran; read outside its inputs: data/limits.json"),
        "{text}"
    );
    // Not reused: it runs again.
    let (run, _) = project.json(&["run", "tool", "--local"]);
    assert_eq!(target(&run, "tool")["result"], "passed", "{run}");

    project.write(
        "citrus.ci",
        "#![citrus(2)]\n\n#[paths(\"tools/check.py\")]\n#[reads(\"data/**\")]\n#[cache]\ncheck tool {\n    run!(\"python3 -B tools/check.py\")?;\n}\n",
    );
    project.git(&["add", "-A"]);
    let (run, _) = project.json(&["run", "tool", "--local"]);
    assert_eq!(target(&run, "tool")["result"], "passed", "{run}");
    let (run, _) = project.json(&["run", "tool", "--local"]);
    assert_eq!(target(&run, "tool")["result"], "reused", "{run}");
}

#[test]
fn a_change_to_what_a_recipe_reads_selects_its_check() {
    let project = Project::v2(
        r#"#![citrus(2)]

#[paths("api/**")]
check api {
    run!("make test-api")?;
}

#[paths("web/**")]
check web {
    run!("make test-web")?;
}

/// The build machinery.
#[paths("make/**", "scripts/**")]
check machinery {
    run!("make ok")?;
}
"#,
    );
    project.write("Makefile", "include make/*.mk\nok:\n\t@true\n");
    project.write("make/api.mk", "test-api:\n\t@./scripts/api-test.sh\n");
    project.write("make/web.mk", "test-web:\n\t@true\n");
    project.write("scripts/api-test.sh", "#!/bin/sh\ntrue\n");
    project.write("api/a.txt", "a\n");
    project.write("web/w.txt", "w\n");
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "make",
    ]);
    let plan = |paths: &str| {
        project.write("paths.txt", paths);
        let output = project.citrus(&["plan", "--paths-file", "paths.txt", "--json"]);
        let plan: Value = serde_json::from_slice(&output.stdout).unwrap();
        plan["plan"]["targets"].clone()
    };
    // The recipe's Makefile and the script it runs select the check that
    // runs them, and still their owner.
    assert_eq!(
        plan("make/api.mk\n"),
        serde_json::json!(["api", "machinery"])
    );
    assert_eq!(
        plan("scripts/api-test.sh\n"),
        serde_json::json!(["api", "machinery"])
    );
    assert_eq!(
        plan("make/web.mk\n"),
        serde_json::json!(["web", "machinery"])
    );
    assert_eq!(plan("api/a.txt\n"), serde_json::json!(["api"]));
}

#[test]
fn checks_run_in_parallel_with_their_output_whole() {
    let project = Project::v2(
        r#"#![citrus(2)]

/// One browser at a time.
#[limit(1)]
service browser;

#[paths("src/**")]
group slow {
    check a {
        run!("python3 parallel.py a")?;
    }

    check b {
        run!("python3 parallel.py b")?;
    }

    check c {
        run!("sh -c 'echo c-begins; sleep 1; echo AssertionError: c broke; exit 3'")?;
    }

    #[needs(browser)]
    check e2e_one {
        run!("sh -c 'date +%s > e2e-one; sleep 1; date +%s >> e2e-one'")?;
    }

    #[needs(browser)]
    check e2e_two {
        run!("sh -c 'date +%s > e2e-two; sleep 1; date +%s >> e2e-two'")?;
    }
}
"#,
    );
    project.write(
        "parallel.py",
        r#"
from pathlib import Path
import sys
import time

name = sys.argv[1]
print(name + "-begins")
Path(".scratch").mkdir(exist_ok=True)
Path(".scratch/" + name).touch()
other = Path(".scratch/" + {"a": "b", "b": "a"}[name])
deadline = time.monotonic() + 10
while not other.exists():
    if time.monotonic() > deadline:
        raise RuntimeError("the other check did not start concurrently")
    time.sleep(0.05)
print(name + "-ends")
"#,
    );
    let (run, code) = project.json(&[
        "run", "--local", "--jobs", "5", "slow.a", "slow.b", "slow.c",
    ]);
    assert_eq!(code, 1, "{run}");
    assert_eq!(target(&run, "slow.a")["result"], "passed", "{run}");
    assert_eq!(target(&run, "slow.c")["result"], "failed", "{run}");
    assert!(
        target(&run, "slow.c")["first_error"]
            .as_str()
            .unwrap_or_default()
            .contains("AssertionError: c broke"),
        "{run}"
    );
    // Each check's output stays between its own markers.
    let log = fs::read_to_string(run["run"]["log"].as_str().unwrap()).unwrap();
    for name in ["a", "b"] {
        let start = log
            .find(&format!("CITRUS_TARGET target=slow.{name} status=START"))
            .unwrap();
        let end = log
            .find(&format!("CITRUS_TARGET target=slow.{name} status=PASS"))
            .unwrap();
        let segment = &log[start..end];
        assert!(
            segment.contains(&format!("{name}-begins"))
                && segment.contains(&format!("{name}-ends")),
            "{log}"
        );
        let other = if name == "a" { "b" } else { "a" };
        assert!(!segment.contains(&format!("{other}-begins")), "{log}");
    }
    // A service's limit keeps its checks apart.
    let (run, code) = project.json(&[
        "run",
        "--local",
        "--jobs",
        "4",
        "slow.e2e-one",
        "slow.e2e-two",
    ]);
    assert_eq!(code, 0, "{run}");
    let times = |file: &str| -> Vec<u64> {
        fs::read_to_string(project.root().join(file))
            .unwrap()
            .lines()
            .map(|line| line.trim().parse().unwrap())
            .collect()
    };
    let (one, two) = (times("e2e-one"), times("e2e-two"));
    assert!(
        one[1] <= two[0] || two[1] <= one[0],
        "overlapped: {one:?} {two:?}"
    );
}

#[test]
fn a_run_streams_its_protocol_for_an_outer_citrus() {
    let project = Project::new("");
    let output = citrus_command()
        // The machine's pool (~/.config/citrus/pool) is not the tests'.
        .env("CITRUS_POOL", "")
        .args(["run", "ok", "--local", "--text"])
        .current_dir(project.root())
        .env("CITRUS_PROTOCOL", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("CITRUS_TARGET target=ok status=START"),
        "{text}"
    );
    assert!(text.contains("fine"), "{text}");
    assert!(
        text.contains("CITRUS_TARGET target=ok status=PASS"),
        "{text}"
    );
}

#[test]
fn a_snapshot_without_git_runs_with_an_outside_repository() {
    let snapshot = tempfile::tempdir().unwrap();
    let repository = tempfile::tempdir().unwrap();
    let root = snapshot.path();
    fs::write(
        root.join("citrus.hrs"),
        r#"
fn main() -> Result<(), String> {
    let check = ci::check("nogit")?;
    ci::paths(check, vec!["src/**".to_string()])?;
    ci::command(check, "sh -c 'if git rev-parse --git-dir >/dev/null 2>&1; then exit 1; fi; echo no-git-here'")?;
    Ok(())
}
"#,
    )
    .unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/a.txt"), "a\n").unwrap();
    let git_dir = repository.path().join("snapshot.git");
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_DIR", &git_dir)
            .env("GIT_WORK_TREE", root)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    git(&["config", "core.worktree", root.to_str().unwrap()]);
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "snapshot",
    ]);
    assert!(!root.join(".git").exists());
    let output = citrus_command()
        // The machine's pool (~/.config/citrus/pool) is not the tests'.
        .env("CITRUS_POOL", "")
        .args(["run", "nogit", "--local", "--text"])
        .current_dir(root)
        .env("CITRUS_GIT_DIR", &git_dir)
        .env("CITRUS_PROTOCOL", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("no-git-here"), "{text}");
}

#[test]
fn a_service_stops_when_the_run_is_over() {
    let project = Project::v2(
        r#"#![citrus(2)]

/// A database for the checks.
service database {
    start { run!("sh -c 'echo started >> service.log'")?; }
    ready { run!("test -f service.log")?; }
    stop { run!("sh -c 'echo stopped >> service.log'")?; }
}

#[paths("src/**")]
#[needs(database)]
group db {
    check reads {
        run!("grep -q started service.log")?;
    }

    check breaks {
        run!("false")?;
    }
}
"#,
    );
    for jobs in ["1", "2"] {
        let _ = fs::remove_file(project.root().join("service.log"));
        let (run, code) = project.json(&[
            "run",
            "--local",
            "--force",
            "--jobs",
            jobs,
            "db.reads",
            "db.breaks",
        ]);
        assert_eq!(code, 1, "{run}");
        assert_eq!(target(&run, "db.reads")["result"], "passed", "{run}");
        let log = fs::read_to_string(project.root().join("service.log")).unwrap();
        assert_eq!(log, "started\nstopped\n", "jobs {jobs}: {run}");
    }
}

#[test]
fn a_run_plans_for_given_paths_and_tells_the_runner() {
    let project = Project::new(
        r#"#![runner(cmd!("sh pool.sh"))]
"#,
    );
    project.write(
        "pool.sh",
        "cp \"$CITRUS_PATHS\" given-paths\nfor t in $(cat \"$CITRUS_TARGETS\"); do echo \"CITRUS_TARGET target=$t status=PASS exit=0 seconds=0\"; done\n",
    );
    project.commit("pool");
    project.write("paths.txt", "other/x\n");
    // No diff with the base: the given path alone decides.
    let (run, code) = project.json(&["run", "--paths-file", "paths.txt", "--remote"]);
    assert_eq!(code, 0, "{run}");
    let names: Vec<&str> = run["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["target"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["fail"], "{run}");
    assert_eq!(
        fs::read_to_string(project.root().join("given-paths")).unwrap(),
        "other/x\n"
    );
}

/// `#[env_file]` adds a file's `KEY=VALUE` lines to a check's environment and
/// `${{NAME}}` in `#[env]` (`${NAME}` once read) names a variable set before it.
#[test]
fn a_check_takes_variables_from_an_env_file_and_refers_to_them() {
    let project = Project::new(
        r#"
#[paths("config/**")]
#[env_file("config/test.env")]
#[env(DATABASE_URL = "${{TEST_URL}}/db")]
check env {
    run!("sh -c 'test \"$DATABASE_URL\" = postgres://h:5432/db && test \"$PORT\" = 5432'")?;
}
"#,
    );
    project.write(
        "config/test.env",
        "# test stack\nTEST_URL=postgres://h:5432\nexport PORT=\"5432\"\n",
    );
    let (run, code) = project.json(&["run", "env"]);
    assert_eq!(code, 0, "{run}");
    assert_eq!(target(&run, "env")["result"], "passed", "{run}");
}

/// `env("NAME=value")` selects by the plan's environment.
#[test]
fn env_conditions_follow_the_plan_environment() {
    let project = Project::hrs(
        r##"
fn main() -> Result<(), String> {
    let check = ci::check("gated")?;
    ci::paths(check, vec!["src/**".to_string()])?;
    ci::when(check, r#"{"env":"GATE=1"}"#)?;
    ci::command(check, "true")?;
    ci::plan_test("gated-by-env", "env-plan.hrs")?;
    Ok(())
}
"##,
    );
    project.write(
        "env-plan.hrs",
        r#"
fn main() -> Result<(), String> {
    let enabled = ci::plan_change(vec!["src/a.txt".to_string()], "", vec!["GATE=1".to_string()])?;
    assert!(ci::selects(enabled, "gated")?);
    let disabled = ci::plan_of(vec!["src/a.txt".to_string()])?;
    assert!(!ci::selects(disabled, "gated")?);
    Ok(())
}
"#,
    );
    let output = project.citrus(&["test", "--text"]);
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The base had `first` before `second`. The next check starts beside the one that lands, so
/// two runs may start in the same second and their ids do not tell the order.
fn landed_before(project: &Project, first: &str, second: &str) -> bool {
    first != second
        && Command::new("git")
            .args(["merge-base", "--is-ancestor", first, second])
            .current_dir(project.root())
            .status()
            .unwrap()
            .success()
}

/// A worktree of `project` on a new branch with one committed change.
fn branch_with(project: &Project, name: &str, path: &str, content: &str) -> PathBuf {
    let dir = project.root().with_extension(name);
    let _ = fs::remove_dir_all(&dir);
    project.git(&[
        "worktree",
        "add",
        "-q",
        "-b",
        name,
        dir.to_str().unwrap(),
        "main",
    ]);
    let file = dir.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, content).unwrap();
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&dir)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        name,
    ]);
    dir
}

fn citrus_at(dir: &Path, queue_dir: &Path, args: &[&str]) -> (Value, i32) {
    citrus_at_env(dir, queue_dir, args, &[])
}

/// `citrus_at` with more environment (the queue processor it starts inherits it).
fn citrus_at_env(
    dir: &Path,
    queue_dir: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> (Value, i32) {
    let output = citrus_command()
        .args(args)
        .envs(env.iter().copied())
        .arg("--json")
        .current_dir(dir)
        .env("CITRUS_AGENT", "test")
        .env("CITRUS_QUEUE_DIR", queue_dir)
        .env("CITRUS_QUEUE_GATHER_SECONDS", "3")
        .env_remove("CLAUDECODE")
        .env_remove("CODEX_THREAD_ID")
        .output()
        .unwrap();
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "not JSON: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (value, output.status.code().unwrap_or(-1))
}

#[test]
fn batch_advice_names_ready_branches_for_a_full_run_and_queue_add() {
    let project = Project::new("");
    let _origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let a = branch_with(&project, "batch-a", "src/batch-a.txt", "a\n");
    let b = branch_with(&project, "batch-b", "src/batch-b.txt", "b\n");
    let dirty = branch_with(&project, "batch-dirty", "src/dirty.txt", "c\n");
    fs::write(dirty.join("src/dirty.txt"), "dirty\n").unwrap();
    let command = |args: &[&str]| {
        let output = citrus_command()
            .args(args)
            .arg("--json")
            .current_dir(&a)
            .env("CITRUS_QUEUE_DIR", queue_dir.path())
            .env("CITRUS_QUEUE_GATHER_SECONDS", "3")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        stderr.into_owned()
    };
    for args in [vec!["run", "--local"], vec!["queue", "add", "--wait"]] {
        let stderr = command(&args);
        assert!(stderr.contains("same product: batch-b"), "{stderr}");
        assert!(!stderr.contains("batch-dirty"), "{stderr}");
    }
    fs::remove_dir_all(a).unwrap();
    fs::remove_dir_all(b).unwrap();
    fs::remove_dir_all(dirty).unwrap();
}

/// 23.12: branches of these tests were reported to a real lead: the queue took the relay it
/// found on the machine, whatever the repository.
#[test]
fn a_repository_that_names_no_notifier_tells_nobody() {
    use std::os::unix::fs::PermissionsExt as _;
    let project = Project::new("");
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let told = bin.path().join("told");
    let relay = bin.path().join("owner-hub-relay");
    fs::write(&relay, format!("#!/bin/sh\ncat >> '{}'\n", told.display())).unwrap();
    fs::set_permissions(&relay, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let env = [
        ("PATH", path.as_str()),
        ("CITRUS_QUEUE_BATCH_SIZE", "1"),
        ("CITRUS_QUEUE_GATE", "0"),
    ];
    let state_dir = project.root().join(".git/citrus");
    fs::create_dir_all(&state_dir).unwrap();
    // Three branches land one by one within the hour: what the lead is told about.
    let land_three = |name: &str| {
        let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
        lock.lock().unwrap();
        let added: Vec<(PathBuf, String)> = (1..=3)
            .map(|number| {
                let branch = format!("{name}-{number}");
                let tree = branch_with(&project, &branch, &format!("src/{branch}.txt"), "1\n");
                let (added, code) = citrus_at_env(&tree, queue_dir.path(), &["queue", "add"], &env);
                assert_eq!(code, 0, "{added}");
                let id = added["queue"]["id"].as_str().unwrap().to_owned();
                (tree, id)
            })
            .collect();
        drop(lock);
        for (tree, id) in added {
            let (value, _) = citrus_at_env(&tree, queue_dir.path(), &["queue", "wait", &id], &env);
            assert_eq!(value["queue"]["state"], "merged", "{value}");
        }
    };
    land_three("quiet");
    assert!(!told.exists(), "{}", fs::read_to_string(&told).unwrap());

    let command = serde_json::to_string(&[relay.to_str().unwrap()]).unwrap();
    project.git(&["config", "citrus.notify", &command]);
    land_three("loud");
    let text = fs::read_to_string(&told).unwrap();
    assert!(text.contains("loud-3"), "{text}");
}

#[test]
fn the_queue_lands_a_batch_and_leaves_out_the_branch_that_breaks_it() {
    let project = Project::new("");
    let origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let a = branch_with(&project, "qa", "src/qa.txt", "a\n");
    let b = branch_with(&project, "qb", "src/qb.txt", "b\n");
    let broken = branch_with(&project, "qc", "other/qc", "breaks `fail`\n");
    let mut ids = Vec::new();
    for dir in [&a, &b, &broken] {
        let (added, code) = citrus_at(dir, queue_dir.path(), &["queue", "add"]);
        assert_eq!(code, 0, "{added}");
        assert_eq!(added["queue"]["state"], "queued", "{added}");
        ids.push(added["queue"]["id"].as_str().unwrap().to_owned());
    }
    // Asking again returns the same entry.
    let (again, _) = citrus_at(&a, queue_dir.path(), &["queue", "add"]);
    assert_eq!(again["queue"]["id"], ids[0].as_str());

    let (first, code) = citrus_at(&a, queue_dir.path(), &["queue", "wait", &ids[0]]);
    assert_eq!(code, 0, "{first}");
    assert_eq!(first["queue"]["state"], "merged", "{first}");
    let (second, code) = citrus_at(&b, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{second}");
    assert_eq!(second["queue"]["state"], "merged", "{second}");
    let (third, code) = citrus_at(&broken, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 1, "{third}");
    assert_eq!(third["queue"]["state"], "failed", "{third}");
    assert!(
        third["queue"]["note"]
            .as_str()
            .unwrap()
            .contains("fail failed"),
        "{third}"
    );
    // The first batch held all three.
    let (status, _) = citrus_at(&a, queue_dir.path(), &["queue", "list"]);
    assert!(status["queue"].as_array().unwrap().len() >= 3, "{status}");
    let landed = Command::new("git")
        .args(["log", "--format=%s", "main"])
        .current_dir(&origin)
        .output()
        .unwrap()
        .stdout;
    let landed = String::from_utf8_lossy(&landed);
    assert!(landed.contains("qa\n"), "{landed}\n{status}");
    assert!(landed.contains("qb\n"), "{landed}\n{status}");
    assert!(!landed.contains("qc"), "{landed}\n{status}");
    assert!(landed.contains("Merge qb into main"), "{landed}\n{status}");

    // Two of the three reached main; the failed one is not a merge wait.
    let (stats, _) = citrus_at(&a, queue_dir.path(), &["stats"]);
    let wait = &stats["stats"]["merge_wait"];
    assert_eq!(wait["landed"], 2, "{stats}");
    let seconds = |key: &str| wait[key].as_i64().unwrap();
    assert!(seconds("median") <= seconds("p90"), "{stats}");
    assert!(seconds("p90") <= seconds("worst"), "{stats}");
}

#[test]
fn urgent_entry_lands_alone_before_waiting_regular_entries() {
    let project = Project::new("");
    let _origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let state_dir = project.root().join(".git/citrus");
    fs::create_dir_all(&state_dir).unwrap();
    let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
    lock.lock().unwrap();

    let a = branch_with(&project, "qa", "src/qa.txt", "a\n");
    let b = branch_with(&project, "qb", "src/qb.txt", "b\n");
    let urgent = branch_with(&project, "urgent", "src/urgent.txt", "urgent\n");
    for dir in [&a, &b] {
        let (added, code) = citrus_at(dir, queue_dir.path(), &["queue", "add"]);
        assert_eq!(code, 0, "{added}");
        assert_eq!(added["queue"]["solo"], false);
    }
    // It turns urgent while it already waits.
    for (args, solo) in [
        (vec!["queue", "add"], false),
        (vec!["queue", "add", "--solo"], true),
    ] {
        let (added, code) = citrus_at(&urgent, queue_dir.path(), &args);
        assert_eq!(code, 0, "{added}");
        assert_eq!(added["queue"]["solo"], solo);
    }
    drop(lock);

    let (urgent, code) = citrus_at(&urgent, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{urgent}");
    let (a, code) = citrus_at(&a, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{a}");
    let (b, code) = citrus_at(&b, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{b}");
    assert_eq!(a["queue"]["batch"], b["queue"]["batch"]);
    assert_ne!(urgent["queue"]["batch"], a["queue"]["batch"]);
    let merged = urgent["queue"]["merged"].as_str().unwrap();
    let commit = a["queue"]["commit"].as_str().unwrap();
    let status = Command::new("git")
        .args(["merge-base", "--is-ancestor", commit, merged])
        .current_dir(project.root())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1), "regular entry landed before urgent");
}

/// `src/*.txt` is checked by `ok`, which has passed quickly; `heavy/**` by a check without a pass.
#[test]
fn a_light_entry_does_not_wait_for_a_heavy_one_queued_before_it() {
    let project =
        Project::new("#[paths(\"heavy/**\")]\ncheck unproven {\n    run!(\"true\")?;\n}\n");
    let _origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let light = branch_with(&project, "light", "src/light.txt", "light\n");
    let heavy = branch_with(&project, "heavy", "heavy/x.txt", "heavy\n");
    // The history that makes `ok` a quick check.
    let (run, code) = citrus_at(&light, queue_dir.path(), &["run", "--local"]);
    assert_eq!(code, 0, "{run}");

    let state_dir = project.root().join(".git/citrus");
    fs::create_dir_all(&state_dir).unwrap();
    let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
    lock.lock().unwrap();
    for dir in [&heavy, &light] {
        let (added, code) = citrus_at_env(
            dir,
            queue_dir.path(),
            &["queue", "add"],
            &[("CITRUS_QUEUE_GATE", "0")],
        );
        assert_eq!(code, 0, "{added}");
    }
    drop(lock);

    let (light, code) = citrus_at(&light, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{light}");
    let (heavy, code) = citrus_at(&heavy, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{heavy}");
    assert_ne!(light["queue"]["batch"], heavy["queue"]["batch"]);
    let status = Command::new("git")
        .args([
            "merge-base",
            "--is-ancestor",
            heavy["queue"]["commit"].as_str().unwrap(),
            light["queue"]["merged"].as_str().unwrap(),
        ])
        .current_dir(project.root())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1), "the heavy entry landed first");
}

#[test]
fn lanes_devices_and_the_board_stay_with_the_installed_build() {
    use std::os::unix::fs::PermissionsExt as _;
    let project = Project::new("");
    let pin = "0123456789abcdef0123456789abcdef01234567";
    fs::create_dir_all(project.root().join(".citrus")).unwrap();
    fs::write(project.root().join(".citrus/pin"), format!("{pin}\n")).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let fake = cache.path().join(format!("citrus-{pin}"));
    fs::write(&fake, "#!/bin/sh\necho pinned\n").unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let pinned = |args: &[&str]| {
        let output = citrus_command()
            .args(args)
            .current_dir(project.root())
            .env_remove("CITRUS_NO_PIN")
            .env_remove("CITRUS_BIN")
            .env("CITRUS_CACHE_DIR", cache.path())
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim() == "pinned"
    };
    assert!(pinned(&["status"]));
    assert!(!pinned(&["device", "--help"]));
    assert!(!pinned(&["--json", "lane", "--help"]));
    assert!(!pinned(&["work", "show", "--help"]));
    assert!(!pinned(&["works", "--help"]));
    assert!(!pinned(&["tasks", "--help"]));
    assert!(!pinned(&["browser", "hold", "--help"]));
    assert!(pinned(&["work", "new", "x", "--unit", "shop"]));
    // A configuration only the pinned build can read.
    fs::write(project.root().join("citrus.hrs"), "not a configuration {").unwrap();
    assert!(pinned(&["works"]));
}

#[test]
fn the_queue_processor_hands_over_to_the_build_its_base_pins() {
    // 14.12: waiters on older builds started the processor three times in a
    // night, and batches ran with an older Citrus than main pinned.
    let project = Project::new("");
    let origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let state_dir = project.root().join(".git/citrus");
    fs::create_dir_all(&state_dir).unwrap();
    let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
    lock.lock().unwrap();
    let a = branch_with(&project, "qa", "src/qa.txt", "a\n");
    let (added, code) = citrus_at(&a, queue_dir.path(), &["queue", "add"]);
    assert_eq!(code, 0, "{added}");
    drop(lock);

    let pin = "0123456789abcdef0123456789abcdef01234567";
    commit_upstream(&origin, ".citrus/pin", &format!("{pin}\n"));
    let cache = tempfile::tempdir().unwrap();
    let marker = cache.path().join("ran");
    let fake = cache.path().join(format!("citrus-{pin}"));
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"$* $CITRUS_QUEUE_HANDOVER\" > {}\n",
            marker.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();

    let output = citrus_command()
        .args(["queue", "work"])
        .current_dir(&a)
        .env("CITRUS_AGENT", "test")
        .env("CITRUS_QUEUE_DIR", queue_dir.path())
        .env("CITRUS_CACHE_DIR", cache.path())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{log}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        log.contains("handing the queue to the pinned build"),
        "{log}"
    );
    let ran = fs::read_to_string(&marker).unwrap_or_default();
    assert_eq!(ran.trim(), format!("queue work {pin}"), "{log}");
    // Nothing landed with the old build.
    let (entry, _) = citrus_at(&a, queue_dir.path(), &["queue", "list"]);
    assert_eq!(entry["queue"][0]["state"], "queued", "{entry}");
}

#[test]
fn merge_train_checks_ahead_and_resumes_after_a_restart() {
    use std::os::fd::AsRawFd;

    let checks = ["a", "b", "c", "d"]
        .map(|name| {
            format!(
                "#[paths(\"proof/{name}\")]\ncheck {name} {{ run!(\"sh proof.sh {name}\")?; }}\n"
            )
        })
        .join("\n");
    let project = Project::v2(&format!("#![citrus(2)]\n{checks}"));
    project.write(
        "proof.sh",
        r#"echo "$1" >> "$TRAIN_DIR/executions"
if test "$1" = b; then
    for i in $(seq 1 800); do
        test ! -f "$TRAIN_DIR/release" || exit 1
        sleep 0.1
    done
    exit 2
fi
"#,
    );
    project.commit("checks for the merge train");
    let origin = with_origin(&project);
    let queue = tempfile::tempdir().unwrap();
    let control = tempfile::tempdir().unwrap();
    let branches = ["a", "b", "c", "d"].map(|name| {
        branch_with(
            &project,
            &format!("train-{name}"),
            &format!("proof/{name}"),
            name,
        )
    });

    // Queue all four branches before starting the process the test will restart.
    let state = project.root().join(".git/citrus");
    fs::create_dir_all(&state).unwrap();
    let lock = fs::File::create(state.join("queue.lock")).unwrap();
    // SAFETY: this test owns the descriptor and keeps it through all four adds.
    assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) }, 0);
    let started = Instant::now();
    let queued = branches.each_ref().map(|branch| {
        let (entry, code) = citrus_at(branch, queue.path(), &["queue", "add"]);
        assert_eq!(code, 0, "{entry}");
        entry["queue"]["id"].as_str().unwrap().to_owned()
    });
    drop(lock);

    let log_path = queue.path().join("queue.log");
    let start_processor = || {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap();
        citrus_command()
            .current_dir(project.root())
            .env("CITRUS_QUEUE_DIR", queue.path())
            .env("CITRUS_QUEUE_BATCH_SIZE", "2")
            .env("TRAIN_DIR", control.path())
            .args(["queue", "work"])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap()
    };
    let mut processor = start_processor();
    let deadline = Instant::now() + Duration::from_secs(40);
    let (front, next) = loop {
        let log = fs::read_to_string(&log_path).unwrap_or_default();
        let runs = fs::read_to_string(control.path().join("executions")).unwrap_or_default();
        if runs.lines().any(|entry| entry == "b")
            && let Some(next) = log
                .lines()
                .find(|line| line.contains("checking ahead of the base"))
                .and_then(|line| line.split_whitespace().last())
        {
            let (listed, _) = citrus_at(&branches[0], queue.path(), &["queue"]);
            let front = listed["queue"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == queued[0])
                .unwrap();
            assert_eq!(front["state"], "checking", "{listed}");
            break (front["run"].as_str().unwrap().to_owned(), next.to_owned());
        }
        assert!(Instant::now() < deadline, "{log}\n{runs}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let (checked, code) = citrus_at(&branches[2], queue.path(), &["wait", &next]);
    assert_eq!(code, 0, "{checked}");
    assert_eq!(checked["run"]["state"], "passed", "{checked}");
    let (blocked, _) = citrus_at(&branches[0], queue.path(), &["show", &front]);
    assert_eq!(blocked["run"]["state"], "running", "{blocked}");

    processor.kill().unwrap();
    processor.wait().unwrap();
    let mut restarted = start_processor();
    fs::write(control.path().join("release"), "").unwrap();
    assert!(restarted.wait().unwrap().success());

    let log = fs::read_to_string(&log_path).unwrap();
    assert!(log.contains(&format!("run {front} failed")), "{log}");
    let proofs = fs::read_to_string(control.path().join("executions")).unwrap();
    for green in ["a", "c", "d"] {
        assert_eq!(
            proofs.lines().filter(|line| *line == green).count(),
            1,
            "{proofs}\n{log}"
        );
    }
    let (listed, _) = citrus_at(&branches[0], queue.path(), &["queue"]);
    for (index, id) in queued.iter().enumerate() {
        let row = listed["queue"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == *id)
            .unwrap();
        assert_eq!(
            row["state"],
            if index == 1 { "failed" } else { "merged" },
            "{listed}"
        );
    }
    let landed = Command::new("git")
        .current_dir(origin)
        .args(["log", "--format=%s", "main"])
        .output()
        .unwrap();
    let landed = String::from_utf8_lossy(&landed.stdout);
    assert!(
        landed.contains("train-d") && !landed.contains("train-b"),
        "{landed}"
    );
    eprintln!(
        "merge train: {:.2}s, {} check runs; {} red executions",
        started.elapsed().as_secs_f64(),
        log.lines()
            .filter(|line| line.contains(": run r-") || line.contains("checking ahead of the base"))
            .count(),
        proofs.lines().filter(|line| *line == "b").count(),
    );
}

#[test]
fn the_queue_cancels_a_slow_combined_check_and_checks_both_halves() {
    let project = Project::new(
        r#"
#[paths("src/*.txt")]
#[cache(false)]
check combined {
    run!("sh -c 'if test -f src/first.txt && test -f src/second.txt && ! git cat-file -e origin/main:src/first.txt 2>/dev/null; then sleep 30; fi'")?;
}
"#,
    );
    let _origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let first = branch_with(&project, "first", "src/first.txt", "first");
    let second = branch_with(&project, "second", "src/second.txt", "second");
    // The processor the first add starts gathers until the second one joins its batch.
    let settings = [
        ("CITRUS_QUEUE_SPLIT_SECONDS", "1"),
        ("CITRUS_QUEUE_GATHER_SECONDS", "5"),
    ];
    let (a, code) = citrus_at_env(&first, queue_dir.path(), &["queue", "add"], &settings);
    assert_eq!(code, 0, "{a}");
    let (b, code) = citrus_at_env(&second, queue_dir.path(), &["queue", "add"], &settings);
    assert_eq!(code, 0, "{b}");
    let (settled, code) = citrus_at(&second, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{settled}");
    let (settled, code) = citrus_at(&first, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{settled}");
    let log = fs::read_to_string(queue_dir.path().join("queue.log")).unwrap();
    let cancelled = log
        .lines()
        .find_map(|line| line.split_once("reached the batch check time limit; cancelling"))
        .and_then(|(prefix, _)| prefix.split_whitespace().last())
        .unwrap_or_else(|| panic!("{log}"));
    assert!(log.contains("timed out; checking 1 and 1 apart"), "{log}");
    let (run, _) = citrus_at(&first, queue_dir.path(), &["show", cancelled]);
    assert_eq!(run["run"]["state"], "cancelled", "{run}");
}

#[test]
fn the_xcode_lane_defers_an_ad_hoc_build_and_points_at_the_queued_commit() {
    let project = Project::new("");
    let _origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let lanes = tempfile::tempdir().unwrap();
    let branch = branch_with(&project, "lane-queued", "src/lane.txt", "queued");
    fs::write(
        lanes.path().join("priority-queues"),
        project.dir.path().display().to_string(),
    )
    .unwrap();
    // Its own Xcode lock: the Mac's real iOS builds hold /tmp/telenok-xc-build.lock
    // for an hour and more, and this test hung behind them (21.12).
    let lock = lanes.path().join("xc-build.lock");
    fs::write(
        lanes.path().join("policy.json"),
        serde_json::json!({"mac-xcode": {
            "name": "mac-xcode", "capacity": 1, "legacy_lock": lock.to_str().unwrap()
        }})
        .to_string(),
    )
    .unwrap();
    let env = [("CITRUS_LANES_DIR", lanes.path().to_str().unwrap())];
    let (queued, code) = citrus_at_env(&branch, queue_dir.path(), &["queue", "add"], &env);
    assert_eq!(code, 0, "{queued}");
    let id = queued["queue"]["id"].as_str().unwrap();
    let (status, _) = citrus_at_env(&branch, queue_dir.path(), &["status"], &env);
    assert_eq!(status["queue"]["oldest_entry_id"], id);
    assert!(status["queue"]["oldest_wait_seconds"].is_i64());
    let command = |dir: &Path| {
        let mut command = citrus_command();
        command
            .current_dir(dir)
            .envs(env)
            .args(["--text", "lane", "run", "mac-xcode"]);
        command
    };
    let duplicate = command(&branch).args(["--", "true"]).output().unwrap();
    assert!(!duplicate.status.success());
    assert!(
        String::from_utf8_lossy(&duplicate.stderr).contains(&format!("citrus queue wait {id}"))
    );

    let marker = lanes.path().join("admitted");
    let mut adhoc = command(project.dir.path())
        .args(["--", "touch"])
        .arg(&marker)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(800));
    assert!(adhoc.try_wait().unwrap().is_none());
    assert!(!marker.exists());
    let delivery = command(&branch)
        .env("CITRUS_RUN_PRIORITY", "40")
        .args(["--", "true"])
        .output()
        .unwrap();
    assert!(
        delivery.status.success(),
        "{}",
        String::from_utf8_lossy(&delivery.stderr)
    );
    let (settled, code) = citrus_at(&branch, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{settled}");
    assert!(adhoc.wait().unwrap().success());
    assert!(marker.exists());
}

/// The 21.12 kernel panic in small: a parent with workers, each under the limit,
/// all together over it. The lane stops every one of them, also a worker in a
/// process group of its own.
#[cfg(target_os = "macos")]
#[test]
fn a_lane_command_over_its_memory_is_stopped_with_all_its_workers() {
    let lanes = tempfile::tempdir().unwrap();
    let pids = lanes.path().join("pids");
    let worker = "$SIG{TERM}='IGNORE'; setpgrp(0,0) if $ARGV[1]; \
         open(my $f,'>>',$ARGV[0]); print $f \"$$\\n\"; close $f; \
         my $x='a' x (120<<20); sleep 60";
    let run = |limit: &str| {
        citrus_command()
            .env("CITRUS_LANES_DIR", lanes.path())
            .env("CITRUS_LANE_MEMORY_MIB", limit)
            // Not the pool slot's tree the tests themselves run in.
            .current_dir(lanes.path())
            .args(["--text", "lane", "run", "memory-test", "--", "sh", "-c"])
            .arg("perl -e \"$1\" \"$2\" 0 & perl -e \"$1\" \"$2\" 1 & sleep \"$3\"")
            .args(["sh", worker])
            .arg(&pids)
            .arg(if limit == "200" { "60" } else { "5" })
            .output()
            .unwrap()
    };
    let started = Instant::now();
    let output = run("200");
    let said = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(137), "{said}");
    assert!(
        said.contains("over its own CITRUS_LANE_MEMORY_MIB=200"),
        "{said}"
    );
    assert!(started.elapsed() < Duration::from_secs(40));
    std::thread::sleep(Duration::from_millis(500));
    let listed = fs::read_to_string(&pids).unwrap();
    assert_eq!(listed.lines().count(), 2, "{listed}");
    for pid in listed.lines() {
        // SAFETY: signal 0 only checks for existence.
        let gone = unsafe { libc::kill(pid.parse().unwrap(), 0) } != 0;
        assert!(gone, "worker {pid} outlived the lane");
    }
    let history = fs::read_to_string(lanes.path().join("history.jsonl")).unwrap();
    assert!(history.contains("\"outcome\":\"memory\""), "{history}");
    // The same command under its limit runs to its end.
    let output = run("2000");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// 24.12: most simulators came by `citrus lane run`, past the rule for `citrus device`.
#[test]
fn any_command_of_a_device_lane_waits_for_a_release() {
    let lanes = tempfile::tempdir().unwrap();
    let file = |name: &str| lanes.path().join(name);
    let run = |lane: &str| {
        let mut command = citrus_command();
        command
            .env("CITRUS_LANES_DIR", lanes.path())
            .env_remove("CITRUS_LANE")
            .env_remove("RUNNER_ENVIRONMENT")
            // Not the pool slot's tree the tests themselves run in.
            .current_dir(lanes.path())
            .args(["--text", "lane", "run", lane]);
        command
    };
    let wait = |what: &str, ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mut release = run("heavy")
        .env("CITRUS_RELEASE_ID", "rel-test")
        .args(["--priority", "release", "--label", "garvis", "--", "sh", "-c"])
        .arg("touch started; for i in $(seq 1 1200); do test ! -f go || exit 0; sleep 0.1; done; exit 1")
        .spawn()
        .unwrap();
    wait("the release never started", &|| file("started").exists());
    let devices = ["mac-sim", "android-emu"].map(|lane| {
        let said = fs::File::create(file(&format!("{lane}.said"))).unwrap();
        let child = run(lane)
            .args(["--", "touch", &format!("{lane}.booted")])
            .stderr(said)
            .spawn()
            .unwrap();
        (lane, child)
    });
    for (lane, _) in &devices {
        wait(&format!("{lane} did not wait"), &|| {
            fs::read_to_string(file(&format!("{lane}.said")))
                .unwrap()
                .contains("waiting for the Mac before a device: release garvis")
        });
        assert!(!file(&format!("{lane}.booted")).exists(), "{lane}");
    }
    fs::write(file("go"), "").unwrap();
    assert!(release.wait().unwrap().success());
    // What the load of this machine says next is another test's matter.
    for (_, mut child) in devices {
        // SAFETY: a signal to this test's own child.
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        child.wait().unwrap();
    }
}

/// `citrus lane run --disk-free --disk-stop`: the command waits for its own
/// space without holding the lane, and is stopped with its group under the limit.
#[test]
fn a_lane_command_keeps_its_own_disk_limits() {
    let lanes = tempfile::tempdir().unwrap();
    let file = |name: &str| lanes.path().join(name);
    let free = |gib: &str| {
        // Whole at once: a look in between must not read an empty file.
        fs::write(file("free.new"), gib).unwrap();
        fs::rename(file("free.new"), file("free")).unwrap();
    };
    let citrus = |args: &[&str]| {
        let mut command = citrus_command();
        command
            .env("CITRUS_LANES_DIR", lanes.path())
            .env("CITRUS_TEST_DISK_FREE", file("free"))
            // Not the pool slot's tree the tests themselves run in.
            .current_dir(lanes.path())
            .args(["--text", "lane"])
            .args(args);
        command
    };
    let wait = |what: &str, ready: &mut dyn FnMut() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !ready() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let text = |name: &str| fs::read_to_string(file(name)).unwrap_or_default();

    free("30");
    let refused = citrus(&["run", "bench", "--disk-free", "15", "--disk-stop", "22"])
        .args(["--", "true"])
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(2));
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(
        said.contains("--disk-stop 22 is over --disk-free 15"),
        "{said}"
    );
    // Waiting inside a lane or a pool job would hold what others need.
    for (name, inside) in [
        ("CITRUS_LANE", "the lane work"),
        ("CITRUS_POOL_RUN", "a pool job"),
    ] {
        let refused = citrus(&["run", "bench", "--disk-free", "22", "--", "true"])
            .env(name, "work")
            .output()
            .unwrap();
        assert_eq!(refused.status.code(), Some(2));
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(
            said.contains(&format!("do not work inside {inside}")),
            "{said}"
        );
    }

    free("18");
    let mut build = citrus(&["run", "bench", "--disk-free", "22", "--disk-stop", "15"])
        .args(["--label", "build", "--", "sh", "-c"])
        .arg("sleep 300 & echo $! > worker.new; mv worker.new worker; wait")
        .stderr(fs::File::create(file("said")).unwrap())
        .spawn()
        .unwrap();
    let why = "waiting for disk: 18.0 GiB free, needs 22 GiB";
    wait("the build did not say why it waits", &mut || {
        text("said").contains(why)
    });
    let status = citrus(&["status"]).output().unwrap();
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains(why), "{status}");
    // The lane has one place, and the command behind the build gets it.
    let mut other = citrus(&["run", "bench", "--", "true"]).spawn().unwrap();
    wait("a command with enough space was held back", &mut || {
        other
            .try_wait()
            .unwrap()
            .is_some_and(|status| status.success())
    });
    assert!(!file("worker").exists());

    free("22");
    wait("the build did not start", &mut || file("worker").exists());
    free("14");
    let mut code = None;
    wait("the build was not stopped", &mut || {
        code = build.try_wait().unwrap();
        code.is_some()
    });
    let said = text("said");
    assert_eq!(code.unwrap().code(), Some(137), "{said}");
    assert!(
        said.contains("build has 14.0 GiB of disk left, under its --disk-stop 15"),
        "{said}"
    );
    let worker: i32 = text("worker").trim().parse().unwrap();
    // SAFETY: signal 0 only checks for existence.
    wait("a worker outlived the lane", &mut || unsafe {
        libc::kill(worker, 0) != 0
    });
    let history = text("history.jsonl");
    assert!(history.contains("\"outcome\":\"disk\""), "{history}");
}

/// `citrus lane book`: another's command waits while the booking is open, the
/// task's own runs, and the end of the booking lets the other go.
#[test]
fn a_booked_lane_runs_only_its_task() {
    let lanes = tempfile::tempdir().unwrap();
    let file = |name: &str| lanes.path().join(name);
    let citrus = |args: &[&str]| {
        let mut command = citrus_command();
        command
            .env("CITRUS_LANES_DIR", lanes.path())
            .env_remove("CITRUS_LANE")
            .env_remove("CITRUS_POOL_RUN")
            .env_remove("CITRUS_RELEASE_ID")
            .env_remove("RUNNER_ENVIRONMENT")
            // Not the pool slot's tree the tests themselves run in.
            .current_dir(lanes.path())
            .args(["--text", "lane"])
            .args(args);
        command
    };
    let said = |args: &[&str]| {
        let output = citrus(args).output().unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned()
                + &String::from_utf8_lossy(&output.stderr),
        )
    };
    assert!(said(&["run", "bench", "--", "true"]).0);
    let (booked, text) = said(&[
        "book",
        "bench",
        "--minutes",
        "30",
        "--label",
        "calls",
        "--disk-free",
        "1000000",
    ]);
    assert!(booked, "{text}");
    let id = text
        .split_whitespace()
        .find_map(|word| word.strip_prefix("CITRUS_BOOKING="))
        .unwrap()
        .to_owned();
    let (twice, text) = said(&["book", "bench", "--minutes", "5", "--label", "render"]);
    assert!(!twice && text.contains("is taken: calls"), "{text}");
    let mut other = citrus(&["run", "bench", "--", "touch", "other"])
        .stderr(fs::File::create(file("said")).unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !fs::read_to_string(file("said"))
        .unwrap()
        .contains("booked until")
    {
        assert!(Instant::now() < deadline, "the other command did not wait");
        std::thread::sleep(Duration::from_millis(50));
    }
    // The task comes later and passes the one that waits; a disk limit of its
    // own goes before the booking's.
    let own = citrus(&["run", "bench", "--disk-free", "1", "--", "touch", "own"])
        .env("CITRUS_BOOKING", &id)
        .status()
        .unwrap();
    assert!(own.success() && file("own").exists());
    // The disk limits of the booking reach a command that names none.
    let starved = citrus(&["run", "bench", "--", "touch", "starved"])
        .env("CITRUS_BOOKING", &id)
        .stderr(fs::File::create(file("starved-said")).unwrap())
        .spawn();
    let mut starved = starved.unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !fs::read_to_string(file("starved-said"))
        .unwrap()
        .contains("needs 1000000 GiB")
    {
        assert!(Instant::now() < deadline, "the booking's limit is not used");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!file("starved").exists());
    assert!(!file("other").exists());
    let (_, status) = said(&["status"]);
    assert!(status.contains("calls (in use)"), "{status}");
    assert!(said(&["unbook", &id]).0);
    assert!(other.wait().unwrap().success());
    assert!(file("other").exists());
    // The booking is over; the space is short all the same.
    assert!(starved.try_wait().unwrap().is_none());
    starved.kill().unwrap();
    starved.wait().unwrap();
    assert!(!file("starved").exists());
}

/// 24.12: a command queued before the limit was raised kept waiting under the
/// old one, and `lane status` did not say for what.
#[test]
fn a_raised_lane_limit_lets_in_a_command_that_already_waits() {
    let lanes = tempfile::tempdir().unwrap();
    let limit = |capacity: usize| {
        fs::write(
            lanes.path().join("policy.json"),
            serde_json::json!({"places-test": {"name": "places-test", "capacity": capacity}})
                .to_string(),
        )
        .unwrap();
    };
    limit(1);
    let command = |args: &[&str]| {
        let mut command = citrus_command();
        command
            .current_dir(lanes.path())
            .env("CITRUS_LANES_DIR", lanes.path())
            .args(["lane"])
            .args(args);
        command
    };
    let lane = || {
        let output = command(&["status", "--json"]).output().unwrap();
        let status: Value = serde_json::from_slice(&output.stdout).unwrap();
        let lanes = status["lanes"].as_array().unwrap().clone();
        lanes
            .into_iter()
            .find(|lane| lane["lane"] == "places-test")
            .unwrap_or_default()
    };
    let until = |what: &str, ready: &dyn Fn(&Value) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let state = lane();
            if ready(&state) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {state}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let open = lanes.path().join("open");
    let hold = "while [ ! -e \"$1\" ]; do sleep 0.05; done";
    let start = |label: &str| {
        command(&["run", "places-test", "--label", label, "--"])
            .args(["sh", "-c", hold, "sh"])
            .arg(&open)
            .spawn()
            .unwrap()
    };
    let mut first = start("first");
    until("first never ran", &|lane| {
        lane["running"][0]["label"] == "first"
    });
    let mut second = start("second");
    until("the wait has no reason", &|lane| {
        lane["waiting"][0]["note"] == "1 of 1 places taken: first"
    });
    limit(2);
    until("second kept the old limit", &|lane| {
        lane["running"]
            .as_array()
            .is_some_and(|rows| rows.len() == 2)
    });
    fs::write(&open, "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
}

#[test]
fn queue_preflight_runs_between_a_waiting_release_and_agent_check() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    let lint = ci::check("lint")?;
    ci::paths(lint, vec!["lint/*".to_string()])?;
    ci::command(lint, "sh lint.sh")?;
    Ok(())
}
"#,
    );
    project.write(
        "lint.sh",
        r#"if test -f lint/red; then
    "$TEST_CITRUS" lane run preflight-test --label preflight -- \
        sh -c 'echo preflight >> "$1"' sh "$TEST_ORDER" || exit
    exit 1
fi
"#,
    );
    project.commit("lint with a lane");
    let _origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let lanes = tempfile::tempdir().unwrap();
    let order = lanes.path().join("order");
    let unblock = lanes.path().join("unblock");
    let red = branch_with(&project, "preflight-red", "lint/red", "red");
    let other = branch_with(&project, "preflight-independent", "src/other.txt", "ok");
    let (seed, code) = citrus_at(
        project.root(),
        queue_dir.path(),
        &["run", "lint", "--local"],
    );
    assert_eq!(code, 0, "{seed}");

    let command = || {
        let mut command = citrus_command();
        command
            .current_dir(&red)
            .env("CITRUS_LANES_DIR", lanes.path())
            .env("CITRUS_QUEUE_DIR", queue_dir.path());
        command
    };
    let wait_for_lane = |label: &str, state: &str| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let output = command()
                .args(["lane", "status", "--json"])
                .output()
                .unwrap();
            let status: Value = serde_json::from_slice(&output.stdout).unwrap();
            if status["lanes"].as_array().unwrap().iter().any(|lane| {
                lane["lane"] == "preflight-test"
                    && lane[state]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|row| row["label"] == label)
            }) {
                break;
            }
            assert!(Instant::now() < deadline, "{label} never {state}: {status}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mut blocker = command()
        .args([
            "lane",
            "run",
            "preflight-test",
            "--label",
            "blocker",
            "--",
            "sh",
            "-c",
            "for i in $(seq 1 800); do test ! -f \"$1\" || exit 0; sleep 0.1; done; exit 1",
            "sh",
        ])
        .arg(&unblock)
        .spawn()
        .unwrap();
    wait_for_lane("blocker", "running");

    let waiter = |label: &str, priority: &str| {
        let mut waiter = command();
        waiter
            .args([
                "lane",
                "run",
                "preflight-test",
                "--label",
                label,
                "--priority",
                priority,
                "--",
                "sh",
                "-c",
                "echo \"$1\" >> \"$2\"",
                "sh",
                label,
            ])
            .arg(&order);
        // Release priority comes from a release (a self-declared one is an
        // owner build).
        if priority == "release" {
            waiter.env("CITRUS_RELEASE_ID", "rel-test");
        }
        waiter.spawn().unwrap()
    };
    let mut agent = waiter("agent", "agent-check");
    wait_for_lane("agent", "waiting");
    let mut release = waiter("release", "release");
    wait_for_lane("release", "waiting");

    let add = command()
        .args(["queue", "add", "--json"])
        .env("TEST_CITRUS", env!("CARGO_BIN_EXE_citrus"))
        .env("TEST_ORDER", &order)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_lane("preflight", "waiting");

    let mut independent = command()
        .current_dir(&other)
        .args(["queue", "add", "--json"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while independent.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            fs::write(&unblock, "").unwrap();
            let _ = independent.kill();
            let _ = independent.wait();
            let _ = blocker.wait();
            let _ = add.wait_with_output();
            let _ = release.wait();
            let _ = agent.wait();
            panic!("an unrelated submission waited behind preflight");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let independent = independent.wait_with_output().unwrap();
    let accepted: Value = serde_json::from_slice(&independent.stdout).unwrap();
    assert!(independent.status.success(), "{accepted}");
    assert!(accepted["queue"]["id"].is_string(), "{accepted}");

    fs::write(unblock, "").unwrap();
    assert!(blocker.wait().unwrap().success());
    assert!(release.wait().unwrap().success());
    let refused = add.wait_with_output().unwrap();
    assert!(!refused.status.success());
    let refused: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert!(
        refused["error"]
            .as_str()
            .unwrap()
            .contains("not queued: quick checks failed"),
        "{refused}"
    );
    assert!(agent.wait().unwrap().success());
    assert_eq!(
        fs::read_to_string(order).unwrap(),
        "release\npreflight\nagent\n"
    );
}

#[test]
fn queue_add_lets_other_submitters_in_while_its_quick_checks_run() {
    // 13.12: one `queue add` held queue-add.lock for 5 h 44 min while its
    // checks waited, and nine other branches could not even be queued.
    let project = Project::new(
        r#"
#[paths("lint/*")]
check lint {
    run!("sh lint.sh")?;
}
"#,
    );
    let flags = tempfile::tempdir().unwrap();
    let started = flags.path().join("started");
    let go = flags.path().join("go");
    project.write("lint/a", "good\n");
    project.write(
        "lint.sh",
        &format!(
            "if [ -e lint/slow ]; then touch {0}; i=0; while [ ! -e {1} ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done; fi\n",
            started.display(),
            go.display()
        ),
    );
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "lint",
    ]);
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let seed = branch_with(&project, "lseed", "lint/seed", "fine\n");
    let (ran, code) = citrus_at(&seed, queue_dir.path(), &["run", "lint", "--local"]);
    assert_eq!(code, 0, "{ran}");

    let slow = branch_with(&project, "lslow", "lint/slow", "slow\n");
    let mut child = citrus_command()
        .args(["queue", "add", "--json"])
        .current_dir(&slow)
        .env("CITRUS_AGENT", "test")
        .env("CITRUS_QUEUE_DIR", queue_dir.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the quick check never started"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "queue add ended before its check"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // While the check runs, another submitter can take the lock.
    let lock = project.root().join(".git/citrus/queue-add.lock");
    let file = fs::OpenOptions::new().write(true).open(&lock).unwrap();
    assert!(
        file.try_lock().is_ok(),
        "queue add holds {} through its checks",
        lock.display()
    );
    drop(file);
    fs::write(&go, "").unwrap();
    assert!(child.wait().unwrap().success());
    let (listed, _) = citrus_at(&slow, queue_dir.path(), &["queue", "list"]);
    assert_eq!(
        listed["queue"].as_array().map(Vec::len),
        Some(1),
        "{listed}"
    );
}

#[test]
fn light_entries_have_their_turn_after_a_heavy_one_landed() {
    let project = Project::new(
        r#"
#[paths("heavy/*")]
check heavy {
    run!("sleep 6")?;
}
#[paths("light/*")]
check light {
    run!("true")?;
}
"#,
    );
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let env = [
        ("CITRUS_QUEUE_LIGHT_SECONDS", "4"),
        ("CITRUS_QUEUE_GATE", "0"),
    ];
    let at = |tree: &Path, args: &[&str]| citrus_at_env(tree, queue_dir.path(), args, &env);
    // A pass of each on record: their usual time is known.
    let seed = branch_with(&project, "turn-seed", "light/seed", "1\n");
    fs::create_dir_all(seed.join("heavy")).unwrap();
    fs::write(seed.join("heavy/seed"), "1\n").unwrap();
    let (ran, code) = at(&seed, &["run", "heavy", "light", "--local"]);
    assert_eq!(code, 0, "{ran}");

    let add = |tree: &Path| {
        let (added, code) = at(tree, &["queue", "add"]);
        assert_eq!(code, 0, "{added}");
        added["queue"]["id"].as_str().unwrap().to_owned()
    };
    let landed = |tree: &Path, id: &str| {
        let (value, _) = at(tree, &["queue", "wait", id]);
        assert_eq!(value["queue"]["state"], "merged", "{value}");
        value["queue"]["merged"].as_str().unwrap().to_owned()
    };
    let first = branch_with(&project, "turn-first", "heavy/first", "1\n");
    let id = add(&first);
    landed(&first, &id);

    // Another processor takes over: all it knows is in the store.
    let lock_path = project.root().join(".git/citrus/queue.lock");
    let lock = fs::OpenOptions::new().write(true).open(lock_path).unwrap();
    lock.lock().unwrap();
    let heavy = branch_with(&project, "turn-heavy", "heavy/second", "1\n");
    let light = branch_with(&project, "turn-light", "light/second", "1\n");
    let (heavy_id, light_id) = (add(&heavy), add(&light));
    drop(lock);
    let (light, heavy) = (landed(&light, &light_id), landed(&heavy, &heavy_id));
    assert!(
        landed_before(&project, &light, &heavy),
        "light {light}, heavy {heavy}"
    );
}

#[test]
fn a_branch_keeps_its_place_in_the_queue_when_its_commit_changes() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    let check = ci::check("check")?;
    ci::paths(check, vec!["src/**".to_string()])?;
    ci::command(check, "true")?;
    Ok(())
}
"#,
    );
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let env = [("CITRUS_QUEUE_BATCH_SIZE", "1")];
    let add = |tree: &Path| {
        let (added, code) = citrus_at_env(tree, queue_dir.path(), &["queue", "add"], &env);
        assert_eq!(code, 0, "{added}");
        added["queue"]["id"].as_str().unwrap().to_owned()
    };
    let state_dir = project.root().join(".git/citrus");
    fs::create_dir_all(&state_dir).unwrap();
    let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
    lock.lock().unwrap();
    let first = branch_with(&project, "place-first", "src/first", "1\n");
    let second = branch_with(&project, "place-second", "src/second", "1\n");
    let replaced = add(&first);
    let later = add(&second);
    fs::write(first.join("src/first"), "2\n").unwrap();
    let committed = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["commit", "-qam", "fixed"])
        .current_dir(&first)
        .status()
        .unwrap();
    assert!(committed.success());
    let fixed = add(&first);
    assert_ne!(fixed, replaced);
    drop(lock);
    let landed = |tree: &Path, id: &str| {
        let (value, _) = citrus_at_env(tree, queue_dir.path(), &["queue", "wait", id], &env);
        assert_eq!(value["queue"]["state"], "merged", "{value}");
        value["queue"]["merged"].as_str().unwrap().to_owned()
    };
    let (later, fixed) = (landed(&second, &later), landed(&first, &fixed));
    assert!(
        landed_before(&project, &fixed, &later),
        "fixed {fixed}, later {later}"
    );
}

#[test]
fn a_second_queue_processor_leaves_before_it_compiles_the_configuration() {
    // It would fail on this configuration, had it read it.
    let project = Project::hrs("fn main() -> Result<(), String> { nonsense }\n");
    let queue_dir = tempfile::tempdir().unwrap();
    let work = || {
        citrus_command()
            .args(["queue", "work"])
            .current_dir(project.root())
            .env("CITRUS_QUEUE_DIR", queue_dir.path())
            .status()
            .unwrap()
            .code()
    };
    let state_dir = project.root().join(".git/citrus");
    fs::create_dir_all(&state_dir).unwrap();
    let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
    lock.lock().unwrap();
    assert_eq!(work(), Some(0));
    drop(lock);
    assert_ne!(work(), Some(0));
}

#[test]
fn a_paused_queue_starts_no_processor_until_it_is_resumed() {
    let project = Project::new("");
    let _origin = with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let tree = branch_with(&project, "paused", "src/paused.txt", "a\n");
    let at = |args: &[&str]| citrus_at(&tree, queue_dir.path(), args);
    let (paused, code) = at(&["queue", "pause", "calls", "are", "tested"]);
    assert_eq!(code, 0, "{paused}");
    assert_eq!(paused["paused"], "calls are tested");

    let (added, code) = at(&["queue", "add"]);
    assert_eq!(code, 0, "{added}");
    let id = added["queue"]["id"].as_str().unwrap().to_owned();
    // Each of these started one before.
    assert_eq!(at(&["status"]).0["queue"]["paused"], "calls are tested");
    let work = citrus_command()
        .args(["queue", "work"])
        .current_dir(&tree)
        .env("CITRUS_QUEUE_DIR", queue_dir.path())
        .output()
        .unwrap();
    assert!(work.status.success());
    let said = String::from_utf8_lossy(&work.stdout).into_owned();
    assert!(
        said.contains("the queue is paused: calls are tested"),
        "{said}"
    );
    let (list, _) = at(&["queue"]);
    assert_eq!(list["processing"], false, "{list}");
    assert_eq!(list["queue"][0]["state"], "queued", "{list}");
    assert!(!queue_dir.path().join("queue.log").exists());

    let (resumed, code) = at(&["queue", "resume"]);
    assert_eq!(code, 0, "{resumed}");
    assert!(resumed["paused"].is_null(), "{resumed}");
    let landed = at(&["queue", "wait", &id]).0;
    assert_eq!(landed["queue"]["state"], "merged", "{landed}");
}

#[test]
fn queue_add_without_a_verdict_in_time_leaves_the_check_to_the_queue() {
    // 14.12: a submitter waited two hours for its quick checks to get a lane.
    let project = Project::new(
        r#"
#[paths("lint/*")]
check lint {
    run!("sh lint.sh")?;
}
"#,
    );
    let flags = tempfile::tempdir().unwrap();
    let go = flags.path().join("go");
    project.write("lint/a", "good\n");
    project.write(
        "lint.sh",
        &format!(
            "if [ -e lint/slow ]; then i=0; while [ ! -e {0} ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; [ -e {0} ]; fi\n",
            go.display()
        ),
    );
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "lint",
    ]);
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let seed = branch_with(&project, "bseed", "lint/seed", "fine\n");
    let (ran, code) = citrus_at(&seed, queue_dir.path(), &["run", "lint", "--local"]);
    assert_eq!(code, 0, "{ran}");

    let slow = branch_with(&project, "bslow", "lint/slow", "slow\n");
    let (added, code) = citrus_at_env(
        &slow,
        queue_dir.path(),
        &["queue", "add"],
        &[("CITRUS_QUEUE_GATE_SECONDS", "1")],
    );
    fs::write(&go, "").unwrap();
    assert_eq!(code, 0, "{added}");
    assert_eq!(added["queue"]["state"], "queued", "{added}");
    // The branch still lands only after its check.
    let (landed, code) = citrus_at(&slow, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{landed}");
    assert_eq!(landed["queue"]["state"], "merged", "{landed}");
}

#[test]
fn queue_add_runs_the_quick_checks_first_and_queues_nothing_red() {
    let project = Project::new(
        r#"
#[paths("lint/*")]
check lint {
    run!("sh lint.sh")?;
}
"#,
    );
    project.write("lint/a", "good\n");
    project.write(
        "lint.sh",
        "if grep -rq bad lint; then echo 'lint: bad'; exit 1; fi\n",
    );
    project.git(&["add", "-A"]);
    project.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "lint",
    ]);
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    // A pass on record makes `lint` a quick check (its recent passes took seconds).
    let seed = branch_with(&project, "qseed", "lint/seed", "fine\n");
    let (ran, code) = citrus_at(&seed, queue_dir.path(), &["run", "lint", "--local"]);
    assert_eq!(code, 0, "{ran}");

    let red = branch_with(&project, "qred", "lint/b", "bad\n");
    let output = citrus_command()
        .args(["queue", "add", "--json"])
        .current_dir(&red)
        .env("CITRUS_AGENT", "test")
        .env("CITRUS_QUEUE_DIR", queue_dir.path())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let show = |args: &[&str]| {
        let out = citrus_command()
            .args(args)
            .current_dir(&red)
            .env("CITRUS_AGENT", "test")
            .output()
            .unwrap();
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };
    assert!(
        !output.status.success(),
        "{stderr}\nshow: {}\nlog: {}\nfiles: {:?}",
        show(&["show", "last", "--json"]),
        show(&["log", "last", "--full", "--text"]),
        fs::read_dir(red.join("lint"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>()
    );
    // With --json the refusal is the answer's `error`.
    let refused: Value = serde_json::from_slice(&output.stdout).unwrap();
    let error = refused["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("not queued: quick checks failed"),
        "{refused}"
    );
    assert!(error.contains("lint failed"), "{refused}");
    let (listed, _) = citrus_at(&red, queue_dir.path(), &["queue", "list"]);
    assert!(listed["queue"].as_array().unwrap().is_empty(), "{listed}");

    // Skipped on request (the batch then finds it); a green branch is checked and queued.
    let (forced, code) = citrus_at_env(
        &red,
        queue_dir.path(),
        &["queue", "add"],
        &[("CITRUS_QUEUE_GATE", "0")],
    );
    assert_eq!(code, 0, "{forced}");
    assert_eq!(forced["queue"]["state"], "queued", "{forced}");
    let green = branch_with(&project, "qgreen", "lint/c", "good\n");
    let (added, code) = citrus_at(&green, queue_dir.path(), &["queue", "add"]);
    assert_eq!(code, 0, "{added}");
    assert_eq!(added["queue"]["state"], "queued", "{added}");
    let (landed, code) = citrus_at(&green, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 0, "{landed}");
    assert_eq!(landed["queue"]["state"], "merged", "{landed}");
    let (dropped, code) = citrus_at(&red, queue_dir.path(), &["queue", "wait"]);
    assert_eq!(code, 1, "{dropped}");
    assert_eq!(dropped["queue"]["state"], "failed", "{dropped}");
}

#[test]
fn tracked_work_follows_its_queue_entry_to_the_release() {
    let project = release_project();
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let branch = branch_with(&project, "qt", "src/qt.txt", "tracked\n");
    let at = |args: &[&str]| citrus_at(&branch, queue_dir.path(), args);
    let (created, code) = at(&["work", "new", "Tracked change", "--id", "tracked"]);
    assert_eq!(code, 0, "{created}");
    let (closed, _) = at(&["work", "new", "Closed one", "--id", "closed-one"]);
    assert_eq!(closed["task"]["step"], "open");
    at(&["work", "close", "closed-one"]);
    // A closed task queues nothing.
    let (refused, code) = at(&["queue", "add", "--task", "closed-one"]);
    assert_ne!(code, 0, "{refused}");
    let (listed, _) = at(&["queue", "list"]);
    assert!(listed["queue"].as_array().unwrap().is_empty(), "{listed}");

    let (claimed, _) = at(&["work", "claim", "t-tracked", "--as", "agent-q"]);
    assert_eq!(claimed["task"]["turn"], "agent", "{claimed}");
    let (done, code) = at(&[
        "queue",
        "add",
        "--task",
        "tracked",
        "--release",
        "app",
        "--wait-release",
    ]);
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["queue"]["state"], "released", "{done}");
    let release = done["queue"]["started_releases"]
        .as_str()
        .unwrap()
        .strip_prefix("app=")
        .unwrap()
        .to_owned();
    // `works` shows what is stored: nothing has read the release yet.
    let (stored, _) = at(&["works"]);
    assert_eq!(stored["works"][0]["step"], "in-queue", "{stored}");
    let (shown, code) = at(&["work", "show", "t-tracked"]);
    assert_eq!(code, 0, "{shown}");
    // `app` has no verify step: released, and the lead verifies by hand.
    assert_eq!(shown["task"]["step"], "released", "{shown}");
    assert_eq!(shown["task"]["turn"], "lead", "{shown}");
    assert_eq!(shown["task"]["units"], "app", "{shown}");
    // Merged: the claimant's part is done.
    assert_eq!(shown["task"]["claimed_by"], "", "{shown}");
    let links = shown["links"].as_array().unwrap();
    for (kind, value) in [
        ("queue", done["queue"]["id"].as_str().unwrap()),
        ("release", release.as_str()),
        ("branch", "qt"),
    ] {
        assert!(
            links
                .iter()
                .any(|link| link["kind"] == kind && link["value"] == value),
            "{kind} {value}: {shown}"
        );
    }
    assert_eq!(
        shown["progress"]["merged"][0][0], done["queue"]["merged"],
        "{shown}"
    );
    // Released and not verified: stuck only past its own threshold.
    let (calm, _) = at(&["works", "--stuck", "--unreleased-after", "0s"]);
    assert!(calm["stuck"].as_array().unwrap().is_empty(), "{calm}");
    let (stuck, _) = at(&["works", "--stuck", "--unverified-after", "0s"]);
    let row = &stuck["stuck"][0];
    assert_eq!(row["kind"], "unverified", "{stuck}");
    assert!(
        row["text"]
            .as_str()
            .unwrap()
            .contains("no verify or postcheck step"),
        "{stuck}"
    );
    let (verified, code) = at(&["work", "verify", "t-tracked", "smoke passed"]);
    assert_eq!(code, 0, "{verified}");
    assert_eq!(verified["task"]["step"], "verified", "{verified}");
    let (stuck, _) = at(&["works", "--stuck", "--unverified-after", "0s"]);
    assert!(stuck["stuck"].as_array().unwrap().is_empty(), "{stuck}");
}

#[test]
fn queue_and_release_history_use_persisted_state_without_compiling_config() {
    let project = Project::new("");
    project.write("citrus.hrs", "invalid project configuration {");
    let (queue, code) = project.json(&["queue", "list"]);
    assert_eq!(code, 0, "{queue}");
    assert_eq!(queue["queue"], serde_json::json!([]));
    let (history, code) = project.json(&["release", "history", "my_unit"]);
    assert_eq!(code, 0, "{history}");
    assert_eq!(history["unit"], "my-unit");
    assert_eq!(history["releases"], serde_json::json!([]));
}

/// A fork whose tasks live on another repository's board (`#![work_board]`).
fn fork_of(board_origin: &Path) -> Project {
    let fork = release_project();
    fork.extend_hrs(&format!(
        "    ci::work_board(\"origin\", {:?})?;\n",
        board_origin.display().to_string()
    ));
    fork.git(&["add", "-A"]);
    fork.git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "board",
    ]);
    with_origin(&fork);
    fork
}

#[test]
fn a_forks_queue_and_releases_move_the_boards_task() {
    let board = Project::new("");
    let board_origin = with_origin(&board);
    let fork = fork_of(&board_origin);
    let queue_dir = tempfile::tempdir().unwrap();
    let (created, code) = board.json(&["work", "new", "Fork change", "--id", "fork-change"]);
    assert_eq!(code, 0, "{created}");
    board.json(&["work", "new", "Fork by hand", "--id", "fork-hand"]);

    // The fork sees the board's tasks and claims them there.
    let branch = branch_with(&fork, "fq", "src/fq.txt", "forked\n");
    let at = |args: &[&str]| citrus_at(&branch, queue_dir.path(), args);
    let (claimed, code) = at(&["work", "claim", "fork-change", "--as", "agent-f"]);
    assert_eq!(code, 0, "{claimed}");
    let (done, code) = at(&[
        "queue",
        "add",
        "--task",
        "fork-change",
        "--release",
        "app",
        "--wait-release",
    ]);
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["queue"]["state"], "released", "{done}");
    let entry = done["queue"]["id"].as_str().unwrap().to_owned();

    // The board reads the fork's entry and release in the fork's schema.
    let (shown, code) = board.json(&["work", "show", "t-fork-change"]);
    assert_eq!(code, 0, "{shown}");
    assert_eq!(shown["task"]["step"], "released", "{shown}");
    assert_eq!(shown["task"]["units"], "app", "{shown}");
    assert_eq!(
        shown["progress"]["merged"][0][0], done["queue"]["merged"],
        "{shown}"
    );
    let links = shown["links"].as_array().unwrap();
    let queue_link = links
        .iter()
        .find(|link| link["kind"] == "queue")
        .unwrap_or_else(|| panic!("{shown}"));
    let value = queue_link["value"].as_str().unwrap();
    assert!(value.starts_with(&format!("{entry}@citrus_")), "{shown}");
    assert!(links.iter().any(|link| link["kind"] == "repo"), "{shown}");
    // The fork shows the same task, as the board stores it.
    let (seen, _) = at(&["work", "show", "fork-change"]);
    assert_eq!(seen["task"]["step"], "released", "{seen}");
    let (listed, _) = at(&["works"]);
    assert!(
        listed["works"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == "t-fork-hand"),
        "{listed}"
    );
    let (fresh, code) = board.json(&["work", "new", "After first list", "--id", "after-list"]);
    assert_eq!(code, 0, "{fresh}");
    let (listed, code) = at(&["works"]);
    assert_eq!(code, 0, "{listed}");
    assert!(
        listed["works"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == "t-after-list"),
        "{listed}"
    );

    // Merged in the fork and released there by hand later: the release that
    // carries the merge (asked in the fork's Git directory) counts.
    let hand = branch_with(&fork, "fh", "src/fh.txt", "by hand\n");
    let (merged, code) = citrus_at(
        &hand,
        queue_dir.path(),
        &["queue", "add", "--task", "fork-hand", "--wait"],
    );
    assert_eq!(code, 0, "{merged}");
    citrus_at(
        &hand,
        queue_dir.path(),
        &["work", "link", "fork-hand", "--unit", "app"],
    );
    let (shown, _) = board.json(&["work", "show", "t-fork-hand"]);
    assert_eq!(shown["task"]["step"], "merged", "{shown}");
    fork.git(&["pull", "-q", "origin", "main"]);
    let (release, code) = citrus_at(
        &worktree_at(&fork, "by-hand", "main"),
        queue_dir.path(),
        &["release", "start", "app", "--approve", "--unchecked"],
    );
    assert_eq!(code, 0, "{release}");
    let (shown, _) = board.json(&["work", "show", "t-fork-hand"]);
    assert_eq!(shown["task"]["step"], "released", "{shown}");
}

#[test]
fn a_merged_task_whose_unit_is_not_released_is_stuck() {
    let project = release_project();
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let branch = branch_with(&project, "qu", "src/qu.txt", "unreleased\n");
    let at = |args: &[&str]| citrus_at(&branch, queue_dir.path(), args);
    let (created, code) = at(&[
        "work",
        "new",
        "Needs app",
        "--id",
        "needs-app",
        "--unit",
        "app",
    ]);
    assert_eq!(code, 0, "{created}");
    let (done, code) = at(&["queue", "add", "--task", "needs-app", "--wait"]);
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["queue"]["state"], "merged", "{done}");
    let (shown, _) = at(&["work", "show", "t-needs-app"]);
    assert_eq!(shown["task"]["step"], "merged", "{shown}");
    assert_eq!(shown["task"]["turn"], "lead", "{shown}");
    let (stuck, _) = at(&["works", "--stuck", "--unreleased-after", "0s"]);
    let row = stuck["stuck"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["task"] == "t-needs-app")
        .cloned()
        .unwrap_or_else(|| panic!("{stuck}"));
    assert_eq!(row["kind"], "unreleased", "{stuck}");
    assert!(
        row["text"].as_str().unwrap().contains("app not released"),
        "{stuck}"
    );
    // Not yet past the default 15 minutes.
    let (calm, _) = at(&["works", "--stuck"]);
    assert!(calm["stuck"].as_array().unwrap().is_empty(), "{calm}");
    // Released by hand from the base: the release that carries the merge counts.
    project.git(&["pull", "-q", "origin", "main"]);
    let by_hand = worktree_at(&project, "by-hand", "main");
    let (release, code) = citrus_at(
        &by_hand,
        queue_dir.path(),
        &["release", "start", "app", "--approve", "--unchecked"],
    );
    assert_eq!(code, 0, "{release}");
    let (shown, _) = at(&["work", "show", "t-needs-app"]);
    assert_eq!(shown["task"]["step"], "released", "{shown}");
}

#[test]
fn a_task_whose_entry_failed_returns_the_turn_and_follows_the_next_entry() {
    let project = Project::new("");
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    // other/* is checked by `fail`: this branch cannot land.
    let branch = branch_with(&project, "qf", "other/qf", "breaks `fail`\n");
    let at = |args: &[&str]| citrus_at(&branch, queue_dir.path(), args);
    at(&["work", "new", "Fragile", "--id", "fragile"]);
    at(&["work", "claim", "fragile", "--as", "agent-f"]);
    let (failed, code) = at(&["queue", "add", "--task", "fragile", "--wait"]);
    assert_eq!(code, 1, "{failed}");
    assert_eq!(failed["queue"]["state"], "failed", "{failed}");
    let (stuck, code) = at(&["works", "--stuck", "--exit-code"]);
    assert_eq!(code, 1, "{stuck}");
    let row = &stuck["stuck"][0];
    assert_eq!(row["kind"], "queue_failed", "{stuck}");
    assert_eq!(row["to"], "agent", "{stuck}");
    let (shown, _) = at(&["work", "show", "fragile"]);
    assert_eq!(shown["task"]["step"], "in-queue", "{shown}");
    assert_eq!(shown["task"]["turn"], "agent", "{shown}");
    // Fixed and queued again without --task: the new entry follows the task.
    let git = |args: &[&str]| {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&branch)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["rm", "-q", "other/qf"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "fix",
    ]);
    let (landed, code) = at(&["queue", "add", "--wait"]);
    assert_eq!(code, 0, "{landed}");
    let (shown, _) = at(&["work", "show", "fragile"]);
    assert!(
        shown["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["kind"] == "queue" && link["value"] == landed["queue"]["id"]),
        "{shown}"
    );
    assert_eq!(shown["task"]["step"], "merged", "{shown}");
    let (stuck, _) = at(&["works", "--stuck"]);
    assert!(stuck["stuck"].as_array().unwrap().is_empty(), "{stuck}");
    // The worktree reused for another branch: its entry is not the task's.
    git(&["checkout", "-q", "-b", "qf-next"]);
    fs::write(branch.join("src/next.txt"), "next\n").unwrap();
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=t",
        "-c",
        "user.email=t@t",
        "commit",
        "-qm",
        "next",
    ]);
    let (other, code) = at(&["queue", "add", "--wait"]);
    assert_eq!(code, 0, "{other}");
    let (shown, _) = at(&["work", "show", "fragile"]);
    assert!(
        !shown["links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|link| link["value"] == other["queue"]["id"] || link["value"] == "qf-next"),
        "{shown}"
    );
    assert_eq!(shown["task"]["step"], "merged", "{shown}");
}

#[test]
fn a_run_waits_for_the_run_already_checking_the_same_inputs() {
    let project = Project::new(
        "#[paths(\"src/*.txt\")]\ncheck waits {\n    run!(\"sh -c 'sleep 6'\")?;\n}\n",
    );
    let other = project.root().with_extension("same-inputs");
    let _ = fs::remove_dir_all(&other);
    project.git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        other.to_str().unwrap(),
        "HEAD",
    ]);
    // Another snapshot, the same inputs of `waits`.
    fs::write(other.join("other/y"), "elsewhere\n").unwrap();
    let (first, code) = project.json(&["run", "waits", "--detach"]);
    assert_eq!(code, 0, "{first}");
    std::thread::sleep(Duration::from_millis(1500));
    let output = citrus_command()
        .args(["run", "waits", "--json"])
        .current_dir(&other)
        .env("CITRUS_AGENT", "test")
        .env_remove("CLAUDECODE")
        .env_remove("CODEX_THREAD_ID")
        .output()
        .unwrap();
    let second: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_ne!(second["run"]["id"], first["run"]["id"], "{second}");
    let row = target(&second, "waits");
    assert_eq!(row["result"], "passed", "{second}");
    assert_eq!(row["reason"], "joined", "{second}");
    assert_eq!(row["evidence_run"], first["run"]["id"], "{second}");
}

/// 25.12: a run keeps its start in whole seconds. Of two runs started in one second the random
/// end of the id chose the first one, and half of the time the later run checked again.
#[test]
fn a_run_joins_the_one_started_before_it_in_the_same_second() {
    let project = Project::new(
        "#[paths(\"src/*.txt\")]\ncheck waits {\n    run!(\"sh -c 'sleep 60'\")?;\n}\n",
    );
    let other = project.root().with_extension("same-second");
    let _ = fs::remove_dir_all(&other);
    let dir = other.to_str().unwrap();
    project.git(&["worktree", "add", "-q", "--detach", dir, "HEAD"]);
    fs::write(other.join("other/y"), "elsewhere\n").unwrap();
    let queue_dir = tempfile::tempdir().unwrap();
    let at = |dir: &Path, args: &[&str]| citrus_at(dir, queue_dir.path(), args).0;
    // `r-20261225-075825-0f82c4d7`: all but the end is the second it started in.
    let second = |id: &str| id.rsplit_once('-').unwrap().0.to_owned();
    let mut same = 0;
    for _ in 0..30 {
        let past = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        std::thread::sleep(Duration::from_nanos(1_000_000_000 - u64::from(past)));
        let [first, later] = [project.root(), other.as_path()].map(|dir| {
            let run = at(dir, &["run", "waits", "--detach"]);
            run["run"]["id"].as_str().unwrap().to_owned()
        });
        let started = Instant::now();
        let shown = loop {
            let shown = at(&other, &["show", &later]);
            if target(&shown, "waits")["result"] != "pending" {
                break shown;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "{shown}");
            std::thread::sleep(Duration::from_millis(100));
        };
        let row = target(&shown, "waits");
        assert_eq!(
            row["reason"], "joined",
            "{later} beside {first}, {same} pairs of one second before: {shown}"
        );
        assert_eq!(row["evidence_run"], first, "{shown}");
        at(&other, &["cancel", &later]);
        at(project.root(), &["cancel", &first]);
        same += usize::from(second(&first) == second(&later));
        if same == 8 {
            break;
        }
    }
    assert!(same > 0, "no two runs started in one second");
}

#[test]
fn a_queued_branch_marked_for_release_is_released_after_it_lands() {
    let project = release_project();
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let branch = branch_with(&project, "qr", "src/qr.txt", "released\n");
    let (refused, code) = citrus_at(
        &branch,
        queue_dir.path(),
        &["queue", "add", "--release", "nope"],
    );
    assert_eq!(code, 2, "{refused}");
    let (done, code) = citrus_at(
        &branch,
        queue_dir.path(),
        &["queue", "add", "--release", "app", "--wait-release"],
    );
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["queue"]["state"], "released", "{done}");
    let started = done["queue"]["started_releases"].as_str().unwrap();
    let id = started.strip_prefix("app=").unwrap();
    let (release, _) = project.json(&["release", "show", id]);
    assert_eq!(release["release"]["state"], "passed", "{release}");
    assert_eq!(
        release["release"]["commit"].as_str().unwrap(),
        done["queue"]["merged"].as_str().unwrap(),
        "{release}"
    );
}

/// A project whose release `app` logs in and applies `prod`, a fake cluster in `kube`; its check of
/// src/ takes a few seconds and fails on a file that says `broken`. Builds are logged in
/// `kube/builds` as `<artifact> <key>`.
fn queue_release_project(kube: &Path) -> Project {
    let project = Project::new(
        r#"#![main("main")]
#![free_version(cmd!("sh free.sh"))]

#[paths("src/**")]
check guard {
    run!("sh guard.sh")?;
}

#[inputs("src/**")]
#[build(provider = "command", run = cmd!("sh build.sh {{artifact}} {{key}}"))]
artifact api;

#[kubernetes(kubectl = "./kubectl.py", namespace = "shop")]
#[record(annotation = "example.com/release", tag_prefix = "v")]
#[deploy("api", api)]
environment prod;

#[environment(prod)]
#[version(initial = "1.0.0")]
release app {
    step login(r: Release) {
        run!("sh login.sh")?;
    }

    #[production]
    step apply(r: Release) {
        run!("citrus apply prod --approve")?;
    }
}
"#,
    );
    let kube = kube.display().to_string();
    project.write("free.sh", "echo RELEASE=$CITRUS_VERSION\n");
    project.write(
        "guard.sh",
        "sleep 5\nif grep -rq broken src; then echo 'AssertionError: broken'; exit 1; fi\n",
    );
    project.write(
        "build.sh",
        &format!("echo \"$1 $2\" >> {kube}/builds\necho IMAGE=registry.example/$1@sha256:$2\n"),
    );
    project.write(
        "login.sh",
        &format!("printf '%s\\t%s\\n' \"$DOCKER_CONFIG\" \"$PWD\" >> {kube}/logins\n"),
    );
    project.write(
        "kubectl.py",
        &FAKE_KUBECTL.replace(".kube/", &format!("{kube}/")),
    );
    let mut perms = fs::metadata(project.root().join("kubectl.py"))
        .unwrap()
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    fs::set_permissions(project.root().join("kubectl.py"), perms).unwrap();
    project.commit("release config");
    let state = serde_json::json!({
        "deployments": {"api": {"image": "registry.example/api@sha256:old", "annotations": {"example.com/release": "1.0.0"}}},
        "cronjobs": {}, "lease": "api-old", "jobs": []
    });
    fs::write(format!("{kube}/state.json"), state.to_string()).unwrap();
    project
}

/// Building beside the checks is opt-in (`queue::prebuild_enabled`).
const PREBUILD_ON: &[(&str, &str)] = &[("CITRUS_QUEUE_PREBUILD", "1")];

#[test]
fn prebuild_is_off_unless_turned_on() {
    let kube = tempfile::tempdir().unwrap();
    let project = queue_release_project(kube.path());
    let output = citrus_command()
        .args(["release", "prebuild", "app", "--text"])
        .current_dir(project.root())
        .env_remove("CITRUS_QUEUE_PREBUILD")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("prebuild is off"), "{text}");
    assert!(!kube.path().join("builds").exists(), "built: {text}");
    assert!(!kube.path().join("logins").exists(), "logged in: {text}");
}

#[test]
fn a_batch_builds_its_release_images_while_it_is_checked_and_the_release_reuses_them() {
    let kube = tempfile::tempdir().unwrap();
    let project = queue_release_project(kube.path());
    with_origin(&project);
    let queue_dir = tempfile::tempdir().unwrap();
    let docker_config = tempfile::tempdir().unwrap();
    let docker_config = docker_config.path().to_str().unwrap();
    let launcher = tempfile::tempdir().unwrap();
    let stale = launcher.path().join("citrus");
    fs::write(
        &stale,
        "#!/bin/sh\necho 'no environment prod' >&2\nexit 2\n",
    )
    .unwrap();
    fs::set_permissions(&stale, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let current_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(launcher.path().to_path_buf()).chain(std::env::split_paths(&current_path)),
    )
    .unwrap();
    let release_env = [
        PREBUILD_ON[0],
        ("CITRUS_RELEASE_DOCKER_CONFIG", docker_config),
        ("PATH", path.to_str().unwrap()),
        ("CITRUS_NO_PIN", "1"),
    ];
    let builds = || -> Vec<(String, String)> {
        fs::read_to_string(kube.path().join("builds"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let (artifact, key) = line.split_once(' ').unwrap();
                (artifact.to_owned(), key.to_owned())
            })
            .collect()
    };
    let image = || {
        let state: Value =
            serde_json::from_str(&fs::read_to_string(kube.path().join("state.json")).unwrap())
                .unwrap();
        state["deployments"]["api"]["image"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    // A red batch: whatever its prebuild built is not used, nothing is released.
    let broken = branch_with(&project, "qbroken", "src/bad.txt", "broken\n");
    let (failed, code) = citrus_at_env(
        &broken,
        queue_dir.path(),
        &["queue", "add", "--release", "app", "--wait-release"],
        &release_env,
    );
    assert_eq!(code, 1, "{failed}");
    assert_eq!(failed["queue"]["state"], "failed", "{failed}");
    assert!(
        failed["queue"]["started_releases"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "{failed}"
    );
    assert_eq!(image(), "registry.example/api@sha256:old");
    let red = builds();
    assert!(red.len() <= 1, "{red:?}");

    // A green batch: its image builds while it is checked; the release only rolls it.
    let good = branch_with(&project, "qgood", "src/good.txt", "fine\n");
    let (done, code) = citrus_at_env(
        &good,
        queue_dir.path(),
        &["queue", "add", "--release", "app", "--wait-release"],
        &release_env,
    );
    assert_eq!(code, 0, "{done}");
    assert_eq!(done["queue"]["state"], "released", "{done}");
    let merged = done["queue"]["merged"].as_str().unwrap();
    let log = fs::read_to_string(queue_dir.path().join("queue.log")).unwrap();
    assert!(
        log.contains(&format!(
            "prebuild of app at {} beside the checks",
            &merged[..12]
        )),
        "{log}"
    );
    // Built before the release started, which waited for it.
    let prebuilt = log
        .find(&format!("prebuild of app at {} done", &merged[..12]))
        .unwrap_or_else(|| panic!("{log}"));
    let released = log.find("of app from").unwrap_or_else(|| panic!("{log}"));
    assert!(prebuilt < released, "{log}");
    let green: Vec<_> = builds().into_iter().skip(red.len()).collect();
    assert_eq!(
        green.len(),
        1,
        "built once, by the prebuild: {green:?}\n{log}"
    );
    assert_eq!(green[0].0, "api");
    assert_eq!(
        image(),
        format!("registry.example/api@sha256:{}", green[0].1),
        "the release rolled the prebuilt image"
    );
    // The prebuild ran the unit's steps before production (its credentials) in its checkout.
    let logins = fs::read_to_string(kube.path().join("logins")).unwrap();
    for checkout in ["/prebuild", "/release-app"] {
        assert!(
            logins.lines().any(|line| {
                line.split_once('\t').is_some_and(|(config, worktree)| {
                    config == docker_config && worktree.ends_with(checkout)
                })
            }),
            "{logins}"
        );
    }
    let started = done["queue"]["started_releases"].as_str().unwrap();
    let id = started.strip_prefix("app=").unwrap();
    let (release, _) = project.json(&["release", "show", id]);
    assert_eq!(release["release"]["state"], "passed", "{release}");
}

#[test]
fn hrust_make_example_plans_source_and_docs_changes() {
    let project = Project::new("");
    fs::remove_file(project.root().join("citrus.ci")).unwrap();
    project.write("citrus.hrs", include_str!("../examples/make/citrus.hrs"));
    project.write("Makefile", include_str!("../examples/make/Makefile"));
    project.write("api/lib.rs", include_str!("../examples/make/api/lib.rs"));
    project.write(
        "docs/index.md",
        include_str!("../examples/make/docs/index.md"),
    );
    project.write("Cargo.lock", include_str!("../examples/make/Cargo.lock"));
    project.commit("Make example");

    let paths = ["api/lib.rs\n", "docs/index.md\n", "Cargo.lock\n", ""];
    let plan_for = |paths: &str| {
        project.write("paths.txt", paths);
        let (output, code) = project.json(&["plan", "--paths-file", "paths.txt", "--base", "HEAD"]);
        assert_eq!(code, 0, "{output}");
        (output["plan"].clone(), output["run"].clone())
    };
    let declarations = || {
        let (output, code) = project.json(&["targets"]);
        assert_eq!(code, 0, "{output}");
        let mut targets = output["targets"].as_array().unwrap().clone();
        for target in &mut targets {
            target.as_object_mut().unwrap().remove("source");
        }
        targets
    };

    let expected = paths.map(plan_for);
    assert_eq!(expected[0].0["targets"], serde_json::json!(["test-api"]));
    assert_eq!(expected[1].0["targets"], serde_json::json!(["lint-docs"]));
    assert_eq!(expected[3].0["targets"], serde_json::json!([]));
    let names: Vec<_> = declarations()
        .into_iter()
        .map(|target| target["target"].clone())
        .collect();
    assert!(names.contains(&serde_json::json!("test-api")));
    assert!(names.contains(&serde_json::json!("lint-docs")));

    // Comparing a config edit against HEAD must read the committed .hrs.
    project.write("paths.txt", "citrus.hrs\n");
    project.write(
        "citrus.hrs",
        concat!(
            include_str!("../examples/make/citrus.hrs"),
            "\n// comment\n"
        ),
    );
    let (output, code) = project.json(&["plan", "--paths-file", "paths.txt", "--base", "HEAD"]);
    assert_eq!(code, 0, "{output}");
    assert_eq!(
        output["plan"]["mapped"],
        serde_json::json!([["citrus.hrs", "config"]])
    );
    assert_eq!(output["plan"]["targets"], serde_json::json!([]));
}

#[test]
fn hrust_profiled_example_plans_profiles_and_runs_services() {
    let hrs = include_str!("../examples/profiled/citrus.hrs");
    let project = Project::new("");
    fs::remove_file(project.root().join("citrus.ci")).unwrap();
    project.write("checks.sh", include_str!("../examples/profiled/checks.sh"));
    project.write(
        "settings.txt",
        include_str!("../examples/profiled/settings.txt"),
    );
    project.write(
        "src/example.txt",
        include_str!("../examples/profiled/src/example.txt"),
    );
    project.write("README.md", include_str!("../examples/profiled/README.md"));
    project.write("citrus.hrs", hrs);
    project.commit("Profiled example");

    let plan_for = |paths: &str, profile: &[&str]| {
        project.write("paths.txt", paths);
        let args = ["plan", "--paths-file", "paths.txt", "--base", "HEAD"];
        let (output, code) = project.json(&[args.as_slice(), profile].concat());
        assert_eq!(code, 0, "{output}");
        (output["plan"].clone(), output["run"].clone())
    };
    let declarations = |profile: &[&str]| {
        let (output, code) = project.json(&[&["targets", "--fingerprints"], profile].concat());
        assert_eq!(code, 0, "{output}");
        let mut targets = output["targets"].as_array().unwrap().clone();
        for row in &mut targets {
            let row = row.as_object_mut().unwrap();
            row.remove("source");
            row.remove("last_pass");
        }
        targets
    };
    let with_service = ["--profile", "with-service"];
    let parity = || {
        [
            plan_for("src/example.txt\n", &[]),
            plan_for("src/example.txt\n", &with_service),
            plan_for("settings.txt\n", &[]),
            plan_for("README.md\n", &with_service),
            plan_for("", &with_service),
        ]
    };
    let expected = parity();
    assert_eq!(expected[0].0["targets"], serde_json::json!(["api.unit"]));
    assert_eq!(
        expected[1].0["targets"],
        serde_json::json!(["api.integration"])
    );
    assert_eq!(expected[2].0["targets"], serde_json::json!([]));
    assert_eq!(expected[3].0["targets"], serde_json::json!(["lint"]));
    assert_eq!(expected[4].0["targets"], serde_json::json!([]));

    let default_declarations = declarations(&[]);
    let service_declarations = declarations(&with_service);
    let [integration, unit, lint] = default_declarations.as_slice() else {
        panic!("{default_declarations:?}");
    };
    assert_eq!(
        integration["resources"],
        serde_json::json!(["demo-service"])
    );
    assert_eq!(integration["cache"], false);
    assert_eq!(unit["cache"], true);
    assert_eq!(lint["cache"], false);
    assert_eq!(unit["declaration"]["env"]["MODE"], "fast");
    assert_eq!(
        service_declarations[0]["declaration"]["env"]["MODE"],
        "service"
    );
    assert!(unit["fingerprint"].is_string());
    assert!(integration.get("fingerprint").is_none());
    project.write("settings.txt", "disabled\n");
    assert_ne!(declarations(&[])[1]["fingerprint"], unit["fingerprint"]);
    project.write(
        "settings.txt",
        include_str!("../examples/profiled/settings.txt"),
    );

    let run_service = |jobs: &str, code_expected, log_expected| {
        let log = project.root().join("service.log");
        assert!(!log.exists());
        let (output, code) = project.json(&[
            "run",
            "--local",
            "--force",
            "--jobs",
            jobs,
            "--profile",
            "with-service",
            "api.integration",
        ]);
        assert_eq!(code, code_expected, "{output}");
        assert_eq!(fs::read_to_string(&log).unwrap(), log_expected);
        fs::remove_file(log).unwrap();
    };

    let full_log = "started\nready\nchecked\nstopped\n";
    run_service("1", 0, full_log);
    project.write("fail-integration", "");
    run_service("2", 1, full_log);
    project.write("fail-ready", "");
    run_service("1", 1, "started\nstopped\n");
}

#[test]
fn hrust_groups_inherit_paths_and_touched_gates_selection() {
    let project = Project::new("");
    fs::remove_file(project.root().join("citrus.ci")).unwrap();
    project.write(
        "citrus.hrs",
        r#"
macro_rules! run {
    ($check:expr, $command:literal) => { ci::command($check, $command) };
}

fn main() -> Result<(), String> {
    let api = ci::group("api")?;
    ci::paths(api, vec!["api/**".to_string()])?;
    ci::reads(api, vec!["Cargo.lock".to_string()])?;
    ci::cache(api, false)?;
    let unit = ci::check("unit")?;
    ci::in_group(unit, api)?;
    ci::when_touched(unit, vec!["api/*.rs".to_string()])?;
    run!(unit, "echo 'api check'")?;
    run!(unit, "echo done")?;
    let docs = ci::check("docs")?;
    ci::when_touched(docs, vec!["docs/**".to_string()])?;
    run!(docs, "echo docs")?;
    Ok(())
}
"#,
    );
    project.commit("hrust configuration");
    for (paths, checks) in [
        ("api/a.rs\n", serde_json::json!(["api.unit"])),
        ("api/a.txt\n", serde_json::json!([])),
        ("docs/a.md\n", serde_json::json!(["docs"])),
        ("", serde_json::json!([])),
    ] {
        project.write("paths.txt", paths);
        let (output, code) = project.json(&["plan", "--paths-file", "paths.txt", "--base", "HEAD"]);
        assert_eq!(code, 0, "{output}");
        assert_eq!(output["plan"]["targets"], checks, "{output}");
        if paths == "api/a.rs\n" {
            assert_eq!(
                output["run"]["api.unit"],
                serde_json::json!([["run", "echo", "api check"], ["run", "echo", "done"]])
            );
        }
    }
}

#[test]
fn hrust_reports_invalid_configuration() {
    let project = Project::new("");
    fs::remove_file(project.root().join("citrus.ci")).unwrap();
    for (source, message) in [
        ("fn main( {", "citrus.hrs"),
        (
            r#"fn main() -> Result<(), String> { ci::command(99, "echo hello")?; Ok(()) }"#,
            "unknown declaration handle 99",
        ),
        (
            r#"fn main() -> Result<(), String> { let p = ci::profile("fast")?; ci::ready(p, "true")?; Ok(()) }"#,
            "is not a service",
        ),
        (
            r#"fn main() -> Result<(), String> { let c = ci::check("unit")?; let s = ci::service("db")?; ci::in_profile(c, s)?; Ok(()) }"#,
            "is not a profile",
        ),
        (
            r#"fn main() -> Result<(), String> { ci::group("test_api")?; ci::group("test-api")?; Ok(()) }"#,
            "duplicate declaration",
        ),
        (
            r#"fn main() -> Result<(), String> { let c = ci::check("check")?; ci::command(c, "echo 'broken")?; Ok(()) }"#,
            "unclosed",
        ),
    ] {
        project.write("citrus.hrs", source);
        let output = project.citrus(&["check", "--text"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(stderr.contains(message), "{stderr}");
    }
}

/// Measure one CLI child, excluding other tests, the database and workers.
/// RUSAGE_CHILDREN would return the peak over every child of this test binary.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
#[allow(clippy::zombie_processes)] // wait4 reaps the child and returns its individual RSS.
fn large_hrust_project_stays_under_200_mb_peak_rss() {
    use std::io::Read;
    use std::os::unix::process::ExitStatusExt;

    let mut source = String::from("fn main() -> Result<(), String> {\n");
    for i in 0..300 {
        source.push_str(&format!(
            "let x{i} = ci::check(\"demo{i}\")?;\nci::paths(x{i}, vec![\"src/{i}\".to_string()])?;\nci::command(x{i}, \"true\")?;\n"
        ));
    }
    source.push_str("Ok(())\n}\n");
    let project = Project::hrs(&source);
    project.git(&[
        "remote",
        "add",
        "origin",
        project.root().join("unused.git").to_str().unwrap(),
    ]);
    project.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    project.git(&["switch", "-qc", "queue-fixture"]);
    project.write("src/1", "one");
    project.commit("select one check");
    // Prevent any processor or remote push. Exercise the real submission path.
    let state = project.root().join(".git/citrus");
    fs::create_dir_all(&state).unwrap();
    let processor = fs::File::create(state.join("queue.lock")).unwrap();
    processor.lock().unwrap();

    use sha2::{Digest, Sha256};
    let hash = hex::encode(Sha256::digest(
        project.root().as_os_str().as_encoded_bytes(),
    ));
    let schema = format!("citrus_rss_{}", &hash[..16]);
    for args in [&["works"][..], &["status"], &["queue", "add"]] {
        let mut output = tempfile::tempfile().unwrap();
        let child = citrus_command()
            .env("CITRUS_STATE_SCHEMA", &schema)
            .args(args)
            .arg("--json")
            .current_dir(project.root())
            .stdout(output.try_clone().unwrap())
            .spawn()
            .unwrap();
        let mut status = 0;
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        loop {
            // SAFETY: this test owns the child and both writable result slots.
            let pid = unsafe { libc::wait4(child.id() as _, &mut status, 0, usage.as_mut_ptr()) };
            if pid > 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            assert_eq!(err.kind(), std::io::ErrorKind::Interrupted, "{err}");
        }
        // SAFETY: a successful blocking wait4 initialized usage and reaped child.
        let rss = unsafe { usage.assume_init() }.ru_maxrss as u64
            * if cfg!(target_os = "linux") { 1024 } else { 1 };
        std::io::Seek::rewind(&mut output).unwrap();
        let mut result = String::new();
        output.read_to_string(&mut result).unwrap();
        assert!(
            std::process::ExitStatus::from_raw(status).success(),
            "{args:?}: {result}"
        );
        if args == ["works"] {
            // The first command created a private schema. Seed 256 MiB of
            // compressible historical detail on the server, including proofs
            // for the selected target. Neither CLI should fetch the file lists.
            postgres::Client::connect(&test_state(), postgres::NoTls)
                .unwrap()
                .batch_execute(&format!(
                    "INSERT INTO {schema}.evidence (target, kind, key, result, run, created, detail)
                     SELECT 'demo1', 'inputs', i::text, 'passed', 'old', i, repeat('x', 524288)
                     FROM generate_series(1,512) AS i"
                ))
                .unwrap();
        }
        eprintln!("{args:?} peak RSS {rss} bytes");
        assert!(
            rss > 0 && rss < 200_000_000,
            "{args:?} peak RSS {rss} bytes"
        );
    }
}

/// `citrus postgres -- COMMAND`: COMMAND reaches a throwaway server through
/// the PG* variables and the URL, gets its own exit code back, and the
/// server's directory is gone afterwards. Skipped where no server is
/// installed or as root (Postgres refuses root; the pool's Linux image).
#[test]
fn postgres_runs_a_command_beside_a_throwaway_server() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("skipped: root");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let script = "psql -XAtc \"select current_user, current_database(), current_setting('work_mem'), \
                  (select datcollate from pg_database where datname = current_database())\" \
                  && echo \"url=$CITRUS_POSTGRES_URL\" && exit 7";
    let output = citrus_command()
        .env("TMPDIR", tmp.path())
        .args([
            "postgres",
            "--user",
            "garvis",
            "--database",
            "garvis_test",
            "--set",
            "work_mem=8MB",
            "--",
            "sh",
            "-c",
            script,
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("no PostgreSQL") {
        eprintln!("skipped: {stderr}");
        return;
    }
    assert_eq!(output.status.code(), Some(7), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("garvis|garvis_test|8MB|C"),
        "{stdout}\n{stderr}"
    );
    assert!(
        stdout.contains("url=postgres://garvis@127.0.0.1:")
            && stdout.contains("/garvis_test?sslmode=disable"),
        "{stdout}"
    );
    let left: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name())
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

/// Lanes of a throwaway directory: `work` ends after two seconds or, while its
/// command works, after six.
fn quiet_lanes() -> tempfile::TempDir {
    let lanes = tempfile::tempdir().unwrap();
    fs::write(
        lanes.path().join("policy.json"),
        serde_json::json!({"work": {"name": "work", "capacity": 1, "ttl": 2}}).to_string(),
    )
    .unwrap();
    lanes
}

fn at_lanes(lanes: &Path, dir: &Path, args: &[&str]) -> Command {
    let mut command = citrus_command();
    command
        .args(args)
        .current_dir(dir)
        .env("CITRUS_LANES_DIR", lanes)
        .env("CITRUS_AGENT_CACHE", lanes.join("agent"))
        .env_remove("CITRUS_POOL_RUN")
        .env_remove("CITRUS_LANE");
    command
}

/// 22.12: the time limit stopped builds that were nearly done.
#[test]
fn a_lane_stops_an_idle_command_at_its_limit_and_lets_a_working_one_finish() {
    let lanes = quiet_lanes();
    let dir = tempfile::tempdir().unwrap();
    let run = |command: &str| {
        let output = at_lanes(
            lanes.path(),
            dir.path(),
            &["lane", "run", "work", "--", command],
        )
        .output()
        .unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };
    let (code, said) = run("sleep 30; true");
    assert_eq!(code, Some(124), "{said}");
    assert!(said.contains("no longer works"), "{said}");
    let (code, said) =
        run("end=$(($(date +%s) + 4)); while test $(date +%s) -lt $end; do :; done; exit 3");
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("still works"), "{said}");
}

#[test]
fn a_lane_records_what_its_command_used() {
    let lanes = quiet_lanes();
    let dir = tempfile::tempdir().unwrap();
    let busy = "end=$(($(date +%s) + 4)); while test $(date +%s) -lt $end; do :; done";
    let output = at_lanes(
        lanes.path(),
        dir.path(),
        &["lane", "run", "free", "--label", "busy", "--", busy],
    )
    .output()
    .unwrap();
    assert!(output.status.success());
    let history = fs::read_to_string(lanes.path().join("history.jsonl")).unwrap();
    let run: Value = serde_json::from_str(history.lines().last().unwrap()).unwrap();
    assert_eq!(run["label"], "busy");
    assert!(run["resource_key"].is_string(), "{run}");
    let cpu = run["cpu_seconds"].as_f64().unwrap();
    assert!(cpu > 0.0 && cpu < 60.0, "{run}");
    if cfg!(target_os = "macos") {
        assert!(run["memory_mib"].as_u64().unwrap() > 0, "{run}");
    }
}

#[test]
fn a_quiet_window_keeps_lanes_out_and_ends_with_its_command() {
    let lanes = quiet_lanes();
    let (inside, elsewhere) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let marker = lanes.path().join("marker");
    let looked = lanes.path().join("looked");
    let state = || {
        let output = at_lanes(lanes.path(), elsewhere.path(), &["quiet", "--json"])
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["quiet"].clone()
    };
    assert!(state().is_null());

    // Work that runs already is waited for; too long, and the window is given up.
    let mut before = at_lanes(
        lanes.path(),
        elsewhere.path(),
        &["lane", "run", "free", "--label", "before", "--", "sleep 5"],
    )
    .spawn()
    .unwrap();
    std::thread::sleep(Duration::from_secs(1));
    let refused = at_lanes(
        lanes.path(),
        inside.path(),
        &["quiet", "1", "--drain", "0", "--", "true"],
    )
    .output()
    .unwrap();
    assert_eq!(refused.status.code(), Some(75));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("before (free)"));
    assert!(state().is_null());

    let script = format!(
        "\"$TEST_CITRUS\" lane run free -- true && until test -e {}; do sleep 0.1; done; test ! -e {}",
        looked.display(),
        marker.display()
    );
    let mut window = at_lanes(
        lanes.path(),
        inside.path(),
        &["quiet", "1", "--label", "calls", "--", &script],
    )
    .env("TEST_CITRUS", env!("CARGO_BIN_EXE_citrus"))
    .spawn()
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(40);
    while state().is_null() {
        assert!(Instant::now() < deadline, "no window");
        std::thread::sleep(Duration::from_millis(100));
    }
    // It stands in the lane before the measured command, which must not wait
    // for it (23.12: on a loaded Mac each waited for the other).
    let mut other = at_lanes(
        lanes.path(),
        elsewhere.path(),
        &["lane", "run", "free", "--", "touch"],
    )
    .arg(&marker)
    .spawn()
    .unwrap();
    while state()["draining"] != Value::Bool(false) {
        assert!(Instant::now() < deadline, "never quiet: {}", state());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(before.try_wait().unwrap().is_some());
    // Whoever looks at the lanes meanwhile does not end the window.
    let look = at_lanes(lanes.path(), elsewhere.path(), &["lane", "status"])
        .output()
        .unwrap();
    assert!(look.status.success());
    assert!(!state().is_null());
    let second = at_lanes(lanes.path(), elsewhere.path(), &["quiet", "1"])
        .output()
        .unwrap();
    assert!(!second.status.success());
    fs::write(&looked, "").unwrap();
    // The measured command used the lane itself and saw nobody else in it.
    assert!(window.wait().unwrap().success());
    assert!(state().is_null());
    assert!(other.wait().unwrap().success());
    assert!(marker.exists());
}

/// A name of its own for each test: clones of one GitHub repository share their state, and
/// tests side by side would take each other's PRs.
fn github_name(github: &tempfile::TempDir) -> String {
    let name = github.path().file_name().unwrap().to_string_lossy();
    name.chars().filter(char::is_ascii_alphanumeric).collect()
}

fn github_url(github: &tempfile::TempDir) -> String {
    format!("git@github.com:o/{}.git", github_name(github))
}

/// GitHub for the PR queue: `gh api` over a bare repository, and an ssh that
/// reaches the same repository under a github.com address. Like GitHub, a PR
/// names the base commit it was made on, however far the base has moved on.
fn fake_github(origin: &Path) -> (tempfile::TempDir, Vec<(&'static str, String)>) {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let script = |name: &str, body: String| {
        let path = dir.path().join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let repo = origin.display();
    let state = dir.path().display().to_string();
    let name = github_name(&dir);
    script(
        "gh",
        format!(
            r#"#!/bin/sh
g() {{ git -C '{repo}' -c user.name=t -c user.email=t@t "$@"; }}
end=$4
if test -e '{state}/away'; then echo 'gh: Server Error (HTTP 502)' >&2; exit 1; fi
n=$(echo "$end" | sed -n 's|.*/pulls/\([0-9]*\).*|\1|p')
case "$end" in
*/merge)
  head=$(g rev-parse "refs/pull/$n/head")
  tree=$(g merge-tree --write-tree main "$head") || exit 1
  sha=$(g commit-tree "$tree" -p main -p "$head" -m "PR $n")
  g update-ref refs/heads/main "$sha"
  echo "$sha" > "{state}/merged-$n"
  echo "{{\"merged\":true,\"sha\":\"$sha\"}}" ;;
*/pulls/*)
  merged=false; sha=null; state=open
  if test -f "{state}/merged-$n"; then
    merged=true; state=closed; sha="\"$(cat "{state}/merged-$n")\""
  fi
  r='{{"full_name":"o/{name}"}}'
  echo "{{\"head\":{{\"ref\":\"pr-$n\",\"sha\":\"$(g rev-parse "refs/pull/$n/head")\",\"repo\":$r}},\"base\":{{\"ref\":\"main\",\"sha\":\"$(g merge-base main "refs/pull/$n/head")\",\"repo\":$r}},\"state\":\"$state\",\"draft\":false,\"merged\":$merged,\"merge_commit_sha\":$sha}}" ;;
*/git/commits/*)
  c=${{end##*/}}
  echo "{{\"tree\":{{\"sha\":\"$(g rev-parse "$c^{{tree}}")\"}},\"parents\":[{{\"sha\":\"$(g rev-parse "$c^1")\"}}]}}" ;;
*) echo '{{}}' ;;
esac
"#
        ),
    );
    let ssh = script(
        "ssh-here",
        format!(
            r#"#!/bin/sh
for last; do :; done
case "$last" in
git-upload-pack*) exec git upload-pack '{repo}' ;;
git-receive-pack*) exec git receive-pack '{repo}' ;;
esac
exit 1
"#
        ),
    );
    let env = vec![
        (
            "PATH",
            format!("{state}:{}", std::env::var("PATH").unwrap_or_default()),
        ),
        ("GIT_SSH_COMMAND", ssh.display().to_string()),
        ("GIT_SSH_VARIANT", "ssh".to_owned()),
    ];
    (dir, env)
}

/// 22.12: PRs landed one at a time, each with a check of its own, and the
/// queue was twelve hours long.
#[test]
fn waiting_pull_requests_are_checked_once_together_and_a_red_one_is_found() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    let check = ci::check("check")?;
    ci::paths(check, vec!["src/**".to_string()])?;
    ci::command(check, "test ! -e src/red.txt")?;
    Ok(())
}
"#,
    );
    let origin = with_origin(&project);
    let (github, env) = fake_github(&origin);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let queue_dir = tempfile::tempdir().unwrap();
    let pull = |number: u32, path: &str| {
        let text = format!("{number}\n");
        let tree = branch_with(&project, &format!("pr-{number}"), path, &text);
        let pushed = Command::new("git")
            .args(["push", "-q", origin.to_str().unwrap()])
            .arg(format!("HEAD:refs/pull/{number}/head"))
            .current_dir(&tree)
            .status()
            .unwrap();
        assert!(pushed.success());
    };
    for (number, path) in [
        (1, "src/one.txt"),
        (2, "src/two.txt"),
        (3, "src/three.txt"),
        (4, "src/four.txt"),
        (5, "src/red.txt"),
        (6, "src/same.txt"),
        (7, "src/same.txt"),
    ] {
        pull(number, path);
    }
    project.git(&["remote", "set-url", "origin", &github_url(&github)]);
    let at = |args: &[&str]| citrus_at_env(project.root(), queue_dir.path(), args, &env);
    let state_dir = project.root().join(".git/citrus");
    fs::create_dir_all(&state_dir).unwrap();
    let land = |numbers: &[u32]| -> Vec<Value> {
        // No processor takes the first one before the others wait beside it.
        let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
        lock.lock().unwrap();
        // Another branch is being submitted all the while: a PR does not wait.
        let submitting = fs::File::create(state_dir.join("queue-add.lock")).unwrap();
        submitting.lock().unwrap();
        let ids: Vec<String> = numbers
            .iter()
            .map(|number| {
                let (added, code) = at(&["queue", "add", "--pr", &number.to_string()]);
                assert_eq!(code, 0, "{added}");
                added["queue"]["id"].as_str().unwrap().to_owned()
            })
            .collect();
        drop(submitting);
        drop(lock);
        ids.iter()
            .map(|id| at(&["queue", "wait", id]).0["queue"].clone())
            .collect()
    };

    let green = land(&[1, 2, 3]);
    for entry in &green {
        assert_eq!(entry["state"], "merged", "{entry}");
        assert_eq!(entry["run"], green[0]["run"], "one check for the batch");
        assert_eq!(entry["merged"], green[2]["merged"]);
        assert!(
            entry["note"].as_str().unwrap().contains("with 3 PRs"),
            "{entry}"
        );
    }

    let mixed = land(&[4, 5]);
    assert_eq!(mixed[0]["state"], "merged", "{}", mixed[0]);
    assert_eq!(mixed[1]["state"], "failed", "{}", mixed[1]);
    let files = Command::new("git")
        .args(["ls-tree", "-r", "--name-only", "main", "src"])
        .current_dir(&origin)
        .output()
        .unwrap();
    let files = String::from_utf8_lossy(&files.stdout).into_owned();
    for path in ["one", "two", "three", "four"] {
        assert!(files.contains(&format!("src/{path}.txt")), "{files}");
    }
    assert!(!files.contains("red"), "{files}");

    // The second meets the base the first moved: its conflict shows before a
    // check, not in GitHub's refusal after one.
    let same = land(&[6, 7]);
    assert_eq!(same[0]["state"], "merged", "{}", same[0]);
    let note = same[0]["note"].as_str().unwrap();
    assert!(note.starts_with("merged through"), "{note}");
    assert_eq!(same[1]["state"], "conflict", "{}", same[1]);
    assert_eq!(same[1]["run"], "", "{}", same[1]);
}

/// 25.12: a processor started by a launchd job had no gh in its PATH and failed every PR.
#[test]
fn a_queue_processor_without_gh_leaves_the_pull_requests_queued() {
    let queue = SideQueue::new();
    queue.pull(1, &["wide"]);
    let root = queue.project.root();
    let lock = fs::File::create(root.join(".git/citrus/queue.lock")).unwrap();
    lock.lock().unwrap();
    let id = queue.add(1);
    drop(lock);
    let work = citrus_command()
        .args(["queue", "work"])
        .current_dir(root)
        .envs(queue.env())
        .env("CITRUS_QUEUE_DIR", queue.queue_dir.path())
        .env("CITRUS_GH", "/nowhere/gh")
        .output()
        .unwrap();
    assert!(!work.status.success());
    let said = String::from_utf8_lossy(&work.stdout).into_owned();
    assert!(said.contains("its PRs stay queued"), "{said}");
    let (list, _) = queue.at(&["queue"]);
    assert_eq!(list["queue"][0]["state"], "queued", "{list}");
    // The next one has it.
    queue.landed(&id);
}

/// 25.12: one failed call to GitHub failed the PR, and someone had to queue it again.
#[test]
fn pull_requests_wait_out_an_outage_of_github_and_land_on_the_check_they_have() {
    let queue = SideQueue::new();
    queue.pull(1, &["wide"]);
    queue.pull(2, &["wide"]);
    let root = queue.project.root();
    let lock = fs::File::create(root.join(".git/citrus/queue.lock")).unwrap();
    lock.lock().unwrap();
    let ids = [queue.add(1), queue.add(2)];
    drop(lock);
    let mut work = citrus_command()
        .args(["queue", "work"])
        .current_dir(root)
        .envs(queue.env())
        .env("CITRUS_QUEUE_DIR", queue.queue_dir.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let checked = queue.until_checked(&ids[0]);
    let away = queue.github.path().join("away");
    fs::write(&away, "").unwrap();
    let waits = |id: &str| {
        let entry = queue.entry(id);
        assert_ne!(entry["state"], "failed", "{entry}");
        entry["state"] == "queued" && entry["note"].as_str().unwrap().contains("GitHub is away")
    };
    let mut looks = 0;
    while !(waits(&ids[0]) && waits(&ids[1])) {
        looks += 1;
        assert!(looks < 120, "{}", queue.entry(&ids[0]));
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    fs::remove_file(&away).unwrap();
    for id in &ids {
        let landed = queue.landed(id);
        assert_eq!(landed["run"], checked["run"], "checked twice: {landed}");
    }
    assert!(work.wait().unwrap().success());
}

/// 23.12: main itself was red, and every batch was halved down to branches that broke nothing.
#[test]
fn a_red_base_stops_the_queue_until_its_fix_lands_first() {
    use std::os::unix::fs::PermissionsExt as _;
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    let check = ci::check("check")?;
    ci::paths(check, vec!["src/**".to_string()])?;
    ci::command(check, "sh -c '! grep -q red src/state.txt'")?;
    Ok(())
}
"#,
    );
    fs::create_dir_all(project.root().join("src")).unwrap();
    fs::write(project.root().join("src/state.txt"), "red\n").unwrap();
    project.git(&["add", "src/state.txt"]);
    project.git(&["commit", "-q", "-m", "break main"]);
    let origin = with_origin(&project);
    let (github, mut env) = fake_github(&origin);
    // The keeper's program, in a home of its own.
    let home = tempfile::tempdir().unwrap();
    let told = home.path().join("told");
    let program = home.path().join(".config/citrus/on-red-base");
    fs::create_dir_all(program.parent().unwrap()).unwrap();
    fs::write(
        &program,
        format!("#!/bin/sh\ncat >> '{0}'; echo >> '{0}'\n", told.display()),
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    env.push(("HOME", home.path().display().to_string()));
    for (name, value) in [("NAME", "t"), ("EMAIL", "t@t")] {
        for who in ["AUTHOR", "COMMITTER"] {
            let key: &'static str = format!("GIT_{who}_{name}").leak();
            env.push((key, value.to_owned()));
        }
    }
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let queue_dir = tempfile::tempdir().unwrap();
    for (number, path, text) in [
        (1, "src/one.txt", "x\n"),
        (2, "src/two.txt", "x\n"),
        (3, "src/state.txt", "green\n"),
    ] {
        let tree = branch_with(&project, &format!("pr-{number}"), path, text);
        let pushed = Command::new("git")
            .args(["push", "-q", origin.to_str().unwrap()])
            .arg(format!("HEAD:refs/pull/{number}/head"))
            .current_dir(&tree)
            .status()
            .unwrap();
        assert!(pushed.success());
    }
    project.git(&["remote", "set-url", "origin", &github_url(&github)]);
    let at = |args: &[&str]| citrus_at_env(project.root(), queue_dir.path(), args, &env);
    let add = |args: &[&str]| -> String {
        let (added, code) = at(&[&["queue", "add", "--pr"][..], args].concat());
        assert_eq!(code, 0, "{added}");
        added["queue"]["id"].as_str().unwrap().to_owned()
    };

    let innocent = [add(&["1"]), add(&["2"])];
    let deadline = Instant::now() + Duration::from_secs(90);
    while !told.is_file() {
        assert!(Instant::now() < deadline, "{}", at(&["queue"]).0);
        std::thread::sleep(Duration::from_millis(200));
    }
    let fix = add(&["3", "--solo"]);
    assert_eq!(
        at(&["queue", "wait", &fix]).0["queue"]["state"],
        "merged",
        "the fix lands on a red base"
    );
    for id in &innocent {
        let entry = at(&["queue", "wait", id]).0["queue"].clone();
        assert_eq!(entry["state"], "merged", "{entry}");
    }
    let merges = Command::new("git")
        .args(["log", "--first-parent", "--reverse", "--format=%s", "main"])
        .current_dir(&origin)
        .output()
        .unwrap();
    let merges = String::from_utf8_lossy(&merges.stdout).into_owned();
    let merges: Vec<&str> = merges
        .lines()
        .filter(|line| line.starts_with("PR "))
        .collect();
    assert_eq!(merges.first(), Some(&"PR 3"), "{merges:?}");
    assert_eq!(merges.len(), 3, "{merges:?}");
    let told = fs::read_to_string(&told).unwrap();
    assert_eq!(told.matches("main is red at").count(), 1, "{told}");
    assert!(told.contains("break main: check."), "{told}");
}

/// Two PRs queued together: the first has a migration numbered below main's last, which the
/// planner sees and selects `order` for; `slow` is of the migrations, `quick` of the second.
struct LateMigration {
    project: Project,
    env: Vec<(&'static str, String)>,
    queue_dir: tempfile::TempDir,
    late: PathBuf,
    _github: tempfile::TempDir,
}

impl LateMigration {
    fn queued(order: &str, slow: &str, cached: bool) -> Self {
        let project = Project::hrs(
            &r#"
fn main() -> Result<(), String> {
    ci::signals("sh signals.sh")?;
    let order = ci::check("order")?;
    ci::when(order, "{\"signal\":\"migrations-out-of-order\"}")?;
    ci::command(order, "ORDER")?;
    let slow = ci::check("slow")?;
    ci::paths(slow, vec!["migrations/**".to_string()])?;
    ci::cache(slow, CACHED)?;
    ci::command(slow, "SLOW")?;
    let quick = ci::check("quick")?;
    ci::paths(quick, vec!["quick/**".to_string()])?;
    ci::command(quick, "sh -c 'exit 0'")?;
    Ok(())
}
"#
            .replace("ORDER", order)
            .replace("SLOW", slow)
            .replace("CACHED", &cached.to_string()),
        );
        fs::write(
            project.root().join("signals.sh"),
            "test ! -e migrations/0001-late.sql || echo 'SIGNAL migrations-out-of-order'\n",
        )
        .unwrap();
        fs::create_dir_all(project.root().join("migrations")).unwrap();
        fs::write(project.root().join("migrations/0002-last.sql"), "x\n").unwrap();
        project.git(&["add", "signals.sh", "migrations"]);
        project.git(&["commit", "-q", "-m", "signals"]);
        let origin = with_origin(&project);
        let (github, env) = fake_github(&origin);
        let mut trees = Vec::new();
        for (number, path) in [(1, "migrations/0001-late.sql"), (2, "quick/fine")] {
            let tree = branch_with(&project, &format!("pr-{number}"), path, "x\n");
            let pushed = Command::new("git")
                .args(["push", "-q", origin.to_str().unwrap()])
                .arg(format!("HEAD:refs/pull/{number}/head"))
                .current_dir(&tree)
                .status()
                .unwrap();
            assert!(pushed.success());
            trees.push(tree);
        }
        project.git(&["remote", "set-url", "origin", &github_url(&github)]);
        let queued = Self {
            project,
            env,
            queue_dir: tempfile::tempdir().unwrap(),
            late: trees.remove(0),
            _github: github,
        };
        let (added, code) = queued.at(queued.project.root(), &["queue", "add", "--pr", "1", "2"]);
        assert_eq!(code, 0, "{added}");
        queued
    }

    fn at(&self, dir: &Path, args: &[&str]) -> (Value, i32) {
        let env: Vec<(&str, &str)> = self.env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        citrus_at_env(dir, self.queue_dir.path(), args, &env)
    }

    /// The entry of a PR once `ready`.
    fn until(&self, number: usize, ready: impl Fn(&Value) -> bool) -> Value {
        let started = Instant::now();
        loop {
            let (list, _) = self.at(self.project.root(), &["queue", "list"]);
            let entry = list["queue"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["branch"] == format!("pr-{number}"))
                .unwrap_or_else(|| panic!("{list}"))
                .clone();
            if ready(&entry) {
                return entry;
            }
            assert!(started.elapsed() < Duration::from_secs(240), "{list}");
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    fn settled(&self, number: usize) -> Value {
        self.until(number, |entry| {
            matches!(entry["state"].as_str(), Some("failed" | "merged"))
        })
    }
}

/// 25.12: the order check fails wherever the pool has no base to compare with: the queue ran
/// it on main too, called main red and named nobody. Before that it waited for the rest of
/// the batch.
#[test]
fn a_late_migration_blames_its_pr_and_not_main() {
    let marks = tempfile::tempdir().unwrap();
    let ended = marks.path().join("slow-ended");
    let queued = LateMigration::queued(
        "sh -c 'git rev-parse -q --verify no-base-here'",
        &format!("sh -c 'sleep 15; echo x >> {}'", ended.display()),
        false,
    );
    let (bad, fine) = (queued.settled(1), queued.settled(2));
    assert_eq!(bad["state"], "failed", "{bad}");
    assert_eq!(fine["state"], "merged", "{fine}");
    // The batch did not wait for it; the PR alone was checked to the end.
    assert_eq!(fs::read_to_string(&ended).unwrap(), "x\n");
}

/// An agent's run joined a check of the batch: cancelling it with the batch would make it red
/// for the agent, and nobody had checked it.
#[test]
fn a_red_batch_is_not_cancelled_under_a_run_that_joined_it() {
    let queued = LateMigration::queued("sh -c 'sleep 10; exit 1'", "sleep 14", true);
    queued.until(1, |entry| {
        entry["run"].as_str().is_some_and(|run| !run.is_empty())
    });
    let (ran, code) = queued.at(&queued.late, &["run", "slow", "--local"]);
    assert_eq!(code, 0, "{ran}");
    let row = target(&ran, "slow");
    assert_eq!(row["reason"], "joined", "{ran}");
    assert_eq!(row["result"], "passed", "{ran}");
    assert_eq!(queued.settled(1)["state"], "failed");
    assert_eq!(queued.settled(2)["state"], "merged");
}

/// 23.12: GitHub still named the main from before the previous merge as the PR's base, so the
/// PR was checked without that merge and landed on it.
#[test]
fn a_pull_request_is_checked_on_the_main_it_lands_on() {
    let project = Project::hrs(
        r#"
fn main() -> Result<(), String> {
    let check = ci::check("check")?;
    ci::paths(check, vec!["src/**".to_string()])?;
    ci::command(check, "sh -c 'test ! -e src/one.txt || test ! -e src/two.txt'")?;
    Ok(())
}
"#,
    );
    let origin = with_origin(&project);
    let (github, env) = fake_github(&origin);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let queue_dir = tempfile::tempdir().unwrap();
    // Both start from the same main: each is green alone, together they are red.
    for (number, path) in [(1, "src/one.txt"), (2, "src/two.txt")] {
        let tree = branch_with(&project, &format!("pr-{number}"), path, "x\n");
        let pushed = Command::new("git")
            .args(["push", "-q", origin.to_str().unwrap()])
            .arg(format!("HEAD:refs/pull/{number}/head"))
            .current_dir(&tree)
            .status()
            .unwrap();
        assert!(pushed.success());
    }
    project.git(&["remote", "set-url", "origin", &github_url(&github)]);
    let land = |number: &str| -> Value {
        let at = |args: &[&str]| citrus_at_env(project.root(), queue_dir.path(), args, &env);
        let (added, code) = at(&["queue", "add", "--pr", number]);
        assert_eq!(code, 0, "{added}");
        let id = added["queue"]["id"].as_str().unwrap();
        at(&["queue", "wait", id]).0["queue"].clone()
    };
    let first = land("1");
    assert_eq!(first["state"], "merged", "{first}");
    let note = first["note"].as_str().unwrap();
    assert!(note.starts_with("merged through"), "{first}");
    let second = land("2");
    assert_eq!(second["state"], "failed", "{second}");
}

/// Several PRs in one command: none is queued when one of them cannot be, and
/// the processor finds all of them waiting.
#[test]
fn several_pull_requests_are_queued_together_or_not_at_all() {
    let queue = SideQueue::new();
    queue.pull(1, &["docs"]);
    queue.pull(2, &["docs"]);
    let (refused, code) = queue.at(&["queue", "add", "--pr", "1", "2", "9"]);
    assert_ne!(code, 0, "{refused}");
    let (listed, _) = queue.at(&["queue", "list"]);
    assert_eq!(listed["queue"].as_array().unwrap().len(), 0, "{listed}");

    let (added, code) = queue.at(&["queue", "add", "--pr", "1", "2", "1", "--wait"]);
    assert_eq!(code, 0, "{added}");
    let entries = added["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{added}");
    for entry in entries {
        assert_eq!(entry["state"], "merged", "{entry}");
    }
    assert_ne!(entries[0]["batch"], "", "{added}");
    assert_eq!(entries[0]["batch"], entries[1]["batch"], "{added}");
}

/// PRs of a project with a slow check, a quick one and one between them.
struct SideQueue {
    project: Project,
    origin: PathBuf,
    github: tempfile::TempDir,
    env: Vec<(&'static str, String)>,
    queue_dir: tempfile::TempDir,
}

impl SideQueue {
    fn new() -> Self {
        let queue_dir = tempfile::tempdir().unwrap();
        let priorities = queue_dir.path().join("priorities");
        let project = Project::hrs(
            &r#"
fn main() -> Result<(), String> {
    let heavy = ci::check("heavy")?;
    ci::paths(heavy, vec!["heavy/**".to_string()])?;
    ci::command(heavy, "sleep 25")?;
    let wide = ci::check("wide")?;
    ci::paths(wide, vec!["wide/**".to_string()])?;
    ci::command(wide, "sleep 6")?;
    let docs = ci::check("docs")?;
    ci::paths(docs, vec!["docs/**".to_string()])?;
    ci::command(docs, "sh -c 'echo $CITRUS_RUN_PRIORITY >> PRIORITIES'")?;
    let outside = ci::check("outside")?;
    ci::paths(outside, vec!["outside/**".to_string()])?;
    ci::cache(outside, false)?;
    ci::command(outside, "sleep 6")?;
    Ok(())
}
"#
            .replace("PRIORITIES", priorities.to_str().unwrap()),
        );
        let origin = with_origin(&project);
        let (github, mut env) = fake_github(&origin);
        for (name, value) in [
            ("CITRUS_QUEUE_LIGHT_SECONDS", "15"),
            ("CITRUS_QUEUE_REPEAT_SECONDS", "4"),
        ] {
            env.push((name, value.to_owned()));
        }
        let queue = Self {
            project,
            origin,
            github,
            env,
            queue_dir,
        };
        // The state belongs to the origin's address: before anything is on record.
        let url = github_url(&queue.github);
        queue.project.git(&["remote", "set-url", "origin", &url]);
        // A pass of each on record: their usual time is known.
        let seed = branch_with(&queue.project, "side-seed", "heavy/seed", "1\n");
        for dir in ["wide", "docs", "outside"] {
            fs::create_dir_all(seed.join(dir)).unwrap();
            fs::write(seed.join(dir).join("seed"), "1\n").unwrap();
        }
        let args = ["run", "heavy", "wide", "docs", "outside", "--local"];
        let (ran, code) = citrus_at_env(&seed, queue.queue_dir.path(), &args, &queue.env());
        assert_eq!(code, 0, "{ran}");
        queue
    }

    fn env(&self) -> Vec<(&str, &str)> {
        self.env.iter().map(|(k, v)| (*k, v.as_str())).collect()
    }

    fn at(&self, args: &[&str]) -> (Value, i32) {
        citrus_at_env(
            self.project.root(),
            self.queue_dir.path(),
            args,
            &self.env(),
        )
    }

    fn pull(&self, number: u32, dirs: &[&str]) {
        let name = format!("pr-{number}");
        let path = |dir: &str| format!("{dir}/{name}");
        let tree = branch_with(&self.project, &name, &path(dirs[0]), "1\n");
        for dir in &dirs[1..] {
            fs::create_dir_all(tree.join(dir)).unwrap();
            fs::write(tree.join(path(dir)), "1\n").unwrap();
        }
        let git = |args: &[&str]| {
            let done = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&tree)
                .status();
            assert!(done.unwrap().success());
        };
        git(&["add", "-A"]);
        git(&["commit", "-q", "--amend", "--no-edit"]);
        let head = format!("HEAD:refs/pull/{number}/head");
        git(&["push", "-q", self.origin.to_str().unwrap(), &head]);
    }

    fn add(&self, number: u32) -> String {
        let (added, code) = self.at(&["queue", "add", "--pr", &number.to_string()]);
        assert_eq!(code, 0, "{added}");
        added["queue"]["id"].as_str().unwrap().to_owned()
    }

    fn entry(&self, id: &str) -> Value {
        let (listed, _) = self.at(&["queue", "list"]);
        listed["queue"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == id)
            .unwrap_or_else(|| panic!("{id} in {listed}"))
            .clone()
    }

    fn until_checked(&self, id: &str) -> Value {
        for _ in 0..120 {
            let entry = self.entry(id);
            if entry["state"] == "checking" && entry["run"] != "" {
                return entry;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        panic!("{id} is not checked: {}", self.entry(id));
    }

    fn landed(&self, id: &str) -> Value {
        let entry = self.at(&["queue", "wait", id]).0["queue"].clone();
        assert_eq!(entry["state"], "merged", "{entry}");
        entry
    }

    fn result(&self, run: &Value, target: &str) -> String {
        let (shown, _) = self.at(&["show", run.as_str().unwrap()]);
        shown["targets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["target"] == target)
            .unwrap_or_else(|| panic!("{target} in {shown}"))["result"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

impl Drop for SideQueue {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let log = self.queue_dir.path().join("queue.log");
            eprintln!("{}", fs::read_to_string(log).unwrap_or_default());
        }
    }
}

/// 23.12: five PRs with a few seconds of checks waited 48 minutes for a heavy batch.
#[test]
fn a_light_pull_request_lands_while_a_heavy_one_is_checked() {
    let queue = SideQueue::new();
    queue.pull(1, &["heavy", "wide", "docs"]);
    queue.pull(2, &["wide"]);
    queue.pull(3, &["docs"]);
    let heavy = queue.add(1);
    let first = queue.until_checked(&heavy);
    // Queued before the other, but the heavy one would repeat its six seconds.
    let shares = queue.add(2);
    let light = queue.add(3);

    let light = queue.landed(&light);
    assert_eq!(queue.entry(&heavy)["state"], "checking");
    assert_eq!(queue.entry(&shares)["state"], "queued");
    assert!(
        light["batch"].as_str().unwrap().starts_with("s-"),
        "{light}"
    );

    let heavy = queue.landed(&heavy);
    assert_ne!(heavy["run"], first["run"], "checked on the moved base");
    assert_eq!(queue.result(&heavy["run"], "heavy"), "reused");
    assert_eq!(queue.result(&heavy["run"], "wide"), "reused");
    assert_eq!(queue.result(&heavy["run"], "docs"), "passed");
    // Beside the heavy batch its checks go before those the heavy one still waits with.
    let priorities = fs::read_to_string(queue.queue_dir.path().join("priorities")).unwrap();
    assert!(priorities.lines().any(|line| line == "45"), "{priorities}");
    assert_eq!(priorities.lines().last(), Some("40"), "{priorities}");
    let note = heavy["note"].as_str().unwrap();
    assert!(note.starts_with("merged through"), "{heavy}");

    let shares = queue.landed(&shares);
    assert!(
        shares["batch"].as_str().unwrap().starts_with("b-"),
        "{shares}"
    );
}

/// The heavy batch would pass a check without `ci::cache` again after every light PR.
#[test]
fn a_light_pull_request_waits_for_a_heavy_one_that_repeats_a_long_check() {
    let queue = SideQueue::new();
    queue.pull(1, &["heavy", "outside"]);
    queue.pull(2, &["docs"]);
    let heavy = queue.add(1);
    queue.until_checked(&heavy);
    let light = queue.add(2);
    let (heavy, light) = (queue.landed(&heavy), queue.landed(&light));
    assert!(
        light["batch"].as_str().unwrap().starts_with("b-"),
        "{light}"
    );
    let merged = |entry: &Value| entry["merged"].as_str().unwrap().to_owned();
    assert!(
        landed_before(&queue.project, &merged(&heavy), &merged(&light)),
        "{heavy} {light}"
    );
}

/// 23.12: a replaced processor's run went on for an hour beside the one that replaced it.
#[test]
fn a_stopped_queue_goes_on_with_its_heavy_check_and_leaves_no_run_behind() {
    let queue = SideQueue::new();
    queue.pull(1, &["heavy"]);
    queue.pull(2, &["wide"]);
    let project = &queue.project;
    let state_dir = project.root().join(".git/citrus");
    let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
    lock.lock().unwrap();
    let (heavy, light) = (queue.add(1), queue.add(2));
    // The light one would go first; it comes when the heavy one is already checked.
    let (withdrawn, code) = queue.at(&["queue", "cancel", &light]);
    assert_eq!(code, 0, "{withdrawn}");
    drop(lock);
    let mut processor = citrus_command()
        .args(["queue", "work"])
        .current_dir(project.root())
        .envs(queue.env())
        .env("CITRUS_QUEUE_DIR", queue.queue_dir.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let heavy_run = queue.until_checked(&heavy)["run"].clone();
    let (again, code) = queue.at(&["queue", "add", "--pr", "2", "--retry"]);
    assert_eq!(code, 0, "{again}");
    let light = again["queue"]["id"].as_str().unwrap().to_owned();
    let light_run = queue.until_checked(&light)["run"].clone();
    processor.kill().unwrap();
    processor.wait().unwrap();

    let light = queue.landed(&light);
    assert_ne!(light["run"], light_run);
    let (shown, _) = queue.at(&["show", light_run.as_str().unwrap()]);
    assert_eq!(shown["run"]["state"], "cancelled", "{shown}");
    queue.landed(&heavy);
    let (shown, _) = queue.at(&["show", heavy_run.as_str().unwrap()]);
    assert_eq!(shown["run"]["state"], "passed", "{shown}");
}

/// 24.12: the one branch that broke a batch could not leave a paused queue whose processor
/// was stopped: its state had to be changed in the database.
#[test]
fn an_entry_a_stopped_processor_left_checking_can_be_cancelled() {
    let queue = SideQueue::new();
    queue.pull(1, &["heavy"]);
    queue.pull(2, &["docs"]);
    let project = &queue.project;
    let state_dir = project.root().join(".git/citrus");
    let lock = fs::File::create(state_dir.join("queue.lock")).unwrap();
    lock.lock().unwrap();
    let heavy = queue.add(1);
    drop(lock);
    let mut processor = citrus_command()
        .args(["queue", "work"])
        .current_dir(project.root())
        .envs(queue.env())
        .env("CITRUS_QUEUE_DIR", queue.queue_dir.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let run = queue.until_checked(&heavy)["run"].clone();
    let (_, code) = queue.at(&["queue", "pause", "a red batch"]);
    assert_eq!(code, 0);
    // Its processor would land it.
    let (refused, code) = queue.at(&["queue", "cancel", &heavy]);
    assert_ne!(code, 0, "{refused}");
    assert_eq!(queue.entry(&heavy)["state"], "checking");
    processor.kill().unwrap();
    processor.wait().unwrap();

    // The processor may have merged it and stopped before it said so.
    let mark = queue.github.path().join("merged-1");
    fs::write(&mark, "0\n").unwrap();
    let (landed, code) = queue.at(&["queue", "cancel", &heavy]);
    assert_ne!(code, 0, "{landed}");
    let error = landed["error"].as_str().unwrap();
    assert!(error.contains("already landed"), "{landed}");
    fs::remove_file(&mark).unwrap();

    let (cancelled, code) = queue.at(&["queue", "cancel", &heavy]);
    assert_eq!(code, 0, "{cancelled}");
    assert_eq!(cancelled["queue"]["state"], "cancelled", "{cancelled}");
    let (shown, _) = queue.at(&["show", run.as_str().unwrap()]);
    assert_eq!(shown["run"]["state"], "cancelled", "{shown}");
    let light = queue.add(2);
    assert_eq!(queue.entry(&light)["state"], "queued");

    let (_, code) = queue.at(&["queue", "resume"]);
    assert_eq!(code, 0);
    queue.landed(&light);
    let (still, _) = queue.at(&["queue", "wait", &heavy]);
    assert_eq!(still["queue"]["state"], "cancelled", "{still}");
}

/// The kernel's first rule goes on and off with one command.
#[test]
fn the_kernel_takes_and_returns_the_mac_turn_by_one_setting() {
    let project = Project::new("");
    let lanes = tempfile::tempdir().unwrap();
    let env = [("CITRUS_LANES_DIR", lanes.path().to_str().unwrap())];
    let dir = tempfile::tempdir().unwrap();
    for (args, by) in [
        (vec!["lane", "kernel-turn"], "lanes"),
        (vec!["lane", "kernel-turn", "on"], "kernel"),
        (vec!["lane", "kernel-turn"], "kernel"),
        (vec!["lane", "kernel-turn", "off"], "lanes"),
        (vec!["lane", "kernel-turn", "off"], "lanes"),
    ] {
        let (answer, code) = citrus_at_env(project.root(), dir.path(), &args, &env);
        assert_eq!(code, 0, "{answer}");
        assert_eq!(answer["mac_turn"], by, "{args:?}");
    }
}
