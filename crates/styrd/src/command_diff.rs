//! Display-only comparison of shell approvals. Never used to grant permission.

use styr_core::event::CommandComparison;

// Bound the work done while recording a request. Don't compare truncated scripts.
pub(crate) const MAX_BYTES: usize = 4096;
const MAX_WORDS: usize = 128;

/// Keep the spelling of each word, including its quoting and escapes. In particular
/// '$HOME' and "$HOME", or '*' and *, must not look like the same command.
/// Split adjacent shell operators too, so e.g. adding "&&rm" exposes "rm".
fn words(command: &str) -> Option<Vec<&str>> {
    if command.len() > MAX_BYTES || command.contains('\0') || command.contains("<<") {
        return None;
    }
    let mut words = Vec::new();
    let mut chars = command.char_indices().peekable();
    let mut quote = None;
    let mut start = 0;
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if quote != Some('\'') => {
                chars.next()?;
            }
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => {}
            '\'' | '"' => quote = Some(c),
            ' ' | '\t' | '\n' | ';' | '&' | '|' | '<' | '>' | '(' | ')' => {
                // In "2>file" the 2 selects stderr. In "2 >file" it's an
                // argument, so keep an attached file descriptor on its operator.
                let fd =
                    matches!(c, '<' | '>') && command[start..i].bytes().all(|b| b.is_ascii_digit());
                if start < i && !fd {
                    words.push(&command[start..i]);
                }
                let operator = if fd { start } else { i };
                start = i + 1;
                if !matches!(c, ' ' | '\t') {
                    if matches!(c, '&' | '|' | '<' | '>')
                        && chars.next_if(|&(_, next)| next == c).is_some()
                    {
                        start += 1;
                    }
                    words.push(&command[operator..start]);
                }
            }
            _ => {}
        }
        if words.len() > MAX_WORDS {
            return None;
        }
    }
    if start < command.len() {
        words.push(&command[start..]);
    }
    (quote.is_none() && !words.is_empty() && words.len() <= MAX_WORDS).then_some(words)
}

/// Longest common subsequence. Matching occurrences in order keeps duplicates
/// and moved arguments visible. Use the same alignment for ranking and display.
fn changes<'a>(old: &[&str], new: &[&'a str]) -> (Vec<&'a str>, bool) {
    let mut lengths = vec![[0u8; MAX_WORDS + 1]; old.len() + 1];
    for (i, a) in old.iter().enumerate() {
        for (j, b) in new.iter().enumerate() {
            lengths[i + 1][j + 1] = if a == b {
                lengths[i][j] + 1
            } else {
                lengths[i][j + 1].max(lengths[i + 1][j])
            };
        }
    }
    let (mut i, mut j) = (old.len(), new.len());
    let mut added = Vec::new();
    let mut flags_removed = false;
    while i > 0 || j > 0 {
        if i > 0 && j > 0 && old[i - 1] == new[j - 1] {
            i -= 1;
            j -= 1;
        } else if j == 0 || (i > 0 && lengths[i - 1][j] > lengths[i][j - 1]) {
            i -= 1;
            flags_removed |= old[i]
                .trim_start_matches(['\'', '"', '\\'])
                .starts_with('-');
        } else {
            j -= 1;
            added.push(new[j]);
        }
    }
    added.reverse();
    (added, flags_removed)
}

