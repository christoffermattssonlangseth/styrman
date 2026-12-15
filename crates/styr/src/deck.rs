//! `styr deck`: open a card deck on the phone from a folder with `items.json`
//! (docs/card-deck.md), and follow it.

use super::call;
use anyhow::{Result, bail};
use clap::Subcommand;
use std::path::PathBuf;
use styr_core::deck::{DeckLabels, DeckState, DeckSummary, rfc3339_ms};
use styr_core::event::now_ms;
use styr_core::ipc::{MAX_DECK_SHARE_MS, Request, Response};

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum DeckCmd {
    /// A deck's progress.
    Status {
        id: String,
        /// As JSON: {"id","title","source","folder","answered","total","state"}.
        #[arg(long)]
        json: bool,
    },
    /// Open decks, then the latest others.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Close a deck; its answers stay in answers.jsonl.
    Cancel { id: String },
    /// Create a browser link for an open deck.
    Share {
        id: String,
        /// Link lifetime in hours or days (up to 30 days).
        #[arg(long, default_value = "7d", value_parser = parse_expiry)]
        expires: i64,
        /// Public base URL. Defaults to the sharing device's Tailscale name
        /// (`styr deck share-node`), else a link that works on this Mac only.
        #[arg(long, value_name = "URL")]
        base_url: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Revoke all browser links for a deck.
    /// Make a team page link: every deck from the given sources, grouped, for
    /// everyone to label. New decks from those sources show up on it by
    /// themselves. `styr deck unshare board` turns team pages off.
    Board {
        /// A section: `"<source>=<label>"`, e.g. `--group "Pictor 2=Panorama"`.
        /// Repeat for more sections, in the order shown.
        #[arg(long = "group", required = true, value_parser = parse_group)]
        groups: Vec<styr_core::ipc::BoardGroup>,
        /// The page's heading.
        #[arg(long, default_value = "Decks")]
        title: String,
        /// `haga`: HagaViewer's look.
        #[arg(long)]
        theme: Option<String>,
        /// Link lifetime in hours or days (up to 30 days).
        #[arg(long, default_value = "30d", value_parser = parse_expiry)]
        expires: i64,
    },
    Unshare { id: String },
    /// List links by deck, creation time, expiry and revocation status.
    Shares {
        #[arg(long)]
        json: bool,
    },
    /// Set up the sharing device once, so links also work from outside: a
    /// separate Tailscale device ("styrman-share") with Funnel on. The Mac's own
    /// Tailscale device is never put on the internet.
    ShareNode,
}

fn state(s: DeckState) -> &'static str {
    match s {
        DeckState::Open => "open",
        DeckState::Done => "done",
        DeckState::Cancelled => "cancelled",
        DeckState::Expired => "expired",
    }
}

/// The status JSON that apps read.
fn status_json(d: &DeckSummary) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": d.id, "title": d.title, "source": d.source, "folder": d.folder,
        "answered": d.answered, "total": d.total, "state": state(d.state),
    });
    // Additive, only when there is something: reviewers from deck.json, and
    // per-annotator progress (status only).
    if !d.reviewers.is_empty() {
        v["reviewers"] = serde_json::json!(d.reviewers);
    }
    if !d.annotators.is_empty() {
        v["annotators"] = serde_json::json!(d.annotators);
    }
    if let Some(pending) = &d.pending {
        v["pending"] = serde_json::json!(pending);
    }
    v
}

fn deck(req: Request) -> Result<DeckSummary> {
    match call(req)? {
        Response::Deck { deck } => Ok(deck),
        _ => bail!("unexpected response"),
    }
}

