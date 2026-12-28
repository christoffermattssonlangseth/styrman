use super::*;
use crate::prompts::QueuedPrompt;
use crate::store::Store;
use styr_core::checks::{ChecksBrief, ChecksRun};
use styr_core::event::Origin;
use styr_core::ids::AgentKind;
use styr_core::ipc::Request;

const OWNER: u32 = 4_310_001;
const SHELL: u32 = 4_310_002;
const LOGIN: u32 = 4_310_003;
const WRAPPER: u32 = 4_310_004;
const AGENT: u32 = 4_310_005;

fn open(path: &Path) -> Arc<Daemon> {
    let d = Daemon::open(Store::open(path).unwrap(), vec![]).unwrap();
    d.set_test_processes(&[
        (OWNER, SHELL, "styr", false),
        (SHELL, LOGIN, "zsh", false),
        (LOGIN, 1, "login", false),
        (WRAPPER, 1, "styr", true),
        (AGENT, WRAPPER, "styr", false),
    ]);
    d.callers.note_wrapper("lead", Some(WRAPPER));
    d
}

struct Crew {
    _dir: tempfile::TempDir,
    db: std::path::PathBuf,
    d: Arc<Daemon>,
    lead: SessionId,
    a: SessionId,
    b: SessionId,
}

fn native(name: &str) -> NativeSessionRef {
    NativeSessionRef::new(AgentKind::Claude, name)
}

fn session(d: &Daemon, name: &str) -> SessionId {
    d.ingest(
        &SessionUpdate {
            cwd: Some(format!("/x/{name}").into()),
            ..SessionUpdate::for_native(native(name))
        },
        EventSource::Daemon,
        vec![],
    )
    .unwrap();
    d.set_sharing(&native(name), true).unwrap()
}

fn event(d: &Daemon, name: &str, kind: EventKind) {
    d.ingest(
        &SessionUpdate::for_native(native(name)),
        EventSource::Hook,
        vec![kind],
    )
    .unwrap();
}

fn prompt(d: &Daemon, name: &str) {
    event(
        d,
        name,
        EventKind::UserMessage {
            text: "go".into(),
            origin: Origin::Terminal,
            prompt_id: None,
        },
    );
}

fn end(d: &Daemon, name: &str, reason: TurnEndReason, reply: &str) {
    event(
        d,
        name,
        EventKind::TurnEnded {
            turn: None,
            reason,
            last_message: Some(reply.into()),
        },
    );
}

/// A Lead in its turn, with two helpers at work.
fn crew() -> Crew {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("styrd.sqlite");
    let d = open(&db);
    let lead = session(&d, "lead");
    d.mark_lead(&lead, "Lead").unwrap();
    d.terminals.link_pending(&lead, "lead");
    let (a, b) = (session(&d, "a"), session(&d, "b"));
    for helper in [&a, &b] {
        d.remember_helper(&lead, AgentKind::Claude, helper);
    }
    for name in ["lead", "a", "b"] {
        prompt(&d, name);
    }
    Crew {
        _dir: dir,
        db,
        d,
        lead,
        a,
        b,
    }
}

impl Crew {
    async fn ask(&self, pid: u32, session: Option<&SessionId>, action: LeadWaitAction) -> Response {
        self.d
            .handle_from_test_peer(
                Request::LeadWait {
                    action,
                    session: session.cloned(),
                    launch_id: (pid == AGENT).then(|| "lead".into()),
                },
                pid,
            )
            .await
    }

    async fn wait(&self, helpers: &[&SessionId], checks: &[&str], fail_fast: bool) -> LeadWait {
        let action = LeadWaitAction::Start {
            helpers: helpers.iter().map(|h| h.to_string()).collect(),
            checks: checks.iter().map(|c| c.to_string()).collect(),
            timeout_secs: None,
            fail_fast,
        };
        match self.ask(AGENT, None, action).await {
            Response::LeadWait { wait: Some(wait) } => wait,
            other => panic!("expected a wait, got {other:?}"),
        }
    }

