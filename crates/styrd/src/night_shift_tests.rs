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

    // An app that shows no goals (an older one) counts as no look.
    d.mark_brief_seen(Some("phone"), &[]).unwrap();
    assert!(d.shift_book().unwrap().goals.iter().all(|g| !g.reviewed));
    d.mark_brief_seen(Some("phone"), std::slice::from_ref(&first))
        .unwrap();
    let reviewed: Vec<_> = d
        .shift_book()
        .unwrap()
        .goals
        .iter()
        .map(|g| g.reviewed)
        .collect();
    assert_eq!(reviewed, [true, false, false]);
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

/// A Lead with a goal running, its prompt taken and the Lead quiet again.
async fn running(d: &Arc<Daemon>) -> (SessionId, String) {
    let lead = lead(d);
    let now = night();
    d.budget.lock().unwrap().fixture = Some(budget(now, 0.30));
    d.lock()
        .store
        .set_brief(&lead, "the owner's earlier goal", 1)
        .unwrap();
    let id = add(d, "first");
    on(d);
    let wait = waiter(d, &lead).await;
    d.night_shift_tick(now).unwrap();
    took(d, wait.await.unwrap().unwrap());
    (lead, id)
}

fn session(d: &Daemon, agent: AgentKind, name: &str) -> (SessionId, SessionUpdate) {
    let native = NativeSessionRef::new(agent, name);
    let mut update = SessionUpdate::for_native(native.clone());
    update.cwd = Some("/test-night-shift".into());
    d.set_sharing(&native, true).unwrap();
    let (id, _) = d
        .ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::SessionStarted {
                agent,
                native,
                cwd: update.cwd.clone(),
                workspace_roots: vec![],
                model: None,
                title: None,
                start: StartKind::New,
            }],
        )
        .unwrap();
    (id, update)
}

fn helper(d: &Daemon, lead: &SessionId, agent: AgentKind, name: &str) -> (SessionId, SessionUpdate) {
    let (id, update) = session(d, agent, name);
    d.lock()
        .store
        .set_meta(
            &format!("{}{id}", crate::peers::HELPER_OF_KEY),
            lead.as_str(),
        )
        .unwrap();
    (id, update)
}

fn answered(d: &Daemon, update: &SessionUpdate) {
    d.ingest(
        update,
        EventSource::Hook,
        vec![
            EventKind::TurnStarted { turn: None },
            EventKind::TurnEnded {
                reason: TurnEndReason::EndTurn,
                last_message: Some("no findings".into()),
                turn: None,
            },
        ],
    )
    .unwrap();
}

fn refusal(d: &Daemon, session: &SessionId, command: &str) -> Option<String> {
    d.night_shift_refusal(session, "Bash", &serde_json::json!({ "command": command }))
        .unwrap()
}

fn goal_limit(d: &Daemon, lead: &SessionId) -> Option<i64> {
    d.lock()
        .store
        .goal_budget(lead)
        .unwrap()
        .and_then(|b| b.limit_cents)
}

fn brief_of(d: &Daemon, lead: &SessionId) -> String {
    d.lock().store.brief_revision(lead).unwrap().unwrap().0
}

#[test]
fn merges_and_installs_are_recognised_in_a_command() {
    for bad in [
        "git push origin main",
        "git -C ../other merge topic",
        "cd x && git pull",
        "bash -c 'git rebase main'",
        "gh pr merge 4 --squash",
        "nice -n 10 cargo install --path crates/styr",
        "cp target/release/styrd ~/.cargo/bin/styrd",
        "ditto Styrman.app /Applications/Styrman.app",
        "xcrun devicectl device install app --device x y.app",
        "./scripts/install-ios.sh",
        "styr service restart",
    ] {
        assert!(forbidden_command(bad).is_some(), "{bad}");
    }
    for fine in [
        "cargo test -q -p styrd",
        "git commit -m 'fix the merge view'",
        "git log --merges",
        "git merge-base main HEAD",
        "scripts/check app",
        "cp a.rs b.rs",
        "npm install",
    ] {
        assert_eq!(forbidden_command(fine), None, "{fine}");
    }
}