/// A shared launcher or change of directory says nothing about the actual
/// command. Exclude these from the score, but keep them in the displayed diff.
fn action<'a>(mut words: &'a [&'a str]) -> &'a [&'a str] {
    while let Some(first) = words.first() {
        let name = first.rsplit('/').next().unwrap_or(first);
        match name {
            "cd" => {
                let Some(i) = words.iter().position(|w| matches!(*w, "&&" | ";" | "\n")) else {
                    break;
                };
                words = &words[i + 1..];
            }
            "sudo" | "env" => {
                words = &words[1..];
                while let Some(option) = words.first().filter(|w| w.starts_with('-')) {
                    let takes_value = matches!(
                        *option,
                        "-u" | "-g" | "-C" | "--user" | "--group" | "--chdir" | "--unset"
                    );
                    words = words
                        .get(1 + usize::from(takes_value)..)
                        .unwrap_or_default();
                }
            }
            "bash" | "sh" | "zsh" | "dash"
                if words
                    .get(1)
                    .is_some_and(|s| s.starts_with('-') && s.contains('c')) =>
            {
                words = &words[2..];
            }
            _ if first.split_once('=').is_some_and(|(key, _)| {
                !key.is_empty() && key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            }) =>
            {
                words = &words[1..]
            }
            _ => break,
        }
    }
    words
}

/// Candidates are newest first, paired with whether the working folder
/// matches. Prefer that folder on a tie, then the more recent answer.
pub(crate) fn compare<'a>(
    command: &str,
    approved: impl IntoIterator<Item = (&'a str, bool)>,
) -> Option<CommandComparison> {
    let new = words(command)?;
    let target = action(&new);
    let mut best = None;
    let mut score = (0, 1, false);
    for (command, same_folder) in approved {
        let Some(old) = words(command) else { continue };
        if old == new && same_folder {
            return Some(CommandComparison::default());
        }
        let source = action(&old);
        if source.is_empty() || target.is_empty() {
            continue;
        }
        let shared = target.len() - changes(source, target).0.len();
        let total = source.len() + target.len();
        // Require at least half the words in common (Dice coefficient),
        // including more than a generic executable such as git or cargo.
        if 4 * shared < total
            || (shared < 2
                && (source[0] != target[0]
                    || crate::daemon::learn::needs_subcommand(source[0]) && source != target))
        {
            continue;
        }
        let rank = shared * score.1;
        let prior = score.0 * total;
        if rank > prior || (rank == prior && same_folder && !score.2) {
            score = (shared, total, same_folder);
            let (added, flags_removed) = changes(&old, &new);
            // Never call a deletion-only edit a repeat.
            best = if added.is_empty() && old != new && !flags_removed {
                None
            } else {
                Some(CommandComparison {
                    new_command_tokens: added
                        .into_iter()
                        .map(|word| match word {
                            "\n" => r"\n".to_owned(),
                            other => other.to_owned(),
                        })
                        .collect(),
                    command_folder_changed: !same_folder,
                    command_flags_removed: flags_removed,
                })
            };
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compare<'a>(
        command: &str,
        approved: impl IntoIterator<Item = &'a str>,
    ) -> Option<Vec<String>> {
        super::compare(command, approved.into_iter().map(|s| (s, true)))
            .map(|diff| diff.new_command_tokens)
    }

    #[test]
    fn wrappers_do_not_make_unrelated_actions_familiar() {
        for prefix in [
            "",
            "sudo ",
            "sudo -u root ",
            "env X=1 ",
            "cd repo && ",
            "cd repo && sudo ",
        ] {
            assert_eq!(
                compare(
                    &format!("{prefix}git push --force origin prod"),
                    [&*format!("{prefix}git status")]
                ),
                None
            );
            assert_eq!(
                compare(&format!("{prefix}rm file"), [&*format!("{prefix}ls dir")]),
                None
            );
        }
        assert_eq!(compare("bash -c 'rm file'", ["bash -c 'ls dir'"]), None);
        assert_eq!(compare("git push", ["git status"]), None);
        assert_eq!(
            compare(
                "cd repo && git push --force origin main",
                ["cd repo && git push origin main"]
            )
            .unwrap(),
            ["--force"]
        );
    }

    #[test]
    fn no_heredoc_comparisons_and_no_silent_flag_removals() {
        let script = "python3 <<EOF\nif dry:\n    delete()\nEOF";
        assert_eq!(compare(script, [script]), None);
        assert_eq!(compare(&script.replace("    ", ""), [script]), None);
        let diff = super::compare(
            "git push origin prod",
            [("git push --dry-run origin main", true)],
        )
        .unwrap();
        assert_eq!(diff.new_command_tokens, ["prod"]);
        assert!(diff.command_flags_removed);
        assert!(
            super::compare(
                "git push origin main",
                [("git push --dry-run origin main", true)]
            )
            .unwrap()
            .command_flags_removed
        );
    }

    #[test]
    fn same_words_only_repeat_in_the_same_folder() {
        let command = "rm -rf .";
        assert!(
            super::compare(command, [(command, false)])
                .unwrap()
                .command_folder_changed
        );
        assert_eq!(
            super::compare(command, [(command, false), (command, true)]),
            Some(CommandComparison::default())
        );
    }

    #[test]
    fn closest_match_wins_even_if_older() {
        let history = [
            "git status",
            "git push origin main",
            "git push upstream main",
        ];
        assert_eq!(
            compare("git push --force origin prod", history).unwrap(),
            ["--force", "prod"]
        );
        assert_eq!(compare("git  push origin main", history), Some(vec![]));
        assert_eq!(compare("git push origin main", []), None);
        assert_eq!(compare("ls main", history), None);
    }

    #[test]
    fn flags_subcommands_hosts_and_chains() {
        assert_eq!(
            compare("git push origin", ["git fetch origin"]).unwrap(),
            ["push"]
        );
        assert_eq!(compare("ssh prod", ["ssh test"]).unwrap(), ["prod"]);
        assert_eq!(
            compare("cargo test&&rm -rf build", ["cargo test"]).unwrap(),
            ["&&", "rm", "-rf", "build"]
        );
        assert_eq!(compare("ls -l -l", ["ls -l"]).unwrap(), ["-l"]);
        assert_eq!(compare("ls 2>log", ["ls 2 >log"]).unwrap(), ["2>"]);
        assert_eq!(
            compare("ls dir\nrm log", ["ls dir"]).unwrap(),
            [r"\n", "rm", "log"]
        );
        assert_eq!(compare("cp a b", ["cp b a"]).unwrap(), ["b"]);
        assert_eq!(compare("ls", ["ls dir"]), None);
    }

    #[test]
    fn quoted_and_escaped_paths_stay_whole() {
        assert_eq!(
            compare(r#"cp "a b" new\ file"#, [r#"cp "a b" old"#]).unwrap(),
            [r"new\ file"]
        );
        assert_eq!(
            compare("scp file 'host:a b'", ["scp file host:old"]).unwrap(),
            ["'host:a b'"]
        );
        assert_eq!(compare("echo *", ["echo '*'"]).unwrap(), ["*"]);
        assert_eq!(compare("echo 'broken", ["echo ok"]), None);
        assert_eq!(compare("ls", ["", "ls '"]), None);
        assert_eq!(compare(&"x ".repeat(MAX_WORDS + 1), ["x"]), None);
    }
}
