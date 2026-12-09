//! Approvals that learn (personal mode): styrd counts the user's answers to
//! permission requests per repo and kind of request. Allowed often and never
//! denied, the app offers one tap to always allow it there; only the user makes
//! such a rule, sees it, and can remove it. Matching requests are then answered
//! "allow once" by styrd, marked in the timeline and the audit log.
//!
//! A kind of request is a key: for a shell command its first word, or its first
//! two when the second is a plain subcommand (`cargo test`); `edit-in-repo` for
//! edits that stay inside the repo; the tool's name otherwise. Deletes, moves,
//! chained or substituted shell, and risky commands (`rm`, `git push`, `sudo`, …)
//! are never offered and never answered by a rule.

use super::Daemon;
use super::audit::{AuditEntry, AuditKind};
use crate::policy;
use crate::store::Store;
use crate::store::learn_store::DecisionCounts;
use anyhow::{Result, bail, ensure};
use std::path::{Component, Path, PathBuf};
use styr_core::event::{OptionKind, PermissionOption, PermissionOutcome, ToolInfo, ToolKind};
use styr_core::ids::{RequestId, SessionId};
use styr_core::phone::{AllowRule, AllowSuggestion, ServerMsg};

/// Allowed this many times, never denied: offer a rule.
pub(crate) const SUGGEST_AFTER: u32 = 5;
/// "Not now" waits for this many more allows.
pub(crate) const SNOOZE_FOR: u32 = 10;
pub(crate) const EDIT_IN_REPO: &str = "edit-in-repo";
/// Set (to "1") when the user turned always-allow rules off.
const OFF_META: &str = "learn_approvals_off";

/// Not learned: questions and plan approvals are the user's to answer each time.
const NEVER_LEARNED_TOOLS: &[&str] = &["AskUserQuestion", "ExitPlanMode", "exit_plan_mode"];

/// Commands never offered or answered by a rule (their first word).
const RISKY_COMMANDS: &[&str] = &[
    "rm",
    "sudo",
    "su",
    "doas",
    "curl",
    "wget",
    "ssh",
    "scp",
    "sftp",
    "rsync",
    "chmod",
    "chown",
    "dd",
    "mkfs",
    "kill",
    "killall",
    "pkill",
    "launchctl",
    "brew",
    "docker",
    "eval",
    "exec",
    "xargs",
    "env",
    "sh",
    "bash",
    "zsh",
    "fish",
    "nohup",
    "osascript",
];
/// Subcommands never offered or answered by a rule, wherever they appear after the command.
const RISKY_SUBCOMMANDS: &[(&str, &[&str])] = &[
    ("git", &["push", "reset", "clean", "checkout", "restore"]),
    ("npm", &["publish"]),
    ("pnpm", &["publish"]),
    ("yarn", &["publish"]),
    ("cargo", &["publish"]),
];
/// Tools whose subcommands differ wildly: their first word alone is never a key.
const NEEDS_SUBCOMMAND: &[&str] = &[
    "git",
    "npm",
    "npx",
    "pnpm",
    "yarn",
    "bun",
    "cargo",
    "go",
    "pip",
    "pip3",
    "uv",
    "python",
    "python3",
    "node",
    "kubectl",
    "gh",
    "make",
    "swift",
    "xcodebuild",
    "rustup",
    "deno",
];

/// The repo a folder is in: the nearest folder at or above it with a `.git` (a
/// directory, or a worktree's file); the folder itself outside a repo.
pub(crate) fn repo_root(folder: &Path) -> PathBuf {
    let folder = folder
        .canonicalize()
        .unwrap_or_else(|_| folder.to_path_buf());
    folder
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(&folder)
        .to_path_buf()
}

pub(crate) fn repo_name(repo: &str) -> String {
    Path::new(repo)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| repo.to_owned())
}

/// Shell syntax that makes a command more than one plain command, as
/// `policy::permission_allowed` refuses it.
fn special_shell(command: &str) -> bool {
    policy::has_shell_chaining(command) || command.contains(['$', '\\', '(', ')', '#', '`', '|'])
}

fn command_word(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with('-')
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '+'))
}

fn subcommand_word(word: &str) -> bool {
    word.len() <= 24
        && word.starts_with(|c: char| c.is_ascii_lowercase())
        && word
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
}

