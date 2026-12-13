use std::fs;

#[allow(dead_code)]
#[path = "../src/tempfile.rs"]
mod tempfile;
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
        "#!/bin/sh\nif [ \"$1 $2 $3 $CITRUS_NO_PIN\" = '--text lane status 1' ]; then printf 'installed lane\\n'; exit 0; fi\n[ \"$1 $2 $4 $CITRUS_NO_PIN\" = 'lane run --label 1' ] || exit 98\nprintf '%s\\n' \"$3\"\nshift 5\n[ \"$1\" = -- ] || exit 99\nshift\nexec \"$@\"\n",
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
