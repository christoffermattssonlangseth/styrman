use super::*;
use styr_core::budget::{AgentBudget, BudgetWindow, Confidence};
use styr_core::event::{EventKind, EventSource, Origin, StartKind, TurnEndReason};
use styr_core::ids::{AgentKind, NativeSessionRef};
use styr_core::ipc::SessionUpdate;

fn budget(now: i64, used: f64) -> Budget {
    let window = BudgetWindow {
        kind: "weekly".into(),
        used_fraction: used,
        // Half of the week is gone.
        resets_at_ms: Some(now + WEEK_MS / 2),
        source: "karv".into(),
        observed_at_ms: now,
        confidence: Confidence::High,
    };
    Budget {
        at_ms: now,
        agents: ["claude", "codex"]
            .map(|agent| AgentBudget {
                agent: agent.into(),
                windows: vec![window.clone()],
                out: None,
                probe_ok_ms: None,
                installed: true,
                verified: true,
            })
            .into(),
    }
}

/// 01:00 local, inside the default window, well after the sessions' last events.
fn night() -> i64 {
    next_local(1, 0, now_ms() + IDLE_MS)
}

fn lead(d: &Daemon) -> SessionId {
    let native = NativeSessionRef::new(AgentKind::Claude, "lead");
    let mut update = SessionUpdate::for_native(native.clone());
    update.cwd = Some("/test-night-shift".into());
    d.set_sharing(&native, true).unwrap();
    let (id, _) = d
        .ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::SessionStarted {
                agent: AgentKind::Claude,
                native,
                cwd: update.cwd.clone(),
                workspace_roots: vec![],
                model: None,
                title: None,
                start: StartKind::New,
            }],
        )
        .unwrap();
    d.mark_lead(&id, "Lead").unwrap();
    id
}

async fn waiter(
    d: &Arc<Daemon>,
    id: &SessionId,
) -> tokio::task::JoinHandle<Option<crate::prompts::QueuedPrompt>> {
    let (daemon, session) = (d.clone(), id.clone());
    let task = tokio::spawn(async move {
        daemon
            .wait_for_prompt(&session, Duration::from_secs(5))
            .await
    });
    while !d.prompts.is_waiting(id) {
        tokio::task::yield_now().await;
    }
    task
}

/// The Lead takes the prompt, answers and goes quiet again.
fn took(d: &Daemon, prompt: crate::prompts::QueuedPrompt) -> String {
    d.ingest(
        &SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "lead")),
        EventSource::Hook,
        vec![
            EventKind::UserMessage {
                text: prompt.text.clone(),
                origin: Origin::Remote(prompt.device),
                prompt_id: prompt.id,
            },
            EventKind::TurnEnded {
                reason: TurnEndReason::EndTurn,
                last_message: None,
                turn: None,
            },
        ],
    )
    .unwrap();
    prompt.text
}

fn daemon() -> Arc<Daemon> {
    Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap()
}

fn add(d: &Daemon, text: &str) -> String {
    d.night_shift_add(text, TaskSize::Small, Some(1250))
        .unwrap();
    d.shift_book().unwrap().goals.last().unwrap().id.clone()
}

fn states(d: &Daemon) -> Vec<ShiftState> {
    d.shift_book()
        .unwrap()
        .goals
        .iter()
        .map(|g| g.state)
        .collect()
}

fn on(d: &Daemon) {
    d.shift_change(ShiftRequest::On {
        from: None,
        until: None,
    })
    .unwrap();
}

#[test]
fn room_needs_both_families_behind_the_weekly_pace() {
    let now = now_ms();
    assert!(room_to_spare(&budget(now, 0.30), now).is_ok());
    assert!(room_to_spare(&budget(now, 0.48), now).is_err());
    let mut one = budget(now, 0.30);
    one.agents.pop();
    assert!(room_to_spare(&one, now).is_err());
    let mut stale = budget(now, 0.30);
    stale.agents[0].windows[0].observed_at_ms = now - USAGE_MAX_AGE_MS - 1;
    assert!(room_to_spare(&stale, now).is_err());
}

