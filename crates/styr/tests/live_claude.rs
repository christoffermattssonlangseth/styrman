//! Live: the real Claude Code, in a real terminal, through the real `styr claude`
//! wrapper and this Mac's running styrd, driven the way the phone drives it.
//!
//! Every flow here broke once with the real Claude while the fakes passed: a long
//! multi-line message (Claude wraps pastes in tags), a multiple-choice question
//! (AskUserQuestion), and a message sent while a question is open. A few small Haiku
//! calls, so it only runs when asked:
//!
//!     cargo test -p styr --test live_claude -- --ignored --nocapture
//!
//! Needs Claude Code logged in and styrd running (`styr status`). It works in a
//! throwaway folder and forgets its session afterwards.

use std::io::{Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use styr_core::EventKind;
use styr_core::event::Origin;
use styr_core::ids::SessionId;
use styr_core::ipc::{Client, Request, Response};

const STYR: &str = env!("CARGO_BIN_EXE_styr");
const MODEL: &str = "claude-haiku-5-5";

struct Term {
    master: std::fs::File,
    screen: vt100::Parser,
    raw: Vec<u8>,
}

impl Term {
    fn pump(&mut self, secs: f64) {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        let mut buf = [0u8; 65536];
        while Instant::now() < end {
            match self.master.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.screen.process(&buf[..n]);
                    self.raw.extend_from_slice(&buf[..n]);
                    // Answer the terminal queries a real terminal would.
                    for (q, r) in [
                        (&b"\x1b[c"[..], &b"\x1b[?62;22c"[..]),
                        (b"\x1b[6n", b"\x1b[1;1R"),
                    ] {
                        if buf[..n].windows(q.len()).any(|w| w == q) {
                            let _ = self.master.write_all(r);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(30))
                }
                Err(_) => break,
            }
        }
    }

    fn text(&self) -> String {
        self.screen.screen().contents()
    }

    fn key(&mut self, bytes: &[u8]) {
        if self.master.write_all(bytes).is_err() {
            panic!(
                "the terminal closed; it showed:\n{}",
                String::from_utf8_lossy(&self.raw)
            );
        }
        self.pump(0.1);
    }
}

fn open_pty() -> (std::fs::File, OwnedFd) {
    let (mut master, mut slave) = (0, 0);
    let mut ws = libc::winsize {
        ws_row: 50,
        ws_col: 140,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty fills two fresh descriptors we take ownership of.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut ws,
        )
    };
    assert_eq!(rc, 0, "openpty");
    unsafe {
        let flags = libc::fcntl(master, libc::F_GETFL);
        libc::fcntl(master, libc::F_SETFL, flags | libc::O_NONBLOCK);
        (
            std::fs::File::from_raw_fd(master),
            OwnedFd::from_raw_fd(slave),
        )
    }
}

fn nz(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap()
}

struct KillGroup(i32);
impl Drop for KillGroup {
    fn drop(&mut self) {
        // SAFETY: signals our own child's process group.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
    }
}

fn client() -> Client {
    Client::new(styr_core::paths::Paths::resolve().socket)
        .with_timeout(Some(Duration::from_secs(10)))
}

fn events(c: &Client, s: &SessionId) -> Vec<styr_core::Event> {
    match c.call(&Request::Events {
        session: s.clone(),
        since_seq: 0,
        limit: 5000,
    }) {
        Ok(Response::Events { events }) => events,
        _ => vec![],
    }
}

/// Wait for `ok`, pumping the terminal; fail with what the screen showed.
fn wait<T>(
    term: &mut Term,
    what: &str,
    secs: u64,
    mut ok: impl FnMut(&mut Term) -> Option<T>,
) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if let Some(v) = ok(term) {
            return v;
        }
        term.pump(0.5);
    }
    panic!(
        "timed out waiting for {what}; the terminal shows:\n{}",
        term.text()
    );
}

fn replied(evs: &[styr_core::Event], word: &str) -> bool {
    evs.iter()
        .any(|e| matches!(&e.kind, EventKind::AssistantMessage { text, .. } if text.contains(word)))
}

