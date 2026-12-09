//! Styrman's Codex hooks: entries in `$CODEX_HOME/hooks.json` that run a small shim
//! (`~/.styrman/codex/styr-hook`), which forwards to `styr hook codex <event>`.
//!
//! Other hooks in the file (the user's own, other tools') are kept as they are; only
//! entries running our shim are replaced. Codex asks the user to trust new or changed
//! hooks once ("Trust all and continue"); we never trust them on the user's behalf.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// The events Styrman listens to. PermissionRequest is left out on purpose: Codex
/// shows its own menu only after that hook returns, and `styr codex` relays the menu.
pub const EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "Stop",
    "SessionEnd",
];

/// Seconds (measured on 0.172.0: Codex hook timeouts are in seconds).
const TIMEOUT_SECS: u64 = 30;

const SHIM: &str = include_str!("../../../plugins/agy/styrman/bin/styr-hook");
/// How to talk to other shared agents (`styr ask`), as a Codex skill.
const PEERS_SKILL: &str = include_str!("../../../plugins/codex/styrman-peers.SKILL.md");
/// How to show the user a figure on the phone (`styr show`).
const SHOW_SKILL: &str = include_str!("../../../plugins/codex/styrman-show.SKILL.md");

fn peers_skill_path() -> Option<PathBuf> {
    Some(codex_home()?.join("skills/styrman-peers/SKILL.md"))
}

fn show_skill_path() -> Option<PathBuf> {
    Some(codex_home()?.join("skills/styrman-show/SKILL.md"))
}
const MARKER: &str = "/.styrman/codex/styr-hook";

pub fn codex_home() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))
}

fn shim_path() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("HOME")?).join(".styrman/codex/styr-hook"))
}

fn ours(entry: &Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hs| {
        hs.iter()
            .any(|h| h["command"].as_str().is_some_and(|c| c.contains(MARKER)))
    })
}

/// `hooks.json` with Styrman's entries (re)placed and everything else kept.
pub fn merged(existing: Option<Value>, shim: &str) -> Value {
    let mut doc = existing
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    if !doc["hooks"].is_object() {
        doc["hooks"] = json!({});
    }
    let hooks = doc["hooks"].as_object_mut().expect("object");
    for groups in hooks.values_mut() {
        if let Some(a) = groups.as_array_mut() {
            a.retain(|g| !ours(g));
        }
    }
    hooks.retain(|_, g| g.as_array().is_none_or(|a| !a.is_empty()));
    for ev in EVENTS {
        let entry = json!({"hooks": [{
            "type": "command",
            "command": format!("{shim} codex {ev}"),
            "timeout": TIMEOUT_SECS,
        }]});
        match hooks.get_mut(*ev).and_then(Value::as_array_mut) {
            Some(a) => a.push(entry),
            None => {
                hooks.insert((*ev).to_owned(), json!([entry]));
            }
        }
    }
    doc
}

/// Whether hooks.json already has exactly our entries.
pub fn installed() -> bool {
    let (Some(home), Some(shim)) = (codex_home(), shim_path()) else {
        return false;
    };
    let shim_ok = std::fs::read_to_string(&shim).is_ok_and(|s| s == SHIM);
    let Ok(text) = std::fs::read_to_string(home.join("hooks.json")) else {
        return false;
    };
    let Ok(doc) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    let skill_ok = peers_skill_path()
        .is_some_and(|p| std::fs::read_to_string(p).is_ok_and(|s| s == PEERS_SKILL))
        && show_skill_path()
            .is_some_and(|p| std::fs::read_to_string(p).is_ok_and(|s| s == SHOW_SKILL));
    shim_ok && skill_ok && merged(Some(doc.clone()), &shim.to_string_lossy()) == doc
}

/// Whether Codex has recorded trust for our hooks (any trust state for hooks.json
/// entries of each of our events). A changed hook needs trusting again, which
/// Codex asks about itself.
pub fn trusted() -> bool {
    let Some(home) = codex_home() else {
        return false;
    };
    let Ok(cfg) = std::fs::read_to_string(home.join("config.toml")) else {
        return false;
    };
    let file = home.join("hooks.json");
    let file = file.to_string_lossy();
    EVENTS
        .iter()
        .all(|ev| cfg.contains(&format!("{file}:{}:", snake(ev))))
}

fn snake(ev: &str) -> String {
    let mut out = String::new();
    for (i, c) in ev.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Codex runs commands in its sandbox, which can't reach Styrman's socket; with
/// `approval_policy = "never"` it can't ask to leave it either. These rules let only
/// `styr ask`, `styr peers`, `styr show` and `styr notes propose` run outside it
/// (the user agrees first).
pub const PEER_RULES: [&str; 4] = [
    r#"prefix_rule(pattern=["styr", "ask"], decision="allow")"#,
    r#"prefix_rule(pattern=["styr", "peers"], decision="allow")"#,
    r#"prefix_rule(pattern=["styr", "show"], decision="allow")"#,
    r#"prefix_rule(pattern=["styr", "notes", "propose"], decision="allow")"#,
];

/// The rules missing from `rules` (a `.rules` file's text), ignoring spacing.
pub fn missing_rules(rules: &str) -> Vec<&'static str> {
    let squash = |t: &str| t.split_whitespace().collect::<String>();
    let have: Vec<String> = rules.lines().map(squash).collect();
    PEER_RULES
        .into_iter()
        .filter(|r| !have.contains(&squash(r)))
        .collect()
}

