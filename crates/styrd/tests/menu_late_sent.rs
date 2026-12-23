//! The wrapper's "sent" for a terminal menu answer can arrive after the phone
//! gave up waiting. The card must still say the phone answered it, unless
//! something else did.

mod common;

use std::time::Duration;

use common::*;
use futures_util::StreamExt;
use serde_json::{Value, json};
use styr_core::adapter::RawHook;
use styr_core::audit::AuditKind;
use styr_core::event::{EventKind, EventSource, OptionKind, PermissionOutcome, Resolver};
use styr_core::ids::{AgentKind, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{
    Request, Response, SessionUpdate, TerminalMenuOutcome, TerminalPrompt, WRAPPER_LEVEL,
};
use styr_core::phone::{PairResponse, ServerMsg};

/// `recv`, but for waits longer than the menu timeout.
async fn patient(ws: &mut Ws) -> ServerMsg {
    loop {
        let message = ws.next().await.expect("closed").unwrap();
        if message.is_text() {
            return serde_json::from_str(message.to_text().unwrap()).unwrap();
        }
    }
}

/// A shared Codex session in terminal "L" whose menu the phone has just answered,
/// with the fake wrapper holding the keys.
struct Answered {
    d: Daemon,
    ws: Ws,
    session: SessionId,
    request: RequestId,
    attempt: RequestId,
    /// A resolution that reached the phone while it waited for the timeout.
    early: Option<(PermissionOutcome, Resolver)>,
}

async fn answered() -> Answered {
    let d = Daemon::start().await;
    let (code, _, urls) = d.pairing().await;
    let paired: PairResponse = pair(&d, &http_base(&urls[0]), &code)
        .await
        .json()
        .await
        .unwrap();
    let hook = |event: &str, extra: Value| {
        let mut payload = json!({"session_id": "cx1", "cwd": "/work/repo", "hook_event_name": event,
            "model": "m", "permission_mode": "default", "transcript_path": null});
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Request::Hook {
            hook: RawHook {
                agent: AgentKind::Codex,
                event: event.into(),
                payload,
                launched_by_styr: true,
                agent_pid: None,
                launch_id: Some("L".into()),
                agent_version: None,
                hook_timeout_secs: None,
            },
        }
    };
    d.call(hook("SessionStart", json!({"source": "startup"})))
        .await;
    d.call(Request::ShareLaunch {
        launch_id: "L".into(),
        shared: true,
        agent: None,
        cwd: None,
        agent_pid: None,
    })
    .await;
    d.call(hook(
        "PreToolUse",
        json!({"turn_id": "t", "tool_name": "Bash", "tool_input": {"command": "touch x"}, "tool_use_id": "c1"}),
    ))
    .await;
    let sock = d.paths.socket.clone();
    let wrapper = tokio::task::spawn_blocking(move || {
        styr_core::ipc::Client::new(sock)
            .with_timeout(None)
            .call(&Request::AttachTerminal {
                launch_id: "L".into(),
                agent: Some(AgentKind::Codex),
                cwd: Some("/work/repo".into()),
                level: WRAPPER_LEVEL,
            })
    });

    let mut ws = connect(&urls[0], &paired.token).await.unwrap();
    let session = loop {
        if let ServerMsg::Sessions { sessions } = recv(&mut ws).await {
            break sessions
                .iter()
                .find(|s| s.native_id == "cx1")
                .unwrap()
                .id
                .clone();
        }
    };
    send(
        &mut ws,
        json!({"type": "subscribe", "session": session, "since_seq": 0}),
    )
    .await;
    while !matches!(recv(&mut ws).await, ServerMsg::Subscribed { .. }) {}
    d.call(Request::TerminalPrompt {
        blocked_without_card: false,
        launch_id: "L".into(),
        menu_id: Some(RequestId::generate()),
        prompt: Some(TerminalPrompt {
            title: "Would you like to run the following command?".into(),
            detail: "$ touch x".into(),
            options: vec![
                "Yes, proceed".into(),
                "No, and tell Codex what to do differently".into(),
            ],
            selected: 0,
            keys: Vec::new(),
        }),
    })
    .await;
    let request = loop {
        if let ServerMsg::Event { event } = recv(&mut ws).await
            && let EventKind::PermissionRequested { request, .. } = event.kind
        {
            break request;
        }
    };
    send(
        &mut ws,
        json!({"type": "command", "session": session, "command": {"type": "resolve_permission", "request": request, "option": "opt-0"}}),
    )
    .await;
    let Response::AnswerTerminalMenu { attempt, .. } = wrapper.await.unwrap().unwrap() else {
        panic!("expected a menu answer");
    };
    Answered {
        d,
        ws,
        session,
        request,
        attempt,
        early: None,
    }
}

impl Answered {
    async fn menu_gone(&self) {
        self.d
            .call(Request::TerminalPrompt {
                blocked_without_card: false,
                launch_id: "L".into(),
                menu_id: None,
                prompt: None,
            })
            .await;
    }

    async fn report(&self, outcome: TerminalMenuOutcome) {
        let reply = self
            .d
            .call(Request::TerminalMenuOutcome {
                launch_id: "L".into(),
                attempt: self.attempt.clone(),
                outcome,
            })
            .await;
        assert!(matches!(reply, Response::Ok), "{reply:?}");
    }

    async fn resolution(&mut self) -> (PermissionOutcome, Resolver) {
        if let Some(early) = self.early.take() {
            return early;
        }
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let ServerMsg::Event { event } = patient(&mut self.ws).await
                    && let EventKind::PermissionResolved {
                        request,
                        outcome,
                        by,
                        ..
                    } = event.kind
                {
                    assert_eq!(request, self.request);
                    return (outcome, by);
                }
            }
        })
        .await
        .expect("a resolution")
    }

    /// Past the 7 s wait: the phone has been told the answer wasn't confirmed.
    async fn timed_out(&mut self) {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                match patient(&mut self.ws).await {
                    ServerMsg::Error { message, .. } => {
                        assert!(message.contains("didn't confirm"), "{message}");
                        return;
                    }
                    ServerMsg::Event { event } => {
                        if let EventKind::PermissionResolved { outcome, by, .. } = event.kind {
                            self.early = Some((outcome, by));
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the answer times out")
    }

    /// No further resolution reaches the phone.
    async fn no_more_resolutions(&mut self) {
        let next = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                if let ServerMsg::Event { event } = patient(&mut self.ws).await
                    && matches!(event.kind, EventKind::PermissionResolved { .. })
                {
                    return;
                }
            }
        })
        .await;
        assert!(next.is_err(), "the first resolution stands");
    }

    async fn answers_audited(&self) -> usize {
        let Response::Audit { entries } = self
            .d
            .call(Request::Audit {
                since_ms: 0,
                limit: 20,
                person: None,
            })
            .await
        else {
            panic!("expected audit");
        };
        entries
            .iter()
            .filter(|e| {
                e.kind == AuditKind::Approve && e.session.as_deref() == Some(self.session.as_str())
            })
            .count()
    }
}

