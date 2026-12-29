//! The event JSON is a contract with the iOS app and the SQLite history.
//! These tests pin its exact shape; changing one is a protocol change.

use serde_json::json;
use styr_core::Command;
use styr_core::event::*;
use styr_core::ids::*;
use styr_core::ipc::{Request, Response};
use styr_core::phone::{AllowRule, ClientMsg, ServerMsg};

#[test]
fn daemon_health_is_opt_in_and_clears_with_an_empty_list() {
    assert_eq!(styr_core::phone::DAEMON_HEALTH_HEADER, "styr-daemon-health");
    for warnings in [vec!["open files 9/10".to_owned()], vec![]] {
        let wire = json!({"type": "daemon_health", "warnings": warnings});
        assert_eq!(serde_json::to_value(ServerMsg::DaemonHealth { warnings }).unwrap(), wire);
    }
}

#[test]
fn catch_up_wire_shape() {
    let wire = json!({
        "type": "catch_up",
        "since_ms": 1000,
        "until_ms": 121000,
        "items": {
            "answered": [{"session":"S1","request":"R1","title":"Run tests","decision":"Allowed","by":"Terminal"}],
            "expired": [{"session":"S2","request":"R2","title":"Edit files","reason":"Timed out"}],
            "waiting": [{"session":"S3","title":"Pick a branch","since_ms":110000,"question":true,"terminal":true}]
        },
        "counts": {"answered":22,"expired":1,"waiting":1}
    });
    let msg: ServerMsg = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(&msg, ServerMsg::CatchUp { counts, items, .. }
        if counts.answered == 22 && items.answered.len() == 1));
    assert_eq!(serde_json::to_value(msg).unwrap(), wire);
}

#[test]
fn route_probe_wire_shape() {
    use styr_core::phone::{ROUTE_PROBE_HEADER, RouteProbeMsg};
    // The app writes these frames and this header by hand.
    assert_eq!(ROUTE_PROBE_HEADER, "styr-route-probe");
    for (msg, wire) in [
        (RouteProbeMsg::RouteReady, json!({"type": "route_ready"})),
        (RouteProbeMsg::ClaimRoute, json!({"type": "claim_route"})),
        (
            RouteProbeMsg::ConfirmRoute,
            json!({"type": "confirm_route"}),
        ),
        (
            RouteProbeMsg::RouteRefused,
            json!({"type": "route_refused"}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&msg).unwrap(), wire);
        assert_eq!(serde_json::from_value::<RouteProbeMsg>(wire).unwrap(), msg);
    }
    // Neither is a message of the normal connection.
    assert!(serde_json::from_value::<ServerMsg>(json!({"type": "route_ready"})).is_err());
    assert!(serde_json::from_value::<ClientMsg>(json!({"type": "claim_route"})).is_err());
    // An older Mac's hello says nothing: the app tries its routes one at a time.
    let hello: ServerMsg = serde_json::from_str(
        r#"{"type":"hello","protocol":1,"daemon_version":"old","device_id":"d","host":"h"}"#,
    )
    .unwrap();
    assert!(matches!(
        hello,
        ServerMsg::Hello {
            route_probes_supported: false,
            route_handoff_supported: false,
            ..
        }
    ));
}

#[test]
fn hello_catch_up_gap_is_additive() {
    for since in [None, Some(1000)] {
        let mut wire = json!({
            "type":"hello", "protocol":1, "daemon_version":"0.1.0", "device_id":"D",
            "host":"Mac", "usage_supported":false, "projects_supported":false
        });
        if let Some(since) = since {
            wire["catch_up_since_ms"] = json!(since);
        }
        let msg: ServerMsg = serde_json::from_value(wire.clone()).unwrap();
        assert!(
            matches!(&msg, ServerMsg::Hello { catch_up_since_ms, .. } if *catch_up_since_ms == since)
        );
        assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    }
}

#[test]
fn prompt_recall_and_receipt_wire_shape() {
    let recall = json!({"type":"recall_prompt","session":"S","id":"P"});
    let msg: ClientMsg = serde_json::from_value(recall.clone()).unwrap();
    assert!(matches!(&msg, ClientMsg::RecallPrompt { session, id }
        if session.as_str() == "S" && id == "P"));
    assert_eq!(serde_json::to_value(msg).unwrap(), recall);

    for wire in [
        json!({"type":"prompt_recalled","session":"S","id":"P","recalled":true}),
        json!({"type":"prompt_recalled","session":"S","id":"P","recalled":false,"reason":"Already handed to the agent"}),
        json!({"type":"prompt_queued","session":"S","text":"go","position":1,"id":"P","at_ms":42}),
        json!({"type":"prompt_queued","session":"S","text":"go","position":1}),
        json!({"type":"prompt_delivered","session":"S","text":"go","id":"P","at_ms":43}),
        json!({"type":"prompt_delivered","session":"S","text":"go"}),
        json!({"type":"prompt_recalled","session":"S","id":"P","recalled":false,"retryable":true}),
        json!({"type":"prompt_status","session":"S","id":"P","state":"queued","position":2,"at_ms":42,"recallable":true}),
        json!({"type":"prompt_status","session":"S","id":"P","state":"queued","position":2,"recallable":false}),
        json!({"type":"prompt_status","session":"S","id":"P","state":"handed","at_ms":43}),
        json!({"type":"prompt_status","session":"S","id":"P","state":"gone"}),
    ] {
        let msg: ServerMsg = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    }
    let event = json!({
        "session":"S","seq":1,"at_ms":44,"source":"hook","app_prompt_read":true,
        "kind":{"type":"user_message","text":"go","origin":{"from":"remote","device":"D"},"prompt_id":"P"},
    });
    let decoded: Event = serde_json::from_value(event.clone()).unwrap();
    assert!(decoded.app_prompt_read);
    assert_eq!(serde_json::to_value(decoded).unwrap(), event);

    for supported in [false, true] {
        let mut hello = json!({"type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"Mac"});
        if supported {
            hello["prompt_recall_supported"] = json!(true);
        }
        let msg: ServerMsg = serde_json::from_value(hello).unwrap();
        assert!(
            matches!(&msg, ServerMsg::Hello { prompt_recall_supported, .. }
            if *prompt_recall_supported == supported)
        );
        assert_eq!(
            serde_json::to_value(msg)
                .unwrap()
                .get("prompt_recall_supported"),
            supported.then_some(&json!(true))
        );
    }
}

#[test]
fn staged_session_snapshots_wire_shape() {
    let core = json!({
        "type":"sessions_core",
        "sessions":[{
            "id":"S","agent":"claude","native_id":"n","shared":true,"status":"needs_approval",
            "created_ms":1,"updated_ms":2,"last_seq":3
        }]
    });
    let decoded: ServerMsg = serde_json::from_value(core).unwrap();
    assert!(matches!(&decoded, ServerMsg::SessionsCore { sessions }
        if sessions[0].last_seq == 3 && sessions[0].token_usage.is_none()));
    let encoded = serde_json::to_value(decoded).unwrap();
    assert_eq!(encoded["type"], "sessions_core");
    assert_eq!(encoded["sessions"][0]["status"], "needs_approval");

    for enriched in [
        json!({"type":"sessions_enriched","sessions":[{"id":"S","own_branch":"feature","own_branch_repo":"/repo"}]}),
        json!({"type":"sessions_enriched","checkout":{"S":{"cwd":"/repo","peers":[{"id":"T","agent":"codex"}]}}}),
        json!({"type":"sessions_enriched","checkout":{}}),
    ] {
        let decoded: ServerMsg = serde_json::from_value(enriched.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), enriched);
    }
}

#[test]
fn waiting_on_is_additive_in_core_sessions_and_updates() {
    let old = json!({
        "id":"B", "agent":"claude", "native_id":"n", "shared":true,
        "status":"needs_approval", "created_ms":1, "updated_ms":2, "last_seq":3
    });
    let summary: styr_core::ipc::SessionSummary = serde_json::from_value(old.clone()).unwrap();
    assert!(summary.waiting_on.is_empty());
    assert!(
        serde_json::to_value(summary)
            .unwrap()
            .get("waiting_on")
            .is_none()
    );

    let mut current = old;
    current["waiting_on"] = json!(["A", "C"]);
    for msg in [
        json!({"type":"sessions_core", "sessions":[current.clone()]}),
        json!({"type":"session_updated", "session":current}),
    ] {
        let decoded: ServerMsg = serde_json::from_value(msg).unwrap();
        let encoded = serde_json::to_value(decoded).unwrap();
        let session = if encoded["type"] == "sessions_core" {
            &encoded["sessions"][0]
        } else {
            &encoded["session"]
        };
        assert_eq!(session["waiting_on"], json!(["A", "C"]));
    }
}

#[test]
fn edit_overlap_is_additive_in_session_summaries() {
    let old = json!({
        "id":"S", "agent":"codex", "native_id":"n", "shared":true,
        "status":"waiting", "created_ms":1, "updated_ms":2, "last_seq":3
    });
    let summary: styr_core::ipc::SessionSummary = serde_json::from_value(old.clone()).unwrap();
    assert!(!summary.edit_overlap);
    assert!(
        serde_json::to_value(summary)
            .unwrap()
            .get("edit_overlap")
            .is_none()
    );

    let mut current = old;
    current["edit_overlap"] = json!(true);
    let decoded: ServerMsg =
        serde_json::from_value(json!({"type":"session_updated", "session":current})).unwrap();
    assert!(matches!(&decoded, ServerMsg::SessionUpdated { session } if session.edit_overlap));
    assert_eq!(
        serde_json::to_value(decoded).unwrap()["session"]["edit_overlap"],
        json!(true)
    );
}

#[test]
fn notify_replies_wire_shape_is_additive() {
    let update = json!({
        "type": "session_updated",
        "session": {"id":"S", "agent":"claude", "native_id":"n", "shared":true,
                    "status":"waiting", "created_ms":0, "updated_ms":0, "last_seq":0}
    });
    let ServerMsg::SessionUpdated { mut session } = serde_json::from_value(update).unwrap() else {
        panic!("expected session update")
    };
    assert!(!session.notify_replies);
    let off = serde_json::to_value(ServerMsg::SessionUpdated {
        session: session.clone(),
    })
    .unwrap();
    assert!(off["session"].get("notify_replies").is_none());
    session.notify_replies = true;
    let on = serde_json::to_value(ServerMsg::SessionUpdated { session }).unwrap();
    assert_eq!(on["session"]["notify_replies"], true);
    assert!(matches!(
        serde_json::from_value(on).unwrap(),
        ServerMsg::SessionUpdated { session } if session.notify_replies
    ));

    let msg = json!({"type":"set_notify_replies", "session":"S", "on":true});
    assert_eq!(
        serde_json::to_value(ClientMsg::SetNotifyReplies {
            session: "S".into(),
            on: true
        })
        .unwrap(),
        msg
    );
    assert!(matches!(
        serde_json::from_value(msg).unwrap(),
        ClientMsg::SetNotifyReplies { session, on: true } if session.as_str() == "S"
    ));
}

#[test]
fn checkout_activity_is_additive() {
    let legacy = json!({
        "type": "session_updated",
        "session": {"id":"idle", "agent":"claude", "native_id":"n", "cwd":"/repo",
                    "shared":true, "status":"waiting", "created_ms":0, "updated_ms":0, "last_seq":0}
    });
    let ServerMsg::SessionUpdated { session } = serde_json::from_value(legacy.clone()).unwrap()
    else {
        panic!("expected session update")
    };
    assert!(session.checkout_activity.is_none());
    let encoded = serde_json::to_value(ServerMsg::SessionUpdated { session }).unwrap();
    assert!(encoded["session"].get("checkout_activity").is_none());

    let peers = json!([{"id":"peer", "agent":"codex", "name":"Refactor"}]);
    let activity = json!({"cwd":"/repo", "peers":peers});
    let mut current = legacy;
    current["session"]["checkout_activity"] = activity.clone();
    let update: ServerMsg = serde_json::from_value(current).unwrap();
    assert_eq!(serde_json::to_value(update).unwrap()["session"]["checkout_activity"], activity);
    let reply = json!({"type":"checkout_peers", "id":"preview", "peers":peers});
    let decoded: ServerMsg = serde_json::from_value(reply.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), reply);
    let request = json!({"type":"get_checkout_peers", "id":"preview", "cwd":"/repo"});
    let decoded: ClientMsg = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
}

#[test]
fn task_posting_token_ipc() {
    let rows = [
        json!({"op":"task_token_create","name":"poster","launch_id":null}),
        json!({"op":"task_token_list","launch_id":null}),
        json!({"op":"task_token_revoke","name":"poster","launch_id":"managed"}),
    ];
    for row in rows {
        let request: Request = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), row);
    }
    let rows = [
        json!({"result":"task_token_created","token":"st1.example","signing_key":"1234"}),
        json!({"result":"task_tokens","names":["poster"]}),
    ];
    for row in rows {
        let response: Response = serde_json::from_value(row.clone()).unwrap();
        assert_eq!(serde_json::to_value(response).unwrap(), row);
    }
}

#[test]
fn restart_daemon_ipc() {
    let request = json!({"op":"restart_daemon"});
    let decoded: Request = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(decoded, Request::RestartDaemon);
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    let response = json!({"result":"daemon_restarting","pid":42});
    let decoded: Response = serde_json::from_value(response.clone()).unwrap();
    assert_eq!(decoded, Response::DaemonRestarting { pid: 42 });
    assert_eq!(serde_json::to_value(decoded).unwrap(), response);
}