fn open_question(evs: &[styr_core::Event]) -> Option<(styr_core::ids::RequestId, String)> {
    let resolved: Vec<_> = evs
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::PermissionResolved { request, .. } => Some(request.clone()),
            _ => None,
        })
        .collect();
    evs.iter().find_map(|e| match &e.kind {
        EventKind::PermissionRequested { request, tool, .. }
            if tool.name == "AskUserQuestion" && !resolved.contains(request) =>
        {
            Some((
                request.clone(),
                tool.input["questions"][0]["question"].as_str()?.to_owned(),
            ))
        }
        _ => None,
    })
}

#[test]
#[ignore = "live: real Claude Code and this Mac's styrd; a few small Haiku calls"]
fn real_claude_through_the_phone() {
    let c = client();
    assert!(c.call(&Request::Hello).is_ok(), "styrd isn't running");
    // Inside this repo (which you trust in Claude), so Claude skips its "trust this
    // folder?" screen; under target/, which git ignores.
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/live");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::tempdir_in(&base).unwrap();
    let work = std::fs::canonicalize(dir.path()).unwrap();

    let (master, slave) = open_pty();
    let stdio = || Stdio::from(slave.try_clone().unwrap());
    let mut child = Command::new(STYR)
        .args(["claude", "--model", MODEL])
        .current_dir(&work)
        .env("STYR_BIN", STYR)
        .env("TERM", "xterm-256color")
        .env_remove("STYR_WRAPPED")
        .env_remove("STYR_LAUNCH_ID")
        .env_remove("CLAUDECODE")
        .stdin(stdio())
        .stdout(stdio())
        .stderr(stdio())
        .process_group(0)
        .spawn()
        .expect("styr claude");
    let _cleanup = KillGroup(child.id() as i32);
    drop(slave);
    let mut term = Term {
        master,
        screen: vt100::Parser::new(nz(50), nz(140), 0),
        raw: Vec::new(),
    };

    // Claude's first screens: trust this folder, then its input box.
    wait(&mut term, "Claude's input box", 60, |t| {
        let s = t.text();
        (s.contains("? for shortcuts") || s.contains("❯")).then_some(())
    });
    term.pump(1.0);

    // 1. /styr shares it.
    for b in "/styr".bytes() {
        term.key(&[b]);
    }
    term.pump(0.5);
    term.key(b"\r");
    let session = wait(&mut term, "the session to be shared", 30, |_| {
        match c.call(&Request::ListSessions {
            include_unshared: false,
        }) {
            Ok(Response::Sessions { sessions }) => sessions
                .into_iter()
                .find(|s| {
                    s.shared
                        && s.cwd.as_deref().and_then(|p| std::fs::canonicalize(p).ok())
                            == Some(work.clone())
                })
                .map(|s| s.id),
            _ => None,
        }
    });
    eprintln!("live: shared as {session}");
    let send = |text: &str| {
        c.call(&Request::SendPrompt {
            session: session.clone(),
            text: text.into(),
        })
        .expect("send")
    };

    // 2. A long multi-line message from the phone: Claude gets it as a paste, and it
    //    must come back as the phone's own message (so its bubble clears).
    let long = "Reply with exactly PASTE-OK and nothing else.\n\n\
                (The lines below only make this message long, like a pasted note.)\n\
                Line one of the note. Line two of the note. Line three of the note.\n\
                Line four of the note. Line five of the note. Line six of the note.";
    send(long);
    wait(&mut term, "the long message's reply", 120, |_| {
        let evs = events(&c, &session);
        replied(&evs, "PASTE-OK").then_some(())
    });
    let evs = events(&c, &session);
    let mine = evs.iter().find_map(|e| match &e.kind {
        EventKind::UserMessage { text, origin, .. } if text.contains("PASTE-OK") => {
            Some((text.clone(), origin.clone()))
        }
        _ => None,
    });
    let (text, origin) = mine.expect("the long message as a user message");
    assert!(
        matches!(origin, Origin::Remote(_)),
        "came back as the terminal's, not the phone's: {origin:?}"
    );
    assert!(
        !text.contains("pasted_content"),
        "paste tags left in: {text}"
    );
    eprintln!("live: long message ok");

    // 3. A question, answered from the phone; a message sent while it's open waits.
    send(
        "Use the AskUserQuestion tool once to ask me \"Which colour?\" with the two options Red and Blue. \
         After I answer, reply with exactly COLOUR= followed by my answer, and nothing else.",
    );
    let (request, question) = wait(&mut term, "Claude's question", 120, |_| {
        open_question(&events(&c, &session))
    });
    // The phone can answer for as long as Claude lets the hook wait (a day), not
    // the old 9 minutes after which the question was the terminal's only.
    let expires = events(&c, &session).iter().find_map(|e| match &e.kind {
        EventKind::PermissionRequested {
            request: r,
            expires_at_ms,
            ..
        } if *r == request => *expires_at_ms,
        _ => None,
    });
    let left = expires.map(|t| t - styr_core::event::now_ms()).unwrap_or(0);
    assert!(
        left > 3_600_000,
        "the phone may answer for only {} s",
        left / 1000
    );
    send("Reply with exactly AFTER-OK and nothing else.");
    term.pump(3.0);
    assert!(
        !replied(&events(&c, &session), "AFTER-OK"),
        "a message was typed while the question was open"
    );
    let answer = serde_json::json!({ question: "Blue" });
    let r = c
        .call(&Request::AnswerPermission {
            session: session.clone(),
            request,
            option: format!("{}:{answer}", styr_core::event::ANSWER_OPTION),
        })
        .expect("answer");
    assert!(matches!(r, Response::Ok), "{r:?}");
    wait(&mut term, "Claude to use the answer", 120, |_| {
        replied(&events(&c, &session), "COLOUR=Blue").then_some(())
    });
    eprintln!("live: question ok");
    wait(
        &mut term,
        "the message sent during the question",
        120,
        |_| replied(&events(&c, &session), "AFTER-OK").then_some(()),
    );
    eprintln!("live: queued message ok");

    // 4. A shell command, as Claude asks you to run one ("! scripts/install.sh").
    send("! echo BANG-$((40+2))");
    term.pump(8.0);
    let evs = events(&c, &session);
    for e in evs.iter().rev().take(6) {
        eprintln!(
            "live: event {}",
            serde_json::to_string(&e.kind)
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect::<String>()
        );
    }
    eprintln!("live: screen after ! command:\n{}", term.text());
    let _ = std::fs::write(base.join("last-claude-raw.txt"), &term.raw);
    assert!(
        !String::from_utf8_lossy(&term.raw).contains("Error: io:"),
        "styr printed an error: see target/live/last-claude-raw.txt"
    );

    // Done: quit Claude and forget the throwaway session.
    term.key(b"\x03");
    term.key(b"\x03");
    term.pump(1.0);
    let _ = c.call(&Request::ForgetSessions { ids: vec![session] });
    // SAFETY: our child's own process group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
}

