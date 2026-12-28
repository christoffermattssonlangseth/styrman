//! "Don't ask me this again" (personal mode): the owner's "Always for this repo"
//! on an approval or a multiple-choice question.
//!
//! On an approval it makes the same always-allow rule a suggestion would (see
//! `learn`): this module only says which rule that is, and nothing for requests
//! `learn` never learns.
//!
//! On a question (Claude's AskUserQuestion) the picked option is kept per repo
//! and normalized question text. A later session in that repo (or one of its
//! linked worktrees) asking the same question with the same options is answered
//! with it, marked in the timeline and the audit log. Never kept or answered: a
//! typed answer, a question about something destructive or outward (push,
//! delete, install, …), and a question whose options changed.

use super::audit::{AuditEntry, AuditKind};
use super::{AutomaticDecision, Daemon, learn};
use crate::policy;
use crate::store::Store;
use crate::store::learn_store::StoredAnswer;
use anyhow::{Result, bail, ensure};
use std::path::{Path, PathBuf};
use styr_core::event::{
    ANSWER_OPTION, OptionKind, PermissionDecision, PermissionDecisionDestination,
    PermissionDecisionKind, PermissionDecisionScope, PermissionOption, PermissionOutcome, ToolInfo,
};
use styr_core::ids::{RequestId, SessionId};
use styr_core::phone::{AlwaysRuleOffer, SavedAnswer, ServerMsg};

const QUESTION_TOOL: &str = "AskUserQuestion";
/// Where the app lists them.
const CHANGE_AT: &str = "Settings › Notes & rules › Saved answers";

/// Words (and what they start: "pushed", "deleting", "installs") that make a
/// question the owner's to answer every time.
const DESTRUCTIVE_STEMS: &[&str] = &[
    "push",
    "force",
    "delet",
    "remov",
    "drop",
    "install",
    "uninstall",
    "reinstall",
    "deploy",
    "publish",
    "releas",
    "ship",
    "merg",
    "rebas",
    "reset",
    "revert",
    "overwrit",
    "wipe",
    "wiping",
    "eras",
    "destroy",
    "discard",
    "purg",
    "truncat",
    "kill",
    "send",
    "purchas",
    "upload",
];
/// The same, as whole words only.
const DESTRUCTIVE_WORDS: &[&str] = &["rm", "sudo", "prod", "production", "buy", "pay"];

/// A question's text as it is matched: lowercase, single spaces, no Markdown
/// emphasis, no closing punctuation.
pub(crate) fn normalize(text: &str) -> String {
    let lower = text.to_lowercase();
    let plain: String = lower
        .chars()
        .filter(|c| !matches!(c, '*' | '`' | '_'))
        .collect();
    plain
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(['?', '.', '!', ':', ' '])
        .to_owned()
}

/// The first destructive or outward word in a text, or a risky command in a
/// code span (`learn`'s list).
pub(crate) fn destructive(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    for word in lower.split(|c: char| !c.is_alphanumeric()) {
        if word.is_empty() {
            continue;
        }
        if DESTRUCTIVE_WORDS.contains(&word)
            || DESTRUCTIVE_STEMS.iter().any(|stem| word.starts_with(stem))
        {
            return Some(word.to_owned());
        }
    }
    text.split('`')
        .skip(1)
        .step_by(2)
        .map(str::trim)
        .find(|code| !code.is_empty() && learn::risky_command(code))
        .map(str::to_owned)
}

/// One question of a card, as asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Asked {
    pub question: String,
    pub key: String,
    /// The option labels, as shown.
    pub labels: Vec<String>,
    /// Pick-any or pick-one, and the normalized labels, sorted.
    pub options_key: String,
    /// Why it is never kept or answered, if so.
    pub destructive: Option<String>,
}

