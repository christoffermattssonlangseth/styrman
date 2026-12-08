//! agy's menus as its terminal draws them, read back into a `TerminalPrompt`.
//! Shared by the terminal wrapper (`styr`) and the daemon, which re-reads a screen
//! an older wrapper couldn't.

use crate::ipc::TerminalPrompt;

/// agy's menus (permissions, file edits, plan approvals, questions, workspace trust):
///
/// ```text
/// Requesting permission for:
///    touch agy-probe2.txt
/// Run this command?
/// > 1. Yes, run command
///   2. Yes, and always allow in this conversation for …
///   4. No, cancel
///
///   ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command
/// ```
///
/// Anchored on the live footer at the bottom of the screen and parsed upward, so
/// wrapped options stay intact, a `?` in the command/detail never cuts the prompt
/// short, and past transcript text that looks like a menu is ignored.
pub fn detect_agy_prompt(screen: &str) -> Option<TerminalPrompt> {
    let lines: Vec<&str> = screen.lines().collect();
    let footer = agy_footer(&lines)?;
    // Options sit directly above the footer (blank lines aside).
    let mut end = footer;
    while end > 0 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let (first_option, options, selected) =
        parse_agy_numbered(&lines, end).or_else(|| parse_agy_unnumbered(&lines, end))?;
    let block_start = first_option.saturating_sub(30);
    let title_at = find_agy_title(&lines, block_start, first_option)?;
    let title = lines[title_at].trim().to_owned();
    let detail = agy_detail(&lines, block_start, title_at, first_option);
    Some(TerminalPrompt {
        title,
        detail: detail.join("\n"),
        options,
        selected,
        keys: Vec::new(),
    })
}

/// Live footer at the bottom of an agy menu (case-insensitive):
/// `↑/↓ Navigate · tab Amend · …`, `↑/↓ Navigate · enter Confirm`,
/// `↑/↓ navigate · 1-3 select · enter confirm · esc dismiss`,
/// `y/enter confirm · n/esc cancel`.
/// Nothing like `? for shortcuts` (the idle input box) may sit below it.
fn agy_footer(lines: &[&str]) -> Option<usize> {
    let footer = lines.iter().rposition(|l| {
        let lower = l.to_lowercase();
        (lower.contains("↑/↓") && lower.contains("navigate")) || lower.contains("enter confirm")
    })?;
    let below = &lines[footer + 1..];
    if below.iter().any(|l| l.contains("? for shortcuts")) {
        return None;
    }
    // At most agy's status bar (mode · model · effort) may appear below the footer.
    if below.iter().filter(|l| !l.trim().is_empty()).count() > 3 {
        return None;
    }
    Some(footer)
}

/// Numbered agy options above `end` (`> 1. Label` / `  2. Label`), joining wrapped
/// continuation lines onto their option.
fn parse_agy_numbered(lines: &[&str], end: usize) -> Option<(usize, Vec<String>, usize)> {
    let continuation = |l: &str| {
        let t = l.trim_start();
        !t.is_empty() && l.len() - t.len() >= 4 && numbered(l).is_none()
    };
    let mut first = end;
    while first > 0 && (numbered(lines[first - 1]).is_some() || continuation(lines[first - 1])) {
        first -= 1;
    }
    // agy 1.5.26 wraps a long option at column 0 (`  2. Yes, and always allow … with` /
    // `'git add'`), which stops the scan above. Then the menu still runs up to its
    // `1.` option without a blank line between: take everything up to it.
    if first < end
        && !lines[first]
            .trim_start()
            .trim_start_matches(['>', '›'])
            .trim_start()
            .starts_with("1. ")
    {
        let mut up = first;
        while up > 0 && !lines[up - 1].trim().is_empty() {
            up -= 1;
            if numbered(lines[up]).is_some()
                && lines[up]
                    .trim_start()
                    .trim_start_matches(['>', '›'])
                    .trim_start()
                    .starts_with("1. ")
            {
                first = up;
                break;
            }
        }
    }
    while first < end && numbered(lines[first]).is_none() {
        first += 1;
    }
    let mut options: Vec<String> = Vec::new();
    let mut selected = None;
    for l in &lines[first..end] {
        match numbered(l) {
            Some((marked, label)) => {
                if marked {
                    selected = Some(options.len());
                }
                options.push(label.trim().to_owned());
            }
            None => {
                let last = options.last_mut()?;
                if !last.ends_with('-') && !last.ends_with('/') {
                    last.push(' ');
                }
                last.push_str(l.trim());
            }
        }
    }
    let selected = selected?;
    (options.len() >= 2).then_some((first, options, selected))
}

/// Unnumbered agy options above `end` (`> Yes, I trust this folder` / `  No, exit`),
/// joining deeper-indented wrapped lines onto the option above them.
fn parse_agy_unnumbered(lines: &[&str], end: usize) -> Option<(usize, Vec<String>, usize)> {
    let mut first = end;
    while first > 0 && !lines[first - 1].trim().is_empty() {
        first -= 1;
    }
    let block = &lines[first..end];
    // Find the column where option text starts (from the `> ` marked line, or the
    // shallowest non-empty line in the block).
    let marker_col = block.iter().find_map(|l| {
        let lead = l.len() - l.trim_start().len();
        l.trim_start().starts_with('>').then_some(lead)
    })?;
    let text_col = marker_col + 2;
    let mut options: Vec<String> = Vec::new();
    let mut selected = None;
    for l in block {
        let t = l.trim();
        if t.is_empty() {
            continue;
        }
        let lead = l.len() - l.trim_start().len();
        if let Some(rest) = t.strip_prefix('>') {
            selected = Some(options.len());
            options.push(rest.trim().to_owned());
        } else if !options.is_empty() && lead >= text_col + 2 {
            let last = options.last_mut().expect("checked");
            if !last.ends_with('-') && !last.ends_with('/') {
                last.push(' ');
            }
            last.push_str(t);
        } else {
            options.push(t.to_owned());
        }
    }
    let selected = selected?;
    (options.len() >= 2).then_some((first, options, selected))
}

