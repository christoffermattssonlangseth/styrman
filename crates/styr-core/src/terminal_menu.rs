//! Screen-reading rules shared by the wrapper and daemon.

use crate::{agy_menu::numbered, ipc::TerminalPrompt};

/// A Claude menu whose footer confirms that Enter picks the highlighted row.
pub fn claude_confirm_rows<'a, 's>(lines: &'a [&'s str]) -> Option<&'a [&'s str]> {
    let footer = lines.iter().rposition(|line| !line.trim().is_empty())?;
    let footer_text = lines[footer].to_ascii_lowercase();
    if !["enter to confirm", "enter to select", "enter confirm"]
        .iter()
        .any(|hint| footer_text.contains(hint))
    {
        return None;
    }
    let last = lines[..footer]
        .iter()
        .rposition(|line| !line.trim().is_empty())?;
    Some(&lines[..=last])
}

/// A Claude picker that can be handled in its terminal even if its layout is
/// too ambiguous to offer as a card.
pub fn claude_arrow_candidate(lines: &[&str]) -> bool {
    claude_confirm_rows(lines)
        .is_some_and(|rows| rows.iter().any(|row| row.trim_start().starts_with("❯ ")))
}

/// Read a single column of contiguous, one-line choices. The cursor occupies
/// the two columns immediately before the text; siblings indent past it.
pub fn claude_arrow_prompt(lines: &[&str]) -> Option<TerminalPrompt> {
    let rows = claude_confirm_rows(lines)?;
    let footer = lines
        .iter()
        .rev()
        .find(|line| !line.trim().is_empty())?
        .trim();
    let mut hints = footer
        .split('·')
        .map(|hint| hint.trim().to_ascii_lowercase());
    if !matches!(
        hints.next().as_deref(),
        Some("enter to confirm" | "enter to select" | "enter confirm")
    ) || !matches!(
        hints.next().as_deref(),
        None | Some("esc to cancel" | "esc to exit")
    ) || hints.next().is_some()
    {
        return None;
    }

    let mut cursors = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.trim_start().starts_with("❯ "));
    let (cursor, selected_row) = cursors.next()?;
    if cursors.next().is_some() {
        return None;
    }
    let indentation = |row: &str| row.len() - row.trim_start_matches(' ').len();
    let indent = indentation(selected_row) + 2;
    let sibling = |row: &&str| !row.trim().is_empty() && indentation(row) == indent;
    if !rows[cursor + 1..].iter().all(sibling) {
        return None;
    }
    let first = cursor
        - rows[..cursor]
            .iter()
            .rev()
            .take_while(|row| sibling(row))
            .count();
    let context = rows[..first]
        .rsplit(|line| line.trim().starts_with('─'))
        .next()?;
    let previous = context.iter().rev().find(|row| !row.trim().is_empty());
    if rows.len() - first < 2 || previous.is_some_and(|row| indentation(row) >= indent) {
        return None;
    }

    let mut options = Vec::new();
    for row in &rows[first..] {
        let label = row.trim_start().trim_start_matches("❯ ").trim_end();
        if label.is_empty()
            || label.chars().count() > 48
            || numbered(label).is_some()
            || label
                .chars()
                .any(|c| (c.is_whitespace() && c != ' ') || c.is_control())
            || [
                "  ", " - ", " — ", " – ", " · ", " • ", ": ", "|", "│", "…", "...", "↑", "↓", "▲",
                "▼",
            ]
            .iter()
            .any(|separator| label.contains(separator))
            || options.iter().any(|other| other == label)
        {
            return None;
        }
        options.push(label.to_owned());
    }
    if context.iter().rev().take(2).any(|line| {
        let line = line.trim().to_ascii_lowercase();
        line.contains("more above")
            || line.contains("more below")
            || line.starts_with("scroll")
            || line.starts_with(['↑', '↓', '▲', '▼', '…'])
    }) {
        return None;
    }

    let detail = context.join("\n").trim().to_owned();
    let title = detail
        .lines()
        .next()
        .unwrap_or("Choose an option in the terminal")
        .trim()
        .to_owned();
    Some(TerminalPrompt {
        title,
        detail,
        options,
        selected: cursor - first,
        keys: Vec::new(),
    })
}

/// Returns its lines (the bottom of the screen) for the phone. This is the safety
/// net under the menus Styrman reads: a question no one taught it still reaches
/// the phone, where the terminal view's keys answer it.
pub fn waiting_dialog(screen: &str) -> Option<String> {
    const FOOTERS: [&str; 13] = [
        "enter to select",
        "enter to confirm",
        "enter confirm",
        "enter continue",
        "press enter",
        "esc to cancel",
        "esc to go back",
        "esc back",
        "↑/↓",
        "tab/arrow keys",
        "(y/n)",
        "[y/n]",
        "to navigate",
    ];
    // A status line at work, such as a spinner's "(esc to cancel)", is no dialog.
    const AT_WORK: [&str; 4] = [
        "continuing automatically",
        "continuing shortly",
        "thinking",
        "…",
    ];
    let lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    let bottom = &lines[lines.len().saturating_sub(16)..];
    let tail = &bottom[bottom.len().saturating_sub(4)..];
    // The agent's own input box is showing: anything typed there is no dialog.
    if tail.iter().any(|l| {
        let l = l.to_lowercase();
        ["for shortcuts", "shift+tab to cycle", "esc to interrupt"]
            .iter()
            .any(|w| l.contains(w))
    }) {
        return None;
    }
    let footer = tail.iter().any(|l| {
        let l = l.to_lowercase();
        FOOTERS.iter().any(|f| l.contains(f)) && !AT_WORK.iter().any(|w| l.contains(w))
    });
    footer.then(|| {
        bottom
            .iter()
            .map(|l| l.trim_end())
            .collect::<Vec<_>>()
            .join("\n")
    })
}
