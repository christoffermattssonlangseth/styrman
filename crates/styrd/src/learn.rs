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

use super::audit::{AuditEntry, AuditKind};
use super::{AutomaticDecision, Daemon};
use crate::policy;
use crate::store::Store;
use crate::store::learn_store::DecisionCounts;
use anyhow::{Result, bail, ensure};
use std::path::{Component, Path, PathBuf};
use styr_core::event::{
    OptionKind, PermissionDecision, PermissionDecisionDestination, PermissionDecisionKind,
    PermissionDecisionScope, PermissionOption, PermissionOutcome, ToolInfo, ToolKind,
};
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
    "sed",
    // Interpreters that run any code they're given, and macOS `open` (runs apps).
    "perl",
    "ruby",
    "php",
    "lua",
    "awk",
    "gawk",
    "mawk",
    "nawk",
    "tclsh",
    "pwsh",
    "powershell",
    "open",
];
/// Subcommands and flags never offered or answered by a rule, wherever they
/// appear after the command.
const RISKY_SUBCOMMANDS: &[(&str, &[&str])] = &[
    ("git", &["push", "reset", "clean", "checkout", "restore"]),
    // find deletes, runs commands, or writes files with these.
    (
        "find",
        &[
            "-delete", "-exec", "-execdir", "-ok", "-okdir", "-fprint", "-fprint0", "-fprintf",
            "-fls",
        ],
    ),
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

/// Verify both links between the checkout and its Git worktree metadata.
pub(crate) fn linked_worktree_of(checkout: &Path) -> Option<(PathBuf, String)> {
    let gitfile = checkout.canonicalize().ok()?.join(".git");
    if !gitfile.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let contents = std::fs::read_to_string(&gitfile).ok()?;
    let gitdir = gitfile
        .parent()?
        .join(
            contents
                .strip_prefix("gitdir: ")?
                .trim_end_matches(['\r', '\n']),
        )
        .canonicalize()
        .ok()?;
    let worktrees = gitdir.parent()?;
    let main_git = worktrees.parent()?;
    if !gitdir.is_dir()
        || worktrees.file_name()? != "worktrees"
        || main_git.file_name()? != ".git"
        || !main_git.is_dir()
    {
        return None;
    }
    let resolve_link = |name| {
        let link = gitdir.join(name);
        if !link.metadata().ok()?.is_file() {
            return None;
        }
        let target = std::fs::read_to_string(link).ok()?;
        gitdir
            .join(target.trim_end_matches(['\r', '\n']))
            .canonicalize()
            .ok()
    };
    if resolve_link("commondir")? != main_git || resolve_link("gitdir")? != gitfile {
        return None;
    }
    // A bare repository can itself be named ".git".
    let config_file = main_git.join("config");
    if config_file.is_file()
        && let Ok(config) = std::fs::read_to_string(config_file)
    {
        let mut core = false;
        for line in config
            .lines()
            .map(|line| line.split(['#', ';']).next().unwrap_or("").trim())
        {
            if line.starts_with('[') {
                core = line.eq_ignore_ascii_case("[core]");
            } else if core {
                let (key, value) = line.split_once('=').unwrap_or((line, "true"));
                if key.trim_end().eq_ignore_ascii_case("bare")
                    && !matches!(
                        value.trim().trim_matches('"').to_ascii_lowercase().as_str(),
                        "false" | "no" | "off" | "0" | ""
                    )
                {
                    return None;
                }
            }
        }
    }
    Some((
        main_git.parent()?.to_path_buf(),
        gitdir.file_name()?.to_string_lossy().into_owned(),
    ))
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
    if first == "sed" && rest.iter().any(|w| sed_in_place(w)) {
        return true;
    }
    RISKY_SUBCOMMANDS
        .iter()
        .any(|(cmd, subs)| first == *cmd && rest.iter().any(|w| subs.contains(w)))
}

/// Shells, which run whatever `-c` gives them.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "fish", "dash", "ksh", "csh", "tcsh"];

/// The same judgement on a command already split into (unquoted) words, looking
/// at every word, not only the first: a risky program, a risky subcommand or
/// flag anywhere after it (`find . '-exec' …`), `sed` in place, a shell given
/// `-c` anywhere (`xargs sh -c`).
/// Programs that run the command after them (`nice cargo test`): what they
/// run is what's judged. Each with its options that take a separate value.
const WRAPPERS: &[(&str, &[&str])] = &[
    ("nice", &["-n"]),
    ("timeout", &["-s", "-k", "--signal", "--kill-after"]),
    ("time", &[]),
    ("caffeinate", &["-t", "-w"]),
    ("stdbuf", &["-i", "-o", "-e"]),
    (
        "env",
        &["-u", "-C", "-S", "--unset", "--chdir", "--split-string"],
    ),
    ("command", &[]),
    ("exec", &["-a"]),
    ("nohup", &[]),
    ("ionice", &["-c", "-n"]),
    ("chrt", &[]),
    ("taskpolicy", &["-c", "-d", "-g", "-t", "-l"]),
];

/// How many leading words are wrappers (and their options, `NAME=value`
/// assignments, `timeout`'s duration) before the program they run.
pub(crate) fn skip_wrappers(words: &[&str]) -> usize {
    let mut i = 0;
    loop {
        let Some(w) = words.get(i) else { return i };
        // `NAME=value` before a command.
        if w.split_once('=').is_some_and(|(k, _)| {
            !k.is_empty()
                && !k.starts_with('-')
                && k.chars().all(|c| c.is_alphanumeric() || c == '_')
        }) {
            i += 1;
            continue;
        }
        let b = base_name(w);
        let Some((name, valued)) = WRAPPERS.iter().find(|(n, _)| *n == b) else {
            return i;
        };
        i += 1;
        while let Some(o) = words.get(i) {
            if o.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty()
                    && !k.starts_with('-')
                    && k.chars().all(|c| c.is_alphanumeric() || c == '_')
            }) {
                i += 1;
                continue;
            }
            if !o.starts_with('-') || *o == "-" || *o == "--" {
                if *o == "--" {
                    i += 1;
                }
                break;
            }
            let flag = o.split_once('=').map_or(*o, |(f, _)| f);
            i += if valued.contains(&flag) && !o.contains('=') {
                2
            } else {
                1
            };
        }
        // `timeout 60 cargo test`, `chrt 10 make`: a number before the command.
        if matches!(*name, "timeout" | "chrt")
            && words
                .get(i)
                .is_some_and(|d| d.starts_with(|c: char| c.is_ascii_digit()))
        {
            i += 1;
        }
    }
}