#[test]
fn saved_answers_wire_shape() {
    use styr_core::phone::{AlwaysRuleOffer, SavedAnswer};
    for (msg, wire) in [
        (
            ClientMsg::GetAlwaysOffer {
                session: "S".into(),
                request: "R".into(),
            },
            json!({"type": "get_always_offer", "session": "S", "request": "R"}),
        ),
        (
            ClientMsg::GetSavedAnswers { before: None },
            json!({"type": "get_saved_answers"}),
        ),
        (
            ClientMsg::GetSavedAnswers { before: Some(7) },
            json!({"type": "get_saved_answers", "before": 7}),
        ),
        (
            ClientMsg::AnswerAlways {
                session: "S".into(),
                request: "R".into(),
                option: "answer:{\"Which?\":\"A\"}".into(),
                picked: vec!["Which?".into()],
            },
            json!({"type": "answer_always", "session": "S", "request": "R",
                   "option": "answer:{\"Which?\":\"A\"}", "picked": ["Which?"]}),
        ),
        (
            ClientMsg::AnswerAlways {
                session: "S".into(),
                request: "R".into(),
                option: "allow".into(),
                picked: vec![],
            },
            json!({"type": "answer_always", "session": "S", "request": "R", "option": "allow"}),
        ),
        (
            ClientMsg::ForgetSavedAnswer { id: 4 },
            json!({"type": "forget_saved_answer", "id": 4}),
        ),
        (
            ClientMsg::UndoSavedAnswer {
                session: "S".into(),
                request: "R".into(),
            },
            json!({"type": "undo_saved_answer", "session": "S", "request": "R"}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&msg).unwrap(), wire);
        assert_eq!(serde_json::from_value::<ClientMsg>(wire).unwrap(), msg);
    }

    // An offer with nothing to offer is just the request.
    let none = ServerMsg::AlwaysOffer {
        session: "S".into(),
        request: "R".into(),
        rule: None,
        answer: false,
        repo_name: None,
    };
    let wire = json!({"type": "always_offer", "session": "S", "request": "R"});
    assert_eq!(serde_json::to_value(&none).unwrap(), wire);
    assert_eq!(serde_json::from_value::<ServerMsg>(wire).unwrap(), none);
    let rule = ServerMsg::AlwaysOffer {
        session: "S".into(),
        request: "R".into(),
        rule: Some(AlwaysRuleOffer {
            repo: "/r".into(),
            repo_name: "r".into(),
            kind: "execute".into(),
            key: "cargo test".into(),
            label: "`cargo test`".into(),
            worktrees: true,
        }),
        answer: false,
        repo_name: None,
    };
    assert_eq!(
        serde_json::to_value(&rule).unwrap(),
        json!({"type": "always_offer", "session": "S", "request": "R",
               "rule": {"repo": "/r", "repo_name": "r", "kind": "execute", "key": "cargo test",
                        "label": "`cargo test`", "worktrees": true}})
    );
    let question = json!({"type": "always_offer", "session": "S", "request": "R",
                          "answer": true, "repo_name": "r"});
    assert!(matches!(
        serde_json::from_value(question).unwrap(),
        ServerMsg::AlwaysOffer { rule: None, answer: true, repo_name: Some(name), .. } if name == "r"
    ));

    let list = ServerMsg::SavedAnswers {
        answers: vec![SavedAnswer {
            id: 4,
            repo: "/r".into(),
            repo_name: "r".into(),
            question: "Which?".into(),
            answer: "A".into(),
            created_ms: 9,
        }],
        next: None,
    };
    assert_eq!(
        serde_json::to_value(&list).unwrap(),
        json!({"type": "saved_answers", "answers": [
            {"id": 4, "repo": "/r", "repo_name": "r", "question": "Which?", "answer": "A",
             "created_ms": 9}]})
    );
    assert!(matches!(
        serde_json::from_value(json!({"type": "saved_answers", "answers": [], "next": 4})).unwrap(),
        ServerMsg::SavedAnswers { next: Some(4), .. }
    ));
    let gone = ServerMsg::SavedAnswersForgotten {
        ids: vec![4],
        request: Some("R".into()),
    };
    let wire = json!({"type": "saved_answers_forgotten", "ids": [4], "request": "R"});
    assert_eq!(serde_json::to_value(&gone).unwrap(), wire);
    assert_eq!(serde_json::from_value::<ServerMsg>(wire).unwrap(), gone);
    assert_eq!(
        serde_json::to_value(ServerMsg::SavedAnswersForgotten { ids: vec![4], request: None })
            .unwrap(),
        json!({"type": "saved_answers_forgotten", "ids": [4]})
    );
    assert_eq!(
        serde_json::to_value(Request::ForgetSavedAnswer { id: 4 }).unwrap(),
        json!({"op": "forget_saved_answer", "id": 4})
    );
    assert_eq!(
        serde_json::to_value(Request::SavedAnswers).unwrap(),
        json!({"op": "saved_answers"})
    );

    // An older app or daemon reads the new decision kind and destination as unknown;
    // this one writes them by name.
    assert_eq!(
        serde_json::to_value(PermissionDecisionKind::SavedAnswer).unwrap(),
        json!("saved_answer")
    );
    assert_eq!(
        serde_json::to_value(PermissionDecisionDestination::SavedAnswers).unwrap(),
        json!("saved_answers")
    );
}

#[test]
fn allow_rule_worktrees_wire_shape() {
    let old = json!({
        "id": 3, "repo": "/r", "repo_name": "r", "kind": "execute",
        "key": "cargo test", "label": "`cargo test`", "created_ms": 1
    });
    let mut rule: AllowRule = serde_json::from_value(old.clone()).unwrap();
    assert!(!rule.worktrees);
    rule.worktrees = true;
    let mut new = old;
    new["worktrees"] = json!(true);
    assert_eq!(serde_json::to_value(rule).unwrap(), new);

    let old_add =
        json!({"type": "add_allow_rule", "repo": "/r", "kind": "execute", "key": "cargo test"});
    let add: ClientMsg = serde_json::from_value(old_add.clone()).unwrap();
    assert!(matches!(
        add,
        ClientMsg::AddAllowRule {
            worktrees: false,
            ..
        }
    ));
    let mut new_add = old_add;
    new_add["worktrees"] = json!(true);
    assert!(matches!(
        serde_json::from_value(new_add).unwrap(),
        ClientMsg::AddAllowRule {
            worktrees: true,
            ..
        }
    ));

    let toggle = json!({"type": "set_allow_rule_worktrees", "id": 3, "on": true});
    assert_eq!(
        serde_json::to_value(ClientMsg::SetAllowRuleWorktrees { id: 3, on: true }).unwrap(),
        toggle
    );
    assert!(matches!(
        serde_json::from_value(toggle).unwrap(),
        ClientMsg::SetAllowRuleWorktrees { id: 3, on: true }
    ));
    assert_eq!(
        serde_json::to_value(Request::SetAllowRuleWorktrees { id: 3, on: false }).unwrap(),
        json!({"op": "set_allow_rule_worktrees", "id": 3, "on": false})
    );
}

#[test]
fn task_started_shape() {
    roundtrip(
        &EventKind::TaskStarted {
            call: ToolCallId("toolu_bg".into()),
            shell: "bs9ysk70y".into(),
        },
        json!({"type": "task_started", "call": "toolu_bg", "shell": "bs9ysk70y"}),
    );
}

fn roundtrip(kind: &EventKind, expected: serde_json::Value) {
    let v = serde_json::to_value(kind).unwrap();
    assert_eq!(v, expected, "serialized shape changed");
    let back: EventKind = serde_json::from_value(v).unwrap();
    assert_eq!(&back, kind);
}

fn bash_tool() -> ToolInfo {
    ToolInfo {
        name: "Bash".into(),
        kind: ToolKind::Execute,
        title: "Run `cargo test`".into(),
        input: json!({"command": "cargo test"}),
        locations: vec![],
    }
}

#[test]
fn session_started_shape() {
    roundtrip(
        &EventKind::SessionStarted {
            agent: AgentKind::Claude,
            native: NativeSessionRef::new(AgentKind::Claude, "abc"),
            cwd: Some("/repo".into()),
            workspace_roots: vec![],
            model: Some("claude-opus-5-5".into()),
            title: None,
            start: StartKind::New,
        },
        json!({
            "type": "session_started", "agent": "claude",
            "native": {"agent": "claude", "native_id": "abc"},
            "cwd": "/repo", "model": "claude-opus-5-5", "title": null, "start": "new"
        }),
    );
}

#[test]
fn tool_call_shape() {
    roundtrip(
        &EventKind::ToolCall {
            call: "toolu_1".into(),
            tool: bash_tool(),
            status: ToolStatus::Completed,
            output: Some(ToolOutput::Text {
                text: "ok".into(),
                truncated: false,
            }),
        },
        json!({
            "type": "tool_call", "call": "toolu_1",
            "tool": {"name": "Bash", "kind": "execute", "title": "Run `cargo test`",
                     "input": {"command": "cargo test"}},
            "status": "completed",
            "output": {"type": "text", "text": "ok", "truncated": false}
        }),
    );
}

#[test]
fn permission_decision_shapes() {
    let decision = PermissionDecision {
        kind: PermissionDecisionKind::WorkspaceRule,
        text: "Requires an approver under workspace rule ‘cargo test’".into(),
        scope: PermissionDecisionScope::Workspace,
        scope_name: "styrman".into(),
        workspace_id: Some("W1".into()),
        change_at: "Settings › Notes & rules › Approval rules".into(),
        changed_by: "a team owner".into(),
        destination: Some(PermissionDecisionDestination::WorkspaceRules),
    };
    let decision_json = json!({
        "kind": "workspace_rule", "text": decision.text, "scope": "workspace",
        "scope_name": "styrman", "workspace_id": "W1",
        "change_at": "Settings › Notes & rules › Approval rules",
        "changed_by": "a team owner", "destination": "workspace_rules"
    });
    roundtrip(
        &EventKind::PermissionRequested {
            request: "r1".into(),
            call: None,
            tool: bash_tool(),
            reason: None,
            options: vec![],
            expires_at_ms: None,
            decided_by: Some(decision.clone()),
            command_comparison: None,
        },
        json!({
            "type": "permission_requested", "request": "r1", "call": null,
            "tool": bash_tool(), "reason": null, "options": [], "expires_at_ms": null,
            "decided_by": decision_json
        }),
    );
    roundtrip(
        &EventKind::PermissionResolved {
            request: "r2".into(),
            outcome: PermissionOutcome::Selected {
                option: "allow".into(),
                kind: OptionKind::AllowOnce,
            },
            by: Resolver::Daemon,
            decided_by: Some(PermissionDecision {
                text: "Allowed by workspace rule ‘cargo test’".into(),
                ..decision
            }),
        },
        json!({
            "type": "permission_resolved", "request": "r2",
            "outcome": {"outcome": "selected", "option": "allow", "kind": "allow_once"},
            "by": {"by": "daemon"},
            "decided_by": {
                "kind": "workspace_rule", "text": "Allowed by workspace rule ‘cargo test’",
                "scope": "workspace", "scope_name": "styrman", "workspace_id": "W1",
                "change_at": "Settings › Notes & rules › Approval rules",
                "changed_by": "a team owner", "destination": "workspace_rules"
            }
        }),
    );
}

#[test]
fn permission_decision_accepts_future_enum_values() {
    let event: EventKind = serde_json::from_value(json!({
        "type": "permission_resolved", "request": "r1",
        "outcome": {"outcome": "selected", "option": "allow", "kind": "allow_once"},
        "by": {"by": "daemon"},
        "decided_by": {
            "kind": "a_future_rule", "text": "Allowed", "scope": "a_future_scope",
            "scope_name": "styrman", "change_at": "Settings", "changed_by": "a team owner",
            "destination": "a_future_destination"
        }
    }))
    .unwrap();
    assert!(matches!(
        event,
        EventKind::PermissionResolved {
            decided_by: Some(PermissionDecision {
                kind: PermissionDecisionKind::Unknown,
                scope: PermissionDecisionScope::Unknown,
                destination: Some(PermissionDecisionDestination::Unknown),
                ..
            }),
            ..
        }
    ));
}

#[test]
fn command_comparison_is_optional_and_distinguishes_a_repeat() {
    let changed = json!({
        "type":"permission_requested", "request":"r", "call":null, "tool":bash_tool(),
        "reason":null, "options":[], "expires_at_ms":null, "new_command_tokens":[],
        "command_folder_changed":true, "command_flags_removed":true
    });
    let event: EventKind = serde_json::from_value(changed.clone()).unwrap();
    assert!(matches!(
        &event,
        EventKind::PermissionRequested {
            command_comparison: Some(CommandComparison {
                command_folder_changed: true,
                command_flags_removed: true,
                ..
            }),
            ..
        }
    ));
    assert_eq!(serde_json::to_value(event).unwrap(), changed);
    for tokens in [vec![], vec!["--force", "prod"]] {
        roundtrip(
            &EventKind::PermissionRequested {
                request: "r1".into(),
                call: None,
                tool: bash_tool(),
                reason: None,
                options: vec![],
                expires_at_ms: None,
                decided_by: None,
                command_comparison: Some(CommandComparison {
                    new_command_tokens: tokens.iter().map(|s| s.to_string()).collect(),
                    ..Default::default()
                }),
            },
            json!({
                "type": "permission_requested", "request": "r1", "call": null,
                "tool": bash_tool(), "reason": null, "options": [], "expires_at_ms": null,
                "new_command_tokens": tokens
            }),
        );
    }
}

#[test]
fn permission_shapes() {
    roundtrip(
        &EventKind::PermissionRequested {
            request: "r1".into(),
            call: Some("toolu_1".into()),
            tool: bash_tool(),
            reason: None,
            options: vec![
                PermissionOption {
                    id: "allow".into(),
                    kind: OptionKind::AllowOnce,
                    label: "Allow once".into(),
                },
                PermissionOption {
                    id: "deny".into(),
                    kind: OptionKind::RejectOnce,
                    label: "Deny".into(),
                },
            ],
            expires_at_ms: Some(1000),
            decided_by: None,
            command_comparison: None,
        },
        json!({
            "type": "permission_requested", "request": "r1", "call": "toolu_1",
            "tool": {"name": "Bash", "kind": "execute", "title": "Run `cargo test`",
                     "input": {"command": "cargo test"}},
            "reason": null,
            "options": [
                {"id": "allow", "kind": "allow_once", "label": "Allow once"},
                {"id": "deny", "kind": "reject_once", "label": "Deny"}
            ],
            "expires_at_ms": 1000
        }),
    );
    roundtrip(
        &EventKind::PermissionResolved {
            request: "r1".into(),
            outcome: PermissionOutcome::Selected {
                option: "allow".into(),
                kind: OptionKind::AllowOnce,
            },
            by: Resolver::Phone("iphone".into()),
            decided_by: None,
        },
        json!({
            "type": "permission_resolved", "request": "r1",
            "outcome": {"outcome": "selected", "option": "allow", "kind": "allow_once"},
            "by": {"by": "phone", "device": "iphone"}
        }),
    );
    roundtrip(
        &EventKind::PermissionResolved {
            request: "r1".into(),
            outcome: PermissionOutcome::SentUnconfirmed {
                option: "allow".into(),
            },
            by: Resolver::Phone("iphone".into()),
            decided_by: None,
        },
        json!({
            "type": "permission_resolved", "request": "r1",
            "outcome": {"outcome": "sent_unconfirmed", "option": "allow"},
            "by": {"by": "phone", "device": "iphone"}
        }),
    );
    roundtrip(
        &EventKind::PermissionResolved {
            request: "r1".into(),
            outcome: PermissionOutcome::Cancelled,
            by: Resolver::Terminal,
            decided_by: None,
        },
        json!({
            "type": "permission_resolved", "request": "r1",
            "outcome": {"outcome": "cancelled"}, "by": {"by": "terminal"}
        }),
    );
}

