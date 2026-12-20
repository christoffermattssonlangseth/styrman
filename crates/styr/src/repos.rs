use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::checks::ChecksState;
use styr_core::ids::SessionId;
use styr_core::ipc::{Client, RepoDigest, RepoSession, Request, Response, SessionRole};
use styr_core::paths::Paths;

pub(crate) fn run(since: &str, json: bool) -> Result<()> {
    let since_ms = since_ms(since, crate::now_ms())?;
    let Response::Repos { repos, truncated } = Client::new(Paths::resolve().socket)
        .with_timeout(Some(Duration::from_secs(60)))
        .call(&Request::ListRepos { since_ms })?
    else {
        bail!("unexpected repo digest response");
    };
    if truncated {
        eprintln!("Repo digest reached its size limit. Some sessions were omitted.");
    }
    crate::write_stdout(format_args!("{}", render(&repos, json)?))?;
    Ok(())
}

fn since_ms(value: &str, now: i64) -> Result<i64> {
    let (amount, unit) = value.split_at(
        value
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(value.len()),
    );
    let unit_ms = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 604_800_000,
        _ => bail!("--since expects a duration such as 30m, 24h or 7d"),
    };
    amount
        .parse::<i64>()
        .context("invalid --since duration")?
        .checked_mul(unit_ms)
        .and_then(|duration| now.checked_sub(duration))
        .context("--since duration is too large")
}

fn render(repos: &[RepoDigest], json: bool) -> Result<String> {
    if json {
        return Ok(format!("{}\n", serde_json::to_string_pretty(repos)?));
    }
    if repos.is_empty() {
        return Ok("no live or recently ended shared sessions\n".into());
    }
    let now = crate::now_ms();
    let mut out = Vec::new();
    for (index, repo) in repos.iter().enumerate() {
        if index != 0 {
            writeln!(out)?;
        }
        let root = repo
            .root
            .as_deref()
            .map(crate::shorten_home)
            .unwrap_or_else(|| "(unknown folder)".into());
        let priority = if repo.needs_you { " · needs you" } else { "" };
        writeln!(out, "{}{priority}", compact(&root, 140))?;

        let ids: HashSet<_> = repo.sessions.iter().map(|s| &s.id).collect();
        let mut children = HashMap::<_, Vec<_>>::new();
        let mut stack = Vec::new();
        for session in &repo.sessions {
            match session.helper_of.as_ref().filter(|id| ids.contains(id)) {
                Some(parent) => children.entry(parent).or_default().push(session),
                None => stack.push((session, 1)),
            }
        }
        let mut shown = HashSet::new();
        stack.reverse();
        // The second pass also prints all rows if historical helper IDs form a cycle.
        for seed in &repo.sessions {
            if stack.is_empty() {
                stack.push((seed, 1));
            }
            while let Some((session, depth)) = stack.pop() {
                if shown.insert(&session.id) {
                    write_session(&mut out, session, depth, now)?;
                    if let Some(helpers) = children.get(&session.id) {
                        stack.extend(helpers.iter().rev().map(|helper| (*helper, depth + 1)));
                    }
                }
            }
        }
    }
    Ok(String::from_utf8(out)?)
}

fn write_session(
    out: &mut impl Write,
    s: &RepoSession,
    depth: usize,
    now: i64,
) -> std::io::Result<()> {
    let status = match s.status {
        SessionStatus::Working => "working",
        SessionStatus::NeedsApproval => "needs you",
        SessionStatus::Waiting => "waiting",
        SessionStatus::Done => "done",
        SessionStatus::Error => "error",
    };
    let name = match (s.role, s.name.as_deref()) {
        (Some(SessionRole::Lead), Some(name)) if name != "Lead" => {
            format!("Lead ({})", compact(name, 70))
        }
        (Some(SessionRole::Lead), _) => "Lead".into(),
        (_, Some(name)) => compact(name, 76),
        _ => "Untitled".into(),
    };
    let indent = "  ".repeat(depth);
    write!(
        out,
        "{indent}{} {} {name} · {status}",
        short_id(&s.id),
        s.agent
    )?;
    if let Some(tree) = &s.worktree {
        let branch = compact(s.branch.as_deref().unwrap_or("detached"), 72);
        write!(
            out,
            " · {branch} @ {}",
            compact(&crate::shorten_home(tree), 120)
        )?;
    }
    if let Some(parent) = &s.helper_of {
        write!(out, " · helper of {}", short_id(parent))?;
    }
    if s.approvals.count > 0 {
        write!(out, " · {} open", s.approvals.count)?;
        if let Some(title) = &s.approvals.newest_title {
            write!(out, " ({})", compact(title, 80))?;
        }
    }
    if let Some(brief) = &s.checks {
        let result = if brief.state == ChecksState::Passed {
            "pass"
        } else {
            "fail"
        };
        let finished = brief
            .started_ms
            .saturating_add(brief.duration_ms.unwrap_or(0).min(i64::MAX as u64) as i64);
        write!(
            out,
            " · checks {result} {} ago",
            crate::ago(now.saturating_sub(finished))
        )?;
    }
    if let Some(reply) = &s.last_reply {
        write!(out, " · {}", compact(reply, 96))?;
    }
    writeln!(out)
}

fn short_id(id: &SessionId) -> &str {
    let id = id.as_str();
    id.get(id.len().saturating_sub(8)..).unwrap_or(id)
}

fn compact(text: &str, width: usize) -> String {
    let mut chars = text.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut clipped: String = chars.by_ref().take(width).collect();
    if chars.next().is_some() {
        clipped.pop();
        clipped.push('…');
    }
    clipped
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::json;

    #[test]
    fn repos_since_duration() {
        let now = 1_800_000_000_000;
        assert_eq!(since_ms("24h", now).unwrap(), now - 86_400_000);
        assert_eq!(since_ms("30m", now).unwrap(), now - 1_800_000);
        assert_eq!(since_ms("0s", now).unwrap(), now);
        for bad in ["-1h", "h", "2", "garbage", "9223372036854775807d"] {
            assert!(since_ms(bad, now).is_err(), "{bad}");
        }
    }

    #[test]
    fn repos_json_is_an_array_and_text_puts_helpers_below_their_lead() {
        let cli = crate::Cli::try_parse_from(["styr", "repos", "--json"]).unwrap();
        assert!(matches!(cli.cmd, crate::Cmd::Repos { since, json: true } if since == "24h"));
        let fixture = json!([{
            "root": "/repo",
            "git": true,
            "needs_you": false,
            "updated_ms": 2,
            "sessions": [{
                "id": "helper", "agent": "codex", "name": "Helper", "status": "working",
                "updated_ms": 2, "cwd": "/worktree", "worktree": "/worktree", "branch": "topic",
                "helper_of": "parent", "approvals": {"count": 0, "newest_title": null},
                "last_reply": null, "checks": null,
            }, {
                "id": "parent", "agent": "claude", "name": "Lead", "role": "lead", "status": "waiting",
                "updated_ms": 1, "cwd": "/repo", "worktree": "/repo", "branch": "main",
                "helper_of": null, "approvals": {"count": 0, "newest_title": null},
                "last_reply": null, "checks": null,
            }],
        }]);
        let repos: Vec<RepoDigest> = serde_json::from_value(fixture.clone()).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&render(&repos, true).unwrap()).unwrap(),
            fixture
        );
        let text = render(&repos, false).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], "/repo");
        assert!(
            lines[1].starts_with("  parent claude Lead · waiting"),
            "{text}"
        );
        assert!(
            lines[2].starts_with("    helper codex Helper · working"),
            "{text}"
        );
    }
}