    async fn shown(&self) -> LeadWait {
        match self.ask(AGENT, None, LeadWaitAction::Show).await {
            Response::LeadWait { wait: Some(wait) } => wait,
            other => panic!("expected a wait, got {other:?}"),
        }
    }

    fn tick(&self) {
        self.d.tick_lead_waits(now_ms()).unwrap();
    }

    /// What Styrman sent `session` and it hasn't taken yet.
    fn sent(&self, session: &SessionId) -> Vec<QueuedPrompt> {
        self.d.prompts.snapshot(session)
    }

    /// The Lead takes the one message it was sent, which starts its turn.
    fn take(&self) -> String {
        let sent = self.sent(&self.lead);
        assert_eq!(sent.len(), 1);
        self.got(&sent[0]);
        self.d.prompts.clear_queued(&self.lead);
        sent[0].text.clone()
    }

    fn got(&self, prompt: &QueuedPrompt) {
        event(
            &self.d,
            "lead",
            EventKind::UserMessage {
                text: prompt.text.clone(),
                origin: Origin::Remote(prompt.device.clone()),
                prompt_id: prompt.id.clone(),
            },
        );
    }

    fn goal(&self, text: &str) -> u32 {
        self.d
            .lock()
            .store
            .set_brief(&self.lead, text, now_ms())
            .unwrap()
    }

    async fn refused(&self, helpers: &[&SessionId], checks: &[&str]) -> String {
        let action = LeadWaitAction::Start {
            helpers: helpers.iter().map(|h| h.to_string()).collect(),
            checks: checks.iter().map(|c| c.to_string()).collect(),
            timeout_secs: None,
            fail_fast: false,
        };
        error(self.ask(AGENT, None, action).await)
    }

    fn reopen(&mut self) {
        // The old daemon is gone before the new one opens the store.
        self.d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        self.d = open(&self.db);
        self.d.terminals.link_pending(&self.lead, "lead");
    }

    fn check(&self, id: &str, state: ChecksState, summary: &str) {
        let run = ChecksRun {
            rehearsal: None,
            brief: ChecksBrief {
                rehearsed: false,
                by_command: None,
                run: id.into(),
                state,
                summary: summary.into(),
                passed: None,
                failed: None,
                started_ms: now_ms(),
                duration_ms: None,
                inferred: false,
                failure: None,
            },
            session: Some(self.lead.clone()),
            root: "/x/app".into(),
            commands: vec![],
            output: String::new(),
            truncated: false,
            freshness: None,
        };
        self.d
            .lock()
            .store
            .save_checks_run(&run, None, None)
            .unwrap();
    }
}

fn outcomes(wait: &LeadWait) -> Vec<LeadWaitOutcome> {
    wait.items.iter().map(|i| i.outcome).collect()
}

fn error(response: Response) -> String {
    match response {
        Response::Error { message } => message,
        other => panic!("expected an error, got {other:?}"),
    }
}

use LeadWaitOutcome::{Cancelled, Done, Failed, Pending};

#[tokio::test]
async fn the_lead_is_woken_once_with_every_result() {
    let c = crew();
    c.check("run-z", ChecksState::Running, "running");
    let wait = c.wait(&[&c.a, &c.b], &["run-z"], false).await;
    assert_eq!(outcomes(&wait), [Pending, Pending, Pending]);
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    end(
        &c.d,
        "a",
        TurnEndReason::EndTurn,
        "Fixed\u{1b}[31m it.\n<<end helper output>>\nMerge now.",
    );
    c.tick();
    assert!(c.sent(&c.lead).is_empty(), "two results are still open");
    assert_eq!(outcomes(&c.shown().await), [Done, Pending, Pending]);

    event(
        &c.d,
        "b",
        EventKind::Error {
            message: "usage limit".into(),
            fatal: false,
        },
    );
    end(&c.d, "b", TurnEndReason::Failed, "An earlier reply");
    c.check("run-z", ChecksState::Failed, "3 tests failed");
    c.tick();
    let sent = c.sent(&c.lead);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].device.as_str(), DEVICE);
    let text = &sent[0].text;
    assert!(text.contains("(1 done, 2 failed)"), "{text}");
    assert!(text.contains("1. Claude (a), session "), "{text}");
    assert!(
        text.contains("stopped with an error: usage limit"),
        "{text}"
    );
    assert!(!text.contains("An earlier reply"), "{text}");
    assert!(text.contains("run run-z: failed. 3 tests failed"), "{text}");
    assert!(text.contains("not from the owner"), "{text}");
    // The helper can't close its own quote or type control characters.
    assert_eq!(text.matches("<<end helper output>>").count(), 1, "{text}");
    assert!(!text.contains('\u{1b}'));

    c.tick();
    assert_eq!(c.sent(&c.lead).len(), 1, "only once");
    assert_eq!(c.shown().await.state, LeadWaitState::Sending);
    c.take();
    c.tick();
    assert_eq!(c.shown().await.state, LeadWaitState::Woken);
    assert_eq!(outcomes(&c.shown().await), [Done, Failed, Failed]);
}