#[test]
fn message_shapes() {
    roundtrip(
        &EventKind::UserMessage {
            text: "hi".into(),
            origin: Origin::Remote("iphone".into()),
            prompt_id: None,
        },
        json!({"type": "user_message", "text": "hi", "origin": {"from": "remote", "device": "iphone"}}),
    );
    roundtrip(
        &EventKind::AssistantMessage {
            message: "m1".into(),
            text: "Done.".into(),
            mode: TextMode::Final,
        },
        json!({"type": "assistant_message", "message": "m1", "text": "Done.", "mode": "final"}),
    );
    roundtrip(
        &EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some("Done.".into()),
        },
        json!({"type": "turn_ended", "turn": null, "reason": "end_turn", "last_message": "Done."}),
    );
}

#[test]
fn every_variant_roundtrips_and_names_match_tag() {
    let samples = vec![
        EventKind::SessionEnded {
            reason: Some("exit".into()),
        },
        EventKind::SharingChanged { shared: true },
        EventKind::TurnStarted {
            turn: Some("t1".into()),
        },
        EventKind::Reasoning {
            message: "m".into(),
            text: "hmm".into(),
            mode: TextMode::Delta,
        },
        EventKind::Plan {
            entries: vec![PlanEntry {
                content: "x".into(),
                status: PlanStatus::InProgress,
            }],
        },
        EventKind::Notice {
            level: Level::Warning,
            text: "w".into(),
        },
        EventKind::Error {
            message: "boom".into(),
            fatal: true,
        },
        EventKind::GoalReport {
            report: Box::default(),
        },
    ];
    for k in samples {
        let v = serde_json::to_value(&k).unwrap();
        assert_eq!(v["type"], k.name());
        assert_eq!(serde_json::from_value::<EventKind>(v).unwrap(), k);
    }
}

#[test]
fn prompt_review_wire_shape() {
    let review = ServerMsg::PromptReviews {
        session: "S".into(),
        reviews: vec![styr_core::phone::PromptReview {
            batch: "batch".into(),
            text: "prompt".into(),
            prompt_ids: vec!["P".into()],
            includes_anonymous: true,
        }],
    };
    assert_eq!(
        serde_json::to_value(review).unwrap(),
        json!({
            "type": "prompt_reviews", "session": "S",
            "reviews": [{"batch":"batch", "text":"prompt", "prompt_ids":["P"], "includes_anonymous":true}]
        })
    );
    let command = ClientMsg::Command {
        session: "S".into(),
        command: Command::ReviewPrompt {
            batch: "batch".into(),
            retry: true,
        },
    };
    assert_eq!(
        serde_json::to_value(command).unwrap(),
        json!({
            "type":"command", "session":"S", "command":{"type":"review_prompt", "batch":"batch", "retry":true}
        })
    );
}

#[test]
fn command_and_ipc_shapes() {
    let c = Command::ResolvePermission {
        request: "r1".into(),
        option: "allow".into(),
    };
    assert_eq!(
        serde_json::to_value(&c).unwrap(),
        json!({"type": "resolve_permission", "request": "r1", "option": "allow"})
    );
    let r: Request = serde_json::from_value(json!({"op": "list_sessions"})).unwrap();
    assert_eq!(
        r,
        Request::ListSessions {
            include_unshared: false
        }
    );
    let r: Request = serde_json::from_value(json!({"op": "events", "session": "S"})).unwrap();
    assert_eq!(
        r,
        Request::Events {
            session: "S".into(),
            since_seq: 0,
            limit: 500
        }
    );
    assert_eq!(
        serde_json::to_value(Response::Ok).unwrap(),
        json!({"result": "ok"})
    );
}

#[test]
fn session_start_response_routing_metadata_is_additive() {
    let legacy = json!({"result": "session_starting", "session": "s"});
    let response: Response = serde_json::from_value(legacy.clone()).unwrap();
    assert!(matches!(
        &response,
        Response::SessionStarting {
            agent: None,
            routing_reason: None,
            ..
        }
    ));
    assert_eq!(serde_json::to_value(response).unwrap(), legacy);
    let response = Response::SessionStarting {
        session: "s".into(),
        substitution: None,
        agent: Some(AgentKind::Codex),
        routing_reason: Some("hands-on-code → codex".into()),
    };
    assert_eq!(
        serde_json::to_value(response).unwrap(),
        json!({"result": "session_starting", "session": "s",
            "agent": "codex", "routing_reason": "hands-on-code → codex"})
    );
}

#[test]
fn start_lead_shape() {
    use styr_core::phone::ClientMsg;

    for (wire, agent, name) in [
        (json!({"type": "start_lead"}), None, None),
        (
            json!({"type": "start_lead", "agent": "agy", "name": "Captain"}),
            Some("agy"),
            Some("Captain"),
        ),
    ] {
        let expected = ClientMsg::StartLead {
            agent: agent.map(str::to_owned),
            name: name.map(str::to_owned),
            replace: false,
            replaces: None,
        };
        assert_eq!(
            serde_json::from_value::<ClientMsg>(wire.clone()).unwrap(),
            expected
        );
        assert_eq!(serde_json::to_value(expected).unwrap(), wire);
    }
    // Additive: `replace` is omitted when false, and old apps never send it.
    let replace: ClientMsg =
        serde_json::from_value(json!({"type": "start_lead", "replace": true})).unwrap();
    assert_eq!(
        replace,
        ClientMsg::StartLead {
            agent: None,
            name: None,
            replace: true,
            replaces: None
        }
    );
    assert_eq!(
        serde_json::to_value(replace).unwrap(),
        json!({"type": "start_lead", "replace": true})
    );
    let pinned: ClientMsg =
        serde_json::from_value(json!({"type": "start_lead", "replace": true, "replaces": "L1"}))
            .unwrap();
    assert_eq!(
        pinned,
        ClientMsg::StartLead {
            agent: None,
            name: None,
            replace: true,
            replaces: Some("L1".into())
        }
    );
}

#[test]
fn new_session_shapes() {
    use styr_core::phone::{ClientMsg, FolderEntry, FolderListing, ServerMsg};
    let m: ClientMsg = serde_json::from_value(json!({"type": "list_folders"})).unwrap();
    assert_eq!(m, ClientMsg::ListFolders { path: None });
    let m: ClientMsg = serde_json::from_value(
        json!({"type": "start_session", "agent": "codex", "cwd": "/Users/me/work/x", "prompt": "hi"}),
    )
    .unwrap();
    assert_eq!(
        m,
        ClientMsg::StartSession {
            agent: styr_core::ids::AgentKind::Codex,
            cwd: "/Users/me/work/x".into(),
            prompt: Some("hi".into()),
            compare: None,
            goal: false,
            worktree: false,
            size: None,
            model: None,
            effort: None,
            allow_api_billing: false,
        }
    );
    // Starting on an API account is asked for by name, and absent otherwise.
    assert!(
        serde_json::to_value(&m)
            .unwrap()
            .get("allow_api_billing")
            .is_none()
    );
    let m: ClientMsg = serde_json::from_value(json!({"type": "start_session", "agent": "claude",
        "cwd": "/x", "allow_api_billing": true}))
    .unwrap();
    assert!(matches!(
        m,
        ClientMsg::StartSession {
            allow_api_billing: true,
            ..
        }
    ));
    // A size from the app's New session (and a model by name).
    let m: ClientMsg = serde_json::from_value(json!({"type": "start_session", "agent": "claude",
        "cwd": "/x", "size": "small", "model": "opus"}))
    .unwrap();
    assert!(matches!(
        m,
        ClientMsg::StartSession {
            size: Some(styr_core::size::SizeAsk::Small),
            model: Some(ref m),
            effort: None,
            ..
        } if m == "opus"
    ));
    // The size table, read and edited from the app's Settings.
    let m: ClientMsg = serde_json::from_value(json!({"type": "set_size", "agent": "claude",
        "size": "small", "model": "sonnet", "effort": "low"}))
    .unwrap();
    assert!(matches!(
        m,
        ClientMsg::SetSize {
            size: styr_core::size::TaskSize::Small,
            ..
        }
    ));
    let m: ClientMsg = serde_json::from_value(json!({"type": "reset_sizes"})).unwrap();
    assert_eq!(m, ClientMsg::ResetSizes { agent: None });
    let table = serde_json::to_value(ServerMsg::Sizes {
        table: styr_core::size::SizeTable::default(),
    })
    .unwrap();
    assert_eq!(table["type"], "sizes");
    assert_eq!(
        table["table"]["agents"][0],
        json!({"agent": "claude", "small": {"model": "haiku", "effort": "low"},
            "medium": {"model": "sonnet", "effort": "medium"},
            "large": {"model": "opus", "effort": "high"},
            "judgment": {"model": "opus", "effort": "medium"}})
    );
    assert_eq!(
        table["table"]["agents"][1]["small"],
        json!({"effort": "low"})
    );
    // A sized session tells the app what it got and why.
    let c = styr_core::size::SizeChoice {
        size: Some(styr_core::size::TaskSize::Small),
        inferred: true,
        model: Some("haiku".into()),
        model_explicit: false,
        effort: Some("low".into()),
        why: "guessed small task (4 words) → haiku (low effort)".into(),
        substitution: None,
        routing_reason: None,
        routing_kind: None,
    };
    assert_eq!(
        serde_json::to_value(&c).unwrap(),
        json!({"size": "small", "inferred": true, "model": "haiku", "effort": "low",
            "why": "guessed small task (4 words) → haiku (low effort)"})
    );
    let legacy: styr_core::size::SizeChoice =
        serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
    assert_eq!(legacy.routing_reason, None);
    assert_eq!(legacy.routing_kind, None);
    let mut routed = c.clone();
    routed.routing_reason = Some("docs-tests-small-fix → claude haiku, low effort".into());
    routed.routing_kind = Some(styr_core::routing::WorkKind::DocsTestsSmallFix);
    routed.record_substitution(
        styr_core::ids::AgentKind::Claude,
        styr_core::ids::AgentKind::Codex,
        "usage limit",
    );
    let wire = serde_json::to_value(&routed).unwrap();
    assert_eq!(wire["routing_kind"], "docs_tests_small_fix");
    assert_eq!(wire["routing_reason"], routed.routing_reason.unwrap());
    assert!(
        wire["substitution"]
            .as_str()
            .unwrap()
            .contains("usage limit")
    );
    let m: ClientMsg = serde_json::from_value(json!({"type": "start_session", "agent": "claude",
        "cwd": "/Users/me/work/x", "prompt": "hi", "compare": "codex", "goal": true}))
    .unwrap();
    assert!(matches!(
        m,
        ClientMsg::StartSession {
            compare: Some(styr_core::ids::AgentKind::Codex),
            goal: true,
            ..
        }
    ));
    let listing = FolderListing {
        path: "/Users/me/work".into(),
        parent: Some("/Users/me".into()),
        home: "/Users/me".into(),
        entries: vec![FolderEntry {
            name: "x".into(),
            path: "/Users/me/work/x".into(),
            is_repo: true,
        }],
        recent: vec!["/Users/me/work/x".into()],
        agents: vec![
            styr_core::ids::AgentKind::Claude,
            styr_core::ids::AgentKind::Codex,
        ],
        files: vec!["README.md".into()],
        more_files: false,
        git_branch: Some("main".into()),
    };
    assert_eq!(
        serde_json::to_value(ServerMsg::Folders { listing }).unwrap(),
        json!({"type": "folders", "listing": {
            "path": "/Users/me/work", "parent": "/Users/me", "home": "/Users/me",
            "entries": [{"name": "x", "path": "/Users/me/work/x", "is_repo": true}],
            "recent": ["/Users/me/work/x"], "agents": ["claude", "codex"],
            "files": ["README.md"], "more_files": false, "git_branch": "main"}})
    );
    let m: ClientMsg = serde_json::from_value(
        json!({"type": "create_folder", "parent": "/Users/me/work", "name": "new app"}),
    )
    .unwrap();
    assert_eq!(
        m,
        ClientMsg::CreateFolder {
            parent: "/Users/me/work".into(),
            name: "new app".into()
        }
    );
    assert_eq!(
        serde_json::to_value(ServerMsg::SessionStarting {
            session: "S".into()
        })
        .unwrap(),
        json!({"type": "session_starting", "session": "S"})
    );
}

#[test]
fn live_terminal_phone_shapes() {
    use styr_core::phone::{ClientMsg, ServerMsg};

    let input = json!({"type": "terminal_input", "session": "s1", "data": "G1tI"});
    assert!(matches!(
        serde_json::from_value::<ClientMsg>(input).unwrap(),
        ClientMsg::TerminalInput { session, data } if session.as_str() == "s1" && data == "G1tI"
    ));

    let resize = json!({"type": "terminal_resize", "session": "s1", "cols": 44, "rows": 30});
    assert!(matches!(
        serde_json::from_value::<ClientMsg>(resize).unwrap(),
        ClientMsg::TerminalResize { session, cols: 44, rows: 30 } if session.as_str() == "s1"
    ));

    assert_eq!(
        serde_json::to_value(ServerMsg::TerminalFrame {
            session: "s1".into(),
            data: "G1tI".into(),
            full: true,
            cols: 44,
            rows: 30,
        })
        .unwrap(),
        json!({"type": "terminal_frame", "session": "s1", "data": "G1tI", "full": true, "cols": 44, "rows": 30})
    );
}

#[test]
fn reopen_session_phone_shape() {
    use styr_core::phone::ClientMsg;

    let reopen = json!({"type": "reopen_session", "session": "s1"});
    assert!(matches!(
        serde_json::from_value::<ClientMsg>(reopen).unwrap(),
        ClientMsg::ReopenSession { session } if session.as_str() == "s1"
    ));
}

