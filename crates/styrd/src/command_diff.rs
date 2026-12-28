//! Display-only comparison of shell approvals. Never used to grant permission.

// Bound the work done while recording a request. Don't compare truncated scripts.
pub(crate) const MAX_BYTES: usize = 4096;
const MAX_WORDS: usize = 128;

/// Keep the spelling of each word, including its quoting and escapes. In particular
/// '$HOME' and "$HOME", or '*' and *, must not look like the same command.
/// Split adjacent shell operators too, so e.g. adding "&&rm" exposes "rm".
fn words(command: &str) -> Option<Vec<&str>> {
    if command.len() > MAX_BYTES || command.contains('\0') {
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
fn additions<'a>(old: &[&str], new: &[&'a str]) -> Vec<&'a str> {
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
    while j > 0 {
        if i > 0 && old[i - 1] == new[j - 1] {
            i -= 1;
            j -= 1;
        } else if i > 0 && lengths[i - 1][j] > lengths[i][j - 1] {
            i -= 1;
        } else {
            j -= 1;
            added.push(new[j]);
        }
    }
    added.reverse();
    added
}

/// Candidates are newest first. Rank by the fraction of both commands shared
/// in order, keeping the more recent answer on ties.
pub(crate) fn compare<'a>(
    command: &str,
    approved: impl IntoIterator<Item = &'a str>,
) -> Option<Vec<String>> {
    let new = words(command)?;
    let mut best = None;
    let mut score = (0, 1);
    for command in approved {
        let Some(old) = words(command) else { continue };
        if old == new {
            return Some(vec![]);
        }
        let added = additions(&old, &new);
        let shared = new.len() - added.len();
        let total = old.len() + new.len();
        // One common operand or option alone does not make two tools alike.
        if old[0] != new[0] && (shared < 2 || 4 * shared < total) {
            continue;
        }
        if shared * score.1 > score.0 * total {
            score = (shared, total);
            best = Some(added);
        }
    }
    // A deletion alone (e.g. dropping --dry-run) isn't a repeat and has
    // no current token to highlight.
    let added = best.filter(|a| !a.is_empty())?;
    Some(
        added
            .into_iter()
            .map(|word| match word {
                "\n" => r"\n".to_owned(),
                other => other.to_owned(),
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(compare("git push", ["git pull"]).unwrap(), ["push"]);
        assert_eq!(compare("ssh prod", ["ssh test"]).unwrap(), ["prod"]);
        assert_eq!(
            compare("cargo test&&rm -rf build", ["cargo test"]).unwrap(),
            ["&&", "rm", "-rf", "build"]
        );
        assert_eq!(compare("ls -l -l", ["ls -l"]).unwrap(), ["-l"]);
        assert_eq!(compare("ls 2>log", ["ls 2 >log"]).unwrap(), ["2>"]);
        assert_eq!(compare("ls\nrm log", ["ls"]).unwrap(), [r"\n", "rm", "log"]);
        assert_eq!(compare("cp a b", ["cp b a"]).unwrap(), ["b"]);
        assert_eq!(compare("git push", ["git push --dry-run"]), None);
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
