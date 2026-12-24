use anyhow::{Context, Result, bail};
use styr_core::audit::AuditEntry;
use styr_core::event::now_ms;
use styr_core::ipc::{Request, Response};
use unicode_width::UnicodeWidthStr;

pub fn run(since: &str, limit: usize, person: Option<String>, json: bool) -> Result<()> {
    let Response::Audit { entries } = crate::call(Request::Audit {
        since_ms: since_ms(since, now_ms())?,
        limit,
        person,
    })?
    else {
        bail!("unexpected response");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
    } else {
        print_table(&entries)?;
    }
    Ok(())
}

fn since_ms(value: &str, now: i64) -> Result<i64> {
    let (amount, unit_ms) = if let Some(hours) = value.strip_suffix('h') {
        (hours, 3_600_000)
    } else if let Some(days) = value.strip_suffix('d') {
        (days, 86_400_000)
    } else {
        return value
            .parse()
            .context("--since expects hours, days, or Unix milliseconds");
    };

    let amount: i64 = amount.parse().context("invalid --since duration")?;
    if amount < 0 {
        bail!("--since duration must be nonnegative");
    }
    amount
        .checked_mul(unit_ms)
        .and_then(|duration| now.checked_sub(duration))
        .context("--since duration is too large")
}

fn print_table(entries: &[AuditEntry]) -> Result<()> {
    let width = crate::pty::winsize(libc::STDOUT_FILENO)
        .map(|size| usize::from(size.ws_col))
        .filter(|&cols| cols > 0)
        .unwrap_or(100);
    let print_row = |time: &str, kind: &str, actor: &str, session: &str, detail: &str| {
        let actor = clip(actor, 16);
        let session = clip(session, 8);
        let actor_padding = " ".repeat(16 - actor.width());
        let session_padding = " ".repeat(8 - session.width());
        let row = format!(
            "{time:<11}  {kind:<13}  {actor}{actor_padding}  {session}{session_padding}  {detail}"
        );
        println!("{}", clip(row.trim_end(), width));
    };
    print_row("TIME", "KIND", "PERSON", "SESSION", "DETAIL");
    for entry in entries {
        let kind = serde_json::to_value(entry.kind)?;
        let actor = entry.person_id.as_deref().or(entry.device_id.as_deref());
        let session = entry.session.as_deref().unwrap_or("-");
        let start = session.char_indices().rev().nth(7).map_or(0, |(i, _)| i);
        print_row(
            &local_time(entry.at_ms),
            kind.as_str().unwrap_or("-"),
            &one_line(actor.unwrap_or("-")),
            &one_line(&session[start..]),
            &one_line(&entry.detail),
        );
    }
    Ok(())
}

fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            '\u{2028}' | '\u{2029}' => ' ',
            ch if ch.is_control() => ' ',
            ch => ch,
        })
        .collect()
}

fn clip(value: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if value.width() <= width {
        return value.to_owned();
    }
    for (index, ch) in value.char_indices() {
        if value[..index + ch.len_utf8()].width() >= width {
            return format!("{}…", &value[..index]);
        }
    }
    unreachable!("the full text exceeds the requested width")
}

pub(crate) fn local_time(at_ms: i64) -> String {
    local_format(at_ms, c"%m-%d %H:%M")
}

/// "Thu 14:00": for the weekly pace sentence.
pub(crate) fn local_weekday_time(at_ms: i64) -> String {
    local_format(at_ms, c"%a %H:%M")
}

fn local_format(at_ms: i64, format: &std::ffi::CStr) -> String {
    let seconds = at_ms.div_euclid(1_000) as libc::time_t;
    let mut local = std::mem::MaybeUninit::<libc::tm>::uninit();
    let mut out = [0; 32];
    // SAFETY: localtime_r initializes local on success. strftime writes into out.
    let len = unsafe {
        if libc::localtime_r(&seconds, local.as_mut_ptr()).is_null() {
            return "-".into();
        }
        libc::strftime(out.as_mut_ptr().cast(), out.len(), format.as_ptr(), local.as_ptr())
    };
    String::from_utf8_lossy(&out[..len]).into_owned()
}

/// The next time the local clock reads `hour:minute`, in epoch seconds after `now_secs`.
pub(crate) fn next_local_clock(hour: i32, minute: i32, now_secs: i64) -> Option<i64> {
    let now = now_secs as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: localtime_r initializes tm on success; mktime only reads and normalizes it.
    unsafe {
        if libc::localtime_r(&now, tm.as_mut_ptr()).is_null() {
            return None;
        }
        let mut tm = tm.assume_init();
        tm.tm_hour = hour;
        tm.tm_min = minute;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        let mut at = libc::mktime(&mut tm);
        if at <= now {
            tm.tm_mday += 1;
            tm.tm_isdst = -1;
            at = libc::mktime(&mut tm);
        }
        (at > now).then_some(at as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_local_clock_is_the_coming_occurrence() {
        let now = 1_800_000_000;
        for (h, m) in [(0, 0), (12, 30), (23, 59)] {
            let at = next_local_clock(h, m, now).unwrap();
            assert!(at > now && at <= now + 25 * 3600, "{h}:{m} -> {}", at - now);
            assert!(local_format(at * 1000, c"%H:%M").starts_with(&format!("{h:02}:{m:02}")));
        }
    }

    #[test]
    fn parses_relative_and_absolute_times() {
        let now = 1_800_000_000_000;
        assert_eq!(since_ms("24h", now).unwrap(), now - 86_400_000);
        assert_eq!(since_ms("7d", now).unwrap(), now - 604_800_000);
        assert_eq!(since_ms("1234", now).unwrap(), 1234);
        assert!(since_ms("-1h", now).is_err());
        assert!(since_ms("9223372036854775807d", now).is_err());
    }

    #[test]
    fn sanitizes_and_clips_table_text() {
        assert_eq!(one_line("a\nb\x1bc\u{2028}d"), "a b c d");
        assert_eq!(clip("界界界", 5), "界界…");
    }
}