#[tokio::test]
async fn the_lead_and_helpers_cannot_merge_or_install() {
    let d = Daemon::open(Store::open_in_memory().unwrap(), crate::default_adapters()).unwrap();
    let (lead, _) = running(&d).await;
    let (worker, _) = helper(&d, &lead, AgentKind::Codex, "worker");
    let (other, _) = session(&d, AgentKind::Claude, "unrelated");
    for id in [&lead, &worker] {
        assert!(refusal(&d, id, "git merge topic").is_some());
        assert!(refusal(&d, id, "cargo test").is_none());
    }
    assert!(refusal(&d, &other, "git merge topic").is_none());
    // Through the hook, so it holds whatever the agent's own rules allow.
    let reply = d
        .handle_as_test_owner(styr_core::ipc::Request::Hook {
            hook: styr_core::adapter::RawHook {
                agent: AgentKind::Claude,
                event: "PreToolUse".into(),
                payload: serde_json::json!({
                    "session_id": "lead", "cwd": "/test-night-shift",
                    "tool_name": "Bash", "tool_input": {"command": "git push"},
                }),
                launched_by_styr: false,
                agent_pid: None,
                launch_id: None,
                agent_version: None,
                hook_timeout_secs: None,
            },
        })
        .await;
    let styr_core::ipc::Response::HookReply { stdout, .. } = reply else {
        panic!("expected a hook reply")
    };
    assert_eq!(
        stdout.unwrap()["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );
}

#[tokio::test]
async fn a_stopped_goal_is_tracked_until_its_sessions_are_quiet() {
    let d = daemon();
    let (lead, _) = running(&d).await;
    let (worker, update) = helper(&d, &lead, AgentKind::Codex, "worker");
    d.ingest(
        &update,
        EventSource::Hook,
        vec![EventKind::TurnStarted { turn: None }],
    )
    .unwrap();
    assert!(d.night_shift_admit(&lead).is_ok());
    // The weekly share runs out in the middle of the goal.
    d.budget.lock().unwrap().fixture = Some(budget(now_ms(), 0.81));
    assert!(d.night_shift_admit(&lead).is_err(), "no new helper");
    assert_eq!(states(&d), [ShiftState::Stopped]);
    assert!(refusal(&d, &worker, "cargo test").is_some());
    assert!(refusal(&d, &lead, "cargo test").is_some());
    assert!(refusal(&d, &lead, "styr night shift failed x 'out of budget'").is_none());
    // Still working, so its temporary budget stays and nothing else starts.
    assert_eq!(goal_limit(&d, &lead), Some(1250));
    d.night_shift_tick(night()).unwrap();
    assert!(d.shift_book().unwrap().run.is_some());
    answered(&d, &update);
    d.night_shift_tick(night()).unwrap();
    assert!(d.shift_book().unwrap().run.is_none());
    assert_eq!(goal_limit(&d, &lead), None);
    assert_eq!(brief_of(&d, &lead), "the owner's earlier goal");
}

#[tokio::test]
async fn a_goal_prompt_not_taken_in_time_is_withdrawn() {
    let d = daemon();
    let lead = lead(&d);
    let now = night();
    d.budget.lock().unwrap().fixture = Some(budget(now, 0.30));
    let id = add(&d, "first");
    on(&d);
    // Nothing is waiting for prompts: it stays queued.
    d.night_shift_tick(now).unwrap();
    let prompt = format!("night-shift-{id}");
    assert!(d.lock().store.has_queued_prompt(&lead, &prompt).unwrap());
    d.night_shift_tick(now + 7 * 3600 * 1000).unwrap();
    assert!(!d.lock().store.has_queued_prompt(&lead, &prompt).unwrap());
    assert_eq!(states(&d), [ShiftState::Stopped]);
}

#[tokio::test]
async fn a_restart_resends_the_goal_and_finishes_the_cleanup() {
    let d = daemon();
    let lead = lead(&d);
    let now = night();
    d.budget.lock().unwrap().fixture = Some(budget(now, 0.30));
    d.lock()
        .store
        .set_brief(&lead, "the owner's earlier goal", 1)
        .unwrap();
    let id = add(&d, "first");
    on(&d);
    // As left by a crash between recording the run and saving the prompt.
    d.shift_edit(|book| {
        book.goals[0].state = ShiftState::Running;
        book.run = Some(Run {
            goal: id.clone(),
            lead: lead.clone(),
            deadline_ms: now + 3600 * 1000,
            start_cents: 0.0,
            cap_cents: 500,
            previous: None,
            previous_brief: Some("the owner's earlier goal".into()),
            sent: false,
        });
        Ok(())
    })
    .unwrap();
    d.night_shift_tick(now).unwrap();
    let prompt = format!("night-shift-{id}");
    assert!(d.lock().store.has_queued_prompt(&lead, &prompt).unwrap());
    assert!(d.shift_book().unwrap().run.unwrap().sent);
    assert_eq!(goal_limit(&d, &lead), Some(500));
    // And by a crash after the goal finished but before the cleanup.
    d.shift_edit(|book| {
        book.goals[0].state = ShiftState::Done;
        Ok(())
    })
    .unwrap();
    d.night_shift_tick(now).unwrap();
    assert!(d.shift_book().unwrap().run.is_none());
    assert_eq!(goal_limit(&d, &lead), None);
    assert_eq!(brief_of(&d, &lead), "the owner's earlier goal");
}

#[tokio::test]
async fn done_needs_the_other_familys_review_and_passing_checks() {
    let d = daemon();
    let (lead, id) = running(&d).await;
    // Helpers start after the goal; `night()` stamps it in the future.
    d.shift_edit(|book| {
        book.goals[0].started_ms = Some(0);
        Ok(())
    })
    .unwrap();
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path().canonicalize().unwrap();
    for args in [
        &["init", "-q"][..],
        &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "a"],
    ] {
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap()
                .success()
        );
    }
    let folder = root.to_str().unwrap();
    let (same, same_update) = helper(&d, &lead, AgentKind::Claude, "same");
    let (other, other_update) = helper(&d, &lead, AgentKind::Codex, "other");
    let evidence = |review: Option<&SessionId>| {
        d.shift_evidence(&id, Some(folder), review.map(SessionId::as_str))
            .map_err(|e| e.to_string())
    };
    assert!(evidence(None).unwrap_err().contains("--review"));
    answered(&d, &same_update);
    assert!(evidence(Some(&same)).unwrap_err().contains("other agent family"));
    assert!(evidence(Some(&other)).unwrap_err().contains("hasn't finished"));
    answered(&d, &other_update);
    assert!(evidence(Some(&other)).unwrap_err().contains("no checks"));
    let baseline = crate::daemon::checks::fingerprint(&root)
        .unwrap()
        .complete()
        .unwrap();
    let run = styr_core::checks::ChecksRun {
        rehearsal: None,
        brief: styr_core::checks::ChecksBrief {
            rehearsed: false,
            by_command: None,
            run: "c1".into(),
            state: styr_core::checks::ChecksState::Passed,
            summary: "3 tests pass".into(),
            passed: Some(3),
            failed: None,
            started_ms: now_ms(),
            duration_ms: Some(1),
            inferred: false,
            failure: None,
        },
        session: None,
        root: root.clone(),
        commands: vec![],
        output: String::new(),
        truncated: false,
        freshness: None,
    };
    d.lock()
        .store
        .save_checks_run(&run, None, Some(&baseline))
        .unwrap();
    assert!(evidence(Some(&other)).unwrap().contains("3 tests pass"));
    std::fs::write(root.join("late.txt"), "x").unwrap();
    assert!(evidence(Some(&other)).unwrap_err().contains("changed"));
}