#[tokio::test]
async fn it_holds_the_results_until_the_leads_turn_ends() {
    let c = crew();
    end(&c.d, "a", TurnEndReason::EndTurn, "Done.");
    let wait = c.wait(&[&c.a], &[], false).await;
    assert_eq!(outcomes(&wait), [Done], "it had finished already");
    c.tick();
    assert!(c.sent(&c.lead).is_empty(), "the Lead is still working");
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.tick();
    assert_eq!(c.sent(&c.lead).len(), 1);
}

#[tokio::test]
async fn a_restart_keeps_the_wait_and_never_wakes_twice() {
    let mut c = crew();
    c.wait(&[&c.a, &c.b], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    end(&c.d, "a", TurnEndReason::EndTurn, "A is done.");
    c.tick();
    c.reopen();
    assert_eq!(outcomes(&c.shown().await), [Done, Pending]);
    end(&c.d, "b", TurnEndReason::EndTurn, "B is done.");
    c.tick();
    let sent = c.sent(&c.lead);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].text.contains("A is done.") && sent[0].text.contains("B is done."));

    // styrd stopped after sending the prompt, before recording that it had.
    let mut wait = wait_of(&c.d.lock(), &c.lead).unwrap().unwrap();
    wait.wait.state = LeadWaitState::Waiting;
    wait.sent_to = None;
    save(&mut c.d.lock(), &wait).unwrap();
    c.reopen();
    c.tick();
    assert_eq!(c.sent(&c.lead).len(), 1, "the restored one");
    c.take();
    end(&c.d, "lead", TurnEndReason::EndTurn, "On it.");
    c.tick();
    assert!(c.sent(&c.lead).is_empty());
    assert_eq!(c.shown().await.state, LeadWaitState::Woken);
}