#[tokio::test]
async fn off_by_default_and_waits_for_room() {
    let d = daemon();
    let lead = lead(&d);
    let wait = waiter(&d, &lead).await;
    let now = night();
    d.budget.lock().unwrap().fixture = Some(budget(now, 0.30));
    add(&d, "first");
    assert!(!d.shift_book().unwrap().settings.enabled);
    d.night_shift_tick(now).unwrap();
    assert_eq!(states(&d), [ShiftState::Queued]);
    on(&d);
    d.budget.lock().unwrap().fixture = Some(budget(now, 0.70));
    d.night_shift_tick(now).unwrap();
    assert_eq!(states(&d), [ShiftState::Queued]);
    wait.abort();
}

#[tokio::test]
async fn goals_run_in_order_and_stop_after_two_unseen() {
    let d = daemon();
    let lead = lead(&d);
    let now = night();
    d.budget.lock().unwrap().fixture = Some(budget(now, 0.30));
    let first = add(&d, "first");
    let second = add(&d, "second");
    let third = add(&d, "third");
    on(&d);

    let wait = waiter(&d, &lead).await;
    d.night_shift_tick(now).unwrap();
    let text = took(&d, wait.await.unwrap().unwrap());
    assert!(text.starts_with("Take this goal: first"));
    assert!(text.contains("$12.50"));
    assert_eq!(
        d.lock().store.goal_budget(&lead).unwrap().unwrap().limit_cents,
        Some(1250)
    );
    // One at a time.
    d.night_shift_tick(now).unwrap();
    assert_eq!(
        states(&d),
        [ShiftState::Running, ShiftState::Queued, ShiftState::Queued]
    );

    d.shift_finish(&first, ShiftState::Done, "checks pass")
        .unwrap();
    assert_eq!(
        d.lock().store.goal_budget(&lead).unwrap().unwrap().limit_cents,
        None
    );
    let wait = waiter(&d, &lead).await;
    d.night_shift_tick(now).unwrap();
    assert!(took(&d, wait.await.unwrap().unwrap()).contains(&second));
    d.shift_finish(&second, ShiftState::Failed, "needs a decision")
        .unwrap();

    d.night_shift_tick(now).unwrap();
    assert_eq!(states(&d)[2], ShiftState::Queued);
    let brief = d.morning_brief(None, None).unwrap();
    assert_eq!(brief.shift.len(), 2);
    assert_eq!(brief.shift[0].report.as_deref(), Some("checks pass"));

    d.shift_change(ShiftRequest::Seen).unwrap();
    let wait = waiter(&d, &lead).await;
    d.night_shift_tick(now).unwrap();
    assert!(wait.await.unwrap().unwrap().text.contains(&third));
}

#[tokio::test]
async fn a_running_goal_stops_at_the_stop_time() {
    let d = daemon();
    let lead = lead(&d);
    let now = night();
    d.budget.lock().unwrap().fixture = Some(budget(now, 0.30));
    let id = add(&d, "first");
    on(&d);
    let wait = waiter(&d, &lead).await;
    d.night_shift_tick(now).unwrap();
    took(&d, wait.await.unwrap().unwrap());
    d.night_shift_tick(now + 7 * 3600 * 1000).unwrap();
    assert_eq!(states(&d), [ShiftState::Stopped]);
    d.shift_finish(&id, ShiftState::Failed, "half done").unwrap();
    let goal = d.shift_book().unwrap().goals.remove(0);
    assert_eq!(goal.report.as_deref(), Some("Reached the stop time. half done"));
}

#[test]
fn the_list_can_be_reordered_and_checked() {
    let d = daemon();
    let a = add(&d, "a");
    add(&d, "b");
    let c = add(&d, "c");
    d.shift_change(ShiftRequest::Move {
        id: c,
        position: 1,
    })
    .unwrap();
    d.shift_change(ShiftRequest::Remove { id: a }).unwrap();
    let texts: Vec<_> = d
        .shift_book()
        .unwrap()
        .goals
        .into_iter()
        .map(|g| g.text)
        .collect();
    assert_eq!(texts, ["c", "b"]);
    assert!(d.night_shift_add("  ", TaskSize::Small, None).is_err());
    assert!(
        d.shift_change(ShiftRequest::On {
            from: Some("25:00".into()),
            until: None,
        })
        .is_err()
    );
}
