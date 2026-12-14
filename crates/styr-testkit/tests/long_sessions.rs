//! Exercise the public IPC and transcript refresh using the testkit's fake Claude.
use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};
use styr_core::{
    adapter::RawHook,
    ids::AgentKind,
    ipc::{Request, Response},
};
use styr_testkit::{ClaudeScript, TestDaemon};

fn hook(d: &TestDaemon, transcript: &Path, (event, mut payload): (String, serde_json::Value)) {
    payload["transcript_path"] = serde_json::json!(transcript);
    d.client()
        .call(&Request::Hook {
            hook: RawHook {
                agent: AgentKind::Claude,
                event,
                payload,
                launched_by_styr: false,
                agent_pid: None,
                launch_id: None,
                agent_version: None,
                hook_timeout_secs: None,
            },
        })
        .unwrap();
}

#[test]
fn fake_transcript_warns_after_stop_and_configuration_is_editable() {
    let d = TestDaemon::start();
    let dir = tempfile::tempdir().unwrap();
    let transcript = dir.path().join("fake.jsonl");
    std::fs::write(
        &transcript,
        include_bytes!("../../styrd/tests/fixtures/long-session-claude.jsonl"),
    )
    .unwrap();
    // The fixture was recorded on claude-opus-5-5: measure it against 200k as
    // when it was recorded (the default window is now 1M).
    d.client()
        .call(&Request::LongSessionConfig {
            set: Some(("window:claude-opus-5-5".into(), "200000".into())),
        })
        .unwrap();
    let mut agent = ClaudeScript::new("long-session-fake", dir.path().to_string_lossy());
    hook(&d, &transcript, agent.start());
    hook(&d, &transcript, agent.prompt("/styr"));
    hook(&d, &transcript, agent.prompt("Finish the review"));
    assert!(
        d.session_by_native("long-session-fake")
            .unwrap()
            .long_session
            .is_none()
    );
    let until = Instant::now() + Duration::from_secs(5);
    while d
        .session_by_native("long-session-fake")
        .unwrap()
        .token_usage
        .is_none()
    {
        assert!(Instant::now() < until, "expected transcript accounting");
        thread::sleep(Duration::from_millis(10));
    }
    // Let SessionStart's blocking token worker finish before the Stop refresh.
    thread::sleep(Duration::from_millis(50));
    hook(&d, &transcript, agent.stop("Review done"));
    let until = Instant::now() + Duration::from_secs(5);
    let session = loop {
        let s = d.session_by_native("long-session-fake").unwrap();
        if s.long_session
            .as_ref()
            .is_some_and(|state| state.warning.is_some())
        {
            break s;
        }
        assert!(
            Instant::now() < until,
            "expected context warning after Stop"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(
        session
            .long_session
            .unwrap()
            .warning
            .unwrap()
            .contains("65%"),
        true
    );
    let notices = || {
        d.events("long-session-fake").iter().filter(|e| matches!(
        &e.kind, styr_core::event::EventKind::Notice { text, .. } if text.starts_with("Long session:")
    )).count()
    };
    assert_eq!(notices(), 1);
    for (key, value) in [
        ("context-percent", "70"),
        ("cost-per-turn", "0.75"),
        ("window:claude-opus-5-5", "1000000"),
        ("claude-cache-minutes", "60"),
    ] {
        assert!(matches!(
            d.client()
                .call(&Request::LongSessionConfig {
                    set: Some((key.into(), value.into()))
                })
                .unwrap(),
            Response::LongSessionConfig { .. }
        ));
    }
    let config = std::fs::read_to_string(d.paths.data_dir.join("long-session.toml")).unwrap();
    assert!(config.contains("context_percent = 70.0"));
    assert!(config.contains("cost_per_turn = 0.75"));
    assert!(config.contains("claude_cache_minutes = 60"));
    hook(&d, &transcript, agent.prompt("Another turn"));
    assert!(
        d.session_by_native("long-session-fake")
            .unwrap()
            .long_session
            .as_ref()
            .is_none_or(|state| state.warning.is_none())
    );
}