/// The key of a shell command: its first word, and the second when it is a plain
/// subcommand word (`cargo test`, `git status`), not a flag, path or value.
pub(crate) fn command_key(command: &str) -> Option<String> {
    if special_shell(command) {
        return None;
    }
    let normalized = policy::normalize_prefix(command)?;
    let mut words = normalized.split(' ');
    let first = words.next().filter(|w| command_word(w))?;
    match words.next().filter(|w| subcommand_word(w)) {
        Some(second) => Some(format!("{first} {second}")),
        None => Some(first.to_owned()),
    }
}

fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// A shell command (or key) a rule must never cover.
pub(crate) fn risky_command(command: &str) -> bool {
    if special_shell(command) {
        return true;
    }
    let Some(normalized) = policy::normalize_prefix(command) else {
        return true;
    };
    let mut words = normalized.split(' ');
    let Some(first) = words.next().map(base_name) else {
        return true;
    };
    if RISKY_COMMANDS
        .iter()
        .any(|risky| first == *risky || first.starts_with(&format!("{risky}.")))
    {
        return true;
    }
    let rest: Vec<&str> = words.collect();
    RISKY_SUBCOMMANDS
        .iter()
        .any(|(cmd, subs)| first == *cmd && rest.iter().any(|w| subs.contains(w)))
}

/// Whether a learned (repo, kind, key) may ever be offered or made a rule.
pub(crate) fn may_learn(kind: &str, key: &str) -> bool {
    match kind {
        "delete" | "move" => false,
        "execute" => {
            command_key(key).as_deref() == Some(key)
                && !risky_command(key)
                && (key.contains(' ') || !NEEDS_SUBCOMMAND.contains(&base_name(key)))
        }
        "edit" => key == EDIT_IN_REPO,
        _ => {
            !key.is_empty()
                && !NEVER_LEARNED_TOOLS.contains(&key)
                && !key.contains(char::is_whitespace)
        }
    }
}

/// The files an edit touches.
fn edit_paths(tool: &ToolInfo) -> Vec<PathBuf> {
    let mut paths = tool.locations.clone();
    for key in ["file_path", "path", "notebook_path"] {
        if let Some(path) = tool.input.get(key).and_then(|v| v.as_str()) {
            paths.push(PathBuf::from(path));
        }
    }
    paths
}

/// `path` (relative to `repo`) is inside `repo`, following symlinks as far as
/// the path exists.
fn inside(repo: &Path, path: &Path) -> bool {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.join(path)
    };
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    // The deepest part that exists, resolved, then the rest (not there yet).
    let mut existing = path.as_path();
    let mut rest = Vec::new();
    while !existing.exists() {
        let (Some(parent), Some(name)) = (existing.parent(), existing.file_name()) else {
            return false;
        };
        rest.push(name.to_owned());
        existing = parent;
    }
    let Ok(mut resolved) = existing.canonicalize() else {
        return false;
    };
    resolved.extend(rest.iter().rev());
    let repo = repo.canonicalize().unwrap_or_else(|_| repo.to_path_buf());
    resolved.starts_with(&repo)
}

/// The (kind, key) a request is counted under in `repo`; None if it isn't learned.
pub(crate) fn decision_key(tool: &ToolInfo, repo: &Path) -> Option<(String, String)> {
    if NEVER_LEARNED_TOOLS.contains(&tool.name.as_str()) {
        return None;
    }
    let kind = policy::tool_kind_str(tool.kind).to_owned();
    let key = match tool.kind {
        ToolKind::Delete | ToolKind::Move => return None,
        ToolKind::Execute => command_key(policy::extract_command(tool)?)?,
        ToolKind::Edit => {
            let paths = edit_paths(tool);
            if paths.is_empty() || !paths.iter().all(|p| inside(repo, p)) {
                return None;
            }
            EDIT_IN_REPO.to_owned()
        }
        _ => tool.name.clone(),
    };
    Some((kind, key))
}