pub(crate) fn risky_words(words: &[&str]) -> Option<String> {
    // Risky wrappers themselves (`env`, `exec`, `nohup`) are refused below as the
    // first word; the others are looked through.
    if let Some(why) = risky_words_at(words) {
        return Some(why);
    }
    let start = skip_wrappers(words);
    if start > 0 && start < words.len() {
        return risky_words_at(&words[start..]);
    }
    None
}

fn risky_words_at(words: &[&str]) -> Option<String> {
    let first = base_name(words.first()?);
    if RISKY_COMMANDS
        .iter()
        .any(|risky| first == *risky || first.starts_with(&format!("{risky}.")))
    {
        return Some(format!("`{first}` is never allowed unattended"));
    }
    let rest = &words[1..];
    for (cmd, subs) in RISKY_SUBCOMMANDS {
        if first == *cmd
            && let Some(w) = rest.iter().find(|w| subs.contains(w))
        {
            return Some(format!("`{first} {w}` is never allowed unattended"));
        }
    }
    if first == "sed" && rest.iter().any(|w| sed_in_place(w)) {
        return Some("`sed` editing files in place".into());
    }
    for (i, w) in words.iter().enumerate() {
        let b = base_name(w);
        if SHELLS.contains(&b)
            && words[i + 1..].iter().any(|f| {
                f.strip_prefix('-')
                    .is_some_and(|fl| !fl.starts_with('-') && fl.contains('c'))
            })
        {
            return Some(format!("`{b} -c` runs code given inline; refused at night"));
        }
    }
    None
}