/// The heading line of a permission block (`Requesting permission for:`,
/// `Requesting your permission to open URL:`, `Requesting permission for a one-time
/// admin escalation. …`), not the question itself.
fn is_agy_permission_heading(t: &str) -> bool {
    t.starts_with("Requesting permission") || t.starts_with("Requesting your permission")
}

/// The question or prompt title above `first_option`: prefers the last `?` line,
/// else a `Question …` line or a `…:` prompt (such as `Select login method:`) that
/// isn't a section header like `Accessing workspace:`.
fn find_agy_title(lines: &[&str], block_start: usize, first_option: usize) -> Option<usize> {
    let slice = &lines[block_start..first_option];
    if let Some(rel) = slice.iter().rposition(|l| l.trim().ends_with('?')) {
        return Some(block_start + rel);
    }
    slice
        .iter()
        .rposition(|l| {
            let t = l.trim();
            t.starts_with("Question ")
                || (t.ends_with(':')
                    && !is_agy_permission_heading(t)
                    && !t.contains("Accessing workspace:"))
        })
        .map(|rel| block_start + rel)
}

/// Detail lines for an agy menu: what sits under a permission/workspace/plan heading
/// above `title_at`, plus any explanatory lines between `title_at` and the options.
fn agy_detail(
    lines: &[&str],
    block_start: usize,
    title_at: usize,
    first_option: usize,
) -> Vec<String> {
    let mut detail: Vec<String> = Vec::new();
    let above = &lines[block_start..title_at];
    if let Some(rel) = above
        .iter()
        .rposition(|l| is_agy_permission_heading(l.trim()))
    {
        let req = block_start + rel;
        let from = if lines[req].trim().ends_with(':') {
            req + 1
        } else {
            req
        };
        for l in &lines[from..title_at] {
            let t = l.trim();
            if !t.is_empty() {
                detail.push(t.to_owned());
            }
        }
    } else if let Some(rel) = above
        .iter()
        .rposition(|l| l.contains("Accessing workspace:"))
    {
        let ws = block_start + rel;
        if let Some(path) = lines[ws + 1..title_at]
            .iter()
            .map(|l| l.trim())
            .find(|p| !p.is_empty())
        {
            detail.push(path.to_owned());
        }
    } else if let Some(rel) = above
        .iter()
        .rposition(|l| l.trim().starts_with("Your Plan:"))
    {
        let plan = block_start + rel;
        for l in &lines[plan..title_at] {
            let t = l.trim();
            if !t.is_empty() {
                detail.push(t.to_owned());
            }
        }
    } else {
        // E.g. "Edit: src/main.rs" / "New file: foo.txt" right above the question.
        let mut cur = title_at;
        while cur > block_start && lines[cur - 1].trim().is_empty() {
            cur -= 1;
        }
        let mut top = cur;
        while top > block_start && !lines[top - 1].trim().is_empty() {
            top -= 1;
        }
        let labelled = |t: &str| {
            [
                "Edit: ",
                "New file: ",
                "File: ",
                "Path: ",
                "URL: ",
                "Tool: ",
                "Reason: ",
            ]
            .iter()
            .any(|p| t.starts_with(p))
        };
        if lines[top..cur].iter().any(|l| labelled(l.trim())) {
            for l in &lines[top..cur] {
                let t = l.trim();
                if !t.is_empty() {
                    detail.push(t.to_owned());
                }
            }
        }
    }
    for l in &lines[title_at + 1..first_option] {
        let t = l.trim();
        if !t.is_empty() {
            detail.push(t.to_owned());
        }
    }
    detail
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

    /// agy 1.5.26 at 80 columns: long options wrap at column 0, a `Command` heading
    /// and rule sit above, and `esc to cancel … auto · Gemini` below the footer.
    const AGY_1_5_26: &str = "● Editing 1 file (team.rs) (ctrl+o to expand)\nCommand\n────────────────────────────────────────────────────────────────────────────────\nReason: the auto-run safety check did not complete\nRequesting permission for:\n   git add docs/plans/workspaces-hardening.md && git commit -m \"Document\ncurrent team workspace rules and hardening audit\"\nRun this command?\n> 1. Yes, run command\n  2. Yes, and always allow in this conversation for commands that start with\n'git add'\n  3. Yes, and always allow for commands that start with 'git add' (Persist to\nsettings.json)\n  4. No, cancel\n  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command\nesc to cancel                                      auto · Gemini";

    #[test]
    fn reads_a_menu_whose_options_wrap_at_column_zero() {
        let p = detect_agy_prompt(AGY_1_5_26).expect("menu");
        assert_eq!(p.title, "Run this command?");
        assert_eq!(p.selected, 0);
        assert_eq!(
            p.options,
            vec![
                "Yes, run command",
                "Yes, and always allow in this conversation for commands that start with 'git add'",
                "Yes, and always allow for commands that start with 'git add' (Persist to settings.json)",
                "No, cancel",
            ]
        );
        assert!(
            p.detail
                .contains("git add docs/plans/workspaces-hardening.md"),
            "{}",
            p.detail
        );
    }
}
