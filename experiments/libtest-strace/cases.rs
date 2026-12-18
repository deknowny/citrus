#[test]
fn runtime_inputs() {
    match std::fs::read_to_string("inputs/override.txt") {
        Ok(value) => assert_eq!(value.trim(), "safe"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("read override: {error}"),
    }

    assert!(std::fs::read_dir("inputs/catalog").unwrap().any(|entry| {
        entry.unwrap().file_name() == "entry.txt"
    }));

    let child = std::process::Command::new("/bin/cat")
        .arg("inputs/child.txt")
        .output()
        .unwrap();
    assert!(child.status.success());
    assert_eq!(child.stdout, b"child fixture\n");
}

#[test]
fn unrelated() {
    assert_eq!(2 + 2, 4);
}
