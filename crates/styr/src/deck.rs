//! `styr deck`: open a card deck on the phone from a folder with `items.json`
//! (docs/card-deck.md), and follow it.

use super::call;
use anyhow::{Result, bail};
use clap::Subcommand;
use std::path::PathBuf;
use styr_core::deck::{DeckLabels, DeckState, DeckSummary};
use styr_core::ipc::{Request, Response};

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
    serde_json::json!({
        "id": d.id, "title": d.title, "source": d.source, "folder": d.folder,
        "answered": d.answered, "total": d.total, "state": state(d.state),
    })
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
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        };
        let v = status_json(&d);
        assert_eq!(v["state"], "done");
        assert_eq!(v["answered"], 3);
        assert_eq!(v.as_object().unwrap().len(), 7);
    }
}
