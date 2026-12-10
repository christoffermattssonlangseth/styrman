//! Bounded, repo/area-scoped context for Styrman launches.
use super::{Daemon, worktrees::git};
use crate::peers::{AskOutcome, wait_for_reply};
use anyhow::{Context, Result, bail, ensure};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use styr_core::{
    ids::{AgentKind, SessionId},
    size::{TaskSize, resolve},
};

const PACK_CAP: usize = 8000;

pub(super) fn cap(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim().to_owned()
}

/// The common Git directory identifies linked worktrees. The default area is
/// the relative folder, or '.' at the root. Explicit names match exactly.
pub(crate) fn scope(cwd: &Path, area: Option<&str>) -> Result<(String, String, PathBuf)> {
    let root = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?).canonicalize()?;
    let repo = git(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let repo = PathBuf::from(repo)
        .canonicalize()?
        .to_string_lossy()
        .into_owned();
    let cwd = cwd.canonicalize()?;
    let default = cwd
        .strip_prefix(&root)
        .unwrap_or(Path::new(""))
        .to_string_lossy();
    let area = area
        .unwrap_or(if default.is_empty() { "." } else { &default })
        .trim();
    ensure!(
        !area.is_empty() && area.len() <= 256 && !area.contains(['\n', '\r']),
        "invalid area"
    );
    Ok((repo, area.to_owned(), root))
}

impl Daemon {
    /// Single entry point for later routing consumers. Generate using a normal
    /// strong-model launcher, listen for the first completed reply, and cache
    /// only a clean snapshot. A changed file anywhere in the area invalidates
    /// a path pack; named areas conservatively cover the entire repo.
    pub(crate) async fn context_pack(
        self: &Arc<Self>,
        cwd: &Path,
        area: Option<&str>,
    ) -> Result<String> {
        self.context_pack_with(cwd, area, |root, message| {
            let agent = [AgentKind::Claude, AgentKind::Codex]
                .into_iter()
                .find(|a| crate::launcher::launchable_agents().contains(a))
                .context("no strong agent installed")?;
            let size = resolve(
                &self.size_table(),
                agent,
                TaskSize::Large,
                None,
                None,
                None,
                Some("context pack"),
            );
            self.launch_at_with_id(
                agent,
                crate::launcher::inside_home(root)?,
                Some(message.to_owned()),
                "cli".into(),
                None,
                None,
                crate::launcher::random_hex(),
                Some(size),
                None,
                None,
                false,
                crate::launcher::open_terminal,
            )
        })
        .await
    }