#[test]
fn ideas_phone_shapes() {
    use styr_core::phone::{ClientMsg, Idea, ServerMsg};

    let idea = Idea {
        id: "c5164ccf-ce67-4798-aede-06199b4d25b7".into(),
        folder: "/work/repo".into(),
        text: "Write more tests".into(),
        created_ms: 123,
        tried: None,
    };
    let wire_idea = json!({
        "id": idea.id, "folder": "/work/repo", "text": "Write more tests", "created_ms": 123
    });
    for (message, value) in [
        (ClientMsg::GetIdeas, json!({"type": "get_ideas"})),
        (
            ClientMsg::SaveIdea { idea: idea.clone() },
            json!({"type": "save_idea", "idea": wire_idea}),
        ),
        (
            ClientMsg::DeleteIdea {
                id: idea.id.clone(),
            },
            json!({"type": "delete_idea", "id": idea.id}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&message).unwrap(), value);
        assert_eq!(serde_json::from_value::<ClientMsg>(value).unwrap(), message);
    }
    assert_eq!(
        serde_json::to_value(ServerMsg::Ideas { ideas: vec![idea] }).unwrap(),
        json!({"type": "ideas", "ideas": [wire_idea]})
    );
}

#[test]
fn checks_shape() {
    use styr_core::checks::{ChecksBrief, ChecksState};
    roundtrip(
        &EventKind::Checks {
            brief: ChecksBrief {
                run: "01jx".into(),
                state: ChecksState::Failed,
                summary: "3 failing".into(),
                passed: Some(211),
                failed: Some(3),
                started_ms: 1_000,
                duration_ms: Some(38_000),
                inferred: true,
                failure: None,
                rehearsed: false,
                by_command: None,
            },
        },
        json!({
            "type": "checks", "run": "01jx", "state": "failed", "summary": "3 failing",
            "passed": 211, "failed": 3, "started_ms": 1000, "duration_ms": 38000,
            "inferred": true
        }),
    );
    roundtrip(
        &EventKind::Checks {
            brief: ChecksBrief {
                run: "01jy".into(),
                state: ChecksState::Running,
                summary: "Checking…".into(),
                passed: None,
                failed: None,
                started_ms: 5,
                duration_ms: None,
                inferred: false,
                failure: None,
                rehearsed: false,
                by_command: None,
            },
        },
        json!({
            "type": "checks", "run": "01jy", "state": "running", "summary": "Checking…",
            "started_ms": 5, "inferred": false
        }),
    );
}

#[test]
fn check_run_freshness_is_additive() {
    use styr_core::checks::{ChecksFreshness, ChecksRun};

    let old = json!({
        "run": "r", "state": "passed", "summary": "checks pass", "started_ms": 5,
        "inferred": false, "session": "S", "root": "/r",
        "commands": [{"name": "tests", "run": "cargo test"}], "output": "ok", "truncated": true
    });
    let mut run: ChecksRun = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(run.freshness, None);
    assert_eq!(serde_json::to_value(&run).unwrap(), old);
    for (state, wire) in [
        (ChecksFreshness::Matches, "matches"),
        (ChecksFreshness::Changed, "changed"),
        (ChecksFreshness::Unknown, "unknown"),
    ] {
        let mut expected = old.clone();
        expected["freshness"] = json!(wire);
        run.freshness = Some(state);
        assert_eq!(serde_json::to_value(&run).unwrap(), expected);
        assert_eq!(serde_json::from_value::<ChecksRun>(expected).unwrap(), run);
    }
}

#[test]
fn check_run_rehearsal_is_additive() {
    use styr_core::checks::{ChecksRun, Rehearsal, RehearsalConflict, RehearsedRef};

    let old = json!({
        "run": "r", "state": "failed", "summary": "Rehearsal on main: two conflicts (a.rs)",
        "started_ms": 5, "inferred": false, "root": "/r/.git/styrman-rehearsals",
        "commands": [{"name": "tests", "run": "cargo test"}], "output": "", "truncated": false
    });
    let mut run: ChecksRun = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(run.rehearsal, None);
    assert_eq!(serde_json::to_value(&run).unwrap(), old);
    run.rehearsal = Some(Rehearsal {
        repo: "/r".into(),
        base: RehearsedRef {
            name: "main".into(),
            commit: "aaa".into(),
        },
        items: vec![
            RehearsedRef {
                name: "one".into(),
                commit: "bbb".into(),
            },
            RehearsedRef {
                name: "two".into(),
                commit: "ccc".into(),
            },
        ],
        merged: 1,
        conflict: Some(RehearsalConflict {
            item: "two".into(),
            files: vec!["a.rs".into()],
            message: None,
        }),
        not_run: vec!["tests".into()],
        confined: Some("sandbox-exec".into()),
        expired: Some("one moved (bbb → ddd)".into()),
        log: Some("/data/rehearsals/r.log".into()),
    });
    let mut wire = old.clone();
    wire["rehearsal"] = json!({
        "repo": "/r",
        "base": {"name": "main", "commit": "aaa"},
        "items": [{"name": "one", "commit": "bbb"}, {"name": "two", "commit": "ccc"}],
        "merged": 1,
        "conflict": {"item": "two", "files": ["a.rs"]},
        "not_run": ["tests"],
        "confined": "sandbox-exec",
        "expired": "one moved (bbb → ddd)",
        "log": "/data/rehearsals/r.log"
    });
    assert_eq!(serde_json::to_value(&run).unwrap(), wire);
    assert_eq!(serde_json::from_value::<ChecksRun>(wire.clone()).unwrap(), run);
    // The row's brief says so too, under its own key (the run's is the object).
    run.brief.rehearsed = true;
    wire["rehearsed"] = json!(true);
    assert_eq!(serde_json::to_value(&run).unwrap(), wire);
    assert_eq!(serde_json::from_value::<ChecksRun>(wire).unwrap(), run);
    let brief = serde_json::to_value(&run.brief).unwrap();
    assert_eq!(brief["rehearsed"], json!(true));
    assert!(brief.get("rehearsal").is_none());
}

#[test]
fn rehearse_ipc_shape() {
    use styr_core::ipc::Request;
    let roundtrip = |request: &Request, wire: serde_json::Value| {
        assert_eq!(serde_json::to_value(request).unwrap(), wire);
        assert_eq!(&serde_json::from_value::<Request>(wire).unwrap(), request);
    };
    roundtrip(
        &Request::Rehearse {
            folder: "/r".into(),
            base: None,
            items: vec!["one".into(), "two".into()],
            launch_id: None,
        },
        json!({"op": "rehearse", "folder": "/r", "items": ["one", "two"]}),
    );
    roundtrip(
        &Request::Rehearse {
            folder: "/r".into(),
            base: Some("main".into()),
            items: vec!["one".into()],
            launch_id: Some("L".into()),
        },
        json!({"op": "rehearse", "folder": "/r", "base": "main", "items": ["one"], "launch_id": "L"}),
    );
    roundtrip(
        &Request::RehearsalStatus {
            run: "r".into(),
            launch_id: None,
        },
        json!({"op": "rehearsal_status", "run": "r"}),
    );
    roundtrip(
        &Request::RehearsalStatus {
            run: "r".into(),
            launch_id: Some("L".into()),
        },
        json!({"op": "rehearsal_status", "run": "r", "launch_id": "L"}),
    );
}

#[test]
fn optional_shell_reuse_is_additive() {
    use styr_core::phone::ClientMsg;
    let old = json!({"type": "open_shell", "cwd": "/repo", "cols": 0, "rows": 0});
    let msg: ClientMsg = serde_json::from_value(old.clone()).unwrap();
    assert!(matches!(msg, ClientMsg::OpenShell { reuse_except: None, .. }));
    assert_eq!(serde_json::to_value(msg).unwrap(), old);

    let new = json!({"type": "open_shell", "cwd": "/repo", "cols": 0, "rows": 0, "reuse_except": ["sh-busy"]});
    let msg: ClientMsg = serde_json::from_value(new.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), new);
}

#[test]
fn cli_start_context_fields_are_additive() {
    let old: Request = serde_json::from_value(json!({
        "op": "start_session", "agent": "claude", "cwd": "/repo", "prompt": "fix"
    }))
    .unwrap();
    assert!(matches!(
        &old,
        Request::StartSession {
            area: None,
            pack: false,
            ..
        }
    ));
    let old_json = serde_json::to_value(old).unwrap();
    assert!(old_json.get("area").is_none());
    assert!(old_json.get("pack").is_none());
    let new: Request = serde_json::from_value(json!({
        "op": "start_session", "agent": "claude", "cwd": "/repo",
        "prompt": "fix", "area": "src", "pack": true
    }))
    .unwrap();
    assert!(matches!(&new, Request::StartSession { area: Some(a), pack: true, .. } if a == "src"));
    assert!(matches!(
        &new,
        Request::StartSession {
            allow_api_billing: false,
            ..
        }
    ));
    let encoded = serde_json::to_value(new).unwrap();
    assert_eq!(encoded["area"], "src");
    assert_eq!(encoded["pack"], true);
}

#[test]
fn human_task_wire_shapes() {
    use styr_core::task::*;
    let spec = json!({"id":"pick","prompt":"Which?","type":"pick","multiple":true,"options":[{"id":"a","text":"A","image":null},{"id":"b","text":null,"image":"b.png"}]});
    let item: TaskItem = serde_json::from_value(spec.clone()).unwrap();
    assert_eq!(serde_json::to_value(item).unwrap(), spec);
    let a = json!({"id":"pick","answer":["a","b"],"at":"2026-12-10T00:00:00.000Z","by":"Pat"});
    let line: TaskAnswerLine = serde_json::from_value(a.clone()).unwrap();
    assert_eq!(serde_json::to_value(line).unwrap(), a);
    let request = json!({"op":"human_task_create","folder":"/batch","options":{"type":"form","route":{"kind":"team","id":"workspace"},"due_ms":100,"notify":null},"labels":{"right":"yes","left":"no"}});
    let parsed: Request = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), request);
    let mut with_caller = request;
    with_caller["launch_id"] = json!("launch");
    let cancel = json!({"op":"human_task_cancel","id":"task","launch_id":"launch"});
    let config = json!({"op":"human_task_routing","enabled":true});
    for shape in [with_caller, cancel, config] {
        let parsed: Request = serde_json::from_value(shape.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), shape);
    }
    assert_eq!(
        serde_json::from_value::<styr_core::deck::DeckState>(json!("expired")).unwrap(),
        styr_core::deck::DeckState::Expired
    );
    let summary = json!({"id":"task","title":"Form","source":"App","state":"open","answered":0,"total":1,"created_ms":0,"type":"form","route":{"kind":"team","id":"workspace"},"due_ms":100,"claim":null,"labels":null});
    let wire = json!({"result":"human_task","task":summary.clone()});
    let response: Response = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(response).unwrap(), wire);
    let claim: styr_core::team::ClaimKind = serde_json::from_value(json!("task")).unwrap();
    assert_eq!(claim.as_str(), "task");

    let status = json!({"op":"human_task_status","id":"task"});
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<Request>(status.clone()).unwrap()).unwrap(),
        status
    );
    let detail = json!({"id":"task","title":"Form","source":"App","state":"open","answered":0,"total":1,"created_ms":0,"type":"form","route":{"kind":"person","id":"pat"},"due_ms":null,"claim":null,"labels":null,"items":[{"id":"q","prompt":null,"type":"form","fields":[{"id":"ok","label":"OK?","required":true,"type":"yes_no"}]}],"answers":{}});
    assert_eq!(
        serde_json::to_value(serde_json::from_value::<TaskDetail>(detail.clone()).unwrap())
            .unwrap(),
        detail
    );
    // Returned for revision: additive, and still `cancelled` to an app or tool
    // that ignores the new fields. Without them the summary is unchanged (above).
    let mut returned = summary.clone();
    returned["state"] = json!("cancelled");
    returned["returned"] = json!({"reason":"Include the baseline","by":"Pat","at_ms":5});
    returned["successor"] = json!("next");
    let mut replacement = summary.clone();
    replacement["returnable"] = json!(true);
    replacement["revises"] = json!({"id":"task","reason":"Include the baseline"});
    for shape in [returned, replacement] {
        let parsed: TaskSummary = serde_json::from_value(shape.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), shape);
    }
    let options = json!({"type":"compare","route":{"kind":"me"},"due_ms":null,"notify":null,"replaces":"task"});
    let parsed: TaskOptions = serde_json::from_value(options.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), options);
    let give_back = json!({"op":"human_task_return","id":"task","reason":"Include the baseline"});
    let receipt = json!({"op":"human_task_return_read","id":"task"});
    for shape in [give_back, receipt] {
        let parsed: Request = serde_json::from_value(shape.clone()).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), shape);
    }
    let digest = json!({"type":"digest","since_ms":0,"items":[],"tasks":[wire["task"].clone()]});
    let old_digest = json!({"type":"digest","since_ms":0,"items":[]});
    for shape in [digest, old_digest] {
        let msg: styr_core::phone::ServerMsg = serde_json::from_value(shape.clone()).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), shape);
    }
    for shape in [
        json!({"type":"tasks_changed"}),
        json!({"type":"tasks_changed","ids":["t1"]}),
    ] {
        let msg: styr_core::phone::ServerMsg = serde_json::from_value(shape.clone()).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), shape);
    }
    let old_brief = serde_json::to_value(styr_core::morning::MorningBrief::default()).unwrap();
    assert!(old_brief.get("tasks").is_none());
    assert!(old_brief.get("mail").is_none());
    let decoded: styr_core::morning::MorningBrief = serde_json::from_value(old_brief.clone()).unwrap();
    assert!(decoded.mail.is_empty());
    let mut brief = old_brief;
    brief["tasks"] = json!([wire["task"].clone()]);
    brief["mail"] = json!([{
        "account": "gmail:owner@example.test",
        "from_name": "A sender",
        "from_address": "sender@example.test",
        "subject": "An update",
        "received_ms": 5000,
        "id": "gmail:owner@example.test:message"
    }]);
    let parsed: styr_core::morning::MorningBrief = serde_json::from_value(brief.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), brief);
}