/// `sed` editing files in place: `-i`, `-i.bak`, `-i''`, `--in-place[=…]`, or
/// `-i` among combined short flags (`-Ei`, `-ni`).
fn sed_in_place(word: &str) -> bool {
    let word = word.trim_matches(['\'', '"']);
    if word == "--in-place" || word.starts_with("--in-place=") {
        return true;
    }
    word.strip_prefix('-')
        .filter(|flags| !flags.starts_with('-'))
        .is_some_and(|flags| {
            flags.starts_with('i')
                || flags
                    .chars()
                    .take_while(|c| c.is_ascii_alphabetic())
                    .any(|c| c == 'i')
        })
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
        // By tool name, and only for paths inside the repo (see `decision_key`).
        "read" | "search" => {
            !key.is_empty()
                && !NEVER_LEARNED_TOOLS.contains(&key)
                && !key.contains(char::is_whitespace)
        }
        // Fetch, MCP, think and other tools reach outside the repo, or say
        // nothing of where: never learned.
        _ => false,
    }
}

/// The files and folders a request names: its locations and path arguments.
/// None when one of them can't be judged (`~`, `$HOME`: the shell's, not ours).
pub(crate) fn tool_paths(tool: &ToolInfo) -> Option<Vec<PathBuf>> {
    let mut paths = tool.locations.clone();
    for key in [
        "file_path",
        "path",
        "notebook_path",
        "dir_path",
        "directory",
    ] {
        if let Some(path) = tool.input.get(key).and_then(|v| v.as_str()) {
            paths.push(PathBuf::from(path));
        }
    }
    if let Some(list) = tool.input.get("paths").and_then(|v| v.as_array()) {
        for path in list {
            paths.push(PathBuf::from(path.as_str()?));
        }
    }
    // A glob pattern that names a folder (`/etc/**/*.conf`, `../x/*`): its
    // literal part. A plain pattern (`**/*.rs`, a grep regex) stays in the folder.
    if let Some(pattern) = tool.input.get("pattern").and_then(|v| v.as_str())
        && (pattern.starts_with(['/', '~', '$']) || pattern.contains(".."))
    {
        let literal: PathBuf = Path::new(pattern)
            .components()
            .take_while(|c| {
                !c.as_os_str()
                    .to_string_lossy()
                    .contains(['*', '?', '[', '{'])
            })
            .collect();
        paths.push(if literal.as_os_str().is_empty() {
            PathBuf::from(pattern)
        } else {
            literal
        });
    }
    let unjudgeable = |p: &PathBuf| {
        let s = p.to_string_lossy();
        s.starts_with('~') || s.contains('$')
    };
    (!paths.iter().any(unjudgeable)).then_some(paths)
}

/// `path` (relative to `repo`) is inside `repo`, following symlinks: every
/// symlink on the way (dangling or not) must point inside `repo` too.
pub(crate) fn inside(repo: &Path, path: &Path) -> bool {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.join(path)
    };
    if path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    let (Some(repo_r), Some(at)) = (resolve(repo), resolve(&path)) else {
        return false;
    };
    at.starts_with(&repo_r)
}

/// As `inside`, for a path that may have `..` in it: resolved as the system
/// would (each `..` from where the path really is at that point).
pub(crate) fn really_inside(repo: &Path, path: &Path) -> bool {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo.join(path)
    };
    let (Some(repo_r), Some(at)) = (resolve(repo), resolve(&path)) else {
        return false;
    };
    at.starts_with(&repo_r)
}