/// agy, started in a folder it hasn't been trusted in, asks "Do you trust the
/// contents of this project?" before anything else. In a session started from the
/// phone nobody saw that: it must reach the phone as a card, and answering there
/// must get agy going.
#[test]
#[ignore = "live: real agy and this Mac's styrd"]
fn real_agy_trust_question_reaches_the_phone() {
    let c = client();
    assert!(c.call(&Request::Hello).is_ok(), "styrd isn't running");
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/live");
    std::fs::create_dir_all(&base).unwrap();
    let dir = tempfile::tempdir_in(&base).unwrap();
    let work = std::fs::canonicalize(dir.path()).unwrap();

    // As the phone starts it: a placeholder session first, then agy in a terminal
    // that carries its id.
    let launch = format!("{:016x}", std::process::id() as u64 * 7919 + 12345);
    let r = c
        .call(&Request::ShareLaunch {
            launch_id: launch.clone(),
            shared: true,
            agent: Some(styr_core::ids::AgentKind::Antigravity),
            cwd: Some(work.clone()),
            agent_pid: None,
        })
        .expect("placeholder");
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");

    let (master, slave) = open_pty();
    let stdio = || Stdio::from(slave.try_clone().unwrap());
    let mut child = Command::new(STYR)
        .args(["agy"])
        .current_dir(&work)
        .env("STYR_PRESET_LAUNCH_ID", &launch)
        .env("STYR_BIN", STYR)
        .env("TERM", "xterm-256color")
        .env_remove("STYR_WRAPPED")
        .env_remove("STYR_LAUNCH_ID")
        .stdin(stdio())
        .stdout(stdio())
        .stderr(stdio())
        .process_group(0)
        .spawn()
        .expect("styr agy");
    let _cleanup = KillGroup(child.id() as i32);
    drop(slave);
    let mut term = Term {
        master,
        screen: vt100::Parser::new(nz(50), nz(140), 0),
        raw: Vec::new(),
    };
    wait(&mut term, "agy's trust question", 60, |t| {
        t.text().contains("Do you trust").then_some(())
    });

    let session = wait(&mut term, "the placeholder session", 10, |_| {
        match c.call(&Request::ListSessions {
            include_unshared: true,
        }) {
            Ok(Response::Sessions { sessions }) => sessions
                .into_iter()
                .find(|s| s.native_id == format!("launch:{launch}"))
                .map(|s| s.id),
            _ => None,
        }
    });

    // It shows on the phone for a moment: say what it is.
    let _ = c.call(&Request::RenameSession {
        session: session.clone(),
        name: "Styrman self-test".into(),
    });
    let (request, yes) = wait(&mut term, "the trust question on the phone", 30, |_| {
        events(&c, &session)
            .iter()
            .rev()
            .find_map(|e| match &e.kind {
                EventKind::PermissionRequested {
                    request,
                    tool,
                    reason,
                    options,
                    ..
                } if reason.as_deref().is_some_and(|r| r.contains("trust")) => {
                    assert!(
                        tool.title.contains("/target/live/"),
                        "the card names the folder: {}",
                        tool.title
                    );
                    let yes = options
                        .iter()
                        .find(|o| o.label.starts_with("Yes"))?
                        .id
                        .clone();
                    Some((request.clone(), yes))
                }
                _ => None,
            })
    });
    // A message sent while the question is open (as Claude's `styr ask` does when it
    // starts agy) waits, then reaches agy once it's trusted and ready.
    c.call(&Request::SendPrompt {
        session: session.clone(),
        text: "Reply with exactly AGY-OK and nothing else.".into(),
    })
    .expect("send");
    term.pump(2.0);
    assert!(
        term.text().contains("Do you trust"),
        "nothing typed into the question"
    );
    let r = c
        .call(&Request::AnswerPermission {
            session: session.clone(),
            request,
            option: yes,
        })
        .expect("answer");
    assert!(matches!(r, Response::Ok), "{r:?}");
    wait(&mut term, "agy past its trust question", 30, |t| {
        (!t.text().contains("Do you trust")).then_some(())
    });
    eprintln!("live: agy trust ok");
    wait(&mut term, "the queued message to reach agy", 90, |_| {
        replied(&events(&c, &session), "AGY-OK").then_some(())
    });
    eprintln!("live: agy got the message sent before it was trusted");
    term.pump(8.0);
    // Nothing else should look like it waits for you.
    let stray: Vec<String> = events(&c, &session)
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::PermissionRequested { tool, .. } if tool.name == "terminal" => {
                Some(tool.input["screen"].as_str().unwrap_or("").to_owned())
            }
            _ => None,
        })
        .collect();
    assert!(
        stray.is_empty(),
        "a stray 'waiting' card for agy:\n{}",
        stray.join("\n---\n")
    );

    let _ = c.call(&Request::ForgetSessions { ids: vec![session] });
    // SAFETY: our child's own process group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
}

