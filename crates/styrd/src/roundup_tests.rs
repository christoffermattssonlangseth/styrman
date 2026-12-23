use super::*;
use serde_json::{Value, json};
use styr_core::event::{EventSource, Origin, ToolInfo, ToolKind, TurnEndReason};
use styr_core::ids::{AgentKind, NativeSessionRef};
use styr_core::ipc::SessionUpdate;
use styr_core::phone::PushPlatform;
use tokio::sync::mpsc;

const MINUTE: i64 = 60_000;

struct Phone {
    daemon: Arc<Daemon>,
    pushes: mpsc::UnboundedReceiver<Value>,
    _dir: tempfile::TempDir,
}

/// A daemon with one phone ("d") whose pushes go to a fake relay.
async fn phone() -> Phone {
    use axum::{Json, Router, routing::post};
    let (tx, pushes) = mpsc::unbounded_channel();
    let app = Router::new()
        .route(
            "/v1/register",
            post(|| async { Json(json!({"install_id": "i", "secret": "s"})) }),
        )
        .route(
            "/v1/push",
            post(move |Json(v): Json<Value>| {
                let tx = tx.clone();
                async move {
                    let result = if v["token"] == "down" {
                        "failed"
                    } else {
                        tx.send(v).unwrap();
                        "sent"
                    };
                    Json(json!({"result": result}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    crate::push::register_relay(dir.path(), &url).await.unwrap();
    let store = crate::store::Store::open_in_memory().unwrap();
    let daemon = Daemon::open(store, crate::default_adapters()).unwrap();
    daemon.reload_push(Some(dir.path())).unwrap();
    daemon
        .lock()
        .store
        .insert_device("d", "Phone", b"h", 1)
        .unwrap();
    token(&daemon, "phone");
    Phone {
        daemon,
        pushes,
        _dir: dir,
    }
}

fn token(d: &Daemon, token: &str) {
    d.set_push_token("d", token, "production", PushPlatform::Apns)
        .unwrap();
}

fn ingest(d: &Daemon, native: &str, events: Vec<EventKind>) {
    let update = SessionUpdate {
        native: Some(NativeSessionRef::new(AgentKind::Claude, native)),
        cwd: Some("/work/repo".into()),
        ..Default::default()
    };
    d.ingest(&update, EventSource::Hook, events).unwrap();
}

fn prompt() -> EventKind {
    EventKind::UserMessage {
        text: "go".into(),
        origin: Origin::Terminal,
        prompt_id: None,
    }
}

fn started() -> EventKind {
    EventKind::TurnStarted { turn: None }
}

fn ended() -> EventKind {
    EventKind::TurnEnded {
        turn: None,
        reason: TurnEndReason::EndTurn,
        last_message: Some("Done.".into()),
    }
}

/// A shared session that just finished a turn, and that finish's alert.
fn finish(d: &Daemon, native: &str) -> Notification {
    let id = d
        .set_sharing(&NativeSessionRef::new(AgentKind::Claude, native), true)
        .unwrap();
    ingest(d, native, vec![prompt(), started(), ended()]);
    note("TURN", Some(id.clone()), "turn-1", &format!("turn-{id}"))
}

fn note(
    category: &'static str,
    session: Option<SessionId>,
    request: &str,
    collapse: &str,
) -> Notification {
    Notification {
        title: "Claude · repo".into(),
        body: "secret".into(),
        session,
        category: Some(category),
        collapse_id: Some(collapse.into()),
        request: Some(request.into()),
    }
}

fn levels(pairs: &[(AlertKind, PushLevel)]) -> BTreeMap<String, PushLevel> {
    pairs
        .iter()
        .map(|(k, l)| (k.as_str().to_owned(), *l))
        .collect()
}

fn round_up_at_noon(d: &Daemon, kinds: &[AlertKind]) {
    let kinds: Vec<_> = kinds.iter().map(|k| (*k, PushLevel::RoundUp)).collect();
    d.set_push_levels("d", levels(&kinds), vec!["12:00".into()])
        .unwrap();
}

/// Just after the next round-up time.
fn next_noon() -> i64 {
    next_local(12, 0, now_ms()) + 1000
}

fn held(d: &Daemon) -> usize {
    d.lock().store.held_pushes().unwrap().len()
}

#[tokio::test]
async fn without_levels_every_alert_comes_now() {
    let mut p = phone().await;
    let turn = finish(&p.daemon, "a");
    for (category, _) in CATEGORIES {
        let n = Notification {
            category: Some(category),
            ..turn.clone()
        };
        assert_eq!(p.daemon.push_delivery("d", &n), Delivery::Now, "{category}");
    }
    p.daemon.push_to_devices(&turn, false).await;
    assert_eq!(p.pushes.recv().await.unwrap()["category"], "TURN");
    assert_eq!(held(&p.daemon), 0);
}

#[tokio::test]
async fn a_round_up_counts_what_still_waits_at_its_time() {
    let mut p = phone().await;
    let d = p.daemon.clone();
    round_up_at_noon(&d, &[AlertKind::Finished, AlertKind::Nights]);
    let (a, b) = (finish(&d, "a"), finish(&d, "b"));
    for n in [&a, &b, &a] {
        assert!(d.push_to_devices(n, false).await.is_empty());
    }
    d.push_to_devices(&note("NIGHT", None, "night-n1", "night-n1"), false)
        .await;
    assert_eq!(held(&d), 3, "a session's second finish replaces its first");

    // Not before its time; then b was answered and works again.
    d.send_due_roundups(now_ms()).await;
    assert_eq!(held(&d), 3);
    ingest(&d, "b", vec![prompt(), started()]);
    d.send_due_roundups(next_noon()).await;
    let push = p.pushes.recv().await.unwrap();
    assert_eq!(push["category"], CATEGORY);
    assert_eq!(push["body"], "1 answer waiting · 1 night run");
    assert!(push.get("session").is_none(), "{push}");
    assert_eq!(held(&d), 0);
    d.send_due_roundups(next_noon()).await;
    assert!(p.pushes.try_recv().is_err(), "one push");
}

#[tokio::test]
async fn an_empty_round_up_is_skipped() {
    let mut p = phone().await;
    let d = p.daemon.clone();
    d.bundle_finishes("d", 30).unwrap();
    let n = finish(&d, "a");
    d.push_to_devices(&n, false).await;
    assert_eq!(held(&d), 1);
    ingest(&d, "a", vec![prompt(), started()]);
    d.send_due_roundups(now_ms() + 31 * MINUTE).await;
    assert_eq!(held(&d), 0);
    assert!(p.pushes.try_recv().is_err());
}

#[tokio::test]
async fn a_bundle_holds_only_ordinary_finishes_and_ends_by_itself() {
    let mut p = phone().await;
    let d = p.daemon.clone();
    d.bundle_finishes("d", 30).unwrap();
    let (a, b, loud) = (finish(&d, "a"), finish(&d, "b"), finish(&d, "loud"));
    d.notify_replies(loud.session.as_ref().unwrap(), Some(true), true)
        .unwrap();
    for n in [&a, &b] {
        d.push_to_devices(n, false).await;
    }
    assert_eq!(held(&d), 2);
    for (n, category) in [
        (loud, "TURN"),
        (
            note("TURN_FAILED", a.session.clone(), "turn-1", "turn"),
            "TURN_FAILED",
        ),
        (note("BUDGET", a.session.clone(), "x", "budget"), "BUDGET"),
    ] {
        let n = Notification { request: None, ..n };
        d.push_to_devices(&n, false).await;
        assert_eq!(p.pushes.recv().await.unwrap()["category"], category);
    }
    d.send_due_roundups(now_ms() + 29 * MINUTE).await;
    assert!(p.pushes.try_recv().is_err());
    d.send_due_roundups(now_ms() + 31 * MINUTE).await;
    assert_eq!(p.pushes.recv().await.unwrap()["body"], "2 answers waiting");

    // Ended early: what's held goes out at once.
    d.push_to_devices(&a, false).await;
    assert_eq!(held(&d), 1);
    d.bundle_finishes("d", 0).unwrap();
    d.send_due_roundups(now_ms() + 1).await;
    assert_eq!(p.pushes.recv().await.unwrap()["body"], "1 answer waiting");
    assert_eq!(d.push_delivery("d", &a), Delivery::Now);
}

#[tokio::test]
async fn a_finish_seen_in_the_open_app_still_counts_in_the_bundle() {
    let mut p = phone().await;
    let d = p.daemon.clone();
    let n = finish(&d, "a");
    let _gap = d
        .phone_presence
        .connected("d", now_ms(), Duration::from_secs(120));
    d.push_to_devices(&n, false).await;
    assert_eq!(held(&d), 0, "the open app shows it, as before");
    d.bundle_finishes("d", 30).unwrap();
    d.push_to_devices(&n, false).await;
    d.send_due_roundups(now_ms() + 31 * MINUTE).await;
    assert_eq!(p.pushes.recv().await.unwrap()["body"], "1 answer waiting");
}

#[tokio::test]
async fn never_drops_and_the_switches_still_decide_first() {
    let mut p = phone().await;
    let d = p.daemon.clone();
    d.set_push_levels(
        "d",
        levels(&[
            (AlertKind::Finished, PushLevel::Never),
            (AlertKind::Failures, PushLevel::Never),
        ]),
        vec![],
    )
    .unwrap();
    let n = finish(&d, "a");
    d.push_to_devices(&n, false).await;
    let failed = Notification {
        category: Some("TURN_FAILED"),
        ..n.clone()
    };
    d.push_to_devices(&failed, false).await;
    assert_eq!(held(&d), 0);
    // Notify on every reply wins for its session.
    d.notify_replies(n.session.as_ref().unwrap(), Some(true), true)
        .unwrap();
    assert_eq!(d.push_delivery("d", &n), Delivery::Now);
    d.notify_replies(n.session.as_ref().unwrap(), Some(false), true)
        .unwrap();

    // Held, then finished turns were switched off: nothing comes.
    round_up_at_noon(&d, &[AlertKind::Finished]);
    d.push_to_devices(&n, false).await;
    assert_eq!(held(&d), 1);
    d.set_notify("d", true, false).unwrap();
    d.push_to_devices(&finish(&d, "b"), false).await;
    assert_eq!(held(&d), 1, "a level never lets more through");
    d.send_due_roundups(next_noon()).await;
    assert_eq!(held(&d), 0);
    assert!(p.pushes.try_recv().is_err());
}

#[tokio::test]
async fn a_round_up_without_a_time_does_not_hold() {
    let p = phone().await;
    let d = &p.daemon;
    let all: Vec<_> = AlertKind::ALL.map(|k| (k, PushLevel::RoundUp)).into();
    d.set_push_levels("d", levels(&all), vec![]).unwrap();
    let n = finish(d, "a");
    assert_eq!(d.push_delivery("d", &n), Delivery::Now);
    round_up_at_noon(d, &AlertKind::ALL);
    assert_eq!(d.push_delivery("d", &n), Delivery::Hold);
    // Taking the last time away sends what was held.
    d.push_to_devices(&n, false).await;
    d.set_push_levels("d", levels(&all), vec![]).unwrap();
    d.send_due_roundups(now_ms()).await;
    assert_eq!(held(d), 0);
}

#[tokio::test]
async fn failures_and_deadlines_never_wait_for_a_round_up() {
    let p = phone().await;
    let d = &p.daemon;
    round_up_at_noon(d, &AlertKind::ALL);
    let turn = finish(d, "a");
    let session = turn.session.clone().unwrap();
    for category in [
        "TURN_FAILED",
        "BUDGET",
        "GOAL_LIMIT",
        "USAGE_DECISION",
        "TASK_DUE",
    ] {
        let n = note(category, Some(session.clone()), "x", "x");
        assert_eq!(d.push_delivery("d", &n), Delivery::Now, "{category}");
    }
    let ask = |request: &str, expires_at_ms| {
        ingest(
            d,
            "a",
            vec![EventKind::PermissionRequested {
                request: request.into(),
                call: None,
                tool: ToolInfo {
                    name: "Bash".into(),
                    kind: ToolKind::Execute,
                    title: "ls".into(),
                    input: json!({}),
                    locations: vec![],
                },
                reason: None,
                options: vec![],
                expires_at_ms,
                decided_by: None,
            }],
        );
        note("PERMISSION", Some(session.clone()), request, "perm")
    };
    let soon = ask("soon", Some(now_ms() + 1000));
    assert_eq!(d.push_delivery("d", &soon), Delivery::Now);
    let open = ask("open", None);
    assert_eq!(d.push_delivery("d", &open), Delivery::Hold);
    let later = ask("later", Some(now_ms() + 3 * DAY_MS));
    assert_eq!(d.push_delivery("d", &later), Delivery::Hold);
}

#[tokio::test]
async fn a_failed_round_up_is_tried_again_a_few_times() {
    let mut p = phone().await;
    let d = p.daemon.clone();
    d.bundle_finishes("d", 1).unwrap();
    let n = finish(&d, "a");
    d.push_to_devices(&n, false).await;
    let after = now_ms() + 2 * MINUTE;
    token(&d, "down");
    d.send_due_roundups(after).await;
    assert_eq!(held(&d), 1);
    token(&d, "phone");
    d.send_due_roundups(after).await;
    assert_eq!(p.pushes.recv().await.unwrap()["body"], "1 answer waiting");

    d.bundle_finishes("d", 1).unwrap();
    d.push_to_devices(&n, false).await;
    token(&d, "down");
    for _ in 0..=MAX_TRIES {
        assert_eq!(held(&d), 1);
        d.send_due_roundups(now_ms() + 2 * MINUTE).await;
    }
    assert_eq!(held(&d), 0);
}

#[tokio::test]
async fn a_revoked_phone_loses_its_round_up() {
    let mut p = phone().await;
    let d = p.daemon.clone();
    d.bundle_finishes("d", 30).unwrap();
    d.push_to_devices(&finish(&d, "a"), false).await;
    d.lock().store.revoke_device("d").unwrap();
    d.send_due_roundups(now_ms()).await;
    assert_eq!(held(&d), 0);
    assert!(p.pushes.try_recv().is_err());
}

#[test]
fn times_are_checked_and_a_new_one_starts_from_now() {
    let store = crate::store::Store::open_in_memory().unwrap();
    let d = Daemon::open(store, crate::default_adapters()).unwrap();
    let set = |times: &[&str]| {
        let times = times.iter().map(|t| t.to_string()).collect();
        d.set_push_levels("d", levels(&[(AlertKind::Jobs, PushLevel::RoundUp)]), times)
    };
    assert!(set(&["25:00"]).is_err());
    set(&["18:00", "7:05", "18:00"]).unwrap();
    let plan = d.push_plan("d").unwrap();
    assert_eq!(plan.times, ["07:05", "18:00"]);
    // The next one is within a day, and what's held before it is due only then.
    let now = plan.times_set_ms;
    let next = plan.next_time(now).unwrap();
    assert!(!plan.due(AlertKind::Jobs, now - 1, next - 1));
    assert!(plan.due(AlertKind::Jobs, now - 1, next));
    // The same times again don't start over.
    set(&["07:05", "18:00"]).unwrap();
    assert_eq!(d.push_plan("d").unwrap().times_set_ms, now);
}
