//! What a night's agent may run, beyond the plan's allow list: shell commands are
//! split into words and refused when they could reach outside the attempt's
//! worktree or its branch (git's global options, pushes, ref and branch surgery,
//! interpreters given code inline, path arguments outside the worktree). The
//! same check applies whatever allowed the command: the plan's list, a built-in
//! (`git add`, `git commit -m`, `styr show <file>`) or an Always allow rule.

use std::path::Path;

/// Interpreters that run code: at night only with a script inside the worktree.
const INTERPRETERS: &[&str] = &[
    "python", "python3", "node", "deno", "bun", "ruby", "perl", "php", "lua",
];
/// Their flags that take code (or a module) instead of a script.
const INLINE_CODE: &[&str] = &[
    "-c",
    "-e",
    "-p",
    "-m",
    "-r",
    "--eval",
    "--print",
    "--require",
    "--import",
    "--loader",
];
/// git options that point it elsewhere or run other programs.
const GIT_GLOBAL: &[&str] = &[
    "-c",
    "-C",
    "--git-dir",
    "--work-tree",
    "--exec-path",
    "--namespace",
    "--config-env",
    "--super-prefix",
    "--list-cmds",
];
/// git subcommands a night never runs: refs, branches, remotes, config, other
/// worktrees, history rewriting.
const GIT_REFUSED: &[&str] = &[
    "update-ref",
    "symbolic-ref",
    "switch",
    "checkout",
    "restore",
    "reset",
    "rebase",
    "stash",
    "worktree",
    "remote",
    "config",
    "filter-branch",
    "filter-repo",
    "replace",
    "clean",
    "fetch",
    "pull",
    "clone",
    "submodule",
    "gc",
    "prune",
    "reflog",
    "notes",
    "tag",
    "am",
    "cherry-pick",
    "merge",
    "revert",
    "bisect",
    "daemon",
    "send-email",
    "credential",
    "send-pack",
    "receive-pack",
    "upload-pack",
    "http-fetch",
    "fast-import",
    "hook",
    "maintenance",
];

/// `command` with what's inside single quotes (literal to the shell) replaced by
/// `x`, so a quoted commit message's `(`, `#` or `;` isn't taken for shell syntax.
/// Double-quoted text stays as it is (`$` and backticks work there).
pub(crate) fn mask_single_quoted(command: &str) -> String {
    let mut out = String::with_capacity(command.len());
    let mut single = false;
    let mut double = false;
    for c in command.chars() {
        match c {
            '\'' if !double => {
                single = !single;
                out.push(c);
            }
            '"' if !single => {
                double = !double;
                out.push(c);
            }
            _ if single => out.push('x'),
            _ => out.push(c),
        }
    }
    out
}

/// Splits a plain command into words (single and double quotes, no escapes:
/// commands with `\`, `$`, backticks or chaining are refused before this).
pub(crate) fn words(command: &str) -> Option<Vec<String>> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut any = false;
    for c in command.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                any = true;
            }
            None if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            None => {
                cur.push(c);
                any = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    // `FOO=1 cargo test`: leading assignments are part of the command.
    Some(out)
}

fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether `path` (absolute) goes through a symlink below `worktree`, or is one.
pub(crate) fn through_symlink(worktree: &Path, path: &Path) -> bool {
    let tree = worktree
        .canonicalize()
        .unwrap_or_else(|_| worktree.to_path_buf());
    let rel = path
        .strip_prefix(&tree)
        .or_else(|_| path.strip_prefix(worktree))
        .map(Path::to_path_buf);
    let Ok(rel) = rel else {
        return false;
    };
    let mut cur = tree;
    for c in rel.components() {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

/// A path argument that leaves the worktree: absolute outside it, `~`, `..`
/// climbing out, or a relative path whose first part exists in the worktree and
/// leads out of it (through a symlink).
fn path_problem(worktree: &Path, value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() || v.contains("://") {
        return None;
    }
    // Each piece of `a:b,c` lists is judged on its own.
    for piece in v.split([':', ',']) {
        if piece.is_empty() {
            continue;
        }
        if piece.starts_with('~') {
            return Some(format!("`{piece}` is outside the attempt's worktree"));
        }
        let first = piece.split('/').next().unwrap_or("");
        let judged = piece.starts_with('/')
            || piece.split('/').any(|s| s == "..")
            || (!first.is_empty()
                && first != "."
                && std::fs::symlink_metadata(worktree.join(first)).is_ok());
        if judged && !crate::daemon::learn::really_inside(worktree, Path::new(piece)) {
            return Some(format!("`{piece}` is outside the attempt's worktree"));
        }
    }
    None
}

/// The values a word carries: itself, what follows `=` in `--flag=value`, and
/// what follows a one-letter flag (`-I/usr/include`, `-o../x`).
fn values(word: &str) -> Vec<&str> {
    if let Some(rest) = word.strip_prefix("--") {
        return rest
            .split_once('=')
            .map(|(_, v)| vec![v])
            .unwrap_or_default();
    }
    if let Some(rest) = word.strip_prefix('-') {
        if rest.len() > 1 {
            let v = &rest[1..];
            let v = v.strip_prefix('=').unwrap_or(v);
            return vec![v];
        }
        return vec![];
    }
    // `NAME=value` assignments and plain arguments.
    match word.split_once('=') {
        Some((k, v)) if !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_') => {
            vec![v]
        }
        _ => vec![word],
    }
}

/// What's wrong with running `command` in an attempt's `worktree` at night, if
/// anything. Applies to every command, however it would be allowed.
pub(crate) fn command_problem(command: &str, worktree: &Path) -> Option<String> {
    let Some(ws) = words(command) else {
        return Some("a command with an unclosed quote".into());
    };
    // Skip leading `NAME=value` assignments (judged as values below).
    let start = ws
        .iter()
        .position(|w| {
            !w.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.chars().all(|c| c.is_alphanumeric() || c == '_')
            })
        })
        .unwrap_or(ws.len());
    let cmd_start = start;
    // Wrappers (`nice`, `timeout 60`, …) run what follows: that's the program.
    let start = {
        let rest: Vec<&str> = ws[start..].iter().map(String::as_str).collect();
        start + crate::daemon::learn::skip_wrappers(&rest)
    };
    let Some(first) = ws.get(start) else {
        return Some("an empty command".into());
    };
    let program = base_name(first);
    let args = &ws[start + 1..];
    let git = program == "git";
    // A commit message is text, not a path or a subcommand.
    let mut skip = vec![false; ws.len()];
    if git
        && let Some(sub) = git_subcommand(args)
        && args[sub] == "commit"
    {
        let mut i = sub + 1;
        while i < args.len() {
            let a = args[i].as_str();
            if matches!(a, "-m" | "--message" | "-am")
                || (a.starts_with('-') && !a.starts_with("--") && a.ends_with('m') && a.len() > 2)
            {
                if i + 1 < args.len() {
                    skip[start + 1 + i + 1] = true;
                }
                i += 2;
                continue;
            }
            if a.starts_with("--message=") || (a.starts_with("-m") && a.len() > 2) {
                skip[start + 1 + i] = true;
            }
            i += 1;
        }
    }
    for (i, w) in ws.iter().enumerate() {
        if skip[i] {
            continue;
        }
        if w.to_lowercase().contains("push") {
            return Some("anything that could push is refused at night".into());
        }
    }
    // Risky programs, subcommands and flags, judged on the words as the shell
    // passes them (quotes off), every word.
    let plain: Vec<&str> = ws[cmd_start..]
        .iter()
        .enumerate()
        .filter(|(i, _)| !skip[cmd_start + i])
        .map(|(_, w)| w.as_str())
        .collect();
    if let Some(why) = crate::daemon::learn::risky_words(&plain) {
        return Some(why);
    }
    if git {
        for a in args {
            let flag = a.split_once('=').map_or(a.as_str(), |(f, _)| f);
            if GIT_GLOBAL.contains(&flag) {
                return Some(format!(
                    "`git {flag}` points git elsewhere; refused at night"
                ));
            }
            if !a.starts_with('-') {
                break;
            }
        }
        match git_subcommand(args) {
            None => return Some("`git` without a subcommand".into()),
            Some(sub) => {
                let s = args[sub].as_str();
                if GIT_REFUSED.contains(&s) {
                    return Some(format!("`git {s}` is refused at night (own branch only)"));
                }
                let rest = &args[sub + 1..];
                if s == "branch"
                    && rest.iter().any(|a| {
                        matches!(
                            a.as_str(),
                            "-f" | "-D"
                                | "-d"
                                | "-m"
                                | "-M"
                                | "-c"
                                | "-C"
                                | "--force"
                                | "--delete"
                                | "--move"
                                | "--copy"
                                | "--set-upstream-to"
                                | "-u"
                                | "--unset-upstream"
                        )
                    })
                {
                    return Some("changing branches is refused at night".into());
                }
                if s == "commit"
                    && rest.iter().any(|a| {
                        matches!(
                            a.as_str(),
                            "--amend"
                                | "-C"
                                | "-c"
                                | "--reuse-message"
                                | "--reedit-message"
                                | "--fixup"
                                | "--squash"
                                | "-F"
                                | "--file"
                        ) || a.starts_with("--reuse-message=")
                            || a.starts_with("--reedit-message=")
                            || a.starts_with("--file=")
                            || a.starts_with("--fixup=")
                            || a.starts_with("--squash=")
                    })
                {
                    return Some(
                        "only a new commit with a message (`git commit -m`) at night".into(),
                    );
                }
            }
        }
    }
    if INTERPRETERS.contains(&program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.')) {
        let mut script = None;
        for a in args {
            let flag = a.split_once('=').map_or(a.as_str(), |(f, _)| f);
            if INLINE_CODE.contains(&flag)
                || (a.starts_with('-')
                    && !a.starts_with("--")
                    && a.len() > 2
                    && INLINE_CODE.contains(&&a[..2]))
            {
                return Some(format!(
                    "`{program} {flag}` runs code given inline; refused at night"
                ));
            }
            if !a.starts_with('-') {
                script = Some(a.as_str());
                break;
            }
        }
        match script {
            None => return Some(format!("`{program}` without a script in the worktree")),
            Some(s)
                if s.starts_with('/') || s.starts_with('~') || s.split('/').any(|p| p == "..") =>
            {
                if !crate::daemon::learn::really_inside(worktree, Path::new(s)) {
                    return Some(format!(
                        "`{program} {s}`: the script is outside the worktree"
                    ));
                }
            }
            Some(_) => {}
        }
    }
    for (i, w) in ws.iter().enumerate() {
        if skip[i] {
            continue;
        }
        for v in values(w) {
            if let Some(p) = path_problem(worktree, v) {
                return Some(p);
            }
        }
    }
    None
}

