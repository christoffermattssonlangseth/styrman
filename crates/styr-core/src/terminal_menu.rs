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

/// Read the contiguous choice rows by their indentation. A cursor occupies the
/// two columns immediately before the text; the other rows indent past it.
pub fn claude_arrow_prompt(lines: &[&str]) -> Option<TerminalPrompt> {
    let cursor = lines
        .iter()
        .rposition(|line| line.trim_start().starts_with("❯ "))?;
    let indent = lines[cursor].len() - lines[cursor].trim_start().len() + 2;
    let sibling = |line: &&str| {
        let label = line.trim();
        !label.is_empty()
            && !label.starts_with('❯')
            && line.len() - line.trim_start().len() == indent
    };
    if !lines[cursor + 1..].iter().all(sibling) {
        return None;
    }
    let first = cursor
        - lines[..cursor]
            .iter()
            .rev()
            .take_while(|line| sibling(line))
            .count();
    if lines.len() - first < 2 {
        return None;
    }
    let options: Vec<_> = lines[first..]
        .iter()
        .map(|line| line.trim().trim_start_matches("❯ ").to_owned())
        .collect();
    if options.iter().any(|label| numbered(label).is_some()) {
        return None;
    }
    let context = lines[..first]
        .rsplit(|line| line.trim().starts_with('─'))
        .next()?;
    let detail = context.join("\n").trim().to_owned();
    let title = detail
        .lines()
        .next()
        .map(str::trim)
        .unwrap_or("Choose an option in the terminal")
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
