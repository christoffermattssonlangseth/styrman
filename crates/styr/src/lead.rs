use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::Duration;
use styr_core::ids::AgentKind;
use styr_core::ipc::{Client, Request, Response};
use styr_core::paths::Paths;

const PLAYBOOK: &str = include_str!("../../../docs/lead.md");

fn launch_request(
    cwd: PathBuf,
    agent: AgentKind,
    name: Option<String>,
    force: bool,
    cmux_workspace: Option<String>,
    data_dir: &Path,
) -> Request {
    let notes = data_dir.join("lead/notes.md");
    Request::StartLead {
        agent,
        cwd,
        name,
        prompt: format!(
            "{}\n\nFor this Styrman instance, your notes file is `{}`.",
            PLAYBOOK.trim_end(),
            notes.display()
        ),
        cmux_workspace,
        force,
    }
}

pub(crate) fn run(
    dir: Option<PathBuf>,
    agent: AgentKind,
    name: Option<String>,
    force: bool,
) -> Result<()> {
    let cwd = match dir {
        Some(dir) => std::path::absolute(dir)?,
        None => std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("HOME is not set")?,
    };
    let paths = Paths::resolve();
    let request = launch_request(
        cwd,
        agent,
        name,
        force,
        std::env::var("CMUX_WORKSPACE_ID").ok(),
        &paths.data_dir,
    );
    match Client::new(&paths.socket)
        .with_timeout(Some(Duration::from_secs(150)))
        .call(&request)?
    {
        Response::LeadAlreadyLive { session } => {
            println!("Lead is already live ({session}). Use `styr lead --new` to start another.");
        }
        Response::SessionStarting { session, .. } => {
            println!("started Lead ({session}), shared with your phone");
        }
        other => bail!("unexpected Lead response: {other:?}"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn lead_command_builds_the_first_prompt_and_launch_request() {
        let cli = crate::Cli::try_parse_from(["styr", "lead"]).unwrap();
        assert!(
            matches!(cli.cmd, crate::Cmd::Lead { dir: None, agent, name: None, new: false } if agent == "claude")
        );
        let cli = crate::Cli::try_parse_from([
            "styr", "lead", "-C", "/repo", "--agent", "codex", "--name", "Captain", "--new",
        ])
        .unwrap();
        let crate::Cmd::Lead {
            dir: Some(dir),
            agent,
            name,
            new,
        } = cli.cmd
        else {
            panic!("expected Lead options");
        };
        let request = launch_request(
            dir,
            agent.parse().unwrap(),
            name,
            new,
            Some("workspace".into()),
            Path::new("/data"),
        );
        let Request::StartLead {
            agent,
            cwd,
            name,
            prompt,
            cmux_workspace,
            force,
        } = request
        else {
            panic!("expected a Lead launch request");
        };
        assert_eq!(agent, AgentKind::Codex);
        assert_eq!(cwd, Path::new("/repo"));
        assert_eq!(name.as_deref(), Some("Captain"));
        assert_eq!(cmux_workspace.as_deref(), Some("workspace"));
        assert!(force);
        assert!(prompt.starts_with(PLAYBOOK.trim_end()));
        assert!(prompt.contains("/data/lead/notes.md"));
        assert!(crate::Cli::try_parse_from(["styr", "lead", "--agent", "pty"]).is_err());
    }
}