/// Where `path` really is: every symlink on the way followed where it points
/// (its target read component by component, `..` taken from where the link
/// really is, never folded as text), dangling ones too; the part that doesn't
/// exist yet appended as written. None: a loop, or too many links.
pub(crate) fn resolve(path: &Path) -> Option<PathBuf> {
    use std::collections::VecDeque;
    if !path.is_absolute() {
        return None;
    }
    let mut todo: VecDeque<std::ffi::OsString> = VecDeque::new();
    let push_front = |todo: &mut VecDeque<std::ffi::OsString>, p: &Path| {
        for c in p.components().rev() {
            match c {
                Component::RootDir => todo.push_front("/".into()),
                Component::CurDir => {}
                Component::ParentDir => todo.push_front("..".into()),
                Component::Normal(n) => todo.push_front(n.to_owned()),
                Component::Prefix(_) => {}
            }
        }
    };
    push_front(&mut todo, path);
    let mut cur = PathBuf::from("/");
    let mut links = 0;
    let mut missing = false;
    while let Some(c) = todo.pop_front() {
        if c == "/" {
            cur = PathBuf::from("/");
            missing = false;
            continue;
        }
        if c == ".." {
            // `cur` is resolved, so its parent is the real one.
            cur.pop();
            missing = std::fs::symlink_metadata(&cur).is_err();
            continue;
        }
        let next = cur.join(&c);
        if missing {
            cur = next;
            continue;
        }
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                links += 1;
                if links > 40 {
                    return None;
                }
                let target = std::fs::read_link(&next).ok()?;
                // Relative targets start from the link's folder (`cur`, resolved).
                push_front(&mut todo, &target);
            }
            Ok(_) => cur = next,
            Err(_) => {
                missing = true;
                cur = next;
            }
        }
    }
    Some(cur)
}

/// Tools whose first word alone covers too much to be a rule or an allow entry.
pub(crate) fn needs_subcommand(word: &str) -> bool {
    NEEDS_SUBCOMMAND.contains(&base_name(word))
}

/// The (kind, key) a request is counted under in `repo`; None if it isn't learned.
pub(crate) fn decision_key(tool: &ToolInfo, repo: &Path) -> Option<(String, String)> {
    if NEVER_LEARNED_TOOLS.contains(&tool.name.as_str()) {
        return None;
    }
    let kind = policy::tool_kind_str(tool.kind).to_owned();
    let key = match tool.kind {
        ToolKind::Delete | ToolKind::Move => return None,
        // A risky use (`find . -delete`) doesn't count toward offering `find`.
        ToolKind::Execute => {
            let command = policy::extract_command(tool)?;
            if risky_command(command) {
                return None;
            }
            command_key(command)?
        }
        ToolKind::Edit => {
            let paths = tool_paths(tool)?;
            if paths.is_empty() || !paths.iter().all(|p| inside(repo, p)) {
                return None;
            }
            EDIT_IN_REPO.to_owned()
        }
        // Reads need a path; a search without one searches where the agent
        // works, which counts as the repo.
        ToolKind::Read | ToolKind::Search => {
            let paths = tool_paths(tool)?;
            if (paths.is_empty() && tool.kind == ToolKind::Read)
                || !paths.iter().all(|p| inside(repo, p))
            {
                return None;
            }
            tool.name.clone()
        }
        ToolKind::Fetch | ToolKind::Mcp | ToolKind::Think | ToolKind::Other => return None,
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
        // The same paths-inside-the-repo condition as when it was learned.
        ToolKind::Edit | ToolKind::Read | ToolKind::Search => {
            decision_key(tool, repo).is_some_and(|(_, k)| k == rule_key)
        }
        _ => false,
    }
}

pub(crate) fn label(kind: &str, key: &str, repo_name: &str) -> String {
    match (kind, key) {
        ("edit", EDIT_IN_REPO) => format!("edits inside {repo_name}"),
        _ => format!("`{key}`"),
    }
}