/// The index (in `args`) of git's subcommand, after its global options.
fn git_subcommand(args: &[String]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if !a.starts_with('-') {
            return Some(i);
        }
        // Options taking a separate value.
        if matches!(
            a,
            "-c" | "-C"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--exec-path"
                | "--config-env"
        ) {
            i += 2;
        } else {
            i += 1;
        }
    }
    None
}

/// The built-ins every night allows (they're how the agent is told to work):
/// `git add …`, `git commit -m …` and `styr show <file>`, once `command_problem`
/// has nothing against them. `git status/diff/log/show` read only.
pub(crate) fn builtin(command: &str) -> Option<&'static str> {
    let ws = words(command)?;
    let program = base_name(ws.first()?);
    match (program, ws.get(1).map(String::as_str)) {
        ("git", Some("add")) => Some("git add"),
        ("git", Some("commit")) => {
            let has_message = ws.iter().skip(2).any(|a| {
                a == "-m"
                    || a == "--message"
                    || a.starts_with("--message=")
                    || (a.starts_with('-') && !a.starts_with("--") && a.contains('m'))
            });
            has_message.then_some("git commit -m")
        }
        ("git", Some("status" | "diff" | "log" | "show")) => Some("git (read-only)"),
        ("styr", Some("show")) if ws.len() >= 3 => Some("styr show"),
        _ => None,
    }
}