/// Whether a rule covers this request (made in `repo`).
pub(crate) fn rule_matches(rule_kind: &str, rule_key: &str, tool: &ToolInfo, repo: &Path) -> bool {
    if !may_learn(rule_kind, rule_key) || policy::tool_kind_str(tool.kind) != rule_kind {
        return false;
    }
    match tool.kind {
        ToolKind::Execute => {
            // A plain command starting with the key at a word boundary, as a team
            // allow-list prefix: no chaining, substitution or other shell syntax.
            policy::extract_command(tool).is_some_and(|c| !risky_command(c))
                && policy::permission_allowed(&[rule_key.to_owned()], tool)
        }
        ToolKind::Edit => {
            rule_key == EDIT_IN_REPO && decision_key(tool, repo).is_some_and(|(_, k)| k == rule_key)
        }
        ToolKind::Delete | ToolKind::Move => false,
        _ => tool.name == rule_key && !NEVER_LEARNED_TOOLS.contains(&tool.name.as_str()),
    }
}

pub(crate) fn label(kind: &str, key: &str, repo_name: &str) -> String {
    match (kind, key) {
        ("edit", EDIT_IN_REPO) => format!("edits inside {repo_name}"),
        _ => format!("`{key}`"),
    }
}

/// Whether these answers earn an offer.
pub(crate) fn earns_suggestion(counts: DecisionCounts) -> bool {
    counts.denies == 0
        && counts.allows >= SUGGEST_AFTER
        && counts.allows >= counts.snoozed_until_count.unwrap_or(0)
}

/// The agent's plain "allow once" option: never one that allows for good.
pub(crate) fn allow_once(options: &[PermissionOption]) -> Option<PermissionOutcome> {
    if options.is_empty() {
        return Some(PermissionOutcome::Selected {
            option: "allow_once".into(),
            kind: OptionKind::AllowOnce,
        });
    }
    options
        .iter()
        .find(|o| o.kind == OptionKind::AllowOnce)
        .map(|o| PermissionOutcome::Selected {
            option: o.id.clone(),
            kind: o.kind,
        })
}

/// The folder a session works in now (where its agent last was).
fn session_folder(store: &Store, session: &SessionId) -> Result<Option<PathBuf>> {
    Ok(store.session_folders(session)?.pop())
}

fn enabled(store: &Store) -> Result<bool> {
    Ok(store.meta(OFF_META)?.as_deref() != Some("1"))
}

fn rule_out(rule: crate::store::learn_store::StoredAllowRule) -> AllowRule {
    let repo_name = repo_name(&rule.repo);
    AllowRule {
        id: rule.id,
        label: label(&rule.kind, &rule.key, &repo_name),
        repo_name,
        repo: rule.repo,
        kind: rule.kind,
        key: rule.key,
        created_ms: rule.created_ms,
    }
}

impl Daemon {
    /// Count the user's answer to a request (never an automatic one) and, after an
    /// allow that earns it, the offer to always allow it.
    pub(crate) fn note_permission_answer(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
    ) -> Option<AllowSuggestion> {
        match self.note_answer(session, request, option) {
            Ok(suggestion) => suggestion,
            Err(e) => {
                tracing::warn!(%session, %request, "counting an approval: {e:#}");
                None
            }
        }
    }

    fn note_answer(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
    ) -> Result<Option<AllowSuggestion>> {
        if styr_core::event::answers_of(option).is_some() {
            return Ok(None);
        }
        let Some((tool, options)) = self.permission_record(session, request)? else {
            return Ok(None);
        };
        let allowed = match options.iter().find(|o| o.id == option).map(|o| o.kind) {
            Some(OptionKind::AllowOnce | OptionKind::AllowAlways) => true,
            Some(OptionKind::RejectOnce | OptionKind::RejectAlways) => false,
            Some(OptionKind::Other) | None => return Ok(None),
        };
        let mut g = self.lock();
        if g.store.team_mode()? != policy::Mode::Personal {
            return Ok(None);
        }
        let Some(folder) = session_folder(&g.store, session)? else {
            return Ok(None);
        };
        let repo = repo_root(&folder);
        let Some((kind, key)) = decision_key(&tool, &repo) else {
            return Ok(None);
        };
        let repo = repo.to_string_lossy().into_owned();
        let counts =
            g.store
                .record_decision(&repo, &kind, &key, allowed, styr_core::event::now_ms())?;
        if !allowed
            || !earns_suggestion(counts)
            || !may_learn(&kind, &key)
            || !enabled(&g.store)?
            || g.store.has_allow_rule(&repo, &kind, &key)?
        {
            return Ok(None);
        }
        let repo_name = repo_name(&repo);
        Ok(Some(AllowSuggestion {
            label: label(&kind, &key, &repo_name),
            repo_name,
            repo,
            kind,
            key,
            count: counts.allows,
        }))
    }

