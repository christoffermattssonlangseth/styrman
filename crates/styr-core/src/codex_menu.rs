//! Codex's menus as its terminal draws them, read back into a `TerminalPrompt`.
//! Shared by the terminal wrapper (`styr`) and the daemon, which re-reads a screen
//! an older wrapper couldn't.

use crate::ipc::TerminalPrompt;

/// Codex's approval menu (0.172.0), as `styr codex` sees it on screen:
/// ```text
///   Would you like to run the following command?
///   Environment: local
///   Reason: Do you want to allow creating menu.txt in the current workspace?
///   $ touch menu.txt
/// › 1. Yes, proceed (y)
///   2. Yes, and don't ask again for commands that start with `touch menu.txt` (p)
///   3. No, and tell Codex what to do differently (esc)
///   Press enter to confirm or esc to cancel
/// ```
/// Only an open menu counts: the footer must follow the options.
pub fn detect_codex_prompt(screen: &str) -> Option<TerminalPrompt> {
    if let Some(p) = detect_codex_hook_review(screen) {
        return Some(p);
    }
    let lines: Vec<&str> = screen.lines().collect();
    // "Press enter to confirm or esc to cancel" (approvals), "enter confirm · esc
    // skip" (e.g. "Hooks need review" at startup), "enter continue · esc back"
    // (trusting a new folder), "Press enter to continue".
    let footer = lines.iter().rposition(|l| {
        let l = l.trim_start();
        l.starts_with("Press enter to") || (l.starts_with("enter ") && l.contains(" · esc"))
    })?;
    // The options sit directly above the footer (blank lines aside, and the "↓"/"↑"
    // Codex draws there when the list scrolls: unskipped, it hid the options, and
    // the card swapped back and forth with "Waiting for you in the terminal").
    let mut end = footer;
    while end > 0 && lines[end - 1].trim().chars().all(|c| c == '↓' || c == '↑') {
        end -= 1;
    }
    // Options may wrap onto indented continuation lines in a narrow terminal.
    let continuation = |l: &str| {
        let t = l.trim_start();
        !t.is_empty() && l.len() - t.len() >= 4 && numbered(l).is_none()
    };
    let mut first_option = end;
    while first_option > 0
        && (numbered(lines[first_option - 1]).is_some() || continuation(lines[first_option - 1]))
    {
        first_option -= 1;
    }
    // The block must start at an option (not at wrapped detail text above it).
    while first_option < end && numbered(lines[first_option]).is_none() {
        first_option += 1;
    }
    let mut raw: Vec<(bool, String)> = Vec::new();
    for l in &lines[first_option..end] {
        match numbered(l) {
            Some((marked, label)) => raw.push((marked, label.to_owned())),
            None => {
                let last = raw.last_mut()?;
                // Codex breaks long words at '-' or '/'; don't add a space there.
                if !last.1.ends_with('-') && !last.1.ends_with('/') {
                    last.1.push(' ');
                }
                last.1.push_str(l.trim());
            }
        }
    }
    let mut options = Vec::new();
    let mut selected = 0;
    for (marked, label) in &raw {
        if *marked {
            selected = options.len();
        }
        // "Yes, proceed (y)" → "Yes, proceed": the shortcut means nothing on the phone.
        let label = label.trim();
        let label = match label.rfind(" (") {
            Some(i) if label.ends_with(')') && label.len() - i <= 8 => &label[..i],
            _ => label,
        };
        options.push(label.trim().to_owned());
    }
    // The question: the topmost line ending in '?' in the menu's block, which starts
    // after the transcript's last `•`/`›` line ("Reason: …?" lines are detail).
    let block_start = (0..first_option)
        .rev()
        .take(30)
        .find(|&i| {
            let l = lines[i].trim_start();
            l.starts_with('•') || l.starts_with('›')
        })
        .map_or(first_option.saturating_sub(30), |i| i + 1);
    let title_at = (block_start..first_option).find(|&i| lines[i].trim().ends_with('?'));
    // "Trust this folder? Codex can read, …": a question that the line goes on past.
    if title_at.is_none()
        && let Some(i) = (block_start..first_option).find(|&i| lines[i].contains("? "))
    {
        let line = lines[i].trim();
        let q = line.find("? ").expect("found") + 1;
        let detail: Vec<String> = std::iter::once(line[q..].trim().to_owned())
            .chain(
                lines[block_start..first_option]
                    .iter()
                    .enumerate()
                    .filter(|&(j, l)| block_start + j != i && !l.trim().is_empty())
                    .map(|(_, l)| l.trim().to_owned()),
            )
            .filter(|l| !l.is_empty())
            .collect();
        return (options.len() >= 2).then(|| TerminalPrompt {
            title: line[..q].to_owned(),
            detail: detail.join("\n"),
            options,
            selected,
            keys: Vec::new(),
        });
    }
    let title_at =
        title_at.or_else(|| (block_start..first_option).find(|&i| !lines[i].trim().is_empty()))?;
    // In a narrow pane the question wraps ("Would you like to run the following" /
    // "command?"): take the whole sentence, back to the start of its paragraph.
    let mut title_start = title_at;
    while title_start > block_start && !lines[title_start - 1].trim().is_empty() {
        title_start -= 1;
    }
    let title = lines[title_start..=title_at]
        .iter()
        .map(|l| l.trim())
        .collect::<Vec<_>>()
        .join(" ");
    let detail: Vec<String> = lines[title_at + 1..first_option]
        .iter()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect();
    (options.len() >= 2).then(|| TerminalPrompt {
        title,
        detail: detail.join("\n"),
        options,
        selected,
        keys: Vec::new(),
    })
}

