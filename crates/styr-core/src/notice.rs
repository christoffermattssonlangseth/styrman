//! Claude Code's updater notices, which are screen furniture and not part of a reply.

/// Updater notices can occupy their own row or sit to the right of the footer.
/// Match complete notices so a reply can discuss restarting or updating Claude.
pub fn claude_update_notice(line: &str) -> bool {
    let line = line.trim();
    let notice = match line.rsplit_once("  ") {
        Some((footer, notice))
            if footer.starts_with(['⏸', '⏵']) || footer.starts_with("? for shortcuts") =>
        {
            notice
        }
        _ => line,
    };
    let notice = notice.trim_start_matches(['✓', '✔', '✗', '✘']).trim();
    let (message, action) = notice
        .split_once(['·', '—', '–', '!'])
        .or_else(|| notice.split_once(" - "))
        .map_or((notice, ""), |(message, action)| {
            (message.trim(), action.trim())
        });
    // The terminal reader (`screen_lines`) adds Markdown markers directly against styled words.
    let message = message.trim_matches(['*', '`']);
    let restart = ["restart to apply", "/restart to apply", "restart to update"];
    let matches = |text: &str, options: &[&str]| {
        options
            .iter()
            .any(|option| text.eq_ignore_ascii_case(option))
    };
    let action = action.trim_matches(['*', '`']);
    match action {
        "" => {
            matches(
                message,
                &["update installed", "update available", "auto-update failed"],
            ) || matches(message, &restart)
        }
        _ if message.eq_ignore_ascii_case("update installed") => matches(action, &restart),
        _ if message.eq_ignore_ascii_case("update available") => matches(
            &action.replace(['*', '`'], ""),
            &[
                "run claude update",
                "run: brew upgrade claude-code",
                "run: brew upgrade claude-code@latest",
                "run: winget upgrade anthropic.claudecode",
            ],
        ),
        _ if message.eq_ignore_ascii_case("auto-update failed") => matches(
            &action.replace(['*', '`'], ""),
            &[
                "run claude doctor",
                "try claude doctor",
                "try claude doctor or npm i -g @anthropic-ai/claude-code",
            ],
        ),
        _ => false,
    }
}

/// A live preview without its notice lines (wrappers from before they stripped
/// them still send them). `None` when nothing else is left.
pub fn strip_claude_update_notices(text: String) -> Option<String> {
    if !text.lines().any(claude_update_notice) {
        return Some(text);
    }
    let kept: Vec<&str> = text.lines().filter(|l| !claude_update_notice(l)).collect();
    let kept = kept.join("\n");
    let kept = kept.trim_end();
    (!kept.is_empty()).then(|| kept.to_owned())
}