/// The questions of a question card; None if it isn't one with options to pick
/// (or two of its questions, or two options of one, read the same).
pub(crate) fn asked(tool: &ToolInfo) -> Option<Vec<Asked>> {
    if tool.name != QUESTION_TOOL {
        return None;
    }
    let questions = tool.input.get("questions")?.as_array()?;
    let mut out: Vec<Asked> = Vec::new();
    for q in questions {
        let question = q.get("question")?.as_str()?.to_owned();
        let key = normalize(&question);
        let options = q.get("options")?.as_array()?;
        let labels: Vec<String> = options
            .iter()
            .map(|o| o.get("label").and_then(|l| l.as_str()).map(str::to_owned))
            .collect::<Option<_>>()?;
        let mut keys: Vec<String> = labels.iter().map(|l| normalize(l)).collect();
        keys.sort();
        let distinct = keys.windows(2).all(|pair| pair[0] != pair[1]);
        if key.is_empty()
            || labels.len() < 2
            || keys.iter().any(String::is_empty)
            || !distinct
            || out.iter().any(|other| other.key == key)
        {
            return None;
        }
        let multi = q.get("multiSelect").and_then(|m| m.as_bool()) == Some(true);
        let mut words = vec![question.clone()];
        words.extend(q.get("header").and_then(|h| h.as_str()).map(str::to_owned));
        for option in options {
            words.extend(labels_and_descriptions(option));
        }
        out.push(Asked {
            destructive: words.iter().find_map(|text| destructive(text)),
            options_key: format!("{}\n{}", u8::from(multi), keys.join("\n")),
            question,
            key,
            labels,
        });
    }
    (!out.is_empty()).then_some(out)
}

fn labels_and_descriptions(option: &serde_json::Value) -> Vec<String> {
    ["label", "description"]
        .iter()
        .filter_map(|field| option.get(field)?.as_str().map(str::to_owned))
        .collect()
}

/// The offered labels an answer is made of (one, or several joined with ", " as
/// the app and Claude's own dialog do); None for a typed answer.
pub(crate) fn picks<'a>(answer: &str, labels: &'a [String]) -> Option<Vec<&'a str>> {
    let mut rest = answer;
    let mut picked = Vec::new();
    for label in labels {
        if rest == label {
            picked.push(label.as_str());
            return Some(picked);
        }
        if let Some(after) = rest
            .strip_prefix(label.as_str())
            .and_then(|r| r.strip_prefix(", "))
        {
            picked.push(label.as_str());
            rest = after;
        }
    }
    None
}

/// The repo answers are kept for: the checkout's root, or its main checkout when
/// it is a linked worktree (helpers work in their own).
pub(crate) fn answer_repo(folder: &Path) -> PathBuf {
    let checkout = learn::repo_root(folder);
    match learn::linked_worktree_of(&checkout) {
        Some((main, _)) => main,
        None => checkout,
    }
}

fn answer_out(answer: StoredAnswer) -> SavedAnswer {
    SavedAnswer {
        id: answer.id,
        repo_name: learn::repo_name(&answer.repo),
        repo: answer.repo,
        question: answer.question,
        answer: answer.answer,
        created_ms: answer.created_ms,
    }
}

fn is_question(tool: &ToolInfo, options: &[PermissionOption]) -> bool {
    tool.name == QUESTION_TOOL && options.iter().any(|o| o.id == ANSWER_OPTION)
}

fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(120) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