pub(crate) fn run(
    action: Option<DeckCmd>,
    folder: Option<PathBuf>,
    labels: Option<String>,
    json: bool,
) -> Result<()> {
    match action {
        None => {
            let Some(folder) = folder else {
                bail!("which folder? styr deck <folder> --labels right=real,left=false,up=skip");
            };
            let labels =
                DeckLabels::parse(labels.as_deref().unwrap_or("right=yes,left=no,up=skip"))
                    .map_err(anyhow::Error::msg)?;
            let folder = std::path::absolute(folder)?;
            let d = deck(Request::DeckCreate { folder, labels })?;
            if json {
                println!("{}", serde_json::json!({ "id": d.id }));
            } else {
                println!("{}", d.id);
                eprintln!("{} · {} to review, on your phone now", d.source, d.total);
            }
        }
        Some(DeckCmd::Status { id, json }) => {
            let d = deck(Request::DeckStatus { id })?;
            if json {
                println!("{}", status_json(&d));
            } else {
                println!(
                    "{}  {}/{} answered  {}",
                    d.title,
                    d.answered,
                    d.total,
                    state(d.state)
                );
                for a in &d.annotators {
                    println!(
                        "  {}  {}/{}{}",
                        a.by,
                        a.answered,
                        a.total,
                        if a.done { "  done" } else { "" }
                    );
                }
                if let Some(pending) = d.pending.as_ref().filter(|p| !p.is_empty()) {
                    println!("  waiting for: {}", pending.join(", "));
                }
            }
        }
        Some(DeckCmd::List { json }) => {
            let Response::Decks { decks } = call(Request::DeckList)? else {
                bail!("unexpected response");
            };
            if json {
                let v: Vec<_> = decks.iter().map(status_json).collect();
                println!("{}", serde_json::Value::Array(v));
            } else if decks.is_empty() {
                println!("No decks yet.");
            } else {
                for d in decks {
                    println!(
                        "{}  {} · {}  {}/{}  {}",
                        d.id,
                        d.source,
                        d.title,
                        d.answered,
                        d.total,
                        state(d.state)
                    );
                }
            }
        }
        Some(DeckCmd::Cancel { id }) => {
            let d = deck(Request::DeckCancel {
                id,
                launch_id: super::launch_id(),
            })?;
            println!(
                "Cancelled {} ({}/{} answered)",
                d.title, d.answered, d.total
            );
        }
        Some(DeckCmd::Share {
            id,
            expires,
            base_url,
            json,
        }) => {
            share(id, expires, base_url, json)?;
        }
        Some(DeckCmd::ShareNode) => share_node()?,
        Some(DeckCmd::Board {
            groups,
            title,
            theme,
            expires,
        }) => {
            anyhow::ensure!(
                super::launch_id().is_none(),
                "only the machine owner may share decks (run it from your own shell, outside an agent session)"
            );
            let Response::DeckShared { share, port, url } = call(Request::DeckBoardShare {
                title,
                groups,
                expires_ms: now_ms() + expires,
                theme,
            })?
            else {
                bail!("unexpected response");
            };
            let token = share.token.as_deref().unwrap_or_default();
            println!("{}", url.unwrap_or_else(|| format!("http://127.0.0.1:{port}/s/{token}")));
            println!("Team page link, valid until {}. Turn it off with: styr deck unshare board", rfc3339_ms(share.expires_ms));
        }
        Some(DeckCmd::Unshare { id }) => {
            let Response::Ok = call(Request::DeckUnshare { id })? else {
                bail!("unexpected response");
            };
            println!("Deck links revoked.");
        }
        Some(DeckCmd::Shares { json }) => {
            let Response::DeckShares { shares, .. } = call(Request::DeckShares)? else {
                bail!("unexpected response");
            };
            if json {
                println!("{}", serde_json::to_string(&shares)?);
            } else if shares.is_empty() {
                println!("No deck links yet.");
            } else {
                let now = now_ms();
                for share in shares {
                    let status = if share.revoked {
                        "revoked"
                    } else if share.expires_ms <= now {
                        "expired"
                    } else {
                        "unrevoked"
                    };
                    println!(
                        "{}  created {}  expires {}  {}",
                        share.deck_id,
                        rfc3339_ms(share.created_ms),
                        rfc3339_ms(share.expires_ms),
                        status
                    );
                }
            }
        }
    }
    Ok(())
}

fn parse_expiry(value: &str) -> Result<i64, &'static str> {
    const HOUR_MS: i64 = 60 * 60 * 1000;
    const MESSAGE: &str = "use a positive number of hours (Nh) or days (Nd), up to 30d";
    let (digits, unit) = if let Some(hours) = value.strip_suffix('h') {
        (hours, HOUR_MS)
    } else if let Some(days) = value.strip_suffix('d') {
        (days, 24 * HOUR_MS)
    } else {
        return Err(MESSAGE);
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MESSAGE);
    }
    digits
        .parse::<i64>()
        .ok()
        .and_then(|amount| amount.checked_mul(unit))
        .filter(|ms| (1..=MAX_DECK_SHARE_MS).contains(ms))
        .ok_or(MESSAGE)
}

fn share(id: String, expires: i64, base_url: Option<String>, json: bool) -> Result<()> {
    anyhow::ensure!(
        super::launch_id().is_none(),
        "only the machine owner may share decks (run it from your own shell, outside an agent session)"
    );
    let Response::DeckShared { share, port, url } = call(Request::DeckShare {
        id,
        expires_ms: now_ms() + expires,
    })?
    else {
        bail!("unexpected response");
    };
    let token = share
        .token
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("daemon omitted the link token"))?;
    let url = match base_url {
        Some(base) => format!("{}/s/{token}", base.trim_end_matches('/')),
        None => url.unwrap_or_else(|| format!("http://127.0.0.1:{port}/s/{token}")),
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "url": url, "deck_id": share.deck_id, "created_ms": share.created_ms,
                "expires_ms": share.expires_ms, "revoked": share.revoked,
            })
        );
    } else {
        println!("{url}");
    }
    if url.starts_with("http://127.0.0.1") {
        eprintln!("This link works on this Mac only. For links from outside, run `styr deck share-node` once.");
    } else {
        eprintln!("The link works while the deck is open and the Mac is awake.");
    }
    Ok(())
}