    async fn context_pack_with(
        self: &Arc<Self>,
        cwd: &Path,
        area: Option<&str>,
        launch: impl FnOnce(&Path, &str) -> Result<SessionId>,
    ) -> Result<String> {
        let (repo, area, root) = scope(cwd, area)?;
        let commit = git(&root, &["rev-parse", "HEAD"])?;
        let path = if root.join(&area).exists()
            && Path::new(&area).components().all(|c| {
                matches!(
                    c,
                    std::path::Component::Normal(_) | std::path::Component::CurDir
                )
            }) {
            format!(":(literal){area}")
        } else {
            ".".into()
        };
        let clean = || {
            git(&root, &["status", "--porcelain", "--", "."])
                .map(|s| s.is_empty())
                .unwrap_or(false)
        };
        let initially_clean = clean();
        let cached = self.lock().store.pack(&repo, &area)?;
        if let Some((old, text)) = cached {
            if initially_clean
                && git(
                    &root,
                    &[
                        "diff",
                        "--name-only",
                        &old,
                        &commit,
                        "--",
                        &path,
                        ":(glob)**/AGENTS.md",
                        ".styrman/checks.toml",
                        "scripts/check",
                    ],
                )
                .is_ok_and(|s| s.is_empty())
                // The pack may name dependencies outside its area. Also
                // invalidate when any explicitly mentioned repo path changed.
                && git(&root, &["diff", "--name-only", "-z", "--no-renames", &old, &commit, "--", "."])
                    .is_ok_and(|s| !s.split_terminator('\0').any(|path| text.contains(path)))
            {
                return Ok(cap(&text, PACK_CAP));
            }
        }
        let message = format!(
            "Prepare a concise context pack for repository area {area:?}. Identify exact files (write their full repository-relative paths) and functions, one line each, how they fit, AGENTS.md rules, the repository test command (styr check if available), and pitfalls. Read only; do not modify any files. Reply with only the pack, under 1500 words."
        );
        let mut bus = self.subscribe();
        let session = launch(&root, &message)?;
        let outcome =
            wait_for_reply(&mut bus, &session, &message, Duration::from_secs(300), None).await;
        // This was a dedicated, one-shot helper. Reuse its output rather than
        // leaving a strong-model session waiting indefinitely.
        if let Err(error) = self.end_session(&session) {
            tracing::debug!(%session, %error, "could not close context pack helper");
        }
        let text = match outcome {
            AskOutcome::Reply(text)
                if !text.trim().is_empty() && text != "(no text in the reply)" =>
            {
                cap(&text, PACK_CAP)
            }
            _ => bail!("agent did not return a context pack"),
        };
        if initially_clean && clean() && git(&root, &["rev-parse", "HEAD"])? == commit {
            self.lock().store.save_pack(&repo, &area, &commit, &text)?;
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use styr_core::{
        event::{EventKind, EventSource, TurnEndReason},
        ipc::SessionUpdate,
    };

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init"]).unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "first").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        dir
    }

    #[tokio::test]
    async fn pack_uses_strong_launcher_caps_reuses_and_invalidates() {
        let dir = repo();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let make = |root: &Path, message: &str| -> Result<SessionId> {
            let launch = crate::launcher::random_hex();
            let size = resolve(
                &d.size_table(),
                AgentKind::Claude,
                TaskSize::Large,
                None,
                None,
                None,
                Some("context pack"),
            );
            let id = d.launch_at_with_id(
                AgentKind::Claude,
                root.to_path_buf(),
                Some(message.to_owned()),
                "cli".into(),
                None,
                None,
                launch.clone(),
                Some(size),
                None,
                None,
                false,
                |_, _, command, _, _| {
                    assert!(command.contains("opus"), "{command}");
                    Ok("fake")
                },
            )?;
            assert_eq!(d.terminals.take_queued(&id).unwrap().text, message);
            let native = super::super::placeholder_native(AgentKind::Claude, &launch);
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Daemon,
                vec![
                    EventKind::UserMessage {
                        text: message.to_owned(),
                        origin: styr_core::event::Origin::Terminal,
                        prompt_id: None,
                    },
                    EventKind::TurnEnded {
                        turn: None,
                        reason: TurnEndReason::EndTurn,
                        last_message: Some(format!(
                            "support.txt: shared dependency\n{}",
                            "x".repeat(PACK_CAP + 100)
                        )),
                    },
                ],
            )?;
            Ok(id)
        };
        let first = d
            .context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(first.len(), PACK_CAP);
        let again = d
            .context_pack_with(dir.path(), Some("src"), |_, _| {
                panic!("cache should be reused")
            })
            .await
            .unwrap();
        assert_eq!(first, again);
        std::fs::write(dir.path().join("unrelated.txt"), "unrelated").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "unrelated",
            ],
        )
        .unwrap();
        assert_eq!(
            first,
            d.context_pack_with(dir.path(), Some("src"), |_, _| panic!(
                "unrelated commit should not invalidate"
            ))
            .await
            .unwrap()
        );
        std::fs::write(dir.path().join("support.txt"), "dependency").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "dependency",
            ],
        )
        .unwrap();
        d.context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(d.summaries(true).unwrap().len(), 2);
        std::fs::write(dir.path().join("src/lib.rs"), "changed").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "changed",
            ],
        )
        .unwrap();
        let regenerated = d
            .context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(regenerated.len(), PACK_CAP);
        assert_eq!(d.summaries(true).unwrap().len(), 3);
        std::fs::write(dir.path().join("AGENTS.md"), "new rules").unwrap();
        git(dir.path(), &["add", "."]).unwrap();
        git(
            dir.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-m",
                "rules",
            ],
        )
        .unwrap();
        d.context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(d.summaries(true).unwrap().len(), 4);
        // A dirty checkout never uses or replaces a clean cached pack.
        std::fs::write(dir.path().join("src/lib.rs"), "dirty").unwrap();
        d.context_pack_with(dir.path(), Some("src"), make)
            .await
            .unwrap();
        assert_eq!(d.summaries(true).unwrap().len(), 5);
        std::fs::write(dir.path().join("src/lib.rs"), "changed").unwrap();
        d.context_pack_with(dir.path(), Some("src"), |_, _| {
            panic!("clean cache should survive dirty generation")
        })
        .await
        .unwrap();
    }
}
