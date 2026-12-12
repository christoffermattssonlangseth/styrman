use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Output};
use styr_core::ipc::Response;

fn run(args: &[&str], configure: impl FnOnce(&mut Command)) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("styr.sock");
    let reply = match args[0] {
        "status" if args.contains(&"--queued") => Some(Response::UsageQueue { starts: vec![] }),
        "status" => Some(Response::Sessions { sessions: vec![] }),
        "ping" => Some(Response::Hello {
            protocol: 1,
            daemon_version: "test".into(),
            pid: 1,
        }),
        "brief" => Some(Response::MorningBrief {
            brief: Default::default(),
        }),
        "jobs" => Some(Response::Jobs {
            jobs: styr_core::jobs::JobsResponse::List {
                jobs: vec![],
                runs: vec![],
                errors: vec![],
                pending: vec![],
            },
        }),
        "forms" => Some(Response::Forms {
            forms: styr_core::forms::FormsResponse::List { forms: vec![] },
        }),
        _ => None,
    };
    let server = reply.map(|reply| {
        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = String::new();
            if BufReader::new(&stream).read_line(&mut request).unwrap() == 0 {
                return false;
            }
            writeln!(stream, "{}", serde_json::to_string(&reply).unwrap()).unwrap();
            true
        })
    });
    let mut command = Command::new(env!("CARGO_BIN_EXE_styr"));
    command
        .args(args)
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("PATH", dir.path())
        .env("STYR_HOME", dir.path())
        .env("STYR_SOCKET", &socket);
    configure(&mut command);
    let output = command.output();
    if let Some(server) = server {
        // Unblock accept if a regression caused the CLI to exit before sending IPC.
        drop(UnixStream::connect(&socket));
        assert!(server.join().unwrap(), "{args:?}: no IPC request");
    }
    output.unwrap()
}

fn assert_stdout_pipe_closes_quietly(args: &[&str]) {
    let output = run(args, |command| {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        command.stdout(writer);
    });
    assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
    assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
}

#[test]
fn status_exits_successfully_when_stdout_has_no_reader() {
    for args in [
        &["status"][..],
        &["status", "--json"][..],
        &["status", "--queued", "--json"][..],
    ] {
        assert_stdout_pipe_closes_quietly(args);
    }
}

#[test]
fn other_cli_output_exits_quietly_when_stdout_has_no_reader() {
    for args in [
        &["--help"][..],
        &["--version"][..],
        &["ping"][..],
        &["brief"][..],
        &["jobs"][..],
        &["forms"][..],
    ] {
        let output = run(args, |_| {});
        assert!(output.status.success(), "{args:?}: {output:?}");
        assert!(!output.stdout.is_empty(), "{args:?}: {output:?}");
        assert_stdout_pipe_closes_quietly(args);
    }
}

#[test]
fn stdout_file_size_errors_are_reported() {
    use std::os::unix::process::CommandExt;

    for args in [&["status"][..], &["ping"][..], &["--help"][..]] {
        let output = run(args, |command| {
            command.stdout(tempfile::tempfile().unwrap());
            // Make writes to the child's stdout file fail with EFBIG.
            unsafe {
                command.pre_exec(|| {
                    if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR {
                        return Err(std::io::Error::last_os_error());
                    }
                    let limit = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        });
        assert!(
            output.status.code().is_some_and(|code| code != 0),
            "{args:?}: {output:?}"
        );
        assert!(!output.stderr.is_empty(), "{args:?}: {output:?}");
    }
}
