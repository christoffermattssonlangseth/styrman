use super::*;
use crate::store::Store;
use std::path::Path;
use styr_core::event::{
    ANSWER_OPTION, OptionKind, Origin, PermissionOption, PermissionOutcome, Resolver, ToolInfo,
    ToolKind,
};
use styr_core::ids::AgentKind;
use styr_core::ipc::Request;

const OWNER: u32 = 4_320_001;
const SHELL: u32 = 4_320_002;
const LOGIN: u32 = 4_320_003;
const WRAPPER: u32 = 4_320_004;
const AGENT: u32 = 4_320_005;
const HELPER_WRAPPER: u32 = 4_320_006;
const HELPER_AGENT: u32 = 4_320_007;

fn open(path: &Path) -> Arc<Daemon> {
    let d = Daemon::open(Store::open(path).unwrap(), vec![]).unwrap();
    d.set_test_processes(&[
        (OWNER, SHELL, "styr", false),
        (SHELL, LOGIN, "zsh", false),
        (LOGIN, 1, "login", false),
        (WRAPPER, 1, "styr", true),
        (AGENT, WRAPPER, "styr", false),
        (HELPER_WRAPPER, 1, "styr", true),
        (HELPER_AGENT, HELPER_WRAPPER, "styr", false),
    ]);
    d.callers.note_wrapper("lead", Some(WRAPPER));
    d.callers.note_wrapper("helper", Some(HELPER_WRAPPER));
    d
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

fn event(d: &Daemon, name: &str, kind: EventKind) -> Event {
    d.ingest(
        &SessionUpdate::for_native(native(name)),
        EventSource::Hook,
        vec![kind],
    )
    .unwrap();
    let id = d
        .lock()
        .store
        .session_by_native(&native(name))
        .unwrap()
        .unwrap()
        .id;
    d.lock()
        .store
        .events_since(&id, 0, 10_000)
        .unwrap()
        .into_iter()
        .last()
        .unwrap()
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

struct Crew {
    _dir: tempfile::TempDir,
    d: Arc<Daemon>,
    lead: SessionId,
    helper: SessionId,
}

/// A live Lead and the helper it started, with the owner's setting on.
fn crew() -> Crew {
    let dir = tempfile::tempdir().unwrap();
    let d = open(&dir.path().join("styrd.sqlite"));
    let lead = session(&d, "lead");
    d.mark_lead(&lead, "Kapten").unwrap();
    d.terminals.link_pending(&lead, "lead");
    let helper = session(&d, "helper");
    d.terminals.link_pending(&helper, "helper");
    d.remember_helper(&lead, AgentKind::Claude, &helper);
    for name in ["lead", "helper"] {
        prompt(&d, name);
    }
    d.lock()
        .store
        .set_brief(&lead, "Make the export button work offline", now_ms())
        .unwrap();
    d.set_lead_answers_enabled(true).unwrap();
    Crew {
        _dir: dir,
        d,
        lead,
        helper,
    }
}

fn card_input(question: &str) -> serde_json::Value {
    json!({"questions": [{
        "question": question,
        "header": "Layout",
        "multiSelect": false,
        "options": [
            {"label": "Keep the list", "description": "As today"},
            {"label": "Use a grid", "description": "Two columns"}
        ]
    }]})
}

impl Crew {
    /// The helper shows a question card; returns its event and the hook's wait.
    fn card(
        &self,
        input: serde_json::Value,
    ) -> (
        Event,
        RequestId,
        impl std::future::Future<Output = PermissionOutcome> + use<>,
    ) {
        self.card_tool("AskUserQuestion", input)
    }

    fn card_tool(
        &self,
        tool: &str,
        input: serde_json::Value,
    ) -> (
        Event,
        RequestId,
        impl std::future::Future<Output = PermissionOutcome> + use<>,
    ) {
        self.card_until(tool, input, None)
    }

    fn card_until(
        &self,
        tool: &str,
        input: serde_json::Value,
        expires_at_ms: Option<i64>,
    ) -> (
        Event,
        RequestId,
        impl std::future::Future<Output = PermissionOutcome> + use<>,
    ) {
        let request = RequestId::generate();
        let options = vec![PermissionOption {
            id: ANSWER_OPTION.into(),
            kind: OptionKind::Other,
            label: "Answer".into(),
        }];
        let wait = self.d.wait_for_permission(
            self.helper.clone(),
            request.clone(),
            options.clone(),
            Duration::from_secs(600),
        );
        let ev = event(
            &self.d,
            "helper",
            EventKind::PermissionRequested {
                request: request.clone(),
                call: None,
                tool: ToolInfo {
                    name: tool.into(),
                    title: tool.into(),
                    kind: ToolKind::Other,
                    input,
                    locations: vec![],
                },
                reason: None,
                options,
                expires_at_ms,
                decided_by: None,
                command_comparison: None,
            },
        );
        (ev, request, wait)
    }

    fn turn_ends(&self, reply: &str) -> Event {
        event(
            &self.d,
            "helper",
            EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: Some(reply.into()),
            },
        )
    }

    async fn answer_as(&self, pid: u32, answer: Option<&str>, owner: bool) -> Response {
        let offer = self
            .d
            .lead_answers
            .lock()
            .get(&self.helper)
            .map(|o| o.id.clone());
        self.answer_offer(pid, offer, answer, owner).await
    }

    async fn answer_offer(
        &self,
        pid: u32,
        offer: Option<String>,
        answer: Option<&str>,
        owner: bool,
    ) -> Response {
        let launch = match pid {
            AGENT => Some("lead".to_owned()),
            HELPER_AGENT => Some("helper".to_owned()),
            _ => None,
        };
        self.d
            .handle_from_test_peer(
                Request::LeadAnswer {
                    session: self.helper.clone(),
                    offer,
                    answer: answer.map(str::to_owned),
                    owner,
                    launch_id: launch,
                },
                pid,
            )
            .await
    }

    async fn answer(&self, answer: &str) -> String {
        match self.answer_as(AGENT, Some(answer), false).await {
            Response::LeadAnswered { message } => message,
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    /// What Styrman sent the Lead and it hasn't taken yet.
    fn offers_to_lead(&self) -> Vec<String> {
        self.d
            .prompts
            .snapshot(&self.lead)
            .into_iter()
            .filter(|p| p.id.as_deref().is_some_and(|id| id.starts_with(ASK_PREFIX)))
            .map(|p| p.text)
            .collect()
    }

    fn shown(&self) -> Option<LeadAnswerShown> {
        self.d.summary(&self.helper).unwrap().unwrap().lead_answer
    }

    fn offer_id(&self) -> String {
        self.d
            .lead_answers
            .lock()
            .get(&self.helper)
            .unwrap()
            .id
            .clone()
    }

    fn notices(&self) -> Vec<String> {
        self.d
            .lock()
            .store
            .events_since(&self.helper, 0, 10_000)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::Notice { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }
}

fn refused(r: Response) -> String {
    match r {
        Response::Error { message } => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_reply_ending_with_a_question_is_one() {
    assert_eq!(
        plain_question("Done with the parser.\n\nShould the grid keep two columns on iPad?"),
        Some("Should the grid keep two columns on iPad?".into())
    );
    assert_eq!(
        plain_question("Which name do you prefer?\n\nNext:\n- Use `Export`\n- Use `Share`"),
        Some("Which name do you prefer?".into())
    );
    assert_eq!(
        plain_question("**Keep the old API?**"),
        Some("**Keep the old API?**".into())
    );
    assert_eq!(plain_question("Done. Tests pass."), None);
    assert_eq!(plain_question("Is it ok? I went ahead anyway."), None);
}

#[test]
fn push_install_delete_settings_and_money_are_the_owners() {
    for q in [
        "Should I push the branch?",
        "Install the build on the iPhone?",
        "Delete the old fixtures?",
        "Change the default font setting?",
        "This needs a $20 API plan, ok?",
        "Is the extra cost fine?",
        "Merge into main now?",
    ] {
        assert!(is_owners_question(q), "{q}");
    }
    for q in [
        "Keep the list or use a grid?",
        "Should the button say Export or Share?",
        "Name the test file export_tests.rs?",
    ] {
        assert!(!is_owners_question(q), "{q}");
    }
    assert!(card_offerable(&card_input("Keep the list or use a grid?")));
    assert!(!card_offerable(&json!({"questions": [
        {"question": "One?", "options": []}, {"question": "Two?", "options": []}
    ]})));
}

#[test]
fn the_leads_typed_choice_becomes_the_cards_label() {
    let options = vec!["Keep the list".to_owned(), "Use a grid".to_owned()];
    assert_eq!(card_answer("2", &options, false), "Use a grid");
    assert_eq!(card_answer("use a GRID", &options, false), "Use a grid");
    assert_eq!(
        card_answer("1, 2", &options, true),
        "Keep the list, Use a grid"
    );
    assert_eq!(card_answer("3", &options, false), "3");
    assert_eq!(
        card_answer("A list, sorted by date", &options, false),
        "A list, sorted by date"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_lead_answers_a_card_and_the_owner_is_not_pushed() {
    let c = crew();
    let (ev, request, wait) = c.card(card_input("Keep the list or use a grid?"));
    let hold = c.d.lead_answer_hold(&ev).expect("the Lead looks first");
    // The bus sees the same question: still one offer, one prompt.
    assert!(c.d.lead_answer_hold(&ev).is_some());
    let sent = c.offers_to_lead();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let text = &sent[0];
    assert!(
        text.contains(&format!(
            "styr answer {} --offer {}",
            c.helper,
            c.offer_id()
        )),
        "{text}"
    );
    assert!(text.contains("Header: <<Layout>>"), "{text}");
    assert!(text.contains("<<Keep the list or use a grid?>>"), "{text}");
    assert!(text.contains("1. <<Keep the list>>: As today"), "{text}");
    assert!(
        text.contains("Goal: <<Make the export button work offline>>"),
        "{text}"
    );
    assert!(text.contains("--owner"), "{text}");
    assert_eq!(*hold.borrow(), Settled::Open);

    let reply = c.answer("2").await;
    assert!(reply.contains("Use a grid"), "{reply}");
    // The push still waits: it goes out if the answer can't be delivered.
    assert_eq!(*hold.borrow(), Settled::Open);
    let shown = c.shown().expect("the owner sees it, with Undo");
    assert_eq!(shown.answer, "Use a grid");
    assert_eq!(shown.lead_name, "Kapten");
    assert!(shown.undo_until_ms > now_ms());
    // Still the helper's open question until the undo window is over.
    assert!(c.d.broker.is_pending(&c.helper, &request));

    c.d.deliver_lead_answer(&c.helper, &shown.id).await;
    let PermissionOutcome::Selected { option, .. } = wait.await else {
        panic!("the card was answered");
    };
    let answers = styr_core::event::answers_of(&option).unwrap();
    assert_eq!(answers["Keep the list or use a grid?"], "Use a grid");
    assert!(
        !owner_gets_it(hold).await,
        "no push once the helper has the answer"
    );
    assert!(c.shown().is_none());
    let resolved =
        c.d.lock()
            .store
            .events_since(&c.helper, 0, 10_000)
            .unwrap()
            .into_iter()
            .find_map(|e| match e.kind {
                EventKind::PermissionResolved { by, decided_by, .. } => Some((by, decided_by)),
                _ => None,
            })
            .unwrap();
    assert_eq!(resolved.0, Resolver::Phone(DEVICE.into()));
    assert_eq!(resolved.1.unwrap().kind, PermissionDecisionKind::LeadAnswer);
    assert!(
        c.notices()
            .iter()
            .any(|n| n == "Kapten answered: Use a grid")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undo_gives_the_question_back_to_the_owner() {
    let c = crew();
    let (ev, request, _wait) = c.card(card_input("Keep the list or use a grid?"));
    let _hold = c.d.lead_answer_hold(&ev).unwrap();
    c.answer("1").await;
    let id = c.shown().unwrap().id;
    c.d.undo_lead_answer(&c.helper, &id).unwrap();
    assert!(c.shown().is_none());
    c.d.deliver_lead_answer(&c.helper, &id).await;
    assert!(
        c.d.broker.is_pending(&c.helper, &request),
        "the owner answers it"
    );
    assert!(c.notices().is_empty());
    assert!(c.d.undo_lead_answer(&c.helper, &id).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passed_on_or_too_late_goes_to_the_owner() {
    let c = crew();
    let (ev, _request, _wait) = c.card(card_input("Keep the list or use a grid?"));
    let hold = c.d.lead_answer_hold(&ev).unwrap();
    match c.answer_as(AGENT, None, true).await {
        Response::LeadAnswered { message } => assert!(message.contains("owner"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert!(owner_gets_it(hold).await);
    assert!(
        c.offers_to_lead().is_empty(),
        "the untaken offer is withdrawn"
    );
    // A settled question isn't offered again.
    assert!(c.d.lead_answer_hold(&ev).is_none());

    let (ev, _request, _wait) = c.card(card_input("Bold or regular titles?"));
    let hold = c.d.lead_answer_hold(&ev).unwrap();
    let id = c.offer_id();
    c.d.offer_expired(&c.helper, &id);
    assert!(owner_gets_it(hold).await);
    let why = refused(c.answer_as(AGENT, Some("1"), false).await);
    assert!(why.contains("owner"), "{why}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_helpers_own_lead_may_answer() {
    let c = crew();
    let (ev, _request, _wait) = c.card(card_input("Keep the list or use a grid?"));
    let _hold = c.d.lead_answer_hold(&ev).unwrap();
    assert!(refused(c.answer_as(HELPER_AGENT, Some("1"), false).await).contains("Lead"));
    assert!(refused(c.answer_as(OWNER, Some("1"), false).await).contains("app"));
    assert!(c.shown().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_offered_when_it_is_the_owners() {
    let c = crew();
    // Approvals always go to the owner.
    let (ev, _r, _w) = c.card_tool("Bash", json!({"command": "cargo test"}));
    assert!(c.d.lead_answer_hold(&ev).is_none());
    // So do questions about push, install, delete, settings or money.
    let (ev, _r, _w) = c.card(card_input("Push the branch to origin?"));
    assert!(c.d.lead_answer_hold(&ev).is_none());
    // And everything while the owner's setting is off.
    c.d.set_lead_answers_enabled(false).unwrap();
    let (ev, _r, _w) = c.card(card_input("Keep the list or use a grid?"));
    assert!(c.d.lead_answer_hold(&ev).is_none());
    assert!(c.offers_to_lead().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_helper_without_a_live_lead_asks_the_owner() {
    let c = crew();
    let other = session(&c.d, "other");
    prompt(&c.d, "other");
    // Started by a session that isn't a Lead.
    c.d.remember_helper(&other, AgentKind::Codex, &c.helper);
    let (ev, _r, _w) = c.card(card_input("Keep the list or use a grid?"));
    assert!(c.d.lead_answer_hold(&ev).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plain_question_at_turn_end_gets_the_leads_answer_as_a_prompt() {
    let c = crew();
    let ev = c.turn_ends("Parser done.\n\nShould the button say Export or Share?");
    let hold = c.d.lead_answer_hold(&ev).expect("offered");
    let sent = c.offers_to_lead();
    assert!(
        sent[0].contains("<<Should the button say Export or Share?>>"),
        "{sent:?}"
    );
    c.answer("Export, as in the brief").await;
    let id = c.shown().unwrap().id;
    c.d.deliver_lead_answer(&c.helper, &id).await;
    assert!(!owner_gets_it(hold).await);
    let to_helper: Vec<_> =
        c.d.prompts
            .snapshot(&c.helper)
            .into_iter()
            .filter(|p| p.id.as_deref() == Some(&format!("{REPLY_PREFIX}{id}")))
            .collect();
    assert_eq!(to_helper.len(), 1);
    assert!(to_helper[0].text.contains("Export, as in the brief"));
    assert_eq!(to_helper[0].device.as_str(), DEVICE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owner_typing_first_closes_a_plain_offer() {
    let c = crew();
    let ev = c.turn_ends("Should the button say Export or Share?");
    let hold = c.d.lead_answer_hold(&ev).unwrap();
    let typed = event(
        &c.d,
        "helper",
        EventKind::UserMessage {
            text: "Share".into(),
            origin: Origin::Terminal,
            prompt_id: None,
        },
    );
    c.d.lead_answers_saw(&typed);
    assert!(!owner_gets_it(hold).await, "no push: the owner answered");
    assert!(refused(c.answer_as(AGENT, Some("Export"), false).await).contains("no question"));
}

#[test]
fn a_markdown_next_header_is_left_out_too() {
    assert_eq!(
        plain_question("Which name do you prefer?\n\n**Next:**\n- Use `Export`\n- Use `Share`"),
        Some("Which name do you prefer?".into())
    );
    assert_eq!(
        plain_question("Which name?\n\n## Next:\n1. Export"),
        Some("Which name?".into())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_names_its_question() {
    let c = crew();
    let (ev, _r, _w) = c.card(card_input("Keep the list or use a grid?"));
    let _hold = c.d.lead_answer_hold(&ev).unwrap();
    let first = c.offer_id();
    c.d.offer_expired(&c.helper, &first);
    let (ev, _r, _w) = c.card(card_input("Bold or regular titles?"));
    let _hold = c.d.lead_answer_hold(&ev).unwrap();
    // A late answer (or pass) meant for the first question doesn't land on this one.
    let why = refused(
        c.answer_offer(AGENT, Some(first.clone()), Some("1"), false)
            .await,
    );
    assert!(why.contains("no longer waiting"), "{why}");
    let why = refused(c.answer_offer(AGENT, Some(first), None, true).await);
    assert!(why.contains("no longer waiting"), "{why}");
    assert!(refused(c.answer_offer(AGENT, None, Some("1"), false).await).contains("--offer"));
    assert!(c.shown().is_none());
    assert!(
        c.d.lead_answers.lock().contains_key(&c.helper),
        "still open"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_offer_leaves_no_queued_copy() {
    let c = crew();
    let (ev, _r, _w) = c.card(card_input("Keep the list or use a grid?"));
    let _hold = c.d.lead_answer_hold(&ev).unwrap();
    let ask = format!("{ASK_PREFIX}{}", c.offer_id());
    assert!(c.d.lock().store.has_queued_prompt(&c.lead, &ask).unwrap());
    c.d.offer_expired(&c.helper, &c.offer_id());
    assert!(!c.d.lock().store.has_queued_prompt(&c.lead, &ask).unwrap());
    assert!(c.offers_to_lead().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_owners_reply_first_wins_over_a_staged_answer() {
    let c = crew();
    let ev = c.turn_ends("Should the button say Export or Share?");
    let hold = c.d.lead_answer_hold(&ev).unwrap();
    c.answer("Export").await;
    let id = c.shown().unwrap().id;
    // Accepted, not yet picked up: no UserMessage so far.
    c.d.send_prompt(&c.helper, "Share", "phone-1".into(), None)
        .unwrap();
    c.d.deliver_lead_answer(&c.helper, &id).await;
    let from_kapten =
        c.d.prompts
            .snapshot(&c.helper)
            .into_iter()
            .filter(|p| p.device.as_str() == DEVICE)
            .count();
    assert_eq!(from_kapten, 0, "no second reply after the owner's");
    assert!(!owner_gets_it(hold).await, "the owner answered; no push");
    assert!(c.notices().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_undeliverable_answer_goes_to_the_owner() {
    let c = crew();
    let (ev, request, _wait) = c.card(card_input("Keep the list or use a grid?"));
    let hold = c.d.lead_answer_hold(&ev).unwrap();
    c.answer("2").await;
    let id = c.shown().unwrap().id;
    // The hook stopped waiting, unseen by the offer.
    c.d.broker.close(&c.helper, &request);
    c.d.deliver_lead_answer(&c.helper, &id).await;
    assert!(owner_gets_it(hold).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_card_about_to_time_out_is_the_owners() {
    let c = crew();
    let soon = Some(now_ms() + 90_000);
    let (ev, _r, _w) = c.card_until(
        "AskUserQuestion",
        card_input("Keep the list or use a grid?"),
        soon,
    );
    assert!(
        c.d.lead_answer_hold(&ev).is_none(),
        "no time left for the owner after the Lead"
    );
    let later = Some(now_ms() + 180_500);
    let (ev, _r, _w) = c.card_until(
        "AskUserQuestion",
        card_input("Bold or regular titles?"),
        later,
    );
    assert!(c.d.lead_answer_hold(&ev).is_some());
    let sent = c.offers_to_lead();
    assert!(
        sent.iter().any(|t| t.contains("You have 90 seconds")),
        "{sent:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_header_about_deleting_is_the_owners() {
    let c = crew();
    let mut input = card_input("Proceed?");
    input["questions"][0]["header"] = json!("Delete old backups");
    let (ev, _r, _w) = c.card(input);
    assert!(c.d.lead_answer_hold(&ev).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_keeps_the_cards_own_question_key() {
    let c = crew();
    let (ev, _r, wait) = c.card(card_input("Keep the list or use a grid? "));
    let _hold = c.d.lead_answer_hold(&ev).unwrap();
    c.answer("1").await;
    let id = c.shown().unwrap().id;
    c.d.deliver_lead_answer(&c.helper, &id).await;
    let PermissionOutcome::Selected { option, .. } = wait.await else {
        panic!("the card was answered");
    };
    let answers = styr_core::event::answers_of(&option).unwrap();
    assert_eq!(answers["Keep the list or use a grid? "], "Keep the list");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_the_setting_off_gives_open_questions_to_the_owner() {
    let c = crew();
    let (ev, _r, _w) = c.card(card_input("Keep the list or use a grid?"));
    let hold = c.d.lead_answer_hold(&ev).unwrap();
    c.answer("1").await;
    c.d.set_lead_answers_enabled(false).unwrap();
    assert!(owner_gets_it(hold).await);
    assert!(c.shown().is_none());
    assert!(refused(c.answer_as(AGENT, Some("2"), false).await).contains("no question"));
}
