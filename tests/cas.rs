use std::fs;

#[allow(dead_code)]
#[path = "../src/tempfile.rs"]
mod tempfile;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

#[allow(dead_code)]
#[path = "../src/hex.rs"]
mod hex;
use sha2::{Digest, Sha256};

fn step(dir: &Path, cache: &Path, toolchain: &str) -> Command {
    fs::create_dir_all(dir).unwrap();
    if !dir.join("src").exists() {
        fs::write(dir.join("src"), b"hello").unwrap();
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_citrus"));
    cmd.current_dir(dir)
        .env("CITRUS_NO_PIN", "1")
        .env("CITRUS_WORKTREE_CACHE", cache)
        .args([
            "cache",
            "step",
            "--input",
            "src",
            "--toolchain",
            toolchain,
            "--output",
            "out",
        ]);
    cmd
}

fn run(cmd: &mut Command, expected: &str) {
    let output=cmd.args(["--","sh","-ec",
        "echo run >>log; mkdir -p out/sub; cat src >out/a; cp out/a out/sub/b; chmod 755 out/sub/b; ln -s ../a out/sub/link"])
        .output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stderr.contains(expected),
        "{stderr}"
    );
}

#[test]
fn restores_across_copies_and_isolates_writes_and_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cache = root.join("cache");
    let a = root.join("a");
    let b = root.join("b");
    run(&mut step(&a, &cache, "v1"), "CAS miss");
    fs::write(a.join("out/a"), "changed").unwrap();
    run(&mut step(&b, &cache, "v1"), "CAS local");
    assert!(!b.join("log").exists());
    assert_eq!(fs::read(b.join("out/sub/link")).unwrap(), b"hello");
    assert_eq!(
        fs::metadata(b.join("out/sub/b"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    fs::write(b.join("out/a"), "local").unwrap();
    assert_eq!(fs::read(b.join("out/sub/b")).unwrap(), b"hello");
    let c = root.join("c");
    run(&mut step(&c, &cache, "v2"), "CAS miss");
    for (name, file) in [("d", "Cargo.lock"), ("e", "src")] {
        let d = root.join(name);
        let mut cmd = step(&d, &cache, "v1");
        fs::write(d.join(file), "fresh").unwrap();
        run(&mut cmd, "CAS miss");
    }
    run(
        step(&root.join("f"), &cache, "v1").env("RUSTFLAGS", "-g"),
        "CAS miss",
    );
}

#[test]
fn only_pinned_intact_imports_are_accepted() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let bundle = root.join("bundle");
    run(
        step(&root.join("a"), &root.join("cache"), "v1")
            .arg("--export")
            .arg(&bundle),
        "CAS miss",
    );
    let entries = |name: &str| {
        fs::read_dir(bundle.join(name))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect::<Vec<_>>()
    };
    assert_eq!(entries("blobs").len(), 1);
    let pin = hex::encode(Sha256::digest(fs::read(&entries("results")[0]).unwrap()));
    let import = |name: &str, hash: &str, expected: &str| {
        let dir = root.join(name);
        run(
            step(&dir, &root.join(format!("cache-{name}")), "v1")
                .arg("--import")
                .arg(&bundle)
                .arg("--manifest-sha256")
                .arg(hash),
            expected,
        );
        assert_eq!(fs::read(dir.join("out/a")).unwrap(), b"hello");
    };
    import("b", &pin, "CAS remote");
    import("c", "untrusted", "CAS miss");
    let blob = &entries("blobs")[0];
    fs::remove_file(blob).unwrap();
    fs::write(blob, "poison").unwrap();
    import("d", &pin, "CAS miss");
    fs::remove_dir_all(&bundle).unwrap();
    import("e", &pin, "CAS miss");
}

#[test]
fn failure_and_mid_run_changes_do_not_publish() {
    for command in ["exit 2", "echo different > src; mkdir out"] {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let a = tmp.path().join("a");
        let output = step(&a, &cache, "v1")
            .args(["--", "sh", "-c", command])
            .output()
            .unwrap();
        assert_eq!(output.status.success(), !command.starts_with("exit"));
        let b = tmp.path().join("b");
        let mut cmd = step(&b, &cache, "v1");
        cmd.args(["--", "sh", "-c", command]);
        assert!(!String::from_utf8_lossy(&cmd.output().unwrap().stderr).contains("CAS local"));
    }
}

#[test]
fn shared_cargo_lease_and_content_store_span_separate_clones() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let cache = root.join("cache");
    let mut targets = vec![];
    for name in ["a", "b"] {
        let cwd = root.join(name);
        fs::create_dir(&cwd).unwrap();
        for args in [
            vec!["init", "-q"],
            vec![
                "remote",
                "add",
                "origin",
                "https://example.invalid/team/app",
            ],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(&cwd)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let output=Command::new(env!("CARGO_BIN_EXE_citrus")).env("CITRUS_NO_PIN","1")
            .env("CITRUS_WORKTREE_CACHE",&cache).current_dir(&cwd)
            .args(["cache","run","cargo","--","sh","-ec",
            r#"cd "$CARGO_TARGET_DIR"; pwd; mkdir -p debug/deps; echo shared >debug/deps/lib.rlib"#])
            .output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        targets.push(output.stdout);
    }
    assert_eq!(targets[0], targets[1]);
    #[cfg(target_os = "macos")]
    assert!(fs::read_dir(cache).unwrap().flatten().any(|e| {
        e.path()
            .join("blobs")
            .join(hex::encode(Sha256::digest(b"shared\n")))
            .is_file()
    }));
}

#[test]
fn a_pure_check_reuses_only_success_and_flags_are_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("src"), "sample").unwrap();
    for flag in ["one", "one", "two"] {
        let output = Command::new(env!("CARGO_BIN_EXE_citrus"))
            .current_dir(dir)
            .env("CITRUS_NO_PIN", "1")
            .env("CITRUS_WORKTREE_CACHE", dir.join("cas"))
            .args([
                "cache",
                "step",
                "--input",
                "src",
                "--toolchain",
                "test",
                "--",
                "sh",
                "-c",
                "echo $0 >>log",
                flag,
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
    }
    assert_eq!(fs::read_to_string(dir.join("log")).unwrap(), "one\ntwo\n");
}

#[test]
fn rejects_output_through_a_link() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("src"), "sample").unwrap();
    std::os::unix::fs::symlink(dir, dir.join("link")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_citrus"))
        .env("CITRUS_NO_PIN", "1")
        .current_dir(dir)
        .env("CITRUS_WORKTREE_CACHE", dir.join("cas"))
        .args([
            "cache",
            "step",
            "--input",
            "src",
            "--toolchain",
            "test",
            "--output",
            "link/out",
            "--",
            "mkdir",
            "link/out",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!dir.join("out").exists());
}