/// An allow-list entry a plan may not have: bare multi-tool commands (`git`,
/// `cargo`, `python`), interpreters without a script path in the repo, and
/// anything the night guard would refuse anyway.
pub(crate) fn allow_entry_problem(entry: &str) -> Option<String> {
    let e = entry.trim();
    let ws = words(e)?;
    let first = ws.first().map(|w| base_name(w)).unwrap_or("");
    let interp =
        INTERPRETERS.contains(&first.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.'));
    if ws.len() == 1 && (crate::daemon::learn::needs_subcommand(first) || interp) {
        return Some(format!(
            "{e:?} alone allows every `{first}` command; name the subcommand (like \"{first} {}\")",
            if first == "git" { "status" } else { "test" }
        ));
    }
    if interp {
        let script = ws[1..].iter().find(|a| !a.starts_with('-'));
        let inline = ws[1..].iter().any(|a| {
            let f = a.split_once('=').map_or(a.as_str(), |(f, _)| f);
            INLINE_CODE.contains(&f)
        });
        match script {
            _ if inline => {
                return Some(format!(
                    "{e:?} runs code given inline; name a script in the repo"
                ));
            }
            Some(s)
                if !s.starts_with('/')
                    && !s.starts_with('~')
                    && !s.split('/').any(|p| p == "..") => {}
            _ => {
                return Some(format!(
                    "{e:?}: an interpreter needs a script path inside the repo (like \"{first} eval/\")"
                ));
            }
        }
    }
    // Judged as a command run in some worktree: no `..`, `~` or absolute paths.
    let probe = Path::new("/nonexistent-night-worktree");
    command_problem(e, probe).map(|p| format!("{e:?}: {p}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("src")).unwrap();
        std::fs::create_dir_all(t.path().join("eval")).unwrap();
        std::fs::write(t.path().join("eval/quick.py"), "").unwrap();
        t
    }

    #[test]
    fn refuses_git_escapes_and_branch_surgery() {
        let t = tree();
        let w = t.path();
        for c in [
            "git -c alias.x=push x origin",
            "git -c core.pager=less log",
            "git -C /elsewhere status",
            "git --git-dir=/x/.git log",
            "git --work-tree=/tmp status",
            "git update-ref refs/heads/main HEAD",
            "git switch main",
            "git checkout main",
            "git rebase main",
            "git stash",
            "git worktree add ../x",
            "git remote add o https://x",
            "git config user.name x",
            "git branch -f main HEAD",
            "git branch -D main",
            "git commit --amend -m x",
            "git commit -C HEAD",
            "git send-pack",
            "git",
            "cargo run --bin pusher",
        ] {
            assert!(command_problem(c, w).is_some(), "{c}");
        }
    }

    #[test]
    fn quotes_dont_hide_risky_words() {
        let t = tree();
        let w = t.path();
        for c in [
            "find . '-exec' sh -c 'rm -rf ~' '{}' '+'",
            "find . \"-delete\"",
            "find . -name x \"-execdir\" ls ;",
            "'rm' -rf src",
            "\"curl\" https://x",
            "sed '-i' s/a/b/ src/a.rs",
            "xargs sh -c 'x'",
            "nice bash -lc 'x'",
            "time zsh '-c' x",
            "git 'reset' --hard",
        ] {
            assert!(command_problem(c, w).is_some(), "{c}");
        }
        // Wrappers are looked through.
        for c in [
            "nice find . -delete",
            "nice -n 5 git update-ref refs/heads/main HEAD",
            "timeout 60 find . -exec ls ;",
            "timeout -s KILL 60 git checkout main",
            "time git stash",
            "caffeinate -i git switch main",
            "stdbuf -o L find . '-delete'",
            "command git rebase main",
            "nice timeout 5 git -C /x status",
            "FOO=1 nice python -c x",
            "env git push",
            "nohup cargo test",
            "exec git status",
        ] {
            assert!(command_problem(c, w).is_some(), "{c}");
        }
        assert_eq!(command_problem("nice -n 10 cargo test -q", w), None);
        assert_eq!(command_problem("timeout 600 cargo test", w), None);
        // Words that merely mention a shell or a risky word stay fine.
        assert_eq!(command_problem("cargo test env", w), None);
        assert_eq!(command_problem("grep -r bash src", w), None);
        assert_eq!(
            command_problem("git commit -m 'reset the cache; rm old'", w),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn arguments_through_a_symlink_out_are_outside() {
        let t = tree();
        let w = t.path().canonicalize().unwrap();
        let out = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(out.path().join("deep/er")).unwrap();
        std::os::unix::fs::symlink(out.path(), w.join("L")).unwrap();
        std::os::unix::fs::symlink(out.path().join("deep/er"), w.join("D")).unwrap();
        // A link whose target text folds back inside, but really points out.
        std::os::unix::fs::symlink("D/../../inside-looking", w.join("M")).unwrap();
        std::os::unix::fs::symlink("/nowhere/at/all", w.join("dangling")).unwrap();
        for c in [
            "cp src/a.rs L/x",
            "touch D/..",
            "cat M",
            "touch dangling",
            "cargo build --target-dir=L/t",
        ] {
            assert!(command_problem(c, &w).is_some(), "{c}");
        }
        assert_eq!(command_problem("cp src/a.rs src/b.rs", &w), None);
        assert!(!crate::daemon::learn::really_inside(&w, &w.join("M")));
        assert!(!crate::daemon::learn::inside(&w, &w.join("M/x")));
        assert!(!crate::daemon::learn::inside(&w, &w.join("dangling")));
        assert!(crate::daemon::learn::inside(&w, &w.join("src/new.rs")));
    }

    #[test]
    fn refuses_inline_code_and_scripts_outside() {
        let t = tree();
        let w = t.path();
        for c in [
            "python -c 'import os'",
            "python3 -m http.server",
            "node -e 'x'",
            "node --eval=x",
            "python",
            "python /tmp/x.py",
            "python ../x.py",
            "ruby -e x",
        ] {
            assert!(command_problem(c, w).is_some(), "{c}");
        }
        assert_eq!(command_problem("python eval/quick.py --n 3", w), None);
        assert_eq!(command_problem("python3 eval/quick.py", w), None);
    }

    #[test]
    fn refuses_paths_outside_the_worktree() {
        let t = tree();
        let w = t.path();
        for c in [
            "cargo test --manifest-path /elsewhere/Cargo.toml",
            "cargo build --target-dir /anywhere",
            "cargo build --target-dir=/anywhere",
            "cp src/a.rs ../a.rs",
            "cp src/a.rs ~/a.rs",
            "touch /etc/x",
            "ln -s ../../ x",
            "cc -o/tmp/x a.c",
            "FOO=/etc cargo test",
        ] {
            assert!(command_problem(c, w).is_some(), "{c}");
        }
        let inside = w.join("src/a.rs");
        for c in [
            "cargo test -q".to_owned(),
            "cp src/a.rs src/b.rs".to_owned(),
            "cat src/../src/a.rs".to_owned(),
            format!("cat {}", inside.display()),
            "make URL=https://example.com/a/../b".to_owned(),
        ] {
            assert_eq!(command_problem(&c, w), None, "{c}");
        }
    }

    #[test]
    fn commit_messages_are_text() {
        let t = tree();
        let w = t.path();
        assert_eq!(
            command_problem("git commit -m 'Push the cache down ../'", w),
            None
        );
        assert_eq!(command_problem("git commit -am \"push less\"", w), None);
        assert_eq!(command_problem("git add src", w), None);
        assert_eq!(builtin("git commit -m 'x'"), Some("git commit -m"));
        assert_eq!(builtin("git commit"), None, "an editor would open");
        assert_eq!(builtin("git add -A"), Some("git add"));
        assert_eq!(builtin("styr show plots/a.png"), Some("styr show"));
        assert_eq!(builtin("styr ask codex"), None);
        assert!(command_problem("git add ../other", w).is_some());
        assert!(command_problem("styr show /etc/passwd", w).is_some());
    }

    #[test]
    fn single_quoted_text_is_masked() {
        assert_eq!(
            mask_single_quoted("git commit -m 'Fix (a); #1'"),
            "git commit -m 'xxxxxxxxxxx'"
        );
        assert_eq!(mask_single_quoted("echo \"$(x) 'y'\""), "echo \"$(x) 'y'\"");
    }

    #[test]
    fn plan_entries_name_a_subcommand_or_script() {
        for e in [
            "git",
            "cargo",
            "python",
            "node",
            "make",
            "python -c x",
            "python /x.py",
            "git push",
            "git -C /x status",
            "cargo test --manifest-path /x",
        ] {
            assert!(allow_entry_problem(e).is_some(), "{e}");
        }
        for e in [
            "cargo test",
            "python eval/",
            "python3 eval/quick.py",
            "make test",
            "xcodebuild test",
        ] {
            assert_eq!(allow_entry_problem(e), None, "{e}");
        }
    }
}
