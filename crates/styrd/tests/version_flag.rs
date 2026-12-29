//! `styrd --version` prints its version and exits without starting a daemon: a
//! running styrd tries a new binary this way before it restarts into it.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn version_is_printed_without_starting_a_daemon() {
    let home = tempfile::tempdir().unwrap();
    let data = home.path().join("data");
    let mut child = Command::new(env!("CARGO_BIN_EXE_styrd"))
        .arg("--version")
        .env("HOME", home.path())
        .env("STYR_HOME", &data)
        .env("STYR_SOCKET", home.path().join("s"))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            panic!("styrd --version keeps running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", out.status);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("styrd {}\n", styr_core::VERSION)
    );
    // No data folder, lock, database or socket.
    assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0);
}
