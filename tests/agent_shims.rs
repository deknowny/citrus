#[allow(dead_code)]
#[path = "../src/tempfile.rs"]
mod tempfile;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn agent_shims_route_heavy_commands_and_preserve_arguments() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("agent-bin");
    let real = dir.path().join("real");
    fs::create_dir(&shim).unwrap();
    fs::create_dir(&real).unwrap();
    executable(
        &dir.path().join("citrus"),
        "#!/bin/sh\nif [ \"$1 $2 $CITRUS_NO_PIN\" = 'device leased 1' ]; then [ \"$3\" = 11111111-AAAA-BBBB-CCCC-222222222222 ]; exit; fi\nif [ \"$1 $2 $3 $CITRUS_NO_PIN\" = '--text lane status 1' ]; then printf 'installed lane\\n'; exit 0; fi\n[ \"$1 $2 $4 $CITRUS_NO_PIN\" = 'lane run --label 1' ] || exit 98\nprintf '%s\\n' \"$3\"\nshift 5\n[ \"$1\" = -- ] || exit 99\nshift\nexec \"$@\"\n",
    );
    for tool in [
        "citrus",
        "cargo",
        "rustc",
        "pnpm",
        "npm",
        "npx",
        "node",
        "xcodebuild",
        "bazel",
        "swift",
        "swiftc",
        "swift-frontend",
        "xcrun",
        "rustup",
        "docker",
        "playwright",
    ] {
        executable(&shim.join(tool), include_str!("../scripts/agent-shim.sh"));
        executable(
            &real.join(tool),
            "#!/bin/sh\n[ -z \"$CITRUS_NO_PIN\" ] || exit 97\nprintf '%s\\n' \"$@\"\nexit 23\n",
        );
    }
    let run = |tool: &str, args: &[&str], agent: Option<&str>, lane: Option<&str>, queued: &str| {
        let mut cmd = Command::new(shim.join(tool));
        cmd.env_clear()
            .env("HOME", dir.path())
            .env("PATH", std::env::join_paths([&shim, &shim, &real]).unwrap())
            .args(args);
        if let Some(agent) = agent {
            cmd.env(agent, "1");
        }
        if let Some(lane) = lane {
            cmd.env("CITRUS_LANE", lane);
        }
        let output = cmd.output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(23),
            "{tool} {args:?}: {output:?}"
        );
        let expected = queued.to_owned() + &args.join("\n") + "\n";
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            expected,
            "{tool}"
        );
    };
    for (tool, args) in [
        ("cargo", &["+stable", "test", "--", "test with spaces"][..]),
        ("rustc", &["source file.rs", "-o", "destination"]),
        ("pnpm", &["--filter", "@garvis/app", "build"]),
        ("npm", &["run", "e2e"]),
        ("npx", &["playwright", "test"]),
        ("node", &["node_modules/next/dist/bin/next", "build"]),
        ("node", &["--run", "build"]),
        (
            "bazel",
            &["--output_base=/tmp/test target", "build", "//app"],
        ),
        ("bazel", &["query", "//..."]),
        ("bazel", &["info", "output_base"]),
        ("swift", &["build"]),
        ("swift", &["test", "--package-path", "fixture with spaces"]),
        ("swift", &["script.swift", "argument"]),
        ("swiftc", &["source file.swift", "-o", "output"]),
        (
            "swift-frontend",
            &["-frontend", "-emit-module", "source.swift"],
        ),
        (
            "xcrun",
            &[
                "--sdk",
                "macosx",
                "--toolchain",
                "swift",
                "--run",
                "swiftc",
                "source.swift",
            ],
        ),
        ("xcrun", &["swift", "test"]),
        ("xcrun", &["swift-build", "--package-path", "fixture"]),
        ("xcrun", &["swift-driver", "source.swift"]),
        ("rustup", &["run", "stable", "rustc", "source.rs"]),
        ("rustup", &["run", "stable", "cargo", "build"]),
        (
            "rustup",
            &["run", "--install", "stable", "/toolchain/bin/cargo", "test"],
        ),
        ("docker", &["buildx", "build", "."]),
        ("playwright", &["test"]),
    ] {
        run(tool, args, Some("CODEX_THREAD_ID"), None, "heavy\n");
        run(tool, args, Some("CLAUDECODE"), None, "heavy\n");
        run(tool, args, Some("CODEX_THREAD_ID"), Some("heavy"), "");
        run(tool, args, None, None, "");
    }
    for (tool, args) in [
        ("xcodebuild", &["-scheme", "Telenok", "test"][..]),
        ("xcodebuild", &[]),
        ("xcrun", &["xcodebuild", "-scheme", "Telenok", "build"]),
    ] {
        run(tool, args, Some("CODEX_THREAD_ID"), None, "mac-xcode\n");
        run(tool, args, Some("CLAUDECODE"), None, "mac-xcode\n");
        run(tool, args, Some("CODEX_THREAD_ID"), Some("mac-xcode"), "");
        run(tool, args, None, None, "");
    }
    for action in ["boot", "install", "launch", "io", "spawn"] {
        let args = ["--run", "simctl", action, "device"];
        run("xcrun", &args, Some("CODEX_THREAD_ID"), None, "mac-sim\n");
        run("xcrun", &args, Some("CLAUDECODE"), Some("mac-sim"), "");
    }
    // A leased simulator is driven directly, its lease holds the lane; another one waits.
    let held = "11111111-AAAA-BBBB-CCCC-222222222222";
    let other = "33333333-AAAA-BBBB-CCCC-444444444444";
    for (device, queued) in [(held, ""), (other, "mac-sim\n"), ("booted", "mac-sim\n")] {
        for args in [
            &["simctl", "launch", device, "me.telenok.app"][..],
            &[
                "simctl",
                "launch",
                "--console-pty",
                device,
                "me.telenok.app",
            ],
            &["simctl", "install", device, "Telenok App.app"],
            &["simctl", "io", device, "screenshot", "out.png"],
            &["simctl", "spawn", "-s", device, "log", "stream"],
        ] {
            run("xcrun", args, Some("CLAUDECODE"), None, queued);
        }
    }
    let boot = ["simctl", "boot", held];
    run("xcrun", &boot, Some("CLAUDECODE"), None, "mac-sim\n");
    for (tool, args) in [
        ("cargo", &["fmt", "--check"][..]),
        ("cargo", &["metadata", "--no-deps"]),
        ("cargo", &["--version"]),
        ("pnpm", &["install", "--offline"]),
        ("rustc", &["--print", "sysroot"]),
        ("node", &["-e", "console.log('hello')"]),
        ("docker", &["buildx", "version"]),
        ("xcodebuild", &["-showsdks"]),
        ("swift", &["build", "--show-bin-path"]),
        ("swift", &["package", "dump-package"]),
        ("swiftc", &["-print-target-info"]),
        ("swift-frontend", &["-version"]),
        ("xcrun", &["--sdk", "macosx", "--find", "swiftc"]),
        ("xcrun", &["--run"]),
        ("xcrun", &["swiftc", "--version"]),
        ("xcrun", &["swift-build", "--show-bin-path"]),
        ("xcrun", &["swift-package", "dump-package"]),
        ("xcrun", &["swift-demangle", "symbol"]),
        ("xcrun", &["xcodebuild", "-version", "-sdk"]),
        ("xcrun", &["simctl", "list", "devices"]),
        ("rustup", &["which", "cargo"]),
        (
            "rustup",
            &["run", "stable", "cargo", "metadata", "--no-deps"],
        ),
        ("bazel", &["--version"]),
        ("bazel", &["--output_base=/tmp/example", "shutdown"]),
    ] {
        run(tool, args, Some("CODEX_THREAD_ID"), None, "");
    }
    let lanes = Command::new(shim.join("citrus"))
        .env_clear()
        .env("CODEX_THREAD_ID", "1")
        .args(["--text", "lane", "status"])
        .output()
        .unwrap();
    assert!(lanes.status.success(), "{lanes:?}");
    assert_eq!(lanes.stdout, b"installed lane\n");
    run("citrus", &["check"], Some("CODEX_THREAD_ID"), None, "");
    run("citrus", &["lane", "status"], None, None, "");
}