#[tokio::test]
async fn goals_are_for_the_owner_and_the_assigned_lead() {
    let d = daemon();
    let (lead, id) = running(&d).await;
    assert_eq!(d.shift_book().unwrap().assigned[&id], lead);
    // A local process that is neither.
    assert!(d.night_shift_request(ShiftRequest::List, None, None).is_err());
    assert!(
        d.night_shift_request(
            ShiftRequest::Failed {
                id,
                report: "x".into()
            },
            None,
            None
        )
        .is_err()
    );
    {
        let mut g = d.lock();
        g.store.set_team_mode(crate::policy::Mode::Team).unwrap();
        for (id, role) in [
            ("owner", crate::policy::Role::Owner),
            ("viewer", crate::policy::Role::Viewer),
        ] {
            g.store.add_person(id, id, role, 0).unwrap();
            g.store
                .insert_paired_device(id, id, &[], 0, Some(id))
                .unwrap();
        }
    }
    assert_eq!(d.morning_brief(None, Some("owner")).unwrap().shift.len(), 1);
    assert!(d.morning_brief(None, Some("viewer")).unwrap().shift.is_empty());
}

#[tokio::test]
async fn a_mac_in_quiet_hours_does_not_start_night_goals() {
    let d = daemon();
    let lead = lead(&d);
    let wait = waiter(&d, &lead).await;
    let now = night();
    d.budget.lock().unwrap().fixture = Some(budget(now, 0.30));
    add(&d, "first");
    on(&d);
    d.workload.quiet_config(Some("22:00-08:00")).unwrap();
    d.set_quiet_clock(23 * 60);
    d.night_shift_tick(now).unwrap();
    assert_eq!(states(&d), [ShiftState::Queued]);
    let book = d.shift_book().unwrap();
    let why = d.shift_blocker(&book, now).unwrap().unwrap_err();
    assert!(why.contains("quiet hours on this Mac until 08:00"), "{why}");
    wait.abort();
}