/// Codex's review of one hook (0.173.0), after "Review hooks" at startup:
/// ```text
///   PreToolUse hooks
///   1 hook needs review before it can run.
/// › [!]  1  Unnamed hook · new
///   Event     PreToolUse
///   Source    User config - ~/.codex/hooks.json
///   Command   /Users/me/.styrman/codex/styr-hook codex PreToolUse
///   Trust     New hook - review required
///   t trust · esc back
/// ```
/// Answered with keys, not by picking a line: "Trust this hook" presses `t`, "Back" Esc.
fn detect_codex_hook_review(screen: &str) -> Option<TerminalPrompt> {
    let lines: Vec<&str> = screen.lines().collect();
    let footer = lines.iter().rposition(|l| !l.trim().is_empty())?;
    let f = lines[footer].trim();
    if !(f.starts_with("t trust") && f.contains("esc back")) {
        return None;
    }
    let field = |name: &str| {
        lines[..footer].iter().rev().find_map(|l| {
            let rest = l.trim().strip_prefix(name)?;
            rest.starts_with(char::is_whitespace)
                .then(|| rest.trim().to_owned())
        })
    };
    let event = field("Event").unwrap_or_else(|| "A".into());
    let mut detail = vec![format!(
        "{event} hook: {}",
        field("Command").unwrap_or_default()
    )];
    if let Some(src) = field("Source") {
        detail.push(format!("From {src}"));
    }
    Some(TerminalPrompt {
        title: "Trust this hook?".into(),
        detail: detail.join("\n"),
        options: vec!["Trust this hook".into(), "Back".into()],
        selected: 0,
        keys: vec!["t".into(), "esc".into()],
    })
}

/// `› 2. Label` / `  1. Label` → (selected, label).
pub fn numbered(line: &str) -> Option<(bool, &str)> {
    let t = line.trim_start();
    let (marked, rest) = match t.strip_prefix('›').or_else(|| t.strip_prefix('>')) {
        Some(r) => (true, r.trim_start()),
        None => (false, t),
    };
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    rest[digits..]
        .strip_prefix(". ")
        .map(|l| (marked, l.trim_end()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scrolled_approval_sent_as_plain_screen_text_is_read() {
        // What an older wrapper sends as "Waiting for you in the terminal".
        let s = "  Reason: Allow the commit?\n  $ git commit a.py b.py -m 'build'\n\u{203a} 1. Yes, proceed (y)\n  2. Yes, and don't ask again for commands that start with `git\n     commit a.py b.py -m 'build'` (p)\n\u{2193}\n  Press enter to confirm or esc to cancel";
        let p = detect_codex_prompt(s).expect("menu");
        assert_eq!(p.options.len(), 2, "{:?}", p.options);
        assert_eq!(p.options[0], "Yes, proceed");
        assert_eq!(p.selected, 0);
        assert!(p.detail.contains("$ git commit"), "{}", p.detail);
    }
}