#[test]
fn zsh_activation_is_agent_only_and_idempotent() {
    if !Path::new("/bin/zsh").exists() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("agent-path.zsh");
    fs::write(&script, include_str!("../scripts/agent-path.zsh")).unwrap();
    for agent in [None, Some("CODEX_THREAD_ID"), Some("CLAUDECODE")] {
        let mut cmd = Command::new("/bin/zsh");
        cmd.env_clear()
            .env("HOME", dir.path())
            .env("PATH", "/usr/bin:/bin")
            .args(["-fc", ". \"$1\"; . \"$1\"; print -r -- \"$PATH\"", "zsh"])
            .arg(&script);
        if let Some(agent) = agent {
            cmd.env(agent, "1");
        }
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        let shim = dir.path().join(".local/lib/citrus/lane/agent-bin");
        if agent.is_some() {
            assert!(stdout.starts_with(&format!("{}:", shim.display())));
            assert_eq!(stdout.matches(shim.to_str().unwrap()).count(), 1);
        } else {
            assert_eq!(stdout, "/usr/bin:/bin\n");
        }
    }
}

/// `~/.config/citrus/lane-offload` may run a heavy command elsewhere: its status is the answer, 75 leaves it to the lane.
#[test]
fn heavy_work_is_offered_to_the_offload_hook_first() {
    let dir = tempfile::tempdir().unwrap();
    let shim = dir.path().join("agent-bin");
    let real = dir.path().join("real");
    let config = dir.path().join(".config/citrus");
    for path in [&shim, &real, &config] {
        fs::create_dir_all(path).unwrap();
    }
    executable(&dir.path().join("citrus"), "#!/bin/sh\necho lane\n");
    executable(
        &real.join("cargo"),
        "#!/bin/sh\necho here $CARGO_INCREMENTAL\n",
    );
    executable(&real.join("citrus"), "#!/bin/sh\necho pinned\n");
    for tool in ["cargo", "citrus"] {
        executable(&shim.join(tool), include_str!("../scripts/agent-shim.sh"));
    }
    let run = |tool: &str, args: &[&str], hook: &str| {
        executable(&config.join("lane-offload"), hook);
        let output = Command::new(shim.join(tool))
            .env_clear()
            .env("HOME", dir.path())
            .env("CLAUDECODE", "1")
            .env(
                "PATH",
                format!("{}:{}:/usr/bin:/bin", shim.display(), real.display()),
            )
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        (output.status.code(), text)
    };
    let away = "#!/bin/sh\nshift\necho \"away $*\"\nexit 3\n";
    let stay = "#!/bin/sh\nexit 75\n";
    let lane = ["lane", "run", "heavy", "--", "cargo", "test"];
    assert_eq!(
        run("cargo", &["test"], away),
        (Some(3), "away cargo test\n".into())
    );
    assert_eq!(run("cargo", &["test"], stay), (Some(0), "lane\n".into()));
    assert_eq!(run("cargo", &["fmt"], away), (Some(0), "here 0\n".into()));
    assert_eq!(
        run("citrus", &lane, away),
        (Some(3), "away citrus lane run heavy -- cargo test\n".into())
    );
    assert_eq!(run("citrus", &lane, stay), (Some(0), "lane\n".into()));
}