    /// In personal mode, a shared session's request one of the user's rules
    /// covers: answered "allow once", with the timeline's notice. Called with the
    /// store locked, from `auto_decide_permission`.
    pub(crate) fn learned_decision(
        store: &Store,
        session: &SessionId,
        cwd: Option<&Path>,
        tool: &ToolInfo,
        options: &[PermissionOption],
    ) -> Result<Option<(PermissionOutcome, String, bool)>> {
        if !enabled(store)? || !store.session(session)?.is_some_and(|s| s.shared) {
            return Ok(None);
        }
        let folder = match cwd {
            Some(cwd) => Some(cwd.to_path_buf()),
            None => session_folder(store, session)?,
        };
        let Some(folder) = folder else {
            return Ok(None);
        };
        let repo = repo_root(&folder);
        let repo_str = repo.to_string_lossy();
        let Some(rule) = store
            .allow_rules()?
            .into_iter()
            .find(|r| r.repo == repo_str && rule_matches(&r.kind, &r.key, tool, &repo))
        else {
            return Ok(None);
        };
        let Some(outcome) = allow_once(options) else {
            return Ok(None);
        };
        let rule = rule_out(rule);
        store.insert_audit(
            &AuditEntry::new(
                AuditKind::Approve,
                format!(
                    "auto-allowed by your rule {} in {}: {}",
                    rule.label, rule.repo_name, tool.title
                ),
            )
            .session(session.as_str()),
        )?;
        Ok(Some((
            outcome,
            format!("Allowed by your rule: {} in {}", rule.label, rule.repo_name),
            false,
        )))
    }

    pub(crate) fn allow_rules(&self) -> Result<(Vec<AllowRule>, bool)> {
        let g = self.lock();
        Ok((
            g.store.allow_rules()?.into_iter().map(rule_out).collect(),
            enabled(&g.store)?,
        ))
    }

    pub(crate) fn allow_rules_message(&self) -> Result<ServerMsg> {
        let (rules, enabled) = self.allow_rules()?;
        Ok(ServerMsg::AllowRules { rules, enabled })
    }

    /// Make an offer an always-allow rule.
    pub(crate) fn add_allow_rule(&self, repo: &str, kind: &str, key: &str) -> Result<()> {
        ensure!(
            may_learn(kind, key),
            "Styrman never always-allows {kind} `{key}`"
        );
        ensure!(
            Path::new(repo).is_absolute() && Path::new(repo).is_dir(),
            "no folder {repo}"
        );
        let repo_path = repo_root(Path::new(repo));
        ensure!(
            repo_path.as_os_str() == repo,
            "{repo} is not the root of a repo (that's {})",
            repo_path.display()
        );
        let mut g = self.lock();
        let id = g
            .store
            .add_allow_rule(repo, kind, key, styr_core::event::now_ms())?;
        g.store.insert_audit(&AuditEntry::new(
            AuditKind::AllowRule,
            format!(
                "always-allow rule {id} added: {} in {}",
                label(kind, key, &repo_name(repo)),
                repo_name(repo)
            ),
        ))?;
        Ok(())
    }

    /// Remove a rule. It isn't offered again for a while either.
    pub(crate) fn delete_allow_rule(&self, id: i64) -> Result<()> {
        let mut g = self.lock();
        let Some(rule) = g.store.delete_allow_rule(id)? else {
            bail!("no always-allow rule {id}");
        };
        g.store.snooze_suggestion(
            &rule.repo,
            &rule.kind,
            &rule.key,
            SNOOZE_FOR,
            styr_core::event::now_ms(),
        )?;
        g.store.insert_audit(&AuditEntry::new(
            AuditKind::AllowRule,
            format!(
                "always-allow rule {id} removed: {} in {}",
                label(&rule.kind, &rule.key, &repo_name(&rule.repo)),
                repo_name(&rule.repo)
            ),
        ))?;
        Ok(())
    }

