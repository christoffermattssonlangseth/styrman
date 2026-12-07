//! `styr results`: files agents showed, kept with what made them.

use super::{ago, call};
use anyhow::{Result, bail};
use clap::Subcommand;
use styr_core::event::now_ms;
use styr_core::ipc::{Request, Response};
use styr_core::results::{ResultDetail, ResultSummary, ResultVersion};

#[derive(Subcommand, Debug, PartialEq, Eq)]
pub(crate) enum ResultsCmd {
    /// One result with all its versions and where each came from.
    Show { id: String },
    /// Approve a version of a result (the latest unless --version).
    Approve {
        id: String,
        #[arg(long, short = 'v')]
        version: Option<u32>,
        /// Your name in the record (default: git user.name, else your login).
        #[arg(long = "as")]
        by: Option<String>,
    },
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

fn list(results: &[ResultSummary]) {
    if results.is_empty() {
        println!("No results yet. Files an agent shows with `styr show` are kept here.");
        return;
    }
    let now = now_ms();
    let mut folder = "";
    for r in results {
        if r.folder != folder {
            folder = &r.folder;
            println!("{folder}");
        }
        let approved = match &r.approved {
            Some(a) => format!("  approved v{} by {}", a.version, a.by),
            None => String::new(),
        };
        println!(
            "  {}  {}  v{}  {} ago  {}{approved}",
            r.id,
            r.path,
            r.latest.version,
            ago(now - r.updated_ms),
            r.latest.agent,
        );
    }
}

fn version(v: &ResultVersion, now: i64, approvals: &[String]) {
    println!(
        "v{}  {} ago  {}  {} bytes  sha256 {}",
        v.version,
        ago(now - v.created_ms),
        v.mime,
        v.bytes,
        short(&v.sha256)
    );
    let title = v.session_title.as_deref().unwrap_or("untitled");
    println!(
        "    made by {} on {} in session {} ({title})",
        v.agent, v.machine, v.session
    );
    if let Some(c) = &v.caption {
        println!("    caption: {c}");
    }
    if let Some(c) = &v.command {
        let how = if v.guessed {
            " (from the session's shell commands)"
        } else {
            ""
        };
        println!("    command{how}: {c}");
    }
    for i in &v.inputs {
        let hash = i.sha256.as_deref().map_or("not hashed", short);
        println!("    input: {}  {hash}", i.path);
    }
    if let Some(code) = &v.code {
        let branch = code
            .branch
            .as_deref()
            .map(|b| format!(" on {b}"))
            .unwrap_or_default();
        let dirty = match &code.diff_sha256 {
            Some(d) if code.dirty => format!(", with uncommitted changes ({})", short(d)),
            _ => String::new(),
        };
        println!("    code: {}{branch}{dirty}", short(&code.commit));
    }
    for a in approvals {
        println!("    {a}");
    }
}

fn detail(d: &ResultDetail) {
    println!("{}  ({})", d.path, d.folder);
    println!("{}", d.id);
    let now = now_ms();
    for v in &d.versions {
        let approvals: Vec<String> = d
            .approvals
            .iter()
            .filter(|a| a.version == v.version)
            .map(|a| format!("approved by {} {} ago", a.by, ago(now - a.at_ms)))
            .collect();
        version(v, now, &approvals);
    }
}

/// The full id for an id or a unique start of one.
fn resolve(id: &str) -> Result<String> {
    let Response::ResultList { results } = call(Request::ListResults {
        folder: None,
        session: None,
    })?
    else {
        bail!("unexpected response");
    };
    let matches: Vec<_> = results.iter().filter(|r| r.id.starts_with(id)).collect();
    match matches.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => bail!("no result {id}"),
        _ => bail!("{id} matches several results; give more of the id"),
    }
}

fn me() -> String {
    std::process::Command::new("git")
        .args(["config", "user.name"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "someone".into())
}

pub(crate) fn run(action: Option<ResultsCmd>, all: bool, session: Option<String>) -> Result<()> {
    match action {
        None => {
            let folder = if all || session.is_some() {
                None
            } else {
                Some(std::env::current_dir()?.to_string_lossy().into_owned())
            };
            let Response::ResultList { results } = call(Request::ListResults { folder, session })?
            else {
                bail!("unexpected response");
            };
            list(&results);
        }
        Some(ResultsCmd::Show { id }) => {
            let Response::ResultDetail { detail: d } =
                call(Request::GetResult { id: resolve(&id)? })?
            else {
                bail!("unexpected response");
            };
            detail(&d);
        }
        Some(ResultsCmd::Approve { id, version, by }) => {
            let by = by.unwrap_or_else(me);
            let Response::ResultDetail { detail: d } = call(Request::ApproveResult {
                id: resolve(&id)?,
                version,
                by: by.clone(),
            })?
            else {
                bail!("unexpected response");
            };
            let v = version.unwrap_or(d.versions[0].version);
            println!("{} version {v} approved by {by}", d.path);
        }
    }
    Ok(())
}