#[test]
fn usage_report_and_routing_phone_shapes() {
    use styr_core::phone::{ClientMsg, ServerMsg};
    use styr_core::routing::{RoutingTable, SizeBias, WorkKind};
    // An old app never sends the offset: it defaults to UTC.
    let m: ClientMsg = serde_json::from_value(json!({"type": "get_usage_report"})).unwrap();
    assert_eq!(m, ClientMsg::GetUsageReport { tz_offset_minutes: 0 });
    let m: ClientMsg = serde_json::from_value(json!({"type": "set_routing_rule",
        "kind": "plan_design", "agent": "claude", "model": "opus", "effort": "high"}))
    .unwrap();
    assert!(matches!(m, ClientMsg::SetRoutingRule { kind: WorkKind::PlanDesign, .. }));
    let m: ClientMsg =
        serde_json::from_value(json!({"type": "set_routing_bias", "bias": "balanced"})).unwrap();
    assert_eq!(m, ClientMsg::SetRoutingBias { bias: SizeBias::Balanced });
    let m: ClientMsg = serde_json::from_value(json!({"type": "reset_routing"})).unwrap();
    assert_eq!(m, ClientMsg::ResetRouting);
    assert_eq!(serde_json::to_value(ClientMsg::GetRouting).unwrap(), json!({"type": "get_routing"}));

    let view = RoutingTable::default().view(&styr_core::size::SizeTable::default());
    let wire = serde_json::to_value(ServerMsg::Routing { routing: view }).unwrap();
    assert_eq!(wire["type"], "routing");
    assert_eq!(wire["routing"]["bias"], "light");
    let first = &wire["routing"]["rules"][0];
    assert_eq!(first["kind"], "drive");
    assert_eq!(first["agent"], "claude");
    assert_eq!(first["overridden"], false);

    let report = styr_core::usage::UsageReport {
        days: vec![styr_core::usage::DayUsage {
            date: "2026-12-11".into(),
            usage: Default::default(),
        }],
        ..Default::default()
    };
    let wire = serde_json::to_value(ServerMsg::UsageReport { report }).unwrap();
    assert_eq!(wire["type"], "usage_report");
    assert_eq!(wire["report"]["days"][0]["date"], "2026-12-11");
    assert_eq!(wire["report"]["days"][0]["usage"]["estimated_usd"], serde_json::Value::Null);
    assert!(wire["report"]["today"].as_array().unwrap().is_empty());
    // Per-repo rows are additive: an empty report omits them, an old report parses without them.
    assert!(wire["report"].get("repos_today").is_none());
    let old: styr_core::usage::UsageReport =
        serde_json::from_value(json!({"days": [], "models": [], "today": [], "week": []})).unwrap();
    assert!(old.repos_today.is_empty() && old.repos_week.is_empty() && !old.repos_reported);
    let flagged = styr_core::usage::UsageReport { repos_reported: true, ..Default::default() };
    assert_eq!(serde_json::to_value(&flagged).unwrap()["repos_reported"], true);
    let repo = styr_core::usage::RepoSpend {
        name: "tool".into(),
        path: "/r/tool".into(),
        identity: Some("github.com/a/tool".into()),
        checkouts: 2,
        ..Default::default()
    };
    let report = styr_core::usage::UsageReport { repos_today: vec![repo], ..Default::default() };
    let wire = serde_json::to_value(&report).unwrap();
    assert_eq!(wire["repos_today"][0]["identity"], "github.com/a/tool");
    assert_eq!(wire["repos_today"][0]["claude"]["tokens"]["input"], 0);
    assert!(wire.get("repos_week").is_none());
    assert_eq!(serde_json::from_value::<styr_core::usage::UsageReport>(wire).unwrap(), report);
}

#[test]
fn ladder_fields_are_additive() {
    use styr_core::ipc::{Request, SessionSummary};
    let old: Request = serde_json::from_value(json!({
        "op": "start_worktree_session", "agent": "claude", "cwd": "/repo",
        "prompt": "fix", "base": null, "cmux_workspace": null, "launch_id": null
    }))
    .unwrap();
    assert!(matches!(
        old,
        Request::StartWorktreeSession {
            ladder_minutes: None,
            ..
        }
    ));
    let mut old = serde_json::to_value(old).unwrap();
    assert!(old.get("ladder_minutes").is_none());
    assert!(old.get("allow_api_billing").is_none());
    old["ladder_minutes"] = json!(15);
    assert!(matches!(
        serde_json::from_value::<Request>(old).unwrap(),
        Request::StartWorktreeSession {
            ladder_minutes: Some(15),
            ..
        }
    ));

    let mut summary = json!({
        "id":"S2", "agent":"claude", "native_id":"native", "cwd":"/repo",
        "title":null, "model":"sonnet", "shared":true, "status":"waiting",
        "created_ms":1, "updated_ms":2, "last_seq":3
    });
    let old: SessionSummary = serde_json::from_value(summary.clone()).unwrap();
    assert!(old.ladder.is_none());
    assert!(serde_json::to_value(old).unwrap().get("ladder").is_none());
    summary["ladder"] = json!({
        "stuck_minutes":15, "steps":[
        {"session":"S1","agent":"claude","choice":{"model":"haiku","effort":"low","size":"small","why":"routed"},"reason":"routed start","outcome":"checks failed",
         "token_usage":{"tokens":{"input":100,"output":20,"cache_read":0,"cache_write":0},"estimated_usd":0.001}},
        {"session":"S2","agent":"claude","choice":{"model":"sonnet","effort":"medium","size":"medium","why":"retry"},"reason":"checks failed"}
    ]});
    let summary: SessionSummary = serde_json::from_value(summary).unwrap();
    let h = summary.ladder.unwrap();
    assert_eq!(h.steps.len(), 2);
    assert_eq!(h.steps[0].token_usage.as_ref().unwrap().tokens.input, 100);
    assert_eq!(
        h.label().as_deref(),
        Some("escalated from haiku, low effort → sonnet, medium effort: checks failed")
    );
}

#[test]
fn long_session_commands_are_additive() {
    use styr_core::phone::ClientMsg;
    for (msg, shape) in [
        (ClientMsg::FreshSession { session: "S".into() }, json!({"type":"fresh_session","session":"S"})),
        (ClientMsg::DismissLongSession { session: "S".into() }, json!({"type":"dismiss_long_session","session":"S"})),
        (ClientMsg::ConfirmFresh { session: "S".into(), replacement: "N".into() }, json!({"type":"confirm_fresh","session":"S","replacement":"N"})),
        (ClientMsg::DecideCache { session: "S".into(), offer: "C".into(), fresh: true }, json!({"type":"decide_cache","session":"S","offer":"C","fresh":true})),
        (ClientMsg::SetAutoFresh { session: "S".into(), enabled: true, state_folder: None }, json!({"type":"set_auto_fresh","session":"S","enabled":true})),
        (ClientMsg::SetAutoFreshDefault { enabled: true }, json!({"type":"set_auto_fresh_default","enabled":true})),
        (ClientMsg::GetAutoFreshDefault, json!({"type":"get_auto_fresh_default"})),
        (ClientMsg::RequestScreenGlance { request_id: "g1".into() }, json!({"type":"request_screen_glance","request_id":"g1"})),
    ] {
        assert_eq!(serde_json::to_value(msg).unwrap(), shape);
        assert!(serde_json::from_value::<ClientMsg>(shape).is_ok());
    }
    let old = json!({"id":"S","agent":"claude","native_id":"n","shared":true,
        "status":"waiting","created_ms":1,"updated_ms":2,"last_seq":3});
    let summary: styr_core::ipc::SessionSummary = serde_json::from_value(old).unwrap();
    assert!(!summary.auto_fresh);
    assert!(summary.long_session.is_none());
    assert!(summary.fresh_state_folder.is_none());
}

#[test]
fn agent_updated_wire_shape() {
    use styr_core::ipc::SessionSummary;
    let base = json!({"id":"S","agent":"codex","native_id":"n","shared":true,
        "status":"waiting","created_ms":1,"updated_ms":2,"last_seq":3});
    // An old daemon never sends it: false, and false is not sent.
    let mut summary: SessionSummary = serde_json::from_value(base.clone()).unwrap();
    assert!(!summary.agent_updated);
    assert!(serde_json::to_value(&summary).unwrap().get("agent_updated").is_none());
    // Set: a plain boolean.
    summary.agent_updated = true;
    assert_eq!(serde_json::to_value(&summary).unwrap()["agent_updated"], json!(true));
    let mut with = base;
    with["agent_updated"] = json!(true);
    let parsed: SessionSummary = serde_json::from_value(with).unwrap();
    assert!(parsed.agent_updated);
}

#[test]
fn projects_wire_shape() {
    use styr_core::phone::ServerMsg;
    use styr_core::project::Project;

    let messages = [
        (ClientMsg::Projects, json!({"type": "projects"})),
        (
            ClientMsg::AddProject {
                path: "/repo".into(),
                name: Some("Work".into()),
            },
            json!({"type": "add_project", "path": "/repo", "name": "Work"}),
        ),
        (
            ClientMsg::RenameProject {
                id: "p".into(),
                name: "New name".into(),
            },
            json!({"type": "rename_project", "id": "p", "name": "New name"}),
        ),
        (
            ClientMsg::RemoveProject { id: "p".into() },
            json!({"type": "remove_project", "id": "p"}),
        ),
        (
            ClientMsg::MoveProject {
                id: "p".into(),
                to: 0,
            },
            json!({"type": "move_project", "id": "p", "to": 0}),
        ),
    ];
    for (message, value) in messages {
        assert_eq!(serde_json::to_value(&message).unwrap(), value);
        assert_eq!(serde_json::from_value::<ClientMsg>(value).unwrap(), message);
    }
    assert!(matches!(
        serde_json::from_value::<ClientMsg>(json!({"type": "add_project", "path": "/repo"}))
            .unwrap(),
        ClientMsg::AddProject { name: None, .. }
    ));
    let project = Project {
        id: "p".into(),
        name: "Work".into(),
        root: "/repo".into(),
        sessions_open: 2,
    };
    let wire = json!({"type": "projects", "projects": [{"id": "p", "name": "Work", "root": "/repo", "sessions_open": 2}]});
    assert_eq!(
        serde_json::to_value(ServerMsg::Projects {
            projects: vec![project.clone()]
        })
        .unwrap(),
        wire
    );
    let ServerMsg::Projects { projects } = serde_json::from_value(wire).unwrap() else {
        panic!()
    };
    assert_eq!(projects, [project]);
    assert_eq!(
        serde_json::to_value(Request::Projects).unwrap(),
        json!({"op": "projects"})
    );
}

#[test]
fn project_is_optional_on_a_session_summary() {
    use styr_core::ipc::SessionSummary;
    let bare = json!({
        "id": "s", "agent": "claude", "native_id": "native", "cwd": "/repo",
        "shared": true, "status": "waiting", "created_ms": 1, "updated_ms": 2, "last_seq": 3
    });
    let mut session: SessionSummary = serde_json::from_value(bare).unwrap();
    assert_eq!(session.project, None);
    assert!(
        serde_json::to_value(&session)
            .unwrap()
            .get("project")
            .is_none()
    );
    session.project = Some("p".into());
    let wire = serde_json::to_value(&session).unwrap();
    assert_eq!(wire["project"], "p");
    assert_eq!(
        serde_json::from_value::<SessionSummary>(wire)
            .unwrap()
            .project,
        session.project
    );
}

#[test]
fn workload_wire_shape() {
    for wire in [
        json!({"type":"workload_subscribe"}),
        json!({"type":"workload_unsubscribe"}),
        json!({"type":"workload_move_first","id":"C"}),
        json!({"type":"workload_cancel","id":"J"}),
        json!({"type":"workload_pause","paused":false}),
        json!({"type":"workload_stop","id":"C"}),
        json!({"type":"workload_keep_waiting","id":"C"}),
    ] {
        let msg: ClientMsg = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    }
    let wire = json!({
        "type":"workload",
        "items":[
            {"id":"C","kind":"checks","label":"Repo","queued_at":1,"started_at":2,"state":"running","stuck_ms":1500000},
            {"id":"J","kind":"job","label":"Index","queued_at":3,"session":"S","state":"held"}
        ],
        "paused":false,"auto_hold":"Disk low","other_heavy":3,"build_bytes":38000000000_u64
    });
    let decoded: ServerMsg = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(&decoded, ServerMsg::Workload { workload }
        if workload.items.len() == 2 && workload.other_heavy == 3));
    assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
    let old: ServerMsg = serde_json::from_value(json!({
        "type":"hello","protocol":1,"daemon_version":"0.1.0","device_id":"D","host":"Mac"
    }))
    .unwrap();
    assert!(matches!(
        old,
        ServerMsg::Hello {
            workload_supported: false,
            ..
        }
    ));
    let request = json!({"op":"workload","action":{"action":"move_first","id":"J"}});
    let decoded: Request = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
}

#[test]
fn machine_wire_shape() {
    use styr_core::ipc::Response;
    use styr_core::machine::MachineLevel;
    for wire in [
        json!({"type":"machine_end_idle_helpers","sessions":["S1","S2"]}),
        json!({"type":"machine_shutdown_simulators","simulators":["U1"]}),
    ] {
        let msg: ClientMsg = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    }
    let health = json!({
        "level":"critical","summary":"swap 22 GB, disk 6 GB free","since_ms":5,"holding":true,
        "load":400.5,"cores":10,"memory_pressure":2,"swap_bytes":22000000000_u64,
        "free_bytes":6000000000_u64,"processes":1500,"sessions":145,"idle_sessions":120,
        "idle_helpers":[{"session":"S1","name":"fixer","idle_since_ms":1}],
        "simulators":[{"udid":"U1","name":"iPhone 17"},{"udid":"U2","name":"iPad","in_use":true}],
        "build_folders":[{"path":"/private/tmp/x-target","bytes":9000000000_u64}],
        "log":[{"at_ms":5,"text":"Mac critical"}]
    });
    let wire = json!({"type":"machine","machine":health});
    let msg: ServerMsg = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(&msg, ServerMsg::Machine { machine }
        if machine.level == MachineLevel::Critical && machine.idle_simulators().count() == 1));
    assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    let wire = json!({"type":"machine_done","ok":true,"message":"Ended 1 idle helper."});
    let msg: ServerMsg = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), wire);

    // `styr machine`; everything but the level may be missing.
    let request = json!({"op":"machine"});
    let decoded: Request = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    let reply = json!({"result":"machine","machine":{"level":"ok"}});
    assert!(matches!(serde_json::from_value(reply).unwrap(),
        Response::Machine { machine: Some(m) } if m.level == MachineLevel::Ok && !m.holding));
    let off = json!({"result":"machine"});
    assert_eq!(serde_json::to_value(Response::Machine { machine: None }).unwrap(), off);
}