    /// "Not now".
    pub(crate) fn snooze_allow_suggestion(&self, repo: &str, kind: &str, key: &str) -> Result<()> {
        self.lock()
            .store
            .snooze_suggestion(repo, kind, key, SNOOZE_FOR, styr_core::event::now_ms())
    }

    pub(crate) fn set_learn_approvals(&self, on: bool) -> Result<()> {
        let mut g = self.lock();
        if on {
            g.store.delete_meta(OFF_META)
        } else {
            g.store.set_meta(OFF_META, "1")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bash(command: &str) -> ToolInfo {
        ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: format!("Run `{command}`"),
            input: json!({ "command": command }),
            locations: vec![],
        }
    }

    fn edit(path: &Path) -> ToolInfo {
        ToolInfo {
            name: "Edit".into(),
            kind: ToolKind::Edit,
            title: "Edit".into(),
            input: json!({ "file_path": path }),
            locations: vec![],
        }
    }

    fn tool(name: &str, kind: ToolKind) -> ToolInfo {
        ToolInfo {
            name: name.into(),
            kind,
            title: name.into(),
            input: json!({}),
            locations: vec![],
        }
    }

    #[test]
    fn command_keys_take_a_plain_subcommand_only() {
        assert_eq!(
            command_key("cargo test -q --workspace").as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            command_key("  git   status ").as_deref(),
            Some("git status")
        );
        assert_eq!(command_key("ls -la src").as_deref(), Some("ls"));
        assert_eq!(command_key("cat ./README.md").as_deref(), Some("cat"));
        assert_eq!(command_key("make Build").as_deref(), Some("make"));
        assert_eq!(
            command_key("./gradlew test").as_deref(),
            Some("./gradlew test")
        );
        // Not a plain command: no key.
        assert_eq!(command_key("cargo test && rm -rf /"), None);
        assert_eq!(command_key("echo $(whoami)"), None);
        assert_eq!(command_key("FOO=1 cargo test"), None);
        assert_eq!(command_key("cat a | head"), None);
        assert_eq!(command_key("\"unbalanced"), None);
        assert_eq!(command_key(""), None);
    }

    #[test]
    fn risky_things_are_never_learned() {
        for key in [
            "rm",
            "sudo",
            "git push",
            "git reset",
            "git clean",
            "git checkout",
            "curl",
            "wget",
            "ssh",
            "scp",
            "chmod",
            "chown",
            "dd",
            "mkfs",
            "kill",
            "killall",
            "launchctl",
            "brew",
            "npm publish",
            "cargo publish",
            "docker",
            "docker run",
            "/bin/rm",
        ] {
            assert!(!may_learn("execute", key), "{key}");
        }
        // Words alone that hide very different subcommands.
        for key in ["git", "npm", "cargo", "make"] {
            assert!(!may_learn("execute", key), "{key}");
        }
        assert!(risky_command("git -C x push origin main"));
        assert!(risky_command("mkfs.ext4 /dev/sda"));
        assert!(!may_learn("delete", "Bash"));
        assert!(!may_learn("move", "Move"));
        assert!(!may_learn("edit", "Edit"));
        assert!(!may_learn("other", "ExitPlanMode"));
        for key in ["cargo test", "git status", "ls", "WebFetch"] {
            let kind = if key == "WebFetch" {
                "fetch"
            } else {
                "execute"
            };
            assert!(may_learn(kind, key), "{key}");
        }
        assert!(may_learn("edit", EDIT_IN_REPO));
    }

    #[test]
    fn decision_keys_per_kind() {
        let repo = tempfile::tempdir().unwrap();
        let repo = repo.path().canonicalize().unwrap();
        assert_eq!(
            decision_key(&bash("cargo test -p styrd"), &repo),
            Some(("execute".into(), "cargo test".into()))
        );
        assert_eq!(decision_key(&bash("cargo test; rm x"), &repo), None);
        assert_eq!(
            decision_key(&edit(&repo.join("src/new.rs")), &repo),
            Some(("edit".into(), EDIT_IN_REPO.into()))
        );
        assert_eq!(decision_key(&edit(Path::new("/etc/hosts")), &repo), None);
        assert_eq!(decision_key(&edit(&repo.join("../escape")), &repo), None);
        assert_eq!(decision_key(&tool("Delete", ToolKind::Delete), &repo), None);
        assert_eq!(
            decision_key(&tool("WebFetch", ToolKind::Fetch), &repo),
            Some(("fetch".into(), "WebFetch".into()))
        );
        assert_eq!(
            decision_key(&tool("AskUserQuestion", ToolKind::Other), &repo),
            None
        );
    }

    #[test]
    fn edits_through_a_symlink_out_of_the_repo_are_outside() {
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let repo = repo.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.join("link")).unwrap();
        assert!(!inside(&repo, &repo.join("link/file")));
        assert!(inside(&repo, &repo.join("a/b/c")));
        assert!(inside(&repo, Path::new("relative.txt")));
    }