impl Daemon {
    /// What "Always for this repo" would do on an open request's card: the
    /// always-allow rule for an approval, or that a question's answer can be kept.
    pub(crate) fn always_offer(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<ServerMsg> {
        let mut rule = None;
        let mut answer = false;
        let mut repo_name = None;
        if let Some((tool, options)) = self.permission_record(session, request)? {
            let g = self.lock();
            if g.store.team_mode()? == policy::Mode::Personal
                && let Some(folder) = learn::session_folder(&g.store, session)?
            {
                if is_question(&tool, &options) {
                    answer =
                        asked(&tool).is_some_and(|all| all.iter().all(|q| q.destructive.is_none()));
                    repo_name =
                        answer.then(|| learn::repo_name(&answer_repo(&folder).to_string_lossy()));
                } else if learn::enabled(&g.store)? {
                    rule = Self::rule_offer(&tool, &options, &folder);
                }
            }
        }
        Ok(ServerMsg::AlwaysOffer {
            session: session.clone(),
            request: request.clone(),
            rule,
            answer,
            repo_name,
        })
    }

    /// The rule `learn` would offer for this request after enough allows, now.
    fn rule_offer(
        tool: &ToolInfo,
        options: &[PermissionOption],
        folder: &Path,
    ) -> Option<AlwaysRuleOffer> {
        if tool.name == super::briefs::RESERVE_TOOL || tool.name == "terminal" {
            return None;
        }
        learn::allow_once(options)?;
        let checkout = learn::repo_root(folder);
        let (kind, key) = learn::decision_key(tool, &checkout)?;
        if !learn::may_learn(&kind, &key) || !learn::rule_matches(&kind, &key, tool, &checkout) {
            return None;
        }
        // Asked in a helper's worktree: the rule is the repo's, worktrees included.
        let (repo, worktrees) = match learn::linked_worktree_of(&checkout) {
            Some((main, _)) => (main, true),
            None => (checkout, false),
        };
        let repo = repo.to_string_lossy().into_owned();
        let repo_name = learn::repo_name(&repo);
        Some(AlwaysRuleOffer {
            label: learn::label(&kind, &key, &repo_name),
            repo,
            repo_name,
            kind,
            key,
            worktrees,
        })
    }

    pub(crate) fn saved_answers(&self) -> Result<Vec<SavedAnswer>> {
        Ok(self
            .lock()
            .store
            .saved_answers()?
            .into_iter()
            .map(answer_out)
            .collect())
    }

    pub(crate) fn saved_answers_message(&self) -> Result<ServerMsg> {
        Ok(ServerMsg::SavedAnswers {
            answers: self.saved_answers()?,
        })
    }

    /// Keep the picked options of a question card's answer (`answer:{…}`) for the
    /// session's repo.
    pub(crate) fn remember_answer(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
    ) -> Result<()> {
        let Some(given) = styr_core::event::answers_of(option) else {
            bail!("that is not an answer to a question");
        };
        let Some((tool, options)) = self.permission_record(session, request)? else {
            bail!("no such question");
        };
        ensure!(
            is_question(&tool, &options),
            "that request is not a question"
        );
        let Some(questions) = asked(&tool) else {
            bail!("only a question with options to pick can be answered for you");
        };
        let mut g = self.lock();
        ensure!(
            g.store.team_mode()? == policy::Mode::Personal,
            "saved answers are for personal mode"
        );
        let Some(folder) = learn::session_folder(&g.store, session)? else {
            bail!("Styrman doesn't know which repo that session works in");
        };
        let repo = answer_repo(&folder).to_string_lossy().into_owned();
        let repo_name = learn::repo_name(&repo);
        let mut kept = 0;
        let mut refused = None;
        for q in &questions {
            let Some(answer) = given.get(&q.question).and_then(|a| a.as_str()) else {
                continue;
            };
            if let Some(word) = &q.destructive {
                refused = Some(format!(
                    "Styrman asks every time about things like ‘{word}’"
                ));
                continue;
            }
            let Some(picked) = picks(answer, &q.labels) else {
                refused = Some("only a picked option can be kept, not a typed answer".into());
                continue;
            };
            let id = g.store.save_answer(&StoredAnswer {
                id: 0,
                repo: repo.clone(),
                question_key: q.key.clone(),
                options_key: q.options_key.clone(),
                question: q.question.clone(),
                picks: picked
                    .iter()
                    .map(|label| normalize(label))
                    .collect::<Vec<_>>()
                    .join("\n"),
                answer: answer.to_owned(),
                created_ms: styr_core::event::now_ms(),
            })?;
            g.store.insert_audit(
                &AuditEntry::new(
                    AuditKind::AllowRule,
                    format!(
                        "saved answer {id} added in {repo_name}: {} → {}",
                        one_line(&q.question),
                        one_line(answer)
                    ),
                )
                .session(session.as_str()),
            )?;
            kept += 1;
        }
        if kept == 0 {
            bail!(refused.unwrap_or_else(|| "that answer is to another question".into()));
        }
        Ok(())
    }

    pub(crate) fn forget_saved_answer(&self, id: i64) -> Result<()> {
        let mut g = self.lock();
        let Some(answer) = g.store.delete_saved_answer(id)? else {
            bail!("no saved answer {id}");
        };
        g.store.insert_audit(&AuditEntry::new(
            AuditKind::AllowRule,
            format!(
                "saved answer {id} removed in {}: {}",
                learn::repo_name(&answer.repo),
                one_line(&answer.question)
            ),
        ))?;
        Ok(())
    }

    /// "Undo" on a question answered from a saved answer: forget what answered
    /// it. The agent keeps the answer it got.
    pub(crate) fn undo_saved_answer(&self, session: &SessionId, request: &RequestId) -> Result<()> {
        let Some((tool, _)) = self.permission_record(session, request)? else {
            bail!("no such question");
        };
        let Some(questions) = asked(&tool) else {
            bail!("that request is not a question");
        };
        let mut g = self.lock();
        let mut repos: Vec<String> = Vec::new();
        for folder in g.store.session_folders(session)? {
            let repo = answer_repo(&folder).to_string_lossy().into_owned();
            if !repos.contains(&repo) {
                repos.push(repo);
            }
        }
        let mut forgotten = 0;
        for repo in &repos {
            for q in &questions {
                let Some(answer) = g.store.saved_answer(repo, &q.key)? else {
                    continue;
                };
                g.store.delete_saved_answer(answer.id)?;
                g.store.insert_audit(
                    &AuditEntry::new(
                        AuditKind::AllowRule,
                        format!(
                            "saved answer {} removed in {} (undo): {}",
                            answer.id,
                            learn::repo_name(repo),
                            one_line(&answer.question)
                        ),
                    )
                    .session(session.as_str()),
                )?;
                forgotten += 1;
            }
        }
        ensure!(forgotten > 0, "that saved answer is already forgotten");
        Ok(())
    }

    /// In personal mode, a shared session's question the owner answered before in
    /// this repo, with the same options: answered with that choice. Every question
    /// on the card must have one. Called with the store locked
    /// (`auto_decide_permission`).
    pub(crate) fn saved_answer_decision(
        store: &Store,
        session: &SessionId,
        cwd: Option<&Path>,
        tool: &ToolInfo,
        options: &[PermissionOption],
    ) -> Result<Option<AutomaticDecision>> {
        if !is_question(tool, options) || store.team_mode()? != policy::Mode::Personal {
            return Ok(None);
        }
        let Some(questions) = asked(tool) else {
            return Ok(None);
        };
        if questions.iter().any(|q| q.destructive.is_some()) {
            return Ok(None);
        }
        let folder = match cwd {
            Some(cwd) => Some(cwd.to_path_buf()),
            None => learn::session_folder(store, session)?,
        };
        let Some(folder) = folder else {
            return Ok(None);
        };
        let repo = answer_repo(&folder).to_string_lossy().into_owned();
        let mut answers = serde_json::Map::new();
        let mut in_words = Vec::new();
        for q in &questions {
            let Some(saved) = store.saved_answer(&repo, &q.key)? else {
                return Ok(None);
            };
            // Other options than when it was answered: the owner's to answer again.
            if saved.options_key != q.options_key {
                return Ok(None);
            }
            // The labels as this card writes them, in the card's order.
            let wanted: Vec<&str> = saved.picks.lines().collect();
            let picked: Vec<&str> = q
                .labels
                .iter()
                .filter(|label| wanted.contains(&normalize(label).as_str()))
                .map(String::as_str)
                .collect();
            if picked.is_empty() || picked.len() != wanted.len() {
                return Ok(None);
            }
            let answer = picked.join(", ");
            in_words.push(answer.clone());
            answers.insert(q.question.clone(), serde_json::Value::String(answer));
        }
        let name = learn::repo_name(&repo);
        let in_words = one_line(&in_words.join("; "));
        store.insert_audit(
            &AuditEntry::new(
                AuditKind::Answer,
                format!(
                    "answered from your saved answer in {name}: {} → {in_words}",
                    one_line(&questions[0].question)
                ),
            )
            .session(session.as_str()),
        )?;
        Ok(Some(AutomaticDecision {
            outcome: PermissionOutcome::Selected {
                option: format!("{ANSWER_OPTION}:{}", serde_json::Value::Object(answers)),
                kind: OptionKind::Other,
            },
            notice: format!("Answered from your earlier choice: {in_words}"),
            warning: false,
            decided_by: PermissionDecision {
                kind: PermissionDecisionKind::SavedAnswer,
                text: "Answered from your earlier choice".into(),
                scope: PermissionDecisionScope::Repo,
                scope_name: name,
                workspace_id: None,
                change_at: CHANGE_AT.into(),
                changed_by: "the Mac owner".into(),
                destination: Some(PermissionDecisionDestination::SavedAnswers),
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use styr_core::event::ToolKind;

    fn card(questions: serde_json::Value) -> ToolInfo {
        ToolInfo {
            name: QUESTION_TOOL.into(),
            kind: ToolKind::Other,
            title: "Question".into(),
            input: json!({ "questions": questions }),
            locations: vec![],
        }
    }

    fn runner(question: &str, labels: &[&str]) -> serde_json::Value {
        let options: Vec<_> = labels.iter().map(|l| json!({ "label": l })).collect();
        json!({ "question": question, "header": "Tests", "options": options })
    }

    fn answer_option() -> Vec<PermissionOption> {
        vec![PermissionOption {
            id: ANSWER_OPTION.into(),
            kind: OptionKind::Other,
            label: "Answer".into(),
        }]
    }

    #[test]
    fn the_same_question_reads_the_same_however_it_is_written() {
        assert_eq!(
            normalize("  Which **test runner**\nshould I use? "),
            "which test runner should i use"
        );
        assert_eq!(
            normalize("Which test runner should I use"),
            normalize("which `test runner` should I use?!")
        );
        assert_ne!(normalize("Which test runner?"), normalize("Which linter?"));
    }

    #[test]
    fn destructive_and_outward_questions_are_never_kept() {
        for text in [
            "Push the branch now?",
            "Should I delete the old fixtures?",
            "Install the new toolchain?",
            "Deleting 3 files, OK?",
            "Run `rm -rf target` first?",
            "Run `git push` when done?",
            "Force it?",
            "Merge into main?",
            "Deploy to prod?",
            "Reinstall the app?",
        ] {
            assert!(destructive(text).is_some(), "{text}");
        }
        for text in [
            "Which test runner should I use?",
            "Tabs or spaces?",
            "Name the module `answers` or `saved`?",
            "Use `cargo test` or nextest?",
        ] {
            assert_eq!(destructive(text), None, "{text}");
        }
    }

    #[test]
    fn a_card_is_its_questions_with_options_to_pick() {
        let all = asked(&card(json!([runner(
            "Which runner?",
            &["Cargo test", "Nextest"]
        )])))
        .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].key, "which runner");
        assert_eq!(all[0].options_key, "0\ncargo test\nnextest");
        assert_eq!(all[0].destructive, None);
        // Another order is the same options; pick-any, another label or one more are not.
        let other = |q: serde_json::Value| asked(&card(json!([q]))).unwrap()[0].options_key.clone();
        assert_eq!(
            other(runner("Which runner?", &["nextest", "cargo  test"])),
            all[0].options_key
        );
        let mut multi = runner("Which runner?", &["Cargo test", "Nextest"]);
        multi["multiSelect"] = json!(true);
        assert_ne!(other(multi), all[0].options_key);
        assert_ne!(
            other(runner("Which runner?", &["Cargo test", "Nextest", "Both"])),
            all[0].options_key
        );
        // An option's description counts for what is destructive.
        let mut risky = runner("Old fixtures?", &["Keep", "Clean up"]);
        risky["options"][1]["description"] = json!("Deletes tests/fixtures/old");
        assert!(
            asked(&card(json!([risky]))).unwrap()[0]
                .destructive
                .is_some()
        );
        // No options, one option, twice the same question: not a card to keep.
        assert!(asked(&card(json!([{ "question": "Why?" }]))).is_none());
        assert!(asked(&card(json!([runner("Sure?", &["Yes"])]))).is_none());
        let twice = json!([runner("A?", &["x", "y"]), runner("a", &["x", "y"])]);
        assert!(asked(&card(twice)).is_none());
        let mut bash = card(json!([runner("Which runner?", &["a", "b"])]));
        bash.name = "Bash".into();
        assert!(asked(&bash).is_none());
    }

    #[test]
    fn only_offered_labels_are_picks() {
        let labels: Vec<String> = ["Cargo test", "Nextest", "Both, in CI"]
            .iter()
            .map(|l| l.to_string())
            .collect();
        assert_eq!(picks("Nextest", &labels), Some(vec!["Nextest"]));
        assert_eq!(
            picks("Cargo test, Nextest", &labels),
            Some(vec!["Cargo test", "Nextest"])
        );
        assert_eq!(picks("Both, in CI", &labels), Some(vec!["Both, in CI"]));
        assert_eq!(
            picks("Cargo test, Both, in CI", &labels),
            Some(vec!["Cargo test", "Both, in CI"])
        );
        assert_eq!(picks("pytest", &labels), None);
        assert_eq!(picks("Nextest, and something typed", &labels), None);
        assert_eq!(picks("", &labels), None);
    }

    struct Fixture {
        d: std::sync::Arc<Daemon>,
        session: SessionId,
        _home: tempfile::TempDir,
        repo: PathBuf,
    }

    fn fixture(native: &str) -> Fixture {
        use styr_core::ids::{AgentKind, NativeSessionRef};
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let repo = repo.canonicalize().unwrap();
        let session = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, native), true)
            .unwrap();
        Fixture {
            d,
            session,
            _home: home,
            repo,
        }
    }

    fn decide(f: &Fixture, tool: &ToolInfo) -> Option<AutomaticDecision> {
        let g = f.d.lock();
        Daemon::saved_answer_decision(&g.store, &f.session, Some(&f.repo), tool, &answer_option())
            .unwrap()
    }

    fn keep(f: &Fixture, question: &str, labels: &[&str], picked: &[&str]) {
        let tool = card(json!([runner(question, labels)]));
        let q = &asked(&tool).unwrap()[0];
        f.d.lock()
            .store
            .save_answer(&StoredAnswer {
                id: 0,
                repo: f.repo.to_string_lossy().into_owned(),
                question_key: q.key.clone(),
                options_key: q.options_key.clone(),
                question: q.question.clone(),
                picks: picked
                    .iter()
                    .map(|p| normalize(p))
                    .collect::<Vec<_>>()
                    .join("\n"),
                answer: picked.join(", "),
                created_ms: 1,
            })
            .unwrap();
    }

    #[test]
    fn the_same_question_in_the_repo_is_answered_with_the_saved_choice() {
        let f = fixture("answers-same");
        keep(
            &f,
            "Which runner?",
            &["Cargo test", "Nextest"],
            &["Nextest"],
        );
        // Worded and ordered a little differently by the next helper.
        let again = card(json!([runner(
            "Which **runner**?",
            &["nextest", "Cargo test"]
        )]));
        let decision = decide(&f, &again).expect("answered");
        let PermissionOutcome::Selected { option, kind } = &decision.outcome else {
            panic!("not selected")
        };
        assert_eq!(*kind, OptionKind::Other);
        // The answer is this card's own question and label.
        let answers = styr_core::event::answers_of(option).unwrap();
        assert_eq!(answers["Which **runner**?"], "nextest");
        assert_eq!(
            decision.decided_by.kind,
            PermissionDecisionKind::SavedAnswer
        );
        assert_eq!(decision.decided_by.scope_name, "repo");
        assert_eq!(
            decision.notice,
            "Answered from your earlier choice: nextest"
        );
    }

    #[test]
    fn changed_options_other_repos_and_half_known_cards_still_ask() {
        let f = fixture("answers-ask");
        keep(
            &f,
            "Which runner?",
            &["Cargo test", "Nextest"],
            &["Nextest"],
        );
        let same = runner("Which runner?", &["Cargo test", "Nextest"]);
        assert!(decide(&f, &card(json!([same.clone()]))).is_some());
        // One more option, one renamed, or pick-any: asked again.
        for labels in [
            &["Cargo test", "Nextest", "Both"][..],
            &["Cargo test", "Nextest run"],
        ] {
            assert!(decide(&f, &card(json!([runner("Which runner?", labels)]))).is_none());
        }
        let mut multi = same.clone();
        multi["multiSelect"] = json!(true);
        assert!(decide(&f, &card(json!([multi]))).is_none());
        // A second question on the card that has no saved answer.
        let two = json!([same.clone(), runner("Tabs or spaces?", &["Tabs", "Spaces"])]);
        assert!(decide(&f, &card(two.clone())).is_none());
        keep(&f, "Tabs or spaces?", &["Tabs", "Spaces"], &["Spaces"]);
        let both = decide(&f, &card(two)).expect("both known");
        let PermissionOutcome::Selected { option, .. } = &both.outcome else {
            panic!()
        };
        let answers = styr_core::event::answers_of(option).unwrap();
        assert_eq!(answers["Which runner?"], "Nextest");
        assert_eq!(answers["Tabs or spaces?"], "Spaces");
        // Another repo.
        let other = f._home.path().join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        let g = f.d.lock();
        assert!(
            Daemon::saved_answer_decision(
                &g.store,
                &f.session,
                Some(&other),
                &card(json!([same])),
                &answer_option()
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn a_destructive_question_is_never_answered_even_if_one_was_saved() {
        let f = fixture("answers-risky");
        // As if an older build had kept it.
        keep(&f, "Push the branch when done?", &["Yes", "No"], &["Yes"]);
        let tool = card(json!([runner(
            "Push the branch when done?",
            &["Yes", "No"]
        )]));
        assert!(decide(&f, &tool).is_none());
    }

    #[test]
    fn pick_any_answers_keep_every_pick() {
        let f = fixture("answers-multi");
        let mut q = runner("Which checks?", &["Format", "Lint", "Tests"]);
        q["multiSelect"] = json!(true);
        let tool = card(json!([q]));
        let asked_q = &asked(&tool).unwrap()[0];
        f.d.lock()
            .store
            .save_answer(&StoredAnswer {
                id: 0,
                repo: f.repo.to_string_lossy().into_owned(),
                question_key: asked_q.key.clone(),
                options_key: asked_q.options_key.clone(),
                question: asked_q.question.clone(),
                picks: "tests\nformat".into(),
                answer: "Format, Tests".into(),
                created_ms: 1,
            })
            .unwrap();
        let decision = decide(&f, &tool).unwrap();
        let PermissionOutcome::Selected { option, .. } = &decision.outcome else {
            panic!()
        };
        assert_eq!(
            styr_core::event::answers_of(option).unwrap()["Which checks?"],
            "Format, Tests"
        );
    }

    #[test]
    fn a_linked_worktree_shares_its_repos_answers() {
        fn git(dir: &Path, args: &[&str]) -> bool {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_SYSTEM", "/dev/null")
                .output()
                .is_ok_and(|o| o.status.success())
        }
        let home = tempfile::tempdir().unwrap();
        let main = home.path().join("main");
        std::fs::create_dir_all(&main).unwrap();
        let ok = git(&main, &["init", "-q"])
            && git(
                &main,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.com",
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    "init",
                ],
            )
            && git(
                &main,
                &["worktree", "add", "-q", "../helper", "-b", "helper"],
            );
        assert!(ok, "git worktree setup");
        let main = main.canonicalize().unwrap();
        let helper = home.path().join("helper").canonicalize().unwrap();
        assert_eq!(answer_repo(&helper.join("src")), main);
        assert_eq!(answer_repo(&main), main);
    }
}