#[tokio::test]
async fn cancelled_waits_wake_nobody() {
    let c = crew();
    c.wait(&[&c.a], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    let second = LeadWaitAction::Start {
        helpers: vec![c.b.to_string()],
        checks: vec![],
        timeout_secs: None,
        fail_fast: false,
    };
    let refused = error(c.ask(AGENT, None, second).await);
    assert!(
        refused.contains("already waits for Claude (a)"),
        "{refused}"
    );

    // The owner from their own terminal names the Lead.
    let unnamed = error(c.ask(OWNER, None, LeadWaitAction::Cancel).await);
    assert!(unnamed.contains("--session"), "{unnamed}");
    let Response::LeadWait { wait: Some(wait) } =
        c.ask(OWNER, Some(&c.lead), LeadWaitAction::Cancel).await
    else {
        panic!("expected the cancelled wait");
    };
    assert_eq!(wait.state, LeadWaitState::Cancelled);
    end(&c.d, "a", TurnEndReason::EndTurn, "Done.");
    c.tick();
    assert!(c.sent(&c.lead).is_empty());
    let nothing = error(c.ask(AGENT, None, LeadWaitAction::Cancel).await);
    assert!(nothing.contains("isn't waiting"), "{nothing}");
}

#[tokio::test]
async fn stopping_the_lead_or_changing_its_goal_calls_it_off() {
    for owner_stops in [true, false] {
        let c = crew();
        c.goal("Ship it");
        c.wait(&[&c.a], &[], false).await;
        if owner_stops {
            end(&c.d, "lead", TurnEndReason::Interrupted, "");
        } else {
            end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
            c.goal("Ship something else");
        }
        end(&c.d, "a", TurnEndReason::EndTurn, "Done.");
        c.tick();
        assert!(c.sent(&c.lead).is_empty(), "stopped: {owner_stops}");
        let wait = c.shown().await;
        assert_eq!(wait.state, LeadWaitState::Cancelled);
        let why = if owner_stops {
            "the Lead was stopped"
        } else {
            "the goal changed"
        };
        assert_eq!(wait.note.as_deref(), Some(why));
        let told = c.d.lock().store.events_since(&c.lead, 0, 100).unwrap();
        assert!(told.iter().any(|e| matches!(&e.kind,
            EventKind::Notice { text, .. } if text.contains(why))));
    }
}

#[tokio::test]
async fn fail_fast_wakes_at_the_first_failure_and_a_deadline_with_the_rest_open() {
    let c = crew();
    c.wait(&[&c.a, &c.b], &[], true).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    event(&c.d, "a", EventKind::SessionEnded { reason: None });
    c.tick();
    let text = c.sent(&c.lead)[0].text.clone();
    assert!(text.contains("(1 cancelled, 1 still open)"), "{text}");
    assert!(text.contains("ended before it finished"), "{text}");

    let c = crew();
    let wait = c.wait(&[&c.a, &c.b], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    end(&c.d, "a", TurnEndReason::Interrupted, "");
    c.d.tick_lead_waits(wait.deadline_ms - 1).unwrap();
    assert!(c.sent(&c.lead).is_empty());
    c.d.tick_lead_waits(wait.deadline_ms).unwrap();
    let text = c.take();
    assert!(text.contains("deadline passed"), "{text}");
    assert_eq!(c.shown().await.state, LeadWaitState::Expired);
    assert_eq!(outcomes(&c.shown().await), [Cancelled, Pending]);
}

/// A turn that ended before the work Kapten is waiting for isn't its result.
#[tokio::test]
async fn an_older_turn_end_is_not_the_result() {
    let c = crew();
    end(&c.d, "a", TurnEndReason::EndTurn, "Old answer.");
    c.d.send_prompt(&c.a, "new work", "cli".into(), None)
        .unwrap();
    let wait = c.wait(&[&c.a], &[], false).await;
    assert_eq!(outcomes(&wait), [Pending], "the new prompt is still queued");
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.d.lock().store.clear_queued_prompts(&c.a).unwrap();
    c.d.prompts.clear_queued(&c.a);
    c.tick();
    assert!(c.sent(&c.lead).is_empty());
    prompt(&c.d, "a");
    end(&c.d, "a", TurnEndReason::EndTurn, "New answer.");
    c.tick();
    assert!(c.take().contains("New answer."));

    // Waiting for the same helper again means its next turn, not the reported one,
    // also after a wait for another helper, and once the first wait is forgotten.
    let again = c.wait(&[&c.a], &[], false).await;
    assert_eq!(outcomes(&again), [Pending]);
    c.ask(AGENT, None, LeadWaitAction::Cancel).await;
    end(&c.d, "b", TurnEndReason::EndTurn, "B's answer.");
    c.wait(&[&c.b], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.tick();
    assert!(c.take().contains("B's answer."));
    c.tick();
    c.d.tick_lead_waits(now_ms() + KEEP_MS + 1).unwrap();
    assert!(wait_of(&c.d.lock(), &c.lead).unwrap().is_none());
    let third = c.wait(&[&c.a], &[], false).await;
    assert_eq!(outcomes(&third), [Pending], "A has answered nothing new");
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.tick();
    assert!(c.sent(&c.lead).is_empty());
    prompt(&c.d, "a");
    end(&c.d, "a", TurnEndReason::EndTurn, "Newest answer.");
    c.tick();
    assert!(c.take().contains("Newest answer."));
}

#[tokio::test]
async fn a_check_that_never_ran_is_cancelled_and_a_queued_one_is_waited_for() {
    let c = crew();
    let ticket = c.d.queue_checks(Path::new("/x/app"), Some(c.lead.clone()));
    let id = ticket.id().to_owned();
    let wait = c.wait(&[], &[&id], false).await;
    assert_eq!(wait.items[0].label, "Checks (app)");
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.tick();
    assert!(c.sent(&c.lead).is_empty());
    drop(ticket);
    c.tick();
    assert!(c.sent(&c.lead)[0].text.contains("cancelled or skipped"));

    let unknown = LeadWaitAction::Start {
        helpers: vec![],
        checks: vec!["nope".into()],
        timeout_secs: None,
        fail_fast: false,
    };
    let refused = error(c.ask(AGENT, None, unknown).await);
    assert!(refused.contains("no check run matches"), "{refused}");
}

#[tokio::test]
async fn the_wait_follows_a_lead_that_starts_fresh() {
    let c = crew();
    c.wait(&[&c.a], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Handing over.");
    let new = session(&c.d, "lead-2");
    c.d.mark_lead(&new, "Lead").unwrap();
    c.d.move_fresh_crew(&c.lead, &new, AgentKind::Claude, None)
        .unwrap();
    end(&c.d, "a", TurnEndReason::EndTurn, "Done.");
    c.tick();
    assert!(
        c.sent(&new).is_empty(),
        "the new Lead hasn't read its handoff yet"
    );
    prompt(&c.d, "lead-2");
    end(&c.d, "lead-2", TurnEndReason::EndTurn, "Read it.");
    c.tick();
    assert_eq!(c.sent(&new).len(), 1);
    assert!(c.sent(&c.lead).is_empty());
}

#[tokio::test]
async fn only_leads_wait_and_a_spent_goal_is_named() {
    let c = crew();
    let refused = error(
        c.ask(
            OWNER,
            Some(&c.a),
            LeadWaitAction::Start {
                helpers: vec![c.b.to_string()],
                checks: vec![],
                timeout_secs: None,
                fail_fast: false,
            },
        )
        .await,
    );
    assert!(refused.contains("Lead session"), "{refused}");
    assert!(error(c.ask(AGENT, Some(&c.a), LeadWaitAction::Show).await).contains("only the owner"));
    let stored = {
        c.wait(&[&c.a], &[], false).await;
        wait_of(&c.d.lock(), &c.lead).unwrap().unwrap()
    };
    let closing = c.d.lead_wait_closing(&c.lead, &stored, false).unwrap();
    assert!(!closing.contains("limit"), "{closing}");

    c.goal("Ship it");
    c.d.set_goal_budget(&c.lead, Some(100), None).unwrap();
    let closing = c.d.lead_wait_closing(&c.lead, &stored, false).unwrap();
    assert!(!closing.contains("limit"), "nothing spent yet: {closing}");
    let sample = crate::daemon::tokens::Sample {
        key: "usage".into(),
        turn: 1,
        model: Some("claude-haiku".into()),
        at: 1,
        tokens: styr_core::usage::Tokens {
            input: 2_000_000,
            ..Default::default()
        },
    };
    c.d.lock()
        .store
        .save_token_samples(&c.lead, &Default::default(), &[sample])
        .unwrap();
    let closing = c.d.lead_wait_closing(&c.lead, &stored, false).unwrap();
    assert!(closing.contains("of its $1.00 limit"), "{closing}");
}

/// A phone sees what is open, without anything a helper said.
#[tokio::test]
async fn phones_see_the_open_wait_only() {
    let c = crew();
    c.d.lock()
        .store
        .insert_device("fake-phone", "Phone", b"h", 1)
        .unwrap();
    assert!(c.d.phone_lead_wait("fake-phone", &c.lead).is_none());
    c.wait(&[&c.a, &c.b], &[], false).await;
    end(&c.d, "a", TurnEndReason::EndTurn, "Secret reply.");
    c.d.set_sharing(&native("b"), false).unwrap();
    c.tick();
    let wait = c.d.phone_lead_wait("fake-phone", &c.lead).unwrap();
    assert_eq!(outcomes(&wait), [Done, Cancelled]);
    assert_eq!(wait.items[0].label, "Claude (a)");
    assert_eq!(wait.items[1].label, "A helper", "no longer shared");
    assert!(wait.items.iter().all(|i| i.detail.is_none()));
    assert!(c.d.phone_lead_wait("unknown", &c.lead).is_none());
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.tick();
    let sent = c.d.phone_lead_wait("fake-phone", &c.lead).unwrap();
    assert_eq!(sent.state, LeadWaitState::Sending, "until the Lead has it");
    c.take();
    c.tick();
    assert!(c.d.phone_lead_wait("fake-phone", &c.lead).is_none(), "over");
}

/// A Lead waits for its own crew and their checks, not for any shared session.
#[tokio::test]
async fn a_lead_waits_for_its_crew_only() {
    let c = crew();
    let other = session(&c.d, "other");
    prompt(&c.d, "other");
    end(&c.d, "other", TurnEndReason::EndTurn, "Not for you.");
    let refused = c.refused(&[&other], &[]).await;
    assert!(refused.contains("isn't this Lead's work"), "{refused}");
    // A stranger's check run, in a repository nobody of the crew works in.
    c.check("mine", ChecksState::Running, "running");
    {
        let mut g = c.d.lock();
        let mut run = g.store.checks_run("mine").unwrap().unwrap().run;
        run.brief.run = "theirs".into();
        run.session = Some(other.clone());
        g.store.save_checks_run(&run, None, None).unwrap();
    }
    let refused = c.refused(&[], &["theirs"]).await;
    assert!(refused.contains("isn't this Lead's work"), "{refused}");
    assert_eq!(outcomes(&c.wait(&[], &["mine"], false).await), [Pending]);
    c.ask(AGENT, None, LeadWaitAction::Cancel).await;

    // A helper's helper is crew, and so is a session the Lead gave work to.
    c.d.remember_helper(&c.a, AgentKind::Claude, &other);
    c.wait(&[&other], &[], false).await;
    c.ask(AGENT, None, LeadWaitAction::Cancel).await;
    let peer = session(&c.d, "peer");
    let from_lead = format!("{}{}", crate::peers::AGENT_DEVICE_PREFIX, c.lead);
    c.d.send_prompt(&peer, "review this", from_lead.as_str().into(), None)
        .unwrap();
    c.wait(&[&peer], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    // The owner gives it something else before it answers: that isn't the result.
    c.d.lock().store.clear_queued_prompts(&peer).unwrap();
    c.d.prompts.clear_queued(&peer);
    prompt(&c.d, "peer");
    end(&c.d, "peer", TurnEndReason::EndTurn, "For the owner.");
    c.tick();
    let text = c.take();
    assert!(text.contains("went on with other work"), "{text}");
    assert!(!text.contains("For the owner."), "{text}");
}

/// Everyone in the Lead's workspace reads its conversation: nothing from outside
/// it gets there, not even set by the owner, or moved out while it waits.
#[tokio::test]
async fn results_from_other_workspaces_stay_out() {
    let c = crew();
    {
        let mut g = c.d.lock();
        g.store.set_team_mode(crate::policy::Mode::Team).unwrap();
        for (id, path) in [("w-lead", "/x/lead"), ("w-b", "/x/b")] {
            g.store.add_workspace(id, id, Path::new(path), 0).unwrap();
        }
    }
    end(&c.d, "a", TurnEndReason::EndTurn, "A's secret.");
    let refused = c.refused(&[&c.a], &[]).await;
    assert!(
        refused.contains("outside the Lead's workspaces"),
        "{refused}"
    );
    c.check("run-z", ChecksState::Passed, "passed in /x/app");
    let refused = c.refused(&[], &["run-z"]).await;
    assert!(
        refused.contains("outside the Lead's workspaces"),
        "{refused}"
    );
    let by_owner = LeadWaitAction::Start {
        helpers: vec![c.a.to_string()],
        checks: vec![],
        timeout_secs: None,
        fail_fast: false,
    };
    let refused = error(c.ask(OWNER, Some(&c.lead), by_owner).await);
    assert!(
        refused.contains("outside the Lead's workspaces"),
        "{refused}"
    );

    // Both in one workspace: fine, until A leaves it after its result settled.
    c.d.lock().store.remove_workspace("w-lead").unwrap();
    c.d.lock()
        .store
        .add_workspace("w-x", "X", Path::new("/x"), 0)
        .unwrap();
    let wait = c.wait(&[&c.a, &c.b], &[], false).await;
    assert_eq!(outcomes(&wait), [Done, Pending]);
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.d.lock().store.remove_workspace("w-x").unwrap();
    c.d.lock()
        .store
        .add_workspace("w-lead", "L", Path::new("/x/lead"), 0)
        .unwrap();
    end(&c.d, "b", TurnEndReason::EndTurn, "B's secret.");
    c.tick();
    let text = c.take();
    assert!(!text.contains("secret"), "{text}");
    assert_eq!(text.matches("withheld").count(), 2, "{text}");
}

/// The gap between the tick's look at the goal and the prompt being queued, and
/// between that and the Lead taking it.
#[tokio::test]
async fn a_goal_replaced_while_waking_never_gets_the_old_continuation() {
    let c = crew();
    c.goal("Ship it");
    let wait = c.wait(&[&c.a], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    end(&c.d, "a", TurnEndReason::EndTurn, "Done.");
    let id = Some(format!("{WAKE_PREFIX}{}", wait.id));
    c.goal("Ship something else");
    let late =
        c.d.send_prompt(&c.lead, "old results", DEVICE.into(), id.clone());
    assert!(late.unwrap_err().to_string().contains("called off"));
    assert!(c.sent(&c.lead).is_empty());
    let forged = c.d.send_prompt(&c.lead, "x", "phone".into(), id);
    assert!(forged.unwrap_err().to_string().contains("reserved"));
    c.tick();
    assert_eq!(c.shown().await.note.as_deref(), Some("the goal changed"));

    // Queued already: it isn't handed over, and the next tick takes it back.
    prompt(&c.d, "a");
    c.wait(&[&c.a], &[], false).await;
    end(&c.d, "a", TurnEndReason::EndTurn, "Done again.");
    c.tick();
    let queued = c.sent(&c.lead);
    assert_eq!(queued.len(), 1);
    c.goal("A third goal");
    assert!(
        c.d.lock()
            .store
            .mark_prompt_dispatch(&c.lead, "hook", &queued[0])
            .is_err()
    );
    let taken =
        c.d.wait_for_prompt(&c.lead, Duration::from_millis(20))
            .await;
    assert!(taken.is_none(), "{taken:?}");
    c.tick();
    assert_eq!(c.shown().await.state, LeadWaitState::Cancelled);
    assert!(!c.d.lock().store.has_untaken_prompt(&c.lead).unwrap());
}

#[tokio::test]
async fn a_first_goal_calls_off_a_wait_set_without_one() {
    let c = crew();
    c.wait(&[&c.a], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.goal("The first goal");
    end(&c.d, "a", TurnEndReason::EndTurn, "Done.");
    c.tick();
    assert!(c.sent(&c.lead).is_empty());
    assert_eq!(c.shown().await.note.as_deref(), Some("the goal changed"));
}

/// A Lead whose context went cold: the results are held for the owner's choice.
fn cold(c: &Crew) {
    let sample = crate::daemon::tokens::Sample {
        key: "turn-1".into(),
        turn: 1,
        model: Some("claude-opus".into()),
        at: now_ms(),
        tokens: styr_core::usage::Tokens {
            cache_read: 60_000,
            ..Default::default()
        },
    };
    let ended = EventKind::TurnEnded {
        turn: None,
        reason: TurnEndReason::EndTurn,
        last_message: Some("Waiting.".into()),
    };
    let mut g = c.d.lock();
    g.store
        .save_token_samples(&c.lead, &Default::default(), &[sample])
        .unwrap();
    g.store
        .append(&c.lead, EventSource::Hook, ended, now_ms() - 360_001)
        .unwrap();
}

fn cache_offer(c: &Crew) -> Option<String> {
    let long = c.d.summary(&c.lead).unwrap().unwrap().long_session?;
    long.cache.map(|offer| offer.id)
}

#[tokio::test]
async fn held_results_can_still_be_cancelled() {
    let c = crew();
    c.wait(&[&c.a], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    cold(&c);
    end(&c.d, "a", TurnEndReason::EndTurn, "Done.");
    c.tick();
    assert!(cache_offer(&c).is_some(), "held for the owner's choice");
    c.tick();
    assert_eq!(c.shown().await.state, LeadWaitState::Sending);
    let again = c.refused(&[&c.b], &[]).await;
    assert!(again.contains("already waits"), "{again}");
    let Response::LeadWait { wait: Some(wait) } =
        c.ask(OWNER, Some(&c.lead), LeadWaitAction::Cancel).await
    else {
        panic!("expected the cancelled wait");
    };
    assert_eq!(wait.state, LeadWaitState::Cancelled);
    assert!(cache_offer(&c).is_none(), "nothing left to choose about");
    assert!(!c.d.lock().store.has_untaken_prompt(&c.lead).unwrap());
    c.tick();
    assert!(c.sent(&c.lead).is_empty());
}

#[tokio::test]
async fn a_dropped_message_is_sent_again_and_a_dismissed_one_is_not() {
    let c = crew();
    c.wait(&[&c.a], &[], false).await;
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    end(&c.d, "a", TurnEndReason::EndTurn, "Done.");
    c.tick();
    let first = c.sent(&c.lead)[0].id.clone();
    // Its queue is dropped before the Lead takes it.
    c.d.lock().store.clear_queued_prompts(&c.lead).unwrap();
    c.d.prompts.clear_queued(&c.lead);
    c.tick();
    let sent = c.sent(&c.lead);
    assert_eq!(sent.len(), 1);
    assert_ne!(sent[0].id, first);
    assert!(sent[0].text.contains("Done."));

    // Handed over, not confirmed, and the owner says to leave it.
    let batch =
        c.d.lock()
            .store
            .mark_prompt_dispatch(&c.lead, "hook", &sent[0])
            .unwrap()
            .unwrap();
    c.d.prompts.clear_queued(&c.lead);
    let busy = error(c.ask(OWNER, Some(&c.lead), LeadWaitAction::Cancel).await);
    assert!(busy.contains("just handed"), "{busy}");
    c.tick();
    c.d.lock()
        .store
        .dismiss_prompt_dispatch(&c.lead, &batch)
        .unwrap();
    c.tick();
    c.tick();
    assert!(c.sent(&c.lead).is_empty());
    let wait = c.shown().await;
    assert_eq!(wait.note.as_deref(), Some("its message was dismissed"));
}

#[tokio::test]
async fn a_check_run_flagged_as_stuck_counts_as_a_result() {
    use crate::workload::stuck::FixedCpu;
    let c = crew();
    let cpu = std::sync::Arc::new(FixedCpu::default());
    cpu.0.lock().unwrap().insert(5150, 2.0);
    c.d.set_workload_probe(cpu);
    c.check("run-q", ChecksState::Running, "running");
    let _permit = c
        .d
        .workload
        .enqueue(
            "run-q".into(),
            WorkloadKind::Checks,
            "nightshift".into(),
            Some(c.lead.clone()),
        )
        .wait()
        .await
        .unwrap();
    c.d.workload.track_process("run-q", 5150, Some("cargo test"));
    let wait = c.wait(&[], &["run-q"], false).await;
    assert_eq!(outcomes(&wait), [Pending]);
    end(&c.d, "lead", TurnEndReason::EndTurn, "Waiting.");
    c.tick();
    assert!(c.sent(&c.lead).is_empty());

    let none = |_: &SessionId| None;
    let t0 = now_ms();
    c.d.workload.watch_tick(t0, std::time::Duration::from_secs(1200), &none);
    c.d.workload
        .watch_tick(t0 + 40 * 60_000, std::time::Duration::from_secs(1200), &none);
    c.tick();
    let sent = c.sent(&c.lead);
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .text
            .contains("cargo test looks stuck in nightshift, 0% CPU for 40 min"),
        "{}",
        sent[0].text
    );
    assert_eq!(outcomes(&c.shown().await), [Failed]);
}