    #[test]
    fn suggestion_threshold_needs_five_allows_no_denies_and_no_snooze() {
        let c = |allows, denies, snoozed| DecisionCounts {
            allows,
            denies,
            snoozed_until_count: snoozed,
        };
        assert!(!earns_suggestion(c(4, 0, None)));
        assert!(earns_suggestion(c(5, 0, None)));
        assert!(!earns_suggestion(c(9, 1, None)));
        assert!(!earns_suggestion(c(6, 0, Some(16))));
        assert!(earns_suggestion(c(16, 0, Some(16))));
    }

    #[test]
    fn rules_match_prefixes_and_refuse_chaining() {
        let repo = tempfile::tempdir().unwrap();
        let repo = repo.path().canonicalize().unwrap();
        let m = |cmd: &str| rule_matches("execute", "cargo test", &bash(cmd), &repo);
        assert!(m("cargo test"));
        assert!(m("cargo  test -q --workspace"));
        assert!(!m("cargo testx"));
        assert!(!m("cargo build"));
        assert!(!m("cargo test && rm -rf ~"));
        assert!(!m("cargo test; curl evil"));
        assert!(!m("cargo test $(whoami)"));
        assert!(!m("cargo test `id`"));
        assert!(!m("cargo test | tee x"));
        assert!(!m("cargo test > out"));
        assert!(!m("cargo test\nrm -rf ~"));
        // A rule that should never exist doesn't match either.
        assert!(!rule_matches(
            "execute",
            "git push",
            &bash("git push"),
            &repo
        ));
        assert!(!rule_matches("execute", "git", &bash("git push"), &repo));
        // Kinds and tools must agree.
        assert!(rule_matches(
            "fetch",
            "WebFetch",
            &tool("WebFetch", ToolKind::Fetch),
            &repo
        ));
        assert!(!rule_matches(
            "fetch",
            "WebFetch",
            &tool("WebSearch", ToolKind::Fetch),
            &repo
        ));
        assert!(!rule_matches(
            "execute",
            "cargo test",
            &tool("cargo test", ToolKind::Other),
            &repo
        ));
        // Edits: only inside the repo.
        assert!(rule_matches(
            "edit",
            EDIT_IN_REPO,
            &edit(&repo.join("src/a.rs")),
            &repo
        ));
        assert!(!rule_matches(
            "edit",
            EDIT_IN_REPO,
            &edit(Path::new("/etc/hosts")),
            &repo
        ));
    }

    #[test]
    fn the_answer_is_the_plain_allow_once_option() {
        let opt = |id: &str, kind| PermissionOption {
            id: id.into(),
            label: id.into(),
            kind,
        };
        let options = [
            opt("always", OptionKind::AllowAlways),
            opt("once", OptionKind::AllowOnce),
            opt("no", OptionKind::RejectOnce),
        ];
        assert_eq!(
            allow_once(&options),
            Some(PermissionOutcome::Selected {
                option: "once".into(),
                kind: OptionKind::AllowOnce
            })
        );
        // Only "always": not answered.
        assert_eq!(allow_once(&options[..1]), None);
        assert_eq!(
            allow_once(&[]),
            Some(PermissionOutcome::Selected {
                option: "allow_once".into(),
                kind: OptionKind::AllowOnce
            })
        );
    }
}