fn selected_on_phone(resolution: (PermissionOutcome, Resolver)) {
    assert!(
        matches!(&resolution, (PermissionOutcome::Selected { option, .. }, Resolver::Phone(_)) if option == "opt-0"),
        "{resolution:?}"
    );
}

/// The menu left the screen (our keys), the phone gave up, then "sent" arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_sent_after_the_menu_closed_is_the_phones_answer() {
    let mut a = answered().await;
    a.menu_gone().await;
    a.timed_out().await;
    // Closed with no answer (the menu vanished before the timeout: by Styrman).
    let (outcome, _) = a.resolution().await;
    assert_eq!(outcome, PermissionOutcome::Cancelled);
    a.report(TerminalMenuOutcome::Sent).await;
    selected_on_phone(a.resolution().await);
    assert_eq!(a.answers_audited().await, 1);
    // A repeated report changes nothing.
    a.report(TerminalMenuOutcome::Sent).await;
    a.no_more_resolutions().await;
    assert_eq!(a.answers_audited().await, 1);
    a.d.stop().await;
}

/// The menu was still up at the timeout and was seen gone only afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_sent_after_a_later_menu_close_is_the_phones_answer() {
    let mut a = answered().await;
    a.timed_out().await;
    a.menu_gone().await;
    assert_eq!(
        a.resolution().await,
        (PermissionOutcome::Cancelled, Resolver::Terminal)
    );
    a.report(TerminalMenuOutcome::Sent).await;
    selected_on_phone(a.resolution().await);
    a.d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_terminal_answer_before_the_late_report_stands() {
    let mut a = answered().await;
    a.d.call(Request::Ingest {
        session: SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Codex, "cx1")),
        source: EventSource::Hook,
        events: vec![EventKind::PermissionResolved {
            request: a.request.clone(),
            outcome: PermissionOutcome::Selected {
                option: "opt-1".into(),
                kind: OptionKind::RejectOnce,
            },
            by: Resolver::Terminal,
            decided_by: None,
        }],
    })
    .await;
    assert_eq!(a.resolution().await.1, Resolver::Terminal);
    a.timed_out().await;
    a.report(TerminalMenuOutcome::Sent).await;
    a.no_more_resolutions().await;
    a.d.stop().await;
}

/// A key typed first makes the wrapper find its menu stale; no "sent" at all
/// leaves the closed card as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_sent_report_the_closed_card_is_unchanged() {
    for late_report in [Some(TerminalMenuOutcome::StaleMenu), None] {
        let mut a = answered().await;
        a.timed_out().await;
        a.menu_gone().await;
        assert_eq!(
            a.resolution().await,
            (PermissionOutcome::Cancelled, Resolver::Terminal)
        );
        if let Some(outcome) = late_report {
            a.report(outcome).await;
        }
        a.no_more_resolutions().await;
        assert_eq!(a.answers_audited().await, 0);
        a.d.stop().await;
    }
}