/// The safety net: Claude, started from the phone in a folder it has never been
/// trusted in, shows its "trust this folder?" screen, which Styrman has no reader
/// for. It must still reach the phone ("waiting for you in the terminal"), and the
/// phone's keys must answer it.
#[test]
#[ignore = "live: real Claude Code and this Mac's styrd"]
fn an_unknown_dialog_reaches_the_phone_and_its_keys_answer_it() {
    let c = client();
    assert!(c.call(&Request::Hello).is_ok(), "styrd isn't running");
    // Outside any folder Claude trusts.
    let dir = tempfile::tempdir().unwrap();
    let work = std::fs::canonicalize(dir.path()).unwrap();
    let launch = format!("{:016x}", std::process::id() as u64 * 104_729 + 99);
    let r = c
        .call(&Request::ShareLaunch {
            launch_id: launch.clone(),
            shared: true,
            agent: Some(styr_core::ids::AgentKind::Claude),
            cwd: Some(work.clone()),
            agent_pid: None,
        })
        .expect("placeholder");
    assert!(!matches!(r, Response::Error { .. }), "{r:?}");
    let session = match c.call(&Request::ListSessions {
        include_unshared: true,
    }) {
        Ok(Response::Sessions { sessions }) => sessions
            .into_iter()
            .find(|s| s.native_id == format!("launch:{launch}"))
            .map(|s| s.id)
            .expect("placeholder session"),
        r => panic!("{r:?}"),
    };
    let _ = c.call(&Request::RenameSession {
        session: session.clone(),
        name: "Styrman self-test".into(),
    });

    let (master, slave) = open_pty();
    let stdio = || Stdio::from(slave.try_clone().unwrap());
    let mut child = Command::new(STYR)
        .args(["claude", "--model", MODEL])
        .current_dir(&work)
        .env("STYR_PRESET_LAUNCH_ID", &launch)
        .env("STYR_BIN", STYR)
        .env("TERM", "xterm-256color")
        .env_remove("STYR_WRAPPED")
        .env_remove("STYR_LAUNCH_ID")
        .env_remove("CLAUDECODE")
        .stdin(stdio())
        .stdout(stdio())
        .stderr(stdio())
        .process_group(0)
        .spawn()
        .expect("styr claude");
    let _cleanup = KillGroup(child.id() as i32);
    drop(slave);
    let mut term = Term {
        master,
        screen: vt100::Parser::new(nz(50), nz(140), 0),
        raw: Vec::new(),
    };

    let (request, screen) = wait(&mut term, "a 'waiting in the terminal' card", 60, |_| {
        events(&c, &session)
            .iter()
            .rev()
            .find_map(|e| match &e.kind {
                EventKind::PermissionRequested { request, tool, .. } if tool.name == "terminal" => {
                    Some((request.clone(), tool.input["screen"].as_str()?.to_owned()))
                }
                _ => None,
            })
    });
    eprintln!("live: the phone sees:\n{screen}");
    // Answer as from the phone's terminal view: arrow down from the highlighted
    // option to "Yes", then Enter (Claude's trust options have no numbers).
    let opts: Vec<&str> = screen
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with('❯') || l.starts_with("Yes") || l.starts_with("No"))
        .collect();
    let at = opts
        .iter()
        .position(|l| l.starts_with('❯'))
        .expect("a highlighted option");
    let yes = opts
        .iter()
        .position(|l| l.trim_start_matches('❯').trim().starts_with("Yes"))
        .expect("a Yes option");
    let mut keys: Vec<String> =
        vec![if yes > at { "down" } else { "up" }.to_owned(); yes.abs_diff(at)];
    keys.push("enter".into());
    let r = c
        .call(&Request::PressKeys {
            session: session.clone(),
            keys,
        })
        .expect("keys");
    assert!(matches!(r, Response::Ok), "{r:?}");
    wait(&mut term, "the card to close once answered", 30, |_| {
        events(&c, &session)
            .iter()
            .any(|e| matches!(&e.kind, EventKind::PermissionResolved { request: r, .. } if *r == request))
            .then_some(())
    });
    wait(&mut term, "Claude past its trust screen", 30, |t| {
        let s = t.text();
        (!s.contains("Quick safety check") && s.contains("Claude Code v")).then_some(())
    });
    eprintln!("live: unknown dialog answered from the phone");

    let _ = c.call(&Request::ForgetSessions { ids: vec![session] });
    // SAFETY: our child's own process group.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    let _ = child.wait();
}
