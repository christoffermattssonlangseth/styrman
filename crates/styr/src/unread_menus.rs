//! Screens of dialogs Styrman couldn't read, kept as regression fixtures-to-be:
//! `<data dir>/unread-menus/<agent>-<version>-<n>.txt` (on a Mac,
//! ~/Library/Application Support/Styrman/unread-menus). Only the bottom of the
//! screen, where the menu sits, is kept, capped in size and with long token-like
//! words blanked: never a full transcript. `styr agents` lists them; see
//! docs/guide.md ("When an agent update breaks a menu") for turning one into a test.

use std::path::{Path, PathBuf};
use styr_core::ids::AgentKind;

/// Lines kept from the bottom of the screen (the menu box and what's just above it).
const KEEP_LINES: usize = 24;
/// Longest line kept, in characters.
const MAX_LINE: usize = 240;
/// The most captures kept per agent version.
const MAX_PER_VERSION: usize = 5;

pub fn dir() -> PathBuf {
    styr_core::paths::Paths::resolve()
        .data_dir
        .join("unread-menus")
}

/// The part of `screen` worth keeping: its last [`KEEP_LINES`] non-blank lines, each
/// cut at [`MAX_LINE`] characters, with secrets-looking words blanked.
pub fn redact(screen: &str) -> String {
    let lines: Vec<&str> = screen.lines().map(str::trim_end).collect();
    let last = lines
        .iter()
        .rposition(|l| !l.is_empty())
        .map_or(0, |i| i + 1);
    let lines = &lines[..last];
    let mut kept: Vec<String> = Vec::new();
    let mut non_blank = 0;
    for l in lines.iter().rev() {
        if !l.is_empty() {
            non_blank += 1;
        }
        if non_blank > KEEP_LINES {
            break;
        }
        kept.push(
            l.split(' ')
                .map(|w| if token_like(w) { "[redacted]" } else { w })
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(MAX_LINE)
                .collect(),
        );
    }
    kept.reverse();
    let start = kept.iter().position(|l| !l.is_empty()).unwrap_or(0);
    kept[start..].join("\n") + "\n"
}

/// A long run of letters, digits and token punctuation with both letters and
/// digits: an API key, a token, a hash.
fn token_like(w: &str) -> bool {
    w.chars().count() >= 32
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_+/=.".contains(c))
        && w.chars().any(|c| c.is_ascii_digit())
        && w.chars().any(|c| c.is_ascii_alphabetic())
}

fn file_agent(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Antigravity => "agy",
        a => a.as_str(),
    }
}

/// Keep `screen` for `agent` at `version` in `dir`, unless the same screen is already
/// there or that version has [`MAX_PER_VERSION`] captures. The path, when saved.
pub fn save_in(
    dir: &Path,
    agent: AgentKind,
    version: Option<&str>,
    screen: &str,
) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let version: String = version
        .unwrap_or("unknown")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect();
    let text = redact(screen);
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .ok()?;
    let prefix = format!("{}-{version}-", file_agent(agent));
    let mut n = 0;
    for i in 1..=MAX_PER_VERSION {
        let p = dir.join(format!("{prefix}{i}.txt"));
        match std::fs::read_to_string(&p) {
            Ok(old) if old == text => return None,
            Ok(_) => continue,
            Err(_) => {
                n = i;
                break;
            }
        }
    }
    if n == 0 {
        return None;
    }
    let path = dir.join(format!("{prefix}{n}.txt"));
    let mut f = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    f.write_all(text.as_bytes()).ok()?;
    Some(path)
}

pub fn save(agent: AgentKind, version: Option<&str>, screen: &str) -> Option<PathBuf> {
    save_in(&dir(), agent, version, screen)
}

/// Every capture, oldest first.
pub fn list() -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir()) else {
        return vec![];
    };
    let mut v: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "txt"))
        .map(|p| {
            let t = p
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (t, p)
        })
        .collect();
    v.sort();
    v.into_iter().map(|(_, p)| p).collect()
}

/// The version of the agent binary at `bin`, from its install path
/// (…/codex/0.173.0/bin/codex, …/versions/2.1.0).
pub fn version_of_bin(bin: &Path) -> Option<String> {
    let real = std::fs::canonicalize(bin).ok()?;
    real.ancestors().find_map(crate::hook::version_from_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_bottom_capped_and_without_tokens() {
        let mut screen = String::new();
        for i in 0..100 {
            screen.push_str(&format!("transcript line {i}\n"));
        }
        screen.push_str(&"x".repeat(1000));
        screen.push_str("\nkey sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789 here\n");
        screen.push_str("Run this command?\n> 1. Yes\n  2. No\nesc to cancel\n\n\n");
        let r = redact(&screen);
        assert!(!r.contains("transcript line 0\n"), "{r}");
        assert!(r.contains("Run this command?\n> 1. Yes\n  2. No\nesc to cancel\n"));
        assert!(r.contains("key [redacted] here"), "{r}");
        assert!(r.lines().all(|l| l.chars().count() <= MAX_LINE));
        assert_eq!(r.lines().filter(|l| !l.is_empty()).count(), KEEP_LINES);
    }

    #[test]
    fn numbers_captures_skips_repeats_and_caps_them() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("unread-menus");
        let a = save_in(&d, AgentKind::Antigravity, Some("1.5.27"), "menu A\n").unwrap();
        assert!(a.ends_with("agy-1.5.27-1.txt"), "{a:?}");
        assert_eq!(
            save_in(&d, AgentKind::Antigravity, Some("1.5.27"), "menu A\n"),
            None
        );
        for i in 2..=MAX_PER_VERSION {
            let p = save_in(
                &d,
                AgentKind::Antigravity,
                Some("1.5.27"),
                &format!("menu {i}"),
            )
            .unwrap();
            assert!(p.ends_with(format!("agy-1.5.27-{i}.txt")));
        }
        assert_eq!(
            save_in(&d, AgentKind::Antigravity, Some("1.5.27"), "one more"),
            None
        );
        let c = save_in(&d, AgentKind::Codex, None, "menu").unwrap();
        assert!(c.ends_with("codex-unknown-1.txt"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&c).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
