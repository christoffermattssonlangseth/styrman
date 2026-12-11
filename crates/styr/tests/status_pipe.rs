use std::process::Command;

#[test]
fn status_exits_successfully_when_stdout_has_no_reader() {
    let daemon = styr_testkit::TestDaemon::start();
    for args in [
        &["status"][..],
        &["status", "--json"][..],
        &["status", "--queued", "--json"][..],
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = Command::new(env!("CARGO_BIN_EXE_styr"))
            .args(args)
            .env("STYR_HOME", &daemon.paths.data_dir)
            .env("STYR_SOCKET", &daemon.paths.socket)
            .stdout(writer)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    }
}