#[test]
fn work_items_wire_shape() {
    use styr_core::work::{WorkAction, WorkItem, WorkStage};
    let msg = ServerMsg::WorkItems {
        session: "S".into(),
        items: vec![
            WorkItem {
                id: "w1".into(),
                session: "S".into(),
                title: "Work strip".into(),
                stage: WorkStage::NeedsYou,
                note: Some("Pick a colour".into()),
                outline: vec!["Design the strip".into(), "Show progress".into()],
                helpers: vec!["H1".into(), "H2".into()],
                commit: Some("abc1234".into()),
                updated_ms: 1_764_000_000_000,
                derived: styr_core::work::WorkDerived {
                    helpers_finished: true,
                    asking: Some("H2".into()),
                    checks: None,
                    steps: vec![styr_core::work::WorkStep {
                        stage: WorkStage::Writing,
                        at_ms: 3,
                    }],
                    latest: Some(styr_core::work::WorkLatest {
                        text: "Codex: Running tests".into(),
                        at_ms: 4,
                    }),
                    status: Some("Testing the delay bounds".into()),
                    conditions: vec![],
                    time: None,
                    idle: None,
                },
            },
            WorkItem {
                id: "w2".into(),
                session: "S".into(),
                title: "Later".into(),
                stage: WorkStage::Writing,
                note: None,
                outline: vec![],
                helpers: vec![],
                commit: None,
                updated_ms: 5,
                derived: Default::default(),
            },
        ],
        wait: None,
    };
    let value = serde_json::to_value(&msg).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "work_items", "session": "S",
            "items": [
                {"id":"w1", "session":"S", "title":"Work strip", "stage":"needs_you", "note":"Pick a colour",
                 "outline":["Design the strip","Show progress"],
                 "helpers":["H1","H2"], "commit":"abc1234", "updated_ms":1764000000000u64, "helpers_finished":true, "asking":"H2",
                 "steps":[{"stage":"writing","at_ms":3}], "latest":{"text":"Codex: Running tests","at_ms":4},
                 "status":"Testing the delay bounds"},
                {"id":"w2", "session":"S", "title":"Later", "stage":"writing", "updated_ms":5}
            ]
        })
    );
    assert_eq!(serde_json::from_value::<ServerMsg>(value).unwrap(), msg);
    // Optional fields may be missing; the list too.
    assert_eq!(
        serde_json::from_value::<ServerMsg>(json!({"type":"work_items","session":"S"})).unwrap(),
        ServerMsg::WorkItems { session: "S".into(), items: vec![], wait: None }
    );
    for stage in WorkStage::ALL {
        assert_eq!(serde_json::to_value(stage).unwrap(), json!(stage.as_str()));
    }
    let request = styr_core::ipc::Request::Work {
        action: WorkAction::Set {
            item: "2".into(),
            stage: Some(WorkStage::Ready),
            note: None,
            outline: None,
            title: None,
            commit: Some("abc".into()),
        },
        session: None,
        launch_id: Some("L".into()),
    };
    assert_eq!(
        serde_json::to_value(&request).unwrap(),
        json!({"op":"work", "action":{"action":"set","item":"2","stage":"ready","commit":"abc"}, "launch_id":"L"})
    );
    let edit = json!({"action":"set","item":"1","outline":"Save; Show"});
    let action: WorkAction = serde_json::from_value(edit.clone()).unwrap();
    assert_eq!(serde_json::to_value(action).unwrap(), edit);
}

/// What a Lead waits for: additive in `work_items`, so old daemons leave it out
/// and old apps ignore it. The same frame is decoded in ios/StyrmanTests/WorkStripTests.swift.
#[test]
fn lead_wait_wire_shape() {
    use styr_core::ipc::{Request, Response};
    use styr_core::lead_wait::*;
    let wait = LeadWait {
        id: "w".into(),
        state: LeadWaitState::Waiting,
        items: vec![
            LeadWaitItem {
                kind: LeadWaitKind::Helper,
                id: "H1".into(),
                label: "Codex (app)".into(),
                outcome: LeadWaitOutcome::Done,
                detail: None,
            },
            LeadWaitItem {
                kind: LeadWaitKind::Check,
                id: "R".into(),
                label: "Checks (app)".into(),
                outcome: LeadWaitOutcome::Pending,
                detail: None,
            },
        ],
        created_ms: 1,
        deadline_ms: 1_764_000_000_000,
        fail_fast: false,
        note: None,
    };
    let shape = json!({
        "id": "w", "state": "waiting", "created_ms": 1, "deadline_ms": 1764000000000u64,
        "items": [
            {"kind": "helper", "id": "H1", "label": "Codex (app)", "outcome": "done"},
            {"kind": "check", "id": "R", "label": "Checks (app)", "outcome": "pending"}
        ]
    });
    let msg = ServerMsg::WorkItems {
        session: "S".into(),
        items: vec![],
        wait: Some(wait.clone()),
    };
    let value = serde_json::to_value(&msg).unwrap();
    assert_eq!(
        value,
        json!({"type": "work_items", "session": "S", "items": [], "wait": shape})
    );
    assert_eq!(serde_json::from_value::<ServerMsg>(value).unwrap(), msg);
    assert_eq!(
        serde_json::to_value(Response::LeadWait { wait: Some(wait) }).unwrap()["wait"],
        shape
    );
    let request = json!({"op": "lead_wait", "launch_id": "L", "action": {
        "action": "start", "helpers": ["H1"], "checks": ["R"], "timeout_secs": 60, "fail_fast": true}});
    let decoded: Request = serde_json::from_value(request.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), request);
    let request = json!({"op": "lead_wait", "action": {"action": "cancel"}});
    assert!(serde_json::from_value::<Request>(request).is_ok());
}

#[test]
fn work_overview_wire_shape() {
    use styr_core::work::{WorkCounts, WorkEntry, WorkGroup, WorkOverview};
    let msg = ServerMsg::WorkOverview {
        overview: WorkOverview {
            counts: WorkCounts {
                needs_you: 1,
                active: 1,
                ready: 0,
            },
            entries: vec![
                WorkEntry::Job {
                    group: WorkGroup::NeedsYou,
                    run: "R".into(),
                    repo: "/r".into(),
                    repo_name: "r".into(),
                    job: "nightly".into(),
                    outcome: "ready".into(),
                    waiting: Some("Waiting for your review".into()),
                    summary: None,
                    at_ms: 2,
                },
                WorkEntry::Night {
                    group: WorkGroup::Active,
                    id: "N".into(),
                    title: "Speed".into(),
                    state: "building".into(),
                    folder: "/r".into(),
                    error: None,
                    at_ms: 1,
                },
            ],
            more: 3,
        },
    };
    let value = serde_json::to_value(&msg).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "work_overview",
            "counts": {"needs_you": 1, "active": 1, "ready": 0},
            "entries": [
                {"kind":"job", "group":"needs_you", "run":"R", "repo":"/r", "repo_name":"r", "job":"nightly",
                 "outcome":"ready", "waiting":"Waiting for your review", "at_ms":2},
                {"kind":"night", "group":"active", "id":"N", "title":"Speed", "state":"building", "folder":"/r", "at_ms":1}
            ],
            "more": 3
        })
    );
    assert_eq!(serde_json::from_value::<ServerMsg>(value).unwrap(), msg);
    assert_eq!(
        serde_json::from_value::<ServerMsg>(json!({"type":"work_overview"})).unwrap(),
        ServerMsg::WorkOverview { overview: WorkOverview::default() }
    );
    assert_eq!(
        serde_json::to_value(ClientMsg::WorkOverviewSubscribe).unwrap(),
        json!({"type":"work_overview_subscribe"})
    );
}

#[test]
fn screen_glance_replies() {
    for (msg, wire) in [
        (
            ServerMsg::ScreenGlance { request_id: "g1".into(), ok: true, image: Some("t".into()), error: None },
            json!({"type":"screen_glance","request_id":"g1","ok":true,"image":"t"}),
        ),
        (
            ServerMsg::ScreenGlance { request_id: "g1".into(), ok: false, image: None, error: Some("no".into()) },
            json!({"type":"screen_glance","request_id":"g1","ok":false,"error":"no"}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&msg).unwrap(), wire);
        assert_eq!(serde_json::from_value::<ServerMsg>(wire).unwrap(), msg);
    }
}

#[test]
fn request_shown_wire_shape() {
    let wire = json!({"type": "request_shown", "session": "S", "id": "r-1"});
    let msg: styr_core::phone::ClientMsg = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), wire);
}

#[test]
fn goal_permit_wire_shape() {
    use styr_core::phone::{Brief, GoalPermit, GoalPermitAnswer, GoalPermitState};
    let old = json!({"session":"L", "text":"Ship it", "rev":1, "updated_ms":1, "sent":{}});
    let mut brief: Brief = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(brief.permit, None);
    assert_eq!(serde_json::to_value(&brief).unwrap(), old);

    brief.permit = Some(GoalPermit {
        id: "P".into(),
        state: GoalPermitState::Granted,
        checks: vec!["cargo test".into()],
        proposed_ms: 1,
        decided_ms: Some(2),
        answered: 1,
        recent: vec![GoalPermitAnswer {
            session: "H".into(),
            at_ms: 3,
            action: "cargo test -q".into(),
        }],
    });
    let value = serde_json::to_value(&brief).unwrap();
    assert_eq!(
        value["permit"],
        json!({"id":"P", "state":"granted", "checks":["cargo test"], "proposed_ms":1, "decided_ms":2,
               "answered":1, "recent":[{"session":"H", "at_ms":3, "action":"cargo test -q"}]})
    );
    assert_eq!(serde_json::from_value::<Brief>(value).unwrap(), brief);
    let newer: GoalPermit =
        serde_json::from_value(json!({"id":"P", "state":"paused", "proposed_ms":1})).unwrap();
    assert_eq!(newer.state, GoalPermitState::Unknown);

    let msg = json!({"type":"set_goal_permit", "session":"L", "permit":"P", "allow":true});
    let parsed: ClientMsg = serde_json::from_value(msg.clone()).unwrap();
    assert_eq!(serde_json::to_value(parsed).unwrap(), msg);
}

#[test]
fn quiet_report_wire_shape() {
    use styr_core::ids::AgentKind;
    use styr_core::quiet::{QuietAgent, QuietOutcome, QuietReport};
    let msg = ServerMsg::QuietReport {
        report: Some(QuietReport {
            id: "Q".into(),
            host: "Mac".into(),
            quiet_since_ms: 1,
            back_ms: 2,
            agents: vec![QuietAgent {
                session: "S".into(),
                agent: AgentKind::Claude,
                repo: "r".into(),
                title: None,
                outcome: QuietOutcome::Died,
            }],
        }),
    };
    let value = serde_json::to_value(&msg).unwrap();
    assert_eq!(
        value,
        json!({"type": "quiet_report", "report": {
            "id": "Q", "host": "Mac", "quiet_since_ms": 1, "back_ms": 2,
            "agents": [{"session": "S", "agent": "claude", "repo": "r", "outcome": "died"}]
        }})
    );
    assert_eq!(serde_json::from_value::<ServerMsg>(value).unwrap(), msg);
    assert_eq!(
        serde_json::from_value::<ServerMsg>(json!({"type": "quiet_report"})).unwrap(),
        ServerMsg::QuietReport { report: None }
    );
    assert_eq!(
        serde_json::to_value(ClientMsg::DismissQuietReport { id: "Q".into() }).unwrap(),
        json!({"type": "dismiss_quiet_report", "id": "Q"})
    );
}

#[test]
fn goal_report_shape() {
    use styr_core::goal_report::{GoalReport, ReportImage};
    let report = GoalReport {
        report_id: "r1".into(),
        removals: Some(0),
        outcome: "Sign-in works again".into(),
        bullets: vec!["Token refresh no longer races".into()],
        goal_rev: 2,
        checks: None,
        spent_cents: Some(310),
        spend_partial: false,
        limit_cents: Some(1000),
        decision: Some("Install it?".into()),
        choices: vec!["Install it".into(), "Not yet".into()],
        before: None,
        after: Some(ReportImage {
            file: "a1-after.png".into(),
            name: "after.png".into(),
            mime: "image/png".into(),
            bytes: 7,
        }),
    };
    assert_eq!(report.cost_line().as_deref(), Some("$3.10 of $10.00"));
    roundtrip(
        &EventKind::GoalReport {
            report: Box::new(report),
        },
        json!({
            "type": "goal_report",
            "report_id": "r1",
            "removals": 0,
            "outcome": "Sign-in works again",
            "bullets": ["Token refresh no longer races"],
            "goal_rev": 2,
            "spent_cents": 310,
            "limit_cents": 1000,
            "decision": "Install it?",
            "choices": ["Install it", "Not yet"],
            "after": {"file": "a1-after.png", "name": "after.png", "mime": "image/png", "bytes": 7}
        }),
    );
}

#[test]
fn mac_watch_wire_shape() {
    use styr_core::quiet::{MacBeatReply, MacWatchGrant};
    let grant = MacWatchGrant {
        watcher: "B".into(),
        watched: "A".into(),
        token: "t".into(),
        urls: vec!["http://b:1".into()],
    };
    let value = json!({"watcher": "B", "watched": "A", "token": "t", "urls": ["http://b:1"]});
    for (msg, expected) in [
        (
            ClientMsg::CreateMacWatch { id: "A".into(), host: "Mac".into() },
            json!({"type": "create_mac_watch", "id": "A", "host": "Mac"}),
        ),
        (
            ClientMsg::AddMacWatcher { grant: grant.clone() },
            json!({"type": "add_mac_watcher", "grant": value}),
        ),
        (
            ClientMsg::ForgetMacWatch { id: "A".into() },
            json!({"type": "forget_mac_watch", "id": "A"}),
        ),
    ] {
        assert_eq!(serde_json::to_value(msg).unwrap(), expected);
    }
    assert_eq!(
        serde_json::to_value(ServerMsg::MacWatchGrant { grant }).unwrap(),
        json!({"type": "mac_watch_grant", "grant": value})
    );
    assert_eq!(
        serde_json::from_value::<ServerMsg>(json!({"type": "mac_watch", "id": "A"})).unwrap(),
        ServerMsg::MacWatch {
            id: "A".into(),
            can_push: false,
            watches: vec![],
            watchers: vec![],
        }
    );
    assert_eq!(serde_json::to_value(MacBeatReply::default()).unwrap(), json!({}));
}

