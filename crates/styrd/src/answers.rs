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
//! typed answer, a yes/no confirmation, a question that reads as destructive or
//! outward (push, delete, install, email, …), and a question whose options (or
//! what they say they do) changed.
//!
//! What "Always" would keep is worked out when the request is asked, from the
//! checkout it was asked in, and kept only once the owner's answer to that
//! request is accepted (`AnswerAlways`).

use super::audit::{AuditEntry, AuditKind};
use super::{AutomaticDecision, Daemon, Inner, learn};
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
/// Saved answers per page for the app, and how much of a long text it lists.
const PAGE: usize = 100;
const LISTED_CHARS: usize = 300;

/// Words (and what they start: "pushed", "deleting", "installs") that make a
/// question the owner's to answer every time. Wording can't catch every such
/// question, so a yes/no confirmation is never kept either (`CONFIRMATIONS`).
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
    "email",
    "mail",
    "messag",
    "notif",
    "invit",
    "submit",
    "tweet",
    "announc",
    "forward",
    "broadcast",
    "charg",
    "transfer",
    "subscrib",
    "migrat",
    "commit",
    "comment",
];
/// The same, as whole words only.
const DESTRUCTIVE_WORDS: &[&str] = &[
    "rm",
    "sudo",
    "prod",
    "production",
    "buy",
    "pay",
    "post",
    "posts",
    "posting",
    "share",
    "sharing",
    "reply",
    "dm",
    "sms",
    "pr",
];
/// An option that starts like this says "do it" or "don't": the card asks leave
/// for an action, not which way the owner likes things. Never kept.
const CONFIRMATIONS: &[&str] = &[
    "yes", "no", "y", "n", "ok", "okay", "sure", "proceed", "continue", "confirm", "cancel",
    "abort", "approve", "allow", "deny", "go", "do", "don't", "dont", "stop",
];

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
    /// Pick-any or pick-one, and each option's normalized label and description,
    /// sorted: an option that says it does something else is another option.
    pub options_key: String,
    /// Why it is never kept or answered, if so ("things like ‘push’").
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
        let mut meanings = Vec::new();
        for (option, label) in options.iter().zip(&labels) {
            words.extend(labels_and_descriptions(option));
            let says = option
                .get("description")
                .and_then(|d| d.as_str())
                .map(normalize)
                .unwrap_or_default();
            meanings.push(if says.is_empty() {
                normalize(label)
            } else {
                format!("{}\t{says}", normalize(label))
            });
        }
        meanings.sort();
        let confirmation = keys.iter().any(|label| {
            label
                .split(|c: char| !(c.is_alphanumeric() || c == '\''))
                .next()
                .is_some_and(|first| CONFIRMATIONS.contains(&first))
        });
        out.push(Asked {
            destructive: words
                .iter()
                .find_map(|text| destructive(text))
                .map(|word| format!("things like ‘{word}’"))
                .or_else(|| confirmation.then(|| "yes/no confirmations".to_owned())),
            options_key: format!("{}\n{}", u8::from(multi), meanings.join("\n")),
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
    shortened(text, 120)
}

fn shortened(text: &str, chars: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(chars) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

/// What "Always for this repo" would keep for one open request, worked out when
/// it was asked from the checkout it was asked in.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    /// The repo it is kept for (the main checkout of a linked worktree).
    repo: String,
    /// An approval: the rule.
    rule: Option<AlwaysRuleOffer>,
    /// A question whose picked answer can be kept.
    answer: bool,
}

/// The filesystem half of `Pending`, found before the daemon's lock is taken.
/// `folder`: where the request was asked (the hook's cwd).
pub(crate) fn probe(folder: &Path, tool: &ToolInfo, options: &[PermissionOption]) -> Pending {
    let answer = is_question(tool, options)
        && asked(tool).is_some_and(|all| all.iter().all(|q| q.destructive.is_none()));
    Pending {
        repo: answer_repo(folder).to_string_lossy().into_owned(),
        rule: if is_question(tool, options) {
            None
        } else {
            rule_offer(tool, options, folder)
        },
        answer,
    }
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
    // "For this repo" is the main checkout and its linked worktrees, wherever it
    // was asked: helpers work in their own worktree.
    let repo = match learn::linked_worktree_of(&checkout) {
        Some((main, _)) => main,
        None => checkout,
    };
    let repo = repo.to_string_lossy().into_owned();
    let repo_name = learn::repo_name(&repo);
    Some(AlwaysRuleOffer {
        label: learn::label(&kind, &key, &repo_name),
        repo,
        repo_name,
        kind,
        key,
        worktrees: true,
    })
}

/// A saved answer for every question of a card.
struct Match {
    repo_name: String,
    /// The card's first question, as asked.
    first: String,
    answers: serde_json::Map<String, serde_json::Value>,
    in_words: String,
    /// The saved answers used.
    ids: Vec<i64>,
}

/// Remember what "Always" would keep for a request that now waits for the owner
/// (personal mode only). Called with the daemon locked; `probed` was found before.
pub(super) fn note_request(
    g: &mut Inner,
    session: &SessionId,
    request: &RequestId,
    probed: Option<Pending>,
) {
    // Requests answered since: nothing to keep for them any more.
    let store = &g.store;
    g.always
        .retain(|(s, r), _| !store.permission_resolved(s, r).unwrap_or(true));
    let Some(mut pending) = probed else {
        return;
    };
    if g.store.team_mode().ok() != Some(policy::Mode::Personal) {
        return;
    }
    if !learn::enabled(&g.store).unwrap_or(false) {
        pending.rule = None;
    }
    if pending.rule.is_some() || pending.answer {
        g.always.insert((session.clone(), request.clone()), pending);
    }
}

impl Daemon {
    /// What "Always for this repo" would do on an open request's card: the
    /// always-allow rule for an approval, or that a question's answer can be kept.
    /// From what was noted when the request was asked: no disk access here.
    pub(crate) fn always_offer(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<ServerMsg> {
        let g = self.lock();
        let pending = g
            .always
            .get(&(session.clone(), request.clone()))
            .filter(|_| {
                g.store.team_mode().ok() == Some(policy::Mode::Personal)
                    && !g
                        .store
                        .permission_resolved(session, request)
                        .unwrap_or(true)
            });
        Ok(ServerMsg::AlwaysOffer {
            session: session.clone(),
            request: request.clone(),
            rule: pending.and_then(|p| p.rule.clone()),
            answer: pending.is_some_and(|p| p.answer),
            repo_name: pending
                .filter(|p| p.answer)
                .map(|p| learn::repo_name(&p.repo)),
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

    /// One page for the app, newest first, long texts shortened.
    pub(crate) fn saved_answers_message(&self, before: Option<i64>) -> Result<ServerMsg> {
        let mut page = self.lock().store.saved_answers_page(before, PAGE + 1)?;
        let more = page.len() > PAGE;
        page.truncate(PAGE);
        let next = page.last().map(|last| last.id).filter(|_| more);
        Ok(ServerMsg::SavedAnswers {
            answers: page
                .into_iter()
                .map(|mut answer| {
                    answer.question = shortened(&answer.question, LISTED_CHARS);
                    answer.answer = shortened(&answer.answer, LISTED_CHARS);
                    answer_out(answer)
                })
                .collect(),
            next,
        })
    }

    /// After the owner's answer `option` to `request` was accepted with "Always
    /// for this repo" on: make the request's always-allow rule, or keep the
    /// answers to the questions in `picked` (those answered by picking offered
    /// options). For the repo the request was asked in.
    pub(crate) fn keep_always(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        picked: &[String],
    ) -> Result<()> {
        let Some((tool, options)) = self.permission_record(session, request)? else {
            bail!("no such request");
        };
        let pending = self
            .lock()
            .always
            .remove(&(session.clone(), request.clone()));
        let Some(pending) = pending else {
            bail!("Styrman has nothing to keep for that request. It was answered just this once.");
        };
        if let Some(rule) = &pending.rule {
            let allow = learn::allow_once(&options);
            ensure!(
                matches!(&allow, Some(PermissionOutcome::Selected { option: id, .. }) if id == option),
                "only an allow is kept for the repo"
            );
            return self.add_allow_rule(&rule.repo, &rule.kind, &rule.key, rule.worktrees);
        }
        ensure!(
            pending.answer && is_question(&tool, &options),
            "that request has nothing to keep"
        );
        let Some(given) = styr_core::event::answers_of(option) else {
            bail!("that is not an answer to a question");
        };
        let Some(questions) = asked(&tool) else {
            bail!("only a question with options to pick can be answered for you");
        };
        let mut g = self.lock();
        ensure!(
            g.store.team_mode()? == policy::Mode::Personal,
            "saved answers are for personal mode"
        );
        let repo = pending.repo;
        let repo_name = learn::repo_name(&repo);
        let mut kept = 0;
        let mut refused = None;
        for q in &questions {
            let Some(answer) = given.get(&q.question).and_then(|a| a.as_str()) else {
                continue;
            };
            if let Some(why) = &q.destructive {
                refused = Some(format!("Styrman asks every time about {why}"));
                continue;
            }
            // Typed in "Other" (even the same text as an option): not a pick.
            let picked_labels = picked
                .contains(&q.question)
                .then(|| picks(answer, &q.labels))
                .flatten();
            let Some(picked_labels) = picked_labels else {
                refused = Some("only a picked option can be kept, not a typed answer".into());
                continue;
            };
            let id = g.store.save_answer(&StoredAnswer {
                id: 0,
                repo: repo.clone(),
                question_key: q.key.clone(),
                options_key: q.options_key.clone(),
                question: q.question.clone(),
                picks: picked_labels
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

    /// "Undo" on a question answered from saved answers: forget exactly those
    /// (not one saved since, nor another repo's); their ids. The agent keeps the
    /// answer it got.
    pub(crate) fn undo_saved_answer(
        &self,
        session: &SessionId,
        request: &RequestId,
    ) -> Result<Vec<i64>> {
        let mut g = self.lock();
        let used = g
            .store
            .saved_answer_uses(session.as_str(), request.as_str())?;
        ensure!(
            !used.is_empty(),
            "that question wasn't answered from a saved answer"
        );
        let mut forgotten = Vec::new();
        for id in used {
            let Some(answer) = g.store.delete_saved_answer(id)? else {
                continue;
            };
            g.store.insert_audit(
                &AuditEntry::new(
                    AuditKind::AllowRule,
                    format!(
                        "saved answer {id} removed in {} (undo): {}",
                        learn::repo_name(&answer.repo),
                        one_line(&answer.question)
                    ),
                )
                .session(session.as_str()),
            )?;
            forgotten.push(id);
        }
        ensure!(
            !forgotten.is_empty(),
            "that saved answer is already forgotten or replaced"
        );
        Ok(forgotten)
    }

    /// A saved answer, with the same options, for every question on a card asked
    /// in `cwd` (else where the session last was).
    fn saved_answer_match(
        store: &Store,
        session: &SessionId,
        cwd: Option<&Path>,
        tool: &ToolInfo,
        options: &[PermissionOption],
    ) -> Result<Option<Match>> {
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
        let mut ids = Vec::new();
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
            ids.push(saved.id);
        }
        Ok(Some(Match {
            repo_name: learn::repo_name(&repo),
            first: questions[0].question.clone(),
            answers,
            in_words: one_line(&in_words.join("; ")),
            ids,
        }))
    }

    /// Which saved answers answered `request`, for its Undo. Called with the store
    /// locked, right after `saved_answer_decision` decided it.
    pub(crate) fn note_saved_answer_use(
        store: &Store,
        session: &SessionId,
        request: &RequestId,
        cwd: Option<&Path>,
        tool: &ToolInfo,
        options: &[PermissionOption],
    ) -> Result<()> {
        if let Some(found) = Self::saved_answer_match(store, session, cwd, tool, options)? {
            store.record_saved_answer_uses(session.as_str(), request.as_str(), &found.ids)?;
        }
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
        let Some(found) = Self::saved_answer_match(store, session, cwd, tool, options)? else {
            return Ok(None);
        };
        let Match {
            repo_name: name,
            first,
            answers,
            in_words,
            ..
        } = found;
        store.insert_audit(
            &AuditEntry::new(
                AuditKind::Answer,
                format!(
                    "answered from your saved answer in {name}: {} → {in_words}",
                    one_line(&first)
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
            "Email the report to the client?",
            "Post it in the channel?",
            "Open a PR for this?",
            "Notify the team?",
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
        // The same labels, one saying it does something else: other options.
        let described = |says: &str| {
            let mut q = runner("Which data?", &["Use existing", "Make new"]);
            q["options"][0]["description"] = json!(says);
            asked(&card(json!([q]))).unwrap()[0].options_key.clone()
        };
        assert_eq!(
            described("The staging fixture"),
            described("the  staging fixture.")
        );
        assert_ne!(
            described("The staging fixture"),
            described("The shared customer dataset")
        );
        // Leave for an action, whatever its wording, is asked every time.
        for labels in [
            &["Yes", "No"][..],
            &["Yes, go ahead", "Not yet"],
            &["Proceed", "Wait"],
            &["Do it", "Don't"],
        ] {
            let q = runner("Hand the report to the client?", labels);
            assert_eq!(
                asked(&card(json!([q]))).unwrap()[0].destructive.as_deref(),
                Some("yes/no confirmations"),
                "{labels:?}"
            );
        }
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