fn rules_text() -> String {
    let Some(dir) = codex_home().map(|h| h.join("rules")) else {
        return String::new();
    };
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "rules"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether Codex may run `styr ask`, `styr peers`, `styr show` and `styr notes propose`
/// outside its sandbox.
pub fn peers_allowed() -> bool {
    missing_rules(&rules_text()).is_empty()
}

/// Add the missing rules to `$CODEX_HOME/rules/default.rules`.
pub fn allow_peers() -> Result<()> {
    let missing = missing_rules(&rules_text());
    if missing.is_empty() {
        return Ok(());
    }
    let dir = codex_home().context("HOME is not set")?.join("rules");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("default.rules");
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    for r in missing {
        text.push_str(r);
        text.push('\n');
    }
    std::fs::write(&path, text).with_context(|| format!("couldn't write {}", path.display()))
}

/// Codex settings that leave an agent stuck: what's wrong, in plain words. Reads
/// only the top-level keys of `config.toml` (before any `[table]`).
pub fn config_warnings(config: &str) -> Vec<&'static str> {
    let mut sandbox = None;
    let mut approval = None;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            break;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v
            .split('#')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .to_owned();
        match k.trim() {
            "sandbox_mode" => sandbox = Some(v),
            "approval_policy" => approval = Some(v),
            _ => {}
        }
    }
    let mut out = Vec::new();
    if sandbox.as_deref() == Some("read-only") {
        out.push("every Codex session is read-only (sandbox_mode in ~/.codex/config.toml): it can review, but can't change files");
    }
    if approval.as_deref() == Some("never") && sandbox.as_deref() != Some("danger-full-access") {
        out.push("Codex never asks for approval (approval_policy in ~/.codex/config.toml): what its sandbox blocks just fails, and you get no card on the phone");
    }
    out
}

/// `config_warnings` for this Mac's Codex.
pub fn current_config_warnings() -> Vec<&'static str> {
    codex_home()
        .and_then(|h| std::fs::read_to_string(h.join("config.toml")).ok())
        .map(|c| config_warnings(&c))
        .unwrap_or_default()
}

/// Install the shim and our hooks.json entries. Returns whether anything changed.
pub fn install() -> Result<bool> {
    if installed() {
        return Ok(false);
    }
    let home = codex_home().context("HOME is not set")?;
    let shim = shim_path().context("HOME is not set")?;
    std::fs::create_dir_all(shim.parent().expect("parent"))?;
    std::fs::write(&shim, SHIM)?;
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))?;
    std::fs::create_dir_all(&home)?;
    let path = home.join("hooks.json");
    let existing = match std::fs::read_to_string(&path) {
        Ok(t) => Some(serde_json::from_str(&t).with_context(|| {
            format!(
                "{} isn't valid JSON; fix or remove it first",
                path.display()
            )
        })?),
        Err(_) => None,
    };
    let doc = merged(existing, &shim.to_string_lossy());
    let tmp = path.with_extension("json.styrman-tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&doc)? + "\n")?;
    std::fs::rename(&tmp, &path)?;
    for (path, text) in [
        (peers_skill_path(), PEERS_SKILL),
        (show_skill_path(), SHOW_SKILL),
    ] {
        if let Some(skill) = path {
            std::fs::create_dir_all(skill.parent().expect("parent"))?;
            std::fs::write(&skill, text)?;
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHIM_AT: &str = "/Users/dev/.styrman/codex/styr-hook";

    #[test]
    fn settings_that_leave_codex_stuck_are_named() {
        let stuck = "approval_policy = \"never\"\nsandbox_mode = \"read-only\"\n\n[tui]\n";
        assert_eq!(config_warnings(stuck).len(), 2);
        assert!(config_warnings("[profiles.x]\nsandbox_mode = \"read-only\"\n").is_empty());
        assert!(config_warnings("model = \"x\"\n").is_empty());
    }

    #[test]
    fn peer_rules_are_added_once() {
        let mine = r#"prefix_rule(pattern=["cmux", "read-screen"], decision="allow")"#;
        assert_eq!(missing_rules(mine), PEER_RULES.to_vec());
        let spaced = r#"prefix_rule(pattern=["styr","ask"], decision="allow")"#;
        assert_eq!(missing_rules(spaced), PEER_RULES[1..].to_vec());
        assert!(missing_rules(&PEER_RULES.join("\n")).is_empty());
    }

    #[test]
    fn other_hooks_are_kept_and_ours_replaced() {
        let existing = json!({"hooks": {
            "Stop": [{"hooks": [{"type": "command", "command": "notify-me"}]}],
            "PreToolUse": [{"hooks": [{"type": "command", "command": "/old/.styrman/codex/styr-hook codex PreToolUse"}]}],
        }, "other": 1});
        let doc = merged(Some(existing), SHIM_AT);
        assert_eq!(doc["other"], 1);
        let stop = doc["hooks"]["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 2, "user's hook kept, ours added");
        assert_eq!(stop[0]["hooks"][0]["command"], "notify-me");
        let pre = doc["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 1, "the stale entry of ours was replaced");
        assert_eq!(
            pre[0]["hooks"][0]["command"],
            format!("{SHIM_AT} codex PreToolUse")
        );
        assert_eq!(pre[0]["hooks"][0]["timeout"], 30);
        assert!(doc["hooks"].get("PermissionRequest").is_none());
        // Idempotent.
        assert_eq!(merged(Some(doc.clone()), SHIM_AT), doc);
    }

    #[test]
    fn event_names_match_codex_trust_keys() {
        assert_eq!(snake("UserPromptSubmit"), "user_prompt_submit");
        assert_eq!(snake("SessionStart"), "session_start");
    }
}