/// Make the sharing device's folder (the daemon then starts its `tailscaled`), log
/// it in to the tailnet and turn Funnel on for it.
fn share_node() -> Result<()> {
    use styr_core::tailscale::{Node, SHARE_HOSTNAME, daemon_binaries, enable_funnel};
    anyhow::ensure!(
        super::launch_id().is_none(),
        "only the machine owner may set up deck sharing (run it from your own shell, outside an agent session)"
    );
    let (_, cli) = daemon_binaries().ok_or_else(|| {
        anyhow::anyhow!("needs the open-source Tailscale daemon: `brew install tailscale`")
    })?;
    let Response::DeckShares { port: Some(port), .. } = call(Request::DeckShares)? else {
        bail!("the deck share listener isn't running");
    };
    let dir = styr_core::paths::Paths::resolve().data_dir.join("share-node");
    std::fs::create_dir_all(&dir)?;
    let node = Node {
        cli,
        socket: dir.join("tailscaled.sock"),
    };
    eprintln!("Starting the sharing device…");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(40);
    while !node.socket.exists() {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "the daemon didn't start the sharing device; see {}",
            dir.join("tailscaled.log").display()
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    std::thread::sleep(std::time::Duration::from_secs(1));
    if node.state().is_none_or(|s| s.backend != "Running") {
        eprintln!("Log the sharing device in to your tailnet (open the link Tailscale prints):");
        let status = node
            .command()
            .args(["up", &format!("--hostname={SHARE_HOSTNAME}")])
            .status()?;
        anyhow::ensure!(status.success(), "tailscale up failed");
    }
    match enable_funnel(&node, 8443, &format!("http://127.0.0.1:{port}")) {
        Ok(()) => {}
        Err((message, url)) => {
            eprintln!("{message}");
            if let Some(url) = url {
                eprintln!("Allow Funnel for the sharing device here, then run this again: {url}");
            }
            bail!("Funnel isn't on yet");
        }
    }
    let name = node
        .state()
        .and_then(|s| s.dns_name)
        .unwrap_or_else(|| SHARE_HOSTNAME.into());
    println!("Deck links now use https://{name}:8443 and work from outside.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cli, Cmd};
    use clap::Parser;

    #[test]
    fn share_command_parses_the_default_lifetime_and_json_flag() {
        let cli = Cli::try_parse_from(["styr", "deck", "share", "D", "--json"]).unwrap();
        let Cmd::Deck {
            action:
                Some(DeckCmd::Share {
                    id,
                    expires,
                    base_url,
                    json,
                }),
            ..
        } = cli.cmd
        else {
            panic!("expected deck share");
        };
        assert_eq!(id, "D");
        assert_eq!(expires, 604_800_000);
        assert!(base_url.is_none());
        assert!(json);
    }

    #[test]
    fn expiry_accepts_hours_and_days_up_to_thirty_days() {
        assert_eq!(parse_expiry("2h"), Ok(7_200_000));
        assert_eq!(parse_expiry("7d"), Ok(604_800_000));
        assert_eq!(parse_expiry("30d"), Ok(MAX_DECK_SHARE_MS));
        assert_eq!(parse_expiry("720h"), Ok(MAX_DECK_SHARE_MS));
        for invalid in [
            "",
            "h",
            "0d",
            "31d",
            "721h",
            "1.5h",
            "1w",
            "+1d",
            "-1d",
            "1d ",
            "9223372036854775807d",
        ] {
            assert!(parse_expiry(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn status_json_has_the_agreed_fields() {
        let d = DeckSummary {
            id: "d".into(),
            title: "Batch".into(),
            source: "Pictor".into(),
            folder: "/f".into(),
            state: DeckState::Done,
            answered: 3,
            total: 3,
            created_ms: 0,
            labels: DeckLabels::parse("right=real,left=false").unwrap(),
            notice: None,
            reviewers: vec![],
            annotators: vec![],
            pending: None,
        };
        let v = status_json(&d);
        assert_eq!(v["state"], "done");
        assert_eq!(v["answered"], 3);
        assert_eq!(v.as_object().unwrap().len(), 7);
    }
}

fn parse_group(s: &str) -> Result<styr_core::ipc::BoardGroup, String> {
    let (source, label) = s
        .split_once('=')
        .ok_or_else(|| format!("\"{s}\": write it as <source>=<label>"))?;
    let (source, label) = (source.trim(), label.trim());
    if source.is_empty() || label.is_empty() {
        return Err(format!("\"{s}\": both a source and a label are needed"));
    }
    Ok(styr_core::ipc::BoardGroup {
        source: source.into(),
        label: label.into(),
    })
}