#[test]
fn live_check_is_additive() {
    assert_eq!(
        serde_json::to_value(ClientMsg::CheckLive {
            sessions: vec![SessionId::new("s")]
        })
        .unwrap(),
        serde_json::json!({"type": "check_live", "sessions": ["s"]})
    );
    let heads: ServerMsg = serde_json::from_str(
        r#"{"type":"live_heads","heads":[{"session":"s","last_seq":7}]}"#,
    )
    .unwrap();
    assert!(matches!(&heads, ServerMsg::LiveHeads { heads }
        if heads[0].last_seq == 7 && heads[0].open_requests.is_empty()));
    assert_eq!(
        serde_json::to_value(&heads).unwrap(),
        serde_json::json!({"type": "live_heads",
            "heads": [{"session": "s", "last_seq": 7, "open_requests": []}]})
    );
    // An older Mac's hello says nothing: the phone doesn't ask it.
    let hello: ServerMsg = serde_json::from_str(
        r#"{"type":"hello","protocol":1,"daemon_version":"old","device_id":"d","host":"h"}"#,
    )
    .unwrap();
    assert!(matches!(
        hello,
        ServerMsg::Hello {
            live_check_supported: false,
            ..
        }
    ));
}

#[test]
fn push_plan_wire_shape() {
    use std::collections::BTreeMap;
    use styr_core::phone::{AlertKind, PushLevel};
    let levels = BTreeMap::from([
        ("finished".to_owned(), PushLevel::RoundUp),
        ("updates".to_owned(), PushLevel::Never),
    ]);
    let wire_levels = json!({"finished":"round_up", "updates":"never"});
    for (msg, shape) in [
        (ClientMsg::GetPushPlan, json!({"type":"get_push_plan"})),
        (
            ClientMsg::SetPushLevels { levels: levels.clone(), times: vec!["12:00".into()] },
            json!({"type":"set_push_levels", "levels":wire_levels, "times":["12:00"]}),
        ),
        (
            ClientMsg::BundleFinishes { minutes: 30 },
            json!({"type":"bundle_finishes", "minutes":30}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&msg).unwrap(), shape);
        assert_eq!(serde_json::from_value::<ClientMsg>(shape).unwrap(), msg);
    }
    let plan = ServerMsg::PushPlan {
        levels,
        times: vec!["12:00".into()],
        bundle_until_ms: Some(5),
    };
    let wire = json!({"type":"push_plan", "levels":wire_levels, "times":["12:00"], "bundle_until_ms":5});
    assert_eq!(serde_json::to_value(&plan).unwrap(), wire);
    assert_eq!(serde_json::from_value::<ServerMsg>(wire).unwrap(), plan);

    // Kinds and levels of a newer app: kept apart, and never held back.
    let newer: ClientMsg = serde_json::from_value(
        json!({"type":"set_push_levels", "levels":{"finished":"now", "jobs":"weekly", "later":"never"}}),
    )
    .unwrap();
    let ClientMsg::SetPushLevels { levels, times } = newer else {
        panic!("wrong message")
    };
    assert!(times.is_empty());
    assert_eq!(levels["finished"], PushLevel::Now);
    assert_eq!(levels["jobs"], PushLevel::Now);
    assert_eq!(serde_json::to_value(PushLevel::Now).unwrap(), "now");
    let kinds = AlertKind::ALL.map(AlertKind::as_str);
    assert_eq!(
        kinds,
        ["approvals", "failures", "finished", "shared", "jobs", "nights", "tasks", "usage", "updates", "brief"]
    );
    // Old daemons don't say they know it.
    let hello = json!({"type":"hello", "protocol":1, "daemon_version":"0", "device_id":"D", "host":"mac"});
    assert!(matches!(
        serde_json::from_value(hello).unwrap(),
        ServerMsg::Hello { push_levels_supported: false, .. }
    ));
}

#[test]
fn done_marks_wire_shape() {
    let wire = json!({"type": "mark_done", "session": "S1", "turn_ms": 5000});
    let msg: ClientMsg = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(&msg, ClientMsg::MarkDone { turn_ms: 5000, .. }));
    assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    let undo = json!({"type": "undo_done", "session": "S1"});
    let msg: ClientMsg = serde_json::from_value(undo.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), undo);
    assert_eq!(
        serde_json::to_value(ClientMsg::GetDone).unwrap(),
        json!({"type": "get_done"})
    );
    let with_check = json!({"type": "mark_done", "session": "S1", "turn_ms": 5000, "failed_run": "R9"});
    let msg: ClientMsg = serde_json::from_value(with_check.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), with_check);
    let undo_turn = json!({"type": "undo_done", "session": "S1", "turn_ms": 5000});
    let msg: ClientMsg = serde_json::from_value(undo_turn.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), undo_turn);
    let marks = json!({"type": "done_marks", "marks": [{"session": "S1", "turn_ms": 5000, "marked_ms": 6000, "failed_run": "R9"}]});
    let msg: ServerMsg = serde_json::from_value(marks.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), marks);
    // An older daemon's mark without marked_ms still parses.
    let old: ServerMsg = serde_json::from_value(
        json!({"type": "done_marks", "marks": [{"session": "S1", "turn_ms": 5000}]}),
    )
    .unwrap();
    assert!(matches!(old, ServerMsg::DoneMarks { marks } if marks[0].marked_ms == 0));
}

#[test]
fn goal_report_update_and_answer_shape() {
    let answer = ClientMsg::AnswerGoalReport {
        session: "S".into(),
        report_id: "r1".into(),
        choice: "Not yet".into(),
    };
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({"type": "answer_goal_report", "session": "S",
            "report_id": "r1", "choice": "Not yet"})
    );
    assert_eq!(serde_json::from_value::<ClientMsg>(wire).unwrap(), answer);
    roundtrip(
        &EventKind::GoalReportUpdate {
            report_id: "r1".into(),
            checks: None,
            removals: Some(2),
            answer: None,
            closed: true,
        },
        serde_json::json!({"type": "goal_report_update", "report_id": "r1",
            "removals": 2, "closed": true}),
    );
}

#[test]
fn work_conditions_and_time_wire_shape() {
    use styr_core::work::{WorkDerived, WorkTime, verified_line};

    let new = json!({
        "conditions": [
            {"text": "Tests pass", "kind": "checks", "check": "tests", "state": "verified",
             "evidence": "Checks: 3 tests pass", "at_ms": 5},
            {"text": "device tap test", "kind": "owner", "state": "missing"}
        ],
        "time": {"due_ms": 1_200_000, "slow_ms": 1_800_000}
    });
    let derived: WorkDerived = serde_json::from_value(new.clone()).unwrap();
    assert_eq!(serde_json::to_value(&derived).unwrap(), new);
    assert_eq!(
        verified_line(&derived.conditions).as_deref(),
        Some("1 of 2 verified · device tap test missing")
    );
    let time: WorkTime = derived.time.unwrap();
    assert_eq!(time.label(0), "about 20 min left");
    assert_eq!(time.label(1_300_000), "due about now");
    assert_eq!(time.label(1_800_001), "slower than usual");

    // Older daemons send neither, and nothing is added for items without them.
    let old: WorkDerived = serde_json::from_value(json!({})).unwrap();
    assert_eq!(serde_json::to_value(&old).unwrap(), json!({}));

    let confirm = json!({"type": "work_confirm", "session": "S", "item": "w1",
                         "condition": "device tap test", "commit": "abc123"});
    let msg: styr_core::phone::ClientMsg = serde_json::from_value(confirm).unwrap();
    assert!(matches!(
        msg,
        styr_core::phone::ClientMsg::WorkConfirm { undo: false, commit: Some(_), .. }
    ));
}

#[test]
fn usage_pace_gear_and_keep_free_shapes() {
    use styr_core::budget::{FreeRule, Gear, GearMode, PaceForecast, PaceView, UsageSettings};
    // Old daemons send no `pace`; old apps ignore it.
    let old: ServerMsg =
        serde_json::from_value(json!({"type": "usage", "providers": []})).unwrap();
    assert!(matches!(old, ServerMsg::Usage { pace: None, .. }));
    let msg = ServerMsg::Usage {
        providers: vec![],
        budget: None,
        pace: Some(PaceView {
            gear: GearMode::Auto,
            effective: Gear::Eco,
            forecasts: vec![PaceForecast {
                agent: "claude".into(),
                exhausts_at_ms: Some(10),
                resets_at_ms: 20,
            }],
            free: Some(FreeRule { claude_percent: 25, codex_percent: 15, until_ms: 30 }),
        }),
    };
    let wire = serde_json::to_value(&msg).unwrap();
    assert_eq!(
        wire["pace"],
        json!({
            "gear": "auto", "effective": "eco",
            "forecasts": [{"agent": "claude", "exhausts_at_ms": 10, "resets_at_ms": 20}],
            "free": {"claude_percent": 25, "codex_percent": 15, "until_ms": 30}
        })
    );
    // Settings keep their old shape until a gear or rule is set.
    assert_eq!(
        serde_json::to_value(UsageSettings::default()).unwrap(),
        json!({"reserve_percent": 70, "wait_minutes": 180, "timeout_minutes": 10})
    );
    let old: UsageSettings = serde_json::from_value(json!({"reserve_percent": 50})).unwrap();
    assert_eq!((old.gear, old.free), (GearMode::Normal, None));
}

#[test]
fn turn_wire_shape() {
    use styr_core::workload::{TurnAction, TurnState, TurnStatus};
    for wire in [
        json!({"op":"turn","action":{"action":"enter","label":"cargo test","command":"cargo test","cwd":"/r"}}),
        json!({"op":"turn","action":{"action":"enter","label":"l","command":"c"}}),
        json!({"op":"turn","action":{"action":"enter","label":"l","command":"c","token":"1-2"}}),
        json!({"op":"turn","action":{"action":"started","id":"T","child_pid":7,"label":"l","command":"c"}}),
        json!({"op":"turn","action":{"action":"poll","id":"T"}}),
        json!({"op":"turn","action":{"action":"leave","id":"T"}}),
    ] {
        let decoded: Request = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), wire);
    }
    let reply = json!({"result":"turn","turn":{"id":"T","state":"queued","ahead":2,
        "waiting_on":"cargo test","held":"Workload paused","queued_ms":5}});
    let decoded: Response = serde_json::from_value(reply.clone()).unwrap();
    assert!(matches!(&decoded, Response::Turn { turn }
        if turn.state == TurnState::Queued && turn.ahead == 2));
    assert_eq!(serde_json::to_value(decoded).unwrap(), reply);
    let bare = TurnStatus { id: "T".into(), state: TurnState::Running, ahead: 0,
        waiting_on: None, held: None, queued_ms: 0, quiet_until: None };
    assert_eq!(serde_json::to_value(bare).unwrap(),
        json!({"id":"T","state":"running","ahead":0,"queued_ms":0}));
    let _ = TurnAction::Poll { id: "T".into() };
    let canceled: TurnStatus = serde_json::from_value(
        json!({"id":"T","state":"canceled","ahead":0,"queued_ms":0}),
    )
    .unwrap();
    assert_eq!(canceled.state, TurnState::Canceled);
}

#[test]
fn workload_item_command_is_additive() {
    // An item from an older daemon has no command; a turn's item stays kind "checks".
    let old = json!({"type":"workload","items":[
        {"id":"C","kind":"checks","label":"Repo","queued_at":1,"state":"waiting"}],
        "paused":false,"other_heavy":0});
    let msg: ServerMsg = serde_json::from_value(old.clone()).unwrap();
    assert_eq!(serde_json::to_value(&msg).unwrap(), old);
    let new = json!({"type":"workload","items":[
        {"id":"T","kind":"checks","label":"cargo test","queued_at":1,"state":"waiting","command":"cargo test"}],
        "paused":false,"other_heavy":0});
    let msg: ServerMsg = serde_json::from_value(new.clone()).unwrap();
    assert!(matches!(&msg, ServerMsg::Workload { workload }
        if workload.items[0].command.as_deref() == Some("cargo test")));
    assert_eq!(serde_json::to_value(&msg).unwrap(), new);
}

#[test]
fn ship_messages_wire_shape() {
    use styr_core::phone::ClientMsg;
    use styr_core::ship::*;
    for (msg, shape) in [
        (ClientMsg::ShipSubscribe, json!({"type":"ship_subscribe"})),
        (
            ClientMsg::ClearShip {
                repo: "/r".into(),
                run: "x".into(),
            },
            json!({"type":"clear_ship","repo":"/r","run":"x"}),
        ),
        (
            ClientMsg::ShipUnsubscribe,
            json!({"type":"ship_unsubscribe"}),
        ),
        (
            ClientMsg::AcceptShip {
                repo: "/r".into(),
                sha256: "s".into(),
            },
            json!({"type":"accept_ship","repo":"/r","sha256":"s"}),
        ),
        (
            ClientMsg::StartShip {
                repo: "/r".into(),
                sha256: "s".into(),
                base_commit: "b".into(),
                items: vec![ShipPick {
                    id: "w".into(),
                    commit: "c".into(),
                }],
            },
            json!({"type":"start_ship","repo":"/r","sha256":"s","base_commit":"b","items":[{"id":"w","commit":"c"}]}),
        ),
    ] {
        assert_eq!(serde_json::to_value(&msg).unwrap(), shape);
        assert_eq!(serde_json::from_value::<ClientMsg>(shape).unwrap(), msg);
    }
    let wire = json!({"type":"ship","repos":[{
        "repo":"/r","repo_name":"r","base":"main","base_commit":"b","sha256":"s",
        "recipe":[{"kind":"install","commands":["make install"]}],
        "needs_accept":true,"blocked":"Dirty",
        "items":[{"id":"w","title":"Menu","commit":"c","changes":"1 file changed"}],
        "left_out":[{"title":"Font","reason":"No commit"}],
        "run":{"id":"x","outcome":"undo_failed","started_ms":1,"finished_ms":2,"titles":["Menu"],
            "steps":[{"kind":"health","state":"failed","summary":"exit 1","output":"no","started_ms":1,"finished_ms":2}],
            "message":"Undone","kept":"/r/tree"}
    }]});
    let msg: ServerMsg = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(&msg).unwrap(), wire);
    // Everything but the repository can be missing.
    let bare = json!({"type":"ship","repos":[{"repo":"/r","repo_name":"r"}]});
    assert!(
        matches!(serde_json::from_value(bare).unwrap(), ServerMsg::Ship { repos } if repos.len() == 1)
    );
    assert_eq!(
        serde_json::from_value::<ServerMsg>(json!({"type":"ship"})).unwrap(),
        ServerMsg::Ship { repos: vec![] }
    );
}