pub(crate) fn learned_explanation(
    kind: &str,
    key: &str,
    repo: &str,
    scope: String,
) -> PermissionDecision {
    let rule = label(kind, key, repo);
    let rule = rule.trim_matches('`');
    PermissionDecision {
        kind: PermissionDecisionKind::LearnedApproval,
        text: format!("Allowed by your rule ‘{rule}’"),
        scope: PermissionDecisionScope::Repo,
        scope_name: scope,
        workspace_id: None,
        change_at: "Settings › Notes & rules › Always allow".into(),
        changed_by: "the Mac owner".into(),
        destination: Some(PermissionDecisionDestination::AlwaysAllow),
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
    options
        .iter()
        .find(|o| o.kind == OptionKind::AllowOnce && !crate::terminals::is_fallback_key(&o.id))
        .map(|o| PermissionOutcome::Selected {
            option: o.id.clone(),
            kind: o.kind,
        })
}

/// The folder a session works in now (where its agent last was).
pub(crate) fn session_folder(store: &Store, session: &SessionId) -> Result<Option<PathBuf>> {
    Ok(store.session_folders(session)?.pop())
}

pub(crate) fn enabled(store: &Store) -> Result<bool> {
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
        worktrees: rule.worktrees,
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
        if tool.name == super::briefs::RESERVE_TOOL || crate::terminals::is_fallback_key(option) {
            return Ok(None);
        }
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
    /// store locked, after `auto_decide_permission` checks effective sharing.
    pub(crate) fn learned_decision(
        store: &Store,
        session: &SessionId,
        cwd: Option<&Path>,
        tool: &ToolInfo,
        options: &[PermissionOption],
    ) -> Result<Option<AutomaticDecision>> {
        if !enabled(store)? {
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
        let rules = store.allow_rules()?;
        let exact = rules
            .iter()
            .find(|r| r.repo == repo_str && rule_matches(&r.kind, &r.key, tool, &repo));
        let (rule, worktree) = if let Some(rule) = exact {
            (rule, None)
        } else {
            if !rules.iter().any(|r| r.worktrees) {
                return Ok(None);
            }
            let Some((main, name)) = linked_worktree_of(&repo) else {
                return Ok(None);
            };
            let Some(rule) = rules.iter().find(|r| {
                r.worktrees
                    && Path::new(&r.repo) == main
                    && rule_matches(&r.kind, &r.key, tool, &repo)
            }) else {
                return Ok(None);
            };
            (rule, Some(name))
        };
        let Some(outcome) = allow_once(options) else {
            return Ok(None);
        };
        let name = repo_name(&rule.repo);
        let label = label(&rule.kind, &rule.key, &name);
        let scope = match worktree {
            Some(worktree) => format!("{name} (worktree {worktree})"),
            None => name.clone(),
        };
        store.insert_audit(
            &AuditEntry::new(
                AuditKind::Approve,
                format!(
                    "auto-allowed by your rule {label} in {scope}: {}",
                    tool.title
                ),
            )
            .session(session.as_str()),
        )?;
        Ok(Some(AutomaticDecision {
            outcome,
            notice: format!("Allowed by your rule: {label} in {scope}"),
            warning: false,
            decided_by: learned_explanation(&rule.kind, &rule.key, &name, scope),
        }))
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
    pub(crate) fn add_allow_rule(
        &self,
        repo: &str,
        kind: &str,
        key: &str,
        worktrees: bool,
    ) -> Result<()> {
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
            .add_allow_rule(repo, kind, key, styr_core::event::now_ms(), worktrees)?;
        g.store.insert_audit(&AuditEntry::new(
            AuditKind::AllowRule,
            format!(
                "always-allow rule {id} added: {} in {}{}",
                label(kind, key, &repo_name(repo)),
                repo_name(repo),
                if worktrees {
                    ", linked worktrees on"
                } else {
                    ""
                }
            ),
        ))?;
        Ok(())
    }

    pub(crate) fn set_allow_rule_worktrees(&self, id: i64, on: bool) -> Result<()> {
        let mut g = self.lock();
        ensure!(
            g.store.set_allow_rule_worktrees(id, on)?,
            "no always-allow rule {id}"
        );
        if let Some(rule) = g
            .store
            .allow_rules()?
            .into_iter()
            .find(|rule| rule.id == id)
        {
            g.store.insert_audit(&AuditEntry::new(
                AuditKind::AllowRule,
                format!(
                    "always-allow rule {id}: {} in {}, linked worktrees {}",
                    label(&rule.kind, &rule.key, &repo_name(&rule.repo)),
                    repo_name(&rule.repo),
                    if on { "on" } else { "off" }
                ),
            ))?;
        }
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
    fn personal_allow_rules_can_cover_verified_linked_worktrees() {
        use std::{fs, process::Command};
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;

        fn git(dir: &Path, args: &[&str]) {
            let out = Command::new("git")
                .current_dir(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "protocol.file.allow=always",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("repo");
        let other = base.join("other");
        for repo in [&root, &other] {
            fs::create_dir(repo).unwrap();
            git(repo, &["init", "-q"]);
            fs::write(repo.join("tracked.txt"), "test\n").unwrap();
            git(repo, &["add", "tracked.txt"]);
            git(repo, &["commit", "-qm", "Initial"]);
        }
        let internal = root.join(".git/styrman-worktrees/internal");
        fs::create_dir(internal.parent().unwrap()).unwrap();
        let external = base.join("external");
        let other_tree = base.join("other-tree");
        for (repo, tree) in [
            (&root, &internal),
            (&root, &external),
            (&other, &other_tree),
        ] {
            git(
                repo,
                &["worktree", "add", "-q", "--detach", tree.to_str().unwrap()],
            );
        }
        let symlink = base.join("alias");
        std::os::unix::fs::symlink(&external, &symlink).unwrap();
        let forged = base.join("forged");
        fs::create_dir(&forged).unwrap();
        fs::copy(external.join(".git"), forged.join(".git")).unwrap();
        let stale = base.join("stale");
        fs::create_dir(&stale).unwrap();
        fs::write(
            stale.join(".git"),
            format!(
                "gitdir: {}\n",
                root.join(".git/worktrees/missing").display()
            ),
        )
        .unwrap();
        let mismatched = base.join("mismatched");
        let gitdir = root.join(".git/worktrees/mismatched");
        fs::create_dir(&mismatched).unwrap();
        fs::create_dir(&gitdir).unwrap();
        fs::write(
            mismatched.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        fs::write(
            gitdir.join("commondir"),
            other.join(".git").as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        fs::write(
            gitdir.join("gitdir"),
            mismatched.join(".git").as_os_str().as_encoded_bytes(),
        )
        .unwrap();
        git(
            &root,
            &[
                "submodule",
                "add",
                "--quiet",
                other.to_str().unwrap(),
                "sub",
            ],
        );
        let unrelated = base.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        let bare_parent = base.join("bare");
        fs::create_dir(&bare_parent).unwrap();
        let bare = bare_parent.join(".git");
        git(
            &base,
            &[
                "clone",
                "-q",
                "--bare",
                root.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let bare_tree = base.join("bare-tree");
        git(
            &bare,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                bare_tree.to_str().unwrap(),
            ],
        );

        let mut store = Store::open_in_memory().unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "linked-rule");
        let (session, _) = store
            .upsert_session(&SessionUpdate::for_native(native), 1)
            .unwrap();
        store.set_shared(&session.id, true, 1).unwrap();
        let options = [PermissionOption {
            id: "allow".into(),
            kind: OptionKind::AllowOnce,
            label: "Allow once".into(),
        }];
        let decide = |store: &Store, checkout: &Path, tool: &ToolInfo| {
            Daemon::learned_decision(store, &session.id, Some(checkout), tool, &options).unwrap()
        };
        let build = bash("cargo test");
        let root_rule = store
            .add_allow_rule(root.to_str().unwrap(), "execute", "cargo test", 1, false)
            .unwrap();
        assert!(decide(&store, &internal, &build).is_none());
        assert!(store.set_allow_rule_worktrees(root_rule, true).unwrap());
        store
            .add_allow_rule(
                bare_parent.to_str().unwrap(),
                "execute",
                "cargo test",
                1,
                true,
            )
            .unwrap();

        for (checkout, name) in [
            (&internal, "internal"),
            (&external, "external"),
            (&symlink, "external"),
        ] {
            let AutomaticDecision {
                outcome, notice, ..
            } = decide(&store, checkout, &build).expect("worktree rule");
            assert_eq!(
                outcome,
                PermissionOutcome::Selected {
                    option: "allow".into(),
                    kind: OptionKind::AllowOnce,
                }
            );
            assert_eq!(
                notice,
                format!("Allowed by your rule: `cargo test` in repo (worktree {name})")
            );
        }
        for checkout in [
            &forged,
            &stale,
            &mismatched,
            &root.join("sub"),
            &other_tree,
            &bare_tree,
            &unrelated,
        ] {
            assert!(decide(&store, checkout, &build).is_none(), "{checkout:?}");
        }

        store
            .add_allow_rule(root.to_str().unwrap(), "edit", EDIT_IN_REPO, 1, true)
            .unwrap();
        assert!(decide(&store, &internal, &edit(&internal.join("tracked.txt"))).is_some());
        assert!(decide(&store, &internal, &edit(&root.join("tracked.txt"))).is_none());

        // An exact rule takes precedence when both rules cover the request.
        store
            .add_allow_rule(
                internal.to_str().unwrap(),
                "execute",
                "cargo test",
                1,
                false,
            )
            .unwrap();
        let notice = decide(&store, &internal, &build).unwrap().notice;
        assert_eq!(notice, "Allowed by your rule: `cargo test` in internal");
        assert!(store.set_allow_rule_worktrees(root_rule, false).unwrap());
        assert!(decide(&store, &external, &build).is_none());

        let entries = store.audit_entries(0, 100, None).unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.detail.contains("in repo (worktree external)"))
        );
    }

    #[test]
    fn symlinks_on_the_way_must_stay_inside_even_dangling() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        let out = t.path().join("out");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        std::os::unix::fs::symlink(&out, repo.join("to-out")).unwrap();
        std::os::unix::fs::symlink(out.join("not-yet"), repo.join("dangling")).unwrap();
        std::os::unix::fs::symlink("src", repo.join("to-src")).unwrap();
        std::os::unix::fs::symlink("src/missing", repo.join("dangling-in")).unwrap();
        std::os::unix::fs::symlink("../out", repo.join("rel-out")).unwrap();
        assert!(inside(&repo, Path::new("src/a.rs")));
        assert!(inside(&repo, Path::new("new/deep/file")));
        assert!(inside(&repo, Path::new("to-src/a.rs")));
        assert!(inside(&repo, Path::new("dangling-in")));
        assert!(!inside(&repo, Path::new("to-out/x")));
        assert!(!inside(&repo, Path::new("dangling")));
        assert!(!inside(&repo, Path::new("dangling/x")));
        assert!(!inside(&repo, Path::new("rel-out")));
        assert!(!inside(&repo, &out.join("x")));
        assert!(!inside(&repo, Path::new("../out/x")));
        // Absolute paths through the repo's own resolved form.
        assert!(inside(
            &repo,
            &repo.canonicalize().unwrap().join("src/a.rs")
        ));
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
        for key in ["cargo test", "git status", "ls", "find"] {
            assert!(may_learn("execute", key), "{key}");
        }
        assert!(may_learn("edit", EDIT_IN_REPO));
        assert!(may_learn("read", "Read"));
        assert!(may_learn("search", "Grep"));
        // Tools that reach outside the repo, or say nothing of where: never.
        for kind in ["fetch", "mcp", "think", "other"] {
            assert!(!may_learn(kind, "WebFetch"), "{kind}");
        }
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
        for kind in [
            ToolKind::Fetch,
            ToolKind::Mcp,
            ToolKind::Think,
            ToolKind::Other,
        ] {
            assert_eq!(decision_key(&tool("WebFetch", kind), &repo), None);
        }
        // `~` and `$HOME` can't be judged from here: refused, not taken as repo/~.
        assert_eq!(decision_key(&edit(Path::new("~/.zshrc")), &repo), None);
        assert_eq!(decision_key(&edit(Path::new("$HOME/.zshrc")), &repo), None);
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
    fn find_and_sed_flags_that_delete_run_or_write_are_risky() {
        let repo = tempfile::tempdir().unwrap();
        let repo = repo.path().canonicalize().unwrap();
        for cmd in [
            "find . -delete",
            "find / -exec rm {} +",
            "find . -name x -execdir rm {} +",
            "find . -ok rm {} +",
            "find . -okdir rm {} +",
            "find . -fprint out",
            "find . -fprintf out %p",
            "find . -fls out",
            "sed -i s/a/b/ f",
            "sed -i.bak s/a/b/ f",
            "sed -i'' s/a/b/ f",
            "sed -Ei s/a/b/ f",
            "sed -n -i s/a/b/ f",
            "sed --in-place s/a/b/ f",
            "sed --in-place=.bak s/a/b/ f",
        ] {
            assert!(risky_command(cmd), "{cmd}");
            assert_eq!(decision_key(&bash(cmd), &repo), None, "not counted: {cmd}");
            let key = command_key(cmd).unwrap();
            assert!(!rule_matches("execute", &key, &bash(cmd), &repo), "{cmd}");
        }
        // Plain uses still match a learned `find`.
        assert!(rule_matches(
            "execute",
            "find",
            &bash("find . -name '*.rs'"),
            &repo
        ));
        // `sed` never: its script can write files (`w out`) or run commands (`e`).
        assert!(!rule_matches(
            "execute",
            "sed",
            &bash("sed -n 1,20p src/main.rs"),
            &repo
        ));
        assert!(!may_learn("execute", "sed"));
    }

    #[test]
    fn interpreters_and_open_are_never_learned_or_matched() {
        let repo = tempfile::tempdir().unwrap();
        let repo = repo.path().canonicalize().unwrap();
        for word in [
            "perl",
            "ruby",
            "php",
            "lua",
            "awk",
            "gawk",
            "tclsh",
            "pwsh",
            "powershell",
            "open",
        ] {
            let cmd = format!("{word} script");
            assert!(risky_command(&cmd), "{word}");
            assert!(!may_learn("execute", word), "{word}");
            assert!(!may_learn("execute", &cmd), "{word}");
            assert!(!rule_matches("execute", word, &bash(&cmd), &repo), "{word}");
        }
        assert!(risky_command("/usr/bin/awk '{print}' f"));
    }

    fn with_input(name: &str, kind: ToolKind, input: serde_json::Value) -> ToolInfo {
        ToolInfo {
            input,
            ..tool(name, kind)
        }
    }

    #[test]
    fn reads_and_searches_are_learned_only_inside_the_repo() {
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let repo = repo.path().canonicalize().unwrap();
        let read = |path: &str| with_input("Read", ToolKind::Read, json!({ "file_path": path }));
        let inside_read = read(&repo.join("src/main.rs").to_string_lossy());
        assert_eq!(
            decision_key(&inside_read, &repo),
            Some(("read".into(), "Read".into()))
        );
        assert!(rule_matches("read", "Read", &inside_read, &repo));
        for path in [
            "~/.ssh/id_ed25519",
            "/etc/hosts",
            "../other/secret",
            &outside.path().join("x").to_string_lossy(),
        ] {
            assert_eq!(decision_key(&read(path), &repo), None, "{path}");
            assert!(!rule_matches("read", "Read", &read(path), &repo), "{path}");
        }
        // A read that names no path isn't learned.
        let bare = with_input("Read", ToolKind::Read, json!({}));
        assert_eq!(decision_key(&bare, &repo), None);
        assert!(!rule_matches("read", "Read", &bare, &repo));

        // Searches: no path is where the agent works (the repo); else the path.
        let grep = |input| with_input("Grep", ToolKind::Search, input);
        let here = grep(json!({ "pattern": "fn main" }));
        assert_eq!(
            decision_key(&here, &repo),
            Some(("search".into(), "Grep".into()))
        );
        assert!(rule_matches("search", "Grep", &here, &repo));
        assert!(rule_matches(
            "search",
            "Grep",
            &grep(json!({ "pattern": "x", "path": repo.join("src") })),
            &repo
        ));
        assert!(!rule_matches(
            "search",
            "Grep",
            &grep(json!({ "pattern": "x", "path": "/Users" })),
            &repo
        ));
        // A glob whose literal part leaves the repo.
        let glob =
            |pattern: &str| with_input("Glob", ToolKind::Search, json!({ "pattern": pattern }));
        assert!(rule_matches("search", "Glob", &glob("**/*.rs"), &repo));
        for pattern in ["/etc/**/*.conf", "~/.ssh/*", "../*/secrets", "$HOME/*"] {
            assert!(
                !rule_matches("search", "Glob", &glob(pattern), &repo),
                "{pattern}"
            );
        }
        // Locations count too, and the tool must be the rule's.
        let mut located = here.clone();
        located.locations = vec![PathBuf::from("/etc")];
        assert!(!rule_matches("search", "Grep", &located, &repo));
        assert!(!rule_matches("search", "Glob", &here, &repo));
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
        // Kinds and tools must agree; fetches are never covered.
        assert!(!rule_matches(
            "fetch",
            "WebFetch",
            &tool("WebFetch", ToolKind::Fetch),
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
        assert_eq!(allow_once(&[]), None);
    }
}
