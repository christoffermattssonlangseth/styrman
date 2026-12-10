//! Runs only the quiet local check command against a temporary repository.
use std::process::{Command, Output};

fn invoke(dir: &std::path::Path, home: &std::path::Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_styr"))
        .arg("check")
        .current_dir(dir)
        .env("STYR_HOME", home)
        .env("SHELL", "/bin/sh")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap()
}

#[test]
fn quiet_check_distinguishes_config_errors_from_failed_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let home = tmp.path().join("styr-home");
    std::fs::create_dir(&root).unwrap();
    assert_eq!(invoke(&root, &home).status.code(), Some(2));
    // Minimal isolated Git fixture; no git writes or real agent config.
    std::fs::create_dir_all(root.join(".git/objects")).unwrap();
    std::fs::create_dir_all(root.join(".git/refs")).unwrap();
    std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    assert_eq!(invoke(&root, &home).status.code(), Some(2));
    let config = root.join(".styrman/checks.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "enabled = false\n").unwrap();
    assert_eq!(invoke(&root, &home).status.code(), Some(2));
    std::fs::write(&config, "[[check]]\nname = \"fail\"\nrun = \"exit 3\"\n").unwrap();
    let result = invoke(&root, &home);
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    std::fs::write(&config, "[[check]]\nname = \"pass\"\nrun = \"true\"\n").unwrap();
    let result = invoke(&root, &home);
    assert_eq!(result.status.code(), Some(0), "{result:?}");
}