#[test]
fn mark_brief_seen_stays_readable_from_older_apps() {
    use styr_core::phone::ClientMsg;
    let old: ClientMsg = serde_json::from_str(r#"{"type":"mark_brief_seen"}"#).unwrap();
    assert_eq!(old, ClientMsg::MarkBriefSeen { shift: vec![] });
    assert_eq!(
        serde_json::to_string(&old).unwrap(),
        r#"{"type":"mark_brief_seen"}"#
    );
}

#[test]
fn looks_wrong_fix_shares_no_screenshot_unless_said() {
    use styr_core::looks_wrong::LooksWrongFixRequest;
    let old: LooksWrongFixRequest = serde_json::from_value(json!({})).unwrap();
    assert!(!old.share_screenshot);
    let share = LooksWrongFixRequest {
        share_screenshot: true,
    };
    assert_eq!(
        serde_json::to_value(&share).unwrap(),
        json!({"share_screenshot": true})
    );
}

#[test]
fn looks_wrong_report() {
    use styr_core::looks_wrong::*;

    let report = LooksWrongReport {
        note: "twice".into(),
        app: ScreenApp {
            version: "0.1.0 (1)".into(),
            built: "2026-12-23T10:00:00Z".into(),
            platform: "iPhone".into(),
            system: "26.0".into(),
        },
        sessions: vec![ScreenSession {
            session: "s1".into(),
            last_seq: 9,
            items: vec![ScreenRow {
                id: "7".into(),
                kind: "assistant".into(),
                on_screen: true,
            }],
        }],
        events: vec![ConnectionEvent {
            at_ms: 5,
            what: "connected".into(),
        }],
        screenshot: None,
    };
    let wire = json!({
        "note": "twice",
        "app": {"version": "0.1.0 (1)", "built": "2026-12-23T10:00:00Z", "platform": "iPhone", "system": "26.0"},
        "sessions": [{"session": "s1", "last_seq": 9, "items": [{"id": "7", "kind": "assistant", "on_screen": true}]}],
        "events": [{"at_ms": 5, "what": "connected"}]
    });
    assert_eq!(serde_json::to_value(&report).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<LooksWrongReport>(wire).unwrap(),
        report
    );
    assert_eq!(
        serde_json::from_value::<LooksWrongReport>(json!({})).unwrap(),
        LooksWrongReport::default()
    );
    assert_eq!(
        serde_json::to_value(LooksWrongFix {
            session: None,
            queued: true
        })
        .unwrap(),
        json!({"queued": true})
    );
    assert_eq!(
        serde_json::to_value(LooksWrongEntry {
            id: "i".into(),
            created_ms: 1,
            note: "n".into(),
            fix_session: None
        })
        .unwrap(),
        json!({"id": "i", "created_ms": 1, "note": "n"})
    );
}

#[test]
fn status_line_wire_shape() {
    use styr_core::status_line::StatusLine;
    let wire = json!({
        "text": "1 thing needs you. 2 are moving and nothing is ready.",
        "needs_you": 1,
        "moving": 2,
        "ready": 0,
        "lead": "L1",
        "oldest": {"session":"S1","request":"R1","spoken":"Codex wants to run a command.","since_ms":1000},
        "at_ms": 2000
    });
    let line: StatusLine = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(line).unwrap(), wire);
    // Fields are additive: a shorter answer still parses.
    let bare: StatusLine = serde_json::from_value(json!({"text": "Nothing."})).unwrap();
    assert!(bare.lead.is_none() && bare.oldest.is_none());
}

#[test]
fn quiet_hours_are_additive_on_the_workload_wire() {
    use styr_core::workload::{TurnStatus, Workload, WorkloadAction};
    // An older daemon sends neither field; neither is sent when quiet hours are off.
    let old: Workload = serde_json::from_value(json!({"items":[],"paused":false,"other_heavy":0})).unwrap();
    assert_eq!((old.quiet_until.clone(), old.quiet_held), (None, 0));
    assert_eq!(serde_json::to_value(&old).unwrap(), json!({"items":[],"paused":false,"other_heavy":0}));
    let quiet = json!({"items":[],"paused":false,"other_heavy":0,"quiet_until":"08:00","quiet_held":3});
    let decoded: Workload = serde_json::from_value(quiet.clone()).unwrap();
    assert_eq!(serde_json::to_value(decoded).unwrap(), quiet);
    // A turn's reply while quiet, and the new commands.
    let turn: TurnStatus = serde_json::from_value(
        json!({"id":"T","state":"queued","ahead":0,"held":"held until 08:00","queued_ms":0,"quiet_until":"08:00"}),
    )
    .unwrap();
    assert_eq!(turn.quiet_until.as_deref(), Some("08:00"));
    let run: WorkloadAction = serde_json::from_value(json!({"action":"run_now","id":"a"})).unwrap();
    assert_eq!(run, WorkloadAction::RunNow { id: "a".into() });
    let msg: ClientMsg = serde_json::from_value(json!({"type":"workload_run_now","id":"a"})).unwrap();
    assert!(matches!(msg, ClientMsg::WorkloadRunNow { id } if id == "a"));
    let request: Request = serde_json::from_value(json!({"op":"quiet_hours","set":"22:00-08:00"})).unwrap();
    assert!(matches!(request, Request::QuietHours { set: Some(s) } if s == "22:00-08:00"));
}

/// The app API (docs/apps.md) is its own contract with other apps: pin every shape.
#[test]
fn app_api_wire_shape() {
    use styr_core::app_api::{AppClientMsg, AppPairRequest, AppPairResponse, AppServerMsg};
    fn roundtrip_client(wire: serde_json::Value) {
        let msg: AppClientMsg = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    }
    fn roundtrip_server(wire: serde_json::Value) {
        let msg: AppServerMsg = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    }
    roundtrip_client(json!({"type": "hello", "api": 1}));
    roundtrip_client(json!({"type": "list"}));
    roundtrip_client(json!({"type": "start", "agent": "claude", "prompt": "Go",
        "attachments": [{"name": "a.png", "data": "AAAA"}, {"upload": "x.pdf"}], "id": "s1"}));
    roundtrip_client(json!({"type": "send", "session": "S", "text": "hi"}));
    roundtrip_client(json!({"type": "answer", "request": "R", "decision": "deny", "note": "no"}));
    roundtrip_client(json!({"type": "answer", "request": "R", "decision": "allow",
        "answers": {"Which?": "A"}, "session": "S", "id": "a1"}));
    roundtrip_client(json!({"type": "stop", "session": "S"}));
    roundtrip_client(json!({"type": "subscribe", "session": "S", "after_seq": 4}));
    roundtrip_client(json!({"type": "unsubscribe", "session": "S"}));

    roundtrip_server(json!({"type": "hello", "api": 1, "features": ["list"], "app": "lunta",
        "dir": "/Users/me/Lunta Agent", "agents": ["claude", "codex"], "host": "Mac"}));
    roundtrip_server(json!({"type": "sessions", "sessions": [{"id": "S", "agent": "codex",
        "title": "T", "status": "needs_approval", "updated": 5, "last_seq": 9}]}));
    roundtrip_server(json!({"type": "session", "session": {"id": "S", "agent": "claude",
        "status": "working", "updated": 5, "last_seq": 9}}));
    roundtrip_server(json!({"type": "subscribed", "session": "S", "last_seq": 9}));
    roundtrip_server(json!({"type": "unsubscribed", "session": "S", "message": "Not allowed."}));
    roundtrip_server(json!({"type": "started", "session": "S", "id": "s1"}));
    roundtrip_server(json!({"type": "queued", "message": "later"}));
    roundtrip_server(json!({"type": "sent", "session": "S", "queued": true, "id": "m1"}));
    roundtrip_server(json!({"type": "answered", "request": "R"}));
    roundtrip_server(json!({"type": "stopped", "session": "S"}));
    roundtrip_server(json!({"type": "error", "code": "denied", "message": "Not allowed.", "id": "m1"}));
    for event in [
        json!({"kind": "text_delta", "message": "M", "text": "He"}),
        json!({"kind": "message", "role": "assistant", "text": "Hello", "message": "M"}),
        json!({"kind": "message", "role": "user", "text": "Hi"}),
        json!({"kind": "tool", "call": "C", "title": "Run `ls`", "status": "completed"}),
        json!({"kind": "approval", "request": "R", "title": "Run `rm x`", "detail": "rm x",
            "choices": [{"decision": "allow", "label": "Yes"}, {"decision": "deny", "label": "No"}]}),
        json!({"kind": "question", "request": "R", "title": "Pick", "questions": [{"question": "Which?"}]}),
        json!({"kind": "resolved", "request": "R", "outcome": "allow"}),
        json!({"kind": "turn_end", "reason": "end_turn", "last_message": "Done"}),
        json!({"kind": "status", "status": "working"}),
        json!({"kind": "file", "file": "f.png", "name": "plot.png", "mime": "image/png",
            "url": "/v1/app/file/S/f.png"}),
    ] {
        let mut wire = json!({"type": "event", "session": "S", "seq": 3, "at_ms": 7});
        wire.as_object_mut().unwrap().extend(event.as_object().unwrap().clone());
        roundtrip_server(wire);
    }

    let pair: AppPairRequest = serde_json::from_value(json!({"code": "C", "verifier": "V"})).unwrap();
    assert_eq!(serde_json::to_value(pair).unwrap(), json!({"code": "C", "verifier": "V"}));
    let paired = json!({"token": "sa1.I.S", "api": 1, "app": "lunta", "dir": "/d",
        "agents": ["claude", "codex"], "id": "I"});
    let r: AppPairResponse = serde_json::from_value(paired.clone()).unwrap();
    assert_eq!(serde_json::to_value(r).unwrap(), paired);

    // The owner-only phone message that allows a pairing, and its reply.
    let approve = json!({"type": "approve_app_pairing", "app": "lunta", "dir": "~/Lunta Agent",
        "challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM", "callback": "lunta://styrman-paired"});
    let msg: ClientMsg = serde_json::from_value(approve.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), approve);
    let code = json!({"type": "app_pairing_code", "app": "lunta", "code": "K7M2Q9X4RT",
        "mac_url": "http://mac.ts.net:4719", "pin": "ab", "dir": "/Users/me/Lunta Agent",
        "dir_display": "~/Lunta Agent", "callback_url": "lunta://styrman-paired?code=K7M2Q9X4RT",
        "expires_ms": 9, "host": "Mac"});
    let msg: ServerMsg = serde_json::from_value(code.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), code);

    // The owner's refusal of the same request, and the reply that tells the app.
    let deny = json!({"type": "deny_app_pairing", "app": "lunta", "dir": "~/Lunta Agent",
        "challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"});
    let msg: ClientMsg = serde_json::from_value(deny.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), deny);
    let refused = json!({"type": "app_pairing_refused", "app": "lunta",
        "callback_url": "lunta://styrman-paired?error=refused"});
    let msg: ServerMsg = serde_json::from_value(refused.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), refused);

    // Paired apps in the phone's device list (owner only).
    for wire in [json!({"type": "list_apps"}), json!({"type": "revoke_app", "id": "I"})] {
        let msg: ClientMsg = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    }
    let apps = json!({"type": "apps", "apps": [{"id": "I", "name": "Lunta (app) · ~/Lunta Agent",
        "created_ms": 5, "last_seen_ms": 9}]});
    let msg: ServerMsg = serde_json::from_value(apps.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), apps);
}

#[test]
fn app_health_wire_shape() {
    use styr_core::builds::AppBuild;
    use styr_core::phone::ClientMsg;
    // The app writes these names; every field may be left out.
    let wire = json!({
        "type": "app_health",
        "build": {
            "version": "0.1.0", "number": "1",
            "uuids": ["1A2B3C4D-0000-0000-0000-000000000000"],
            "built": "2026-12-27T10:00:00Z", "platform": "iPhone"
        },
        "foreground": true,
        "launch": true,
        "reconnect_ms": 1500,
        "heartbeat_misses": 2,
        "launch_failures": 1
    });
    let msg: ClientMsg = serde_json::from_value(wire.clone()).unwrap();
    assert!(matches!(&msg, ClientMsg::AppHealth { build: Some(AppBuild { commit: None, .. }), launch: true, .. }));
    assert_eq!(serde_json::to_value(msg).unwrap(), wire);
    let bare = json!({"type": "app_health"});
    let msg: ClientMsg = serde_json::from_value(bare.clone()).unwrap();
    assert_eq!(serde_json::to_value(msg).unwrap(), bare);
    // An older Mac's hello says nothing: the app doesn't send it.
    let hello: ServerMsg = serde_json::from_str(
        r#"{"type":"hello","protocol":1,"daemon_version":"old","device_id":"d","host":"h"}"#,
    )
    .unwrap();
    assert!(matches!(hello, ServerMsg::Hello { build_health_supported: false, .. }));
}

#[test]
fn lead_answers_are_additive() {
    use styr_core::phone::{ClientMsg, ServerMsg};
    for (msg, shape) in [
        (ClientMsg::SetLeadAnswers { enabled: true }, json!({"type":"set_lead_answers","enabled":true})),
        (ClientMsg::GetLeadAnswers, json!({"type":"get_lead_answers"})),
        (
            ClientMsg::UndoLeadAnswer { session: "S".into(), id: "a1".into() },
            json!({"type":"undo_lead_answer","session":"S","id":"a1"}),
        ),
    ] {
        assert_eq!(serde_json::to_value(msg).unwrap(), shape);
        assert!(serde_json::from_value::<ClientMsg>(shape).is_ok());
    }
    assert_eq!(
        serde_json::to_value(ServerMsg::LeadAnswers { enabled: true, can_edit: false }).unwrap(),
        json!({"type":"lead_answers","enabled":true,"can_edit":false})
    );
    let shown = json!({"id":"S","agent":"claude","native_id":"n","shared":true,
        "status":"waiting","created_ms":1,"updated_ms":2,"last_seq":3,
        "lead_answer":{"id":"a1","lead_name":"Kapten","question":"List or grid?",
            "answer":"Use a grid","undo_until_ms":5}});
    let summary: styr_core::ipc::SessionSummary = serde_json::from_value(shown).unwrap();
    assert_eq!(summary.lead_answer.unwrap().answer, "Use a grid");
    // An old daemon's decision kinds still parse, and an old reader takes the new one.
    let kind: styr_core::event::PermissionDecisionKind =
        serde_json::from_value(json!("lead_answer")).unwrap();
    assert_eq!(kind, styr_core::event::PermissionDecisionKind::LeadAnswer);
    let ipc = styr_core::ipc::Request::LeadAnswer {
        session: "S".into(),
        offer: Some("a1".into()),
        answer: None,
        owner: true,
        launch_id: None,
    };
    let v = serde_json::to_value(&ipc).unwrap();
    assert_eq!(v["owner"], true);
    assert_eq!(v["offer"], "a1");
    assert!(v.get("answer").is_none());
}
