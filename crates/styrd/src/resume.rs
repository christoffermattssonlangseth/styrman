use super::*;
use crate::{api::Need, checkpoints};
use anyhow::ensure;
use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Instant;
use styr_core::event::{Level, ToolStatus, TurnEndReason};
use styr_core::ids::DeviceId;
use styr_core::resume::*;

const DRAFT_TTL: Duration = Duration::from_secs(600);
const MAX_DRAFTS: usize = 6;
const MAX_COMMITS: usize = 128;

pub(super) struct Draft {
    created: Instant,
    device: String,
    checkpoint: Checkpoint,
}

fn git(path: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&checkpoints::git_bytes(
        path,
        args,
        None,
        &[],
        MAX_RESUME_BYTES,
    )?)
    .into_owned())
}

fn read_object(path: &Path, rev: &str) -> Result<String> {
    Ok(git(path, &["rev-parse", "--verify", rev])?
        .trim()
        .to_owned())
}

fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_id(id: &str) -> bool {
    id.len() == 26
        && id
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn short(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect()
}

/// Strip URL credentials and fragments. Normalize common SSH/HTTPS spelling differences.
fn remote_identity(value: &str) -> Option<String> {
    let value = value.trim();
    if let Some((scheme, rest)) = value.split_once("://") {
        if scheme == "file" {
            return (!rest.is_empty()).then(|| rest.trim_end_matches('/').into());
        }
        if !matches!(scheme, "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (host, path) = rest.split_once('/')?;
        let host = host.rsplit('@').next()?.to_ascii_lowercase();
        let path = path
            .split(['?', '#'])
            .next()?
            .trim_end_matches('/')
            .trim_end_matches(".git");
        return (!host.is_empty() && !path.is_empty()).then(|| format!("{host}/{path}"));
    }
    if let Some((host, path)) = value.split_once(':')
        && !host.contains('/')
        && !path.is_empty()
    {
        let host = host.rsplit('@').next()?.to_ascii_lowercase();
        return Some(format!(
            "{host}/{}",
            path.trim_end_matches('/').trim_end_matches(".git")
        ));
    }
    (!value.is_empty() && !value.contains("::")).then(|| value.trim_end_matches('/').into())
}

fn remotes(root: &Path) -> Vec<String> {
    let mut identities: Vec<String> = git(root, &["remote"])
        .unwrap_or_default()
        .lines()
        .filter_map(|remote| git(root, &["remote", "get-url", "--all", "--", remote]).ok())
        .flat_map(|urls| urls.lines().filter_map(remote_identity).collect::<Vec<_>>())
        .collect();
    identities.sort();
    identities.dedup();
    identities
}

fn checksum(payload: &ResumePayload) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(payload)?)))
}

fn validate_manifest(manifest: &ResumeManifest) -> Result<()> {
    ensure!(valid_id(&manifest.id), "invalid checkpoint id");
    ensure!(
        valid_id(manifest.session.as_str()),
        "invalid source session id"
    );
    ensure!(valid_oid(&manifest.base), "invalid base commit");
    Ok(())
}

fn unpack(checkpoint: &Checkpoint) -> Result<(Vec<u8>, Vec<u8>)> {
    ensure!(checkpoint.version == 1, "unsupported checkpoint format");
    validate_manifest(&checkpoint.payload.manifest)?;
    ensure!(
        checkpoint.payload.patch.len() + checkpoint.payload.bundle.len()
            <= MAX_RESUME_BYTES.div_ceil(3) * 4 + 8,
        "checkpoint exceeds the transfer size limit"
    );
    ensure!(
        checksum(&checkpoint.payload)? == checkpoint.sha256,
        "checkpoint checksum mismatch"
    );
    let patch = STANDARD.decode(&checkpoint.payload.patch)?;
    let bundle = STANDARD.decode(&checkpoint.payload.bundle)?;
    ensure!(
        patch.len() + bundle.len() <= MAX_RESUME_BYTES,
        "checkpoint exceeds the transfer size limit"
    );
    ensure!(
        patch.len() + bundle.len() == checkpoint.payload.manifest.bytes,
        "incorrect checkpoint size"
    );
    Ok((patch, bundle))
}

fn files(root: &Path, base: &str, tree: &str) -> Result<Vec<ResumeFile>> {
    let stats = git(
        root,
        &["diff", "--no-renames", "--numstat", "-z", base, tree, "--"],
    )?;
    Ok(stats
        .split_terminator('\0')
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            Some(ResumeFile {
                added: parts.next()?.parse().ok(),
                removed: parts.next()?.parse().ok(),
                path: parts.next()?.to_owned(),
            })
        })
        .collect())
}

fn notes(goal: &str, events: &[Event]) -> ResumeNotes {
    let answer = events
        .iter()
        .rev()
        .find_map(|event| match &event.kind {
            EventKind::TurnEnded {
                last_message: Some(text),
                ..
            } => Some(text.as_str()),
            EventKind::AssistantMessage {
                text,
                mode: styr_core::event::TextMode::Final,
                ..
            } => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or_default();
    let mut findings = Vec::new();
    if !answer.trim().is_empty() {
        findings.push(format!("Last answer:\n{}", short(answer, 2400)));
    }
    if let Some(plan) = events.iter().rev().find_map(|event| match &event.kind {
        EventKind::Plan { entries } => Some(entries),
        _ => None,
    }) {
        let lines: Vec<_> = plan
            .iter()
            .take(6)
            .map(|p| format!("- {:?}: {}", p.status, short(&p.content, 160)))
            .collect();
        if !lines.is_empty() {
            findings.push(format!("Plan:\n{}", lines.join("\n")));
        }
    }
    let mut failures = Vec::new();
    for event in events.iter().rev() {
        let title = match &event.kind {
            EventKind::ToolCall {
                tool,
                status: ToolStatus::Failed,
                ..
            } => &tool.title,
            EventKind::Error { message, .. } => message,
            EventKind::TurnEnded {
                reason: TurnEndReason::Failed,
                last_message: Some(message),
                ..
            } => message,
            _ => continue,
        };
        let title = short(title, 160);
        if !failures.contains(&title) {
            failures.push(title);
        }
        if failures.len() == 4 {
            break;
        }
    }
    if !failures.is_empty() {
        findings.push(format!("Recent failures:\n- {}", failures.join("\n- ")));
    }
    let next_step = crate::quick::next_steps(answer)
        .into_iter()
        .next()
        .or_else(|| {
            answer.lines().find_map(|line| {
                line.trim()
                    .strip_prefix("Next step:")
                    .map(|s| short(s, 500))
            })
        })
        .unwrap_or_default();
    ResumeNotes {
        goal: short(goal, 8000),
        findings: findings.join("\n\n"),
        next_step,
    }
}

fn capture(
    root: &Path,
    session: &SessionSummary,
    notes: ResumeNotes,
) -> Result<(SourcePreview, Option<Checkpoint>)> {
    let base =
        read_object(root, "HEAD^{commit}").context("the source needs an initial Git commit")?;
    let branch = git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().into());
    let mut manifest = ResumeManifest {
        id: SessionId::generate().0,
        session: session.id.clone(),
        host: Daemon::host_name(),
        agent: session.agent,
        repo: root
            .file_name()
            .unwrap_or(root.as_os_str())
            .to_string_lossy()
            .into(),
        remotes: remotes(root),
        branch,
        base,
        notes,
        files: vec![],
        unpushed: vec![],
        bytes: 0,
    };
    let material = (|| -> Result<(Vec<u8>, Vec<u8>)> {
        if checkpoints::check_limits(root, checkpoints::Limits::default())?.is_some() {
            return Err(checkpoints::ResumeLimit.into());
        }
        let tree = checkpoints::snapshot_tree_excluding(root, &[":(exclude,glob)**/.env"])?;
        manifest.files = files(root, &manifest.base, &tree)?;
        if !manifest.files.is_empty() {
            let paths = manifest
                .files
                .iter()
                .take(12)
                .map(|f| f.path.as_str())
                .collect::<Vec<_>>();
            if !manifest.notes.findings.is_empty() {
                manifest.notes.findings.push_str("\n\n");
            }
            manifest.notes.findings.push_str(&format!(
                "Files in the patch: {}",
                short(&paths.join(", "), 1000)
            ));
        }
        let limit = format!("--max-count={}", MAX_COMMITS + 1);
        let commits = git(
            root,
            &[
                "log",
                &limit,
                "--format=%h %s",
                &manifest.base,
                "--not",
                "--remotes",
            ],
        )?;
        manifest.unpushed = commits.lines().map(|line| short(line, 200)).collect();
        if manifest.unpushed.len() > MAX_COMMITS {
            return Err(checkpoints::ResumeLimit.into());
        }
        let patch = checkpoints::git_bytes(
            root,
            &[
                "diff",
                "--binary",
                "--full-index",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                &manifest.base,
                &tree,
                "--",
            ],
            None,
            &[],
            MAX_RESUME_BYTES,
        )?;
        let bundle = if manifest.unpushed.is_empty() {
            vec![]
        } else {
            checkpoints::git_bytes(
                root,
                &["bundle", "create", "-", "HEAD", "--not", "--remotes"],
                None,
                &[],
                MAX_RESUME_BYTES - patch.len(),
            )?
        };
        ensure!(
            read_object(root, "HEAD^{commit}")? == manifest.base,
            "source HEAD changed during capture; retry"
        );
        Ok((patch, bundle))
    })();
    if !git(
        root,
        &[
            "log",
            "--full-history",
            "-1",
            "--format=%H",
            &manifest.base,
            "--not",
            "--remotes",
            "--",
            ":(glob)**/.env",
        ],
    )?
    .trim()
    .is_empty()
    {
        return Ok((SourcePreview {
            manifest,
            over_limit: false,
            warnings: vec!["Unpushed history contains a .env change. The checkpoint cannot carry that history.".into()],
        }, None));
    }
    let (patch, bundle) = match material {
        Ok(pair) => pair,
        Err(error) if error.is::<checkpoints::ResumeLimit>() => {
            return Ok((
                SourcePreview {
                    manifest,
                    over_limit: true,
                    warnings: vec![],
                },
                None,
            ));
        }
        Err(error) => return Err(error),
    };
    manifest.bytes = patch.len() + bundle.len();
    let payload = ResumePayload {
        manifest: manifest.clone(),
        patch: STANDARD.encode(patch),
        bundle: STANDARD.encode(bundle),
    };
    let checkpoint = Checkpoint {
        version: 1,
        sha256: checksum(&payload)?,
        payload,
    };
    let over_limit = serde_json::to_vec(&checkpoint)?.len() > MAX_RESUME_JSON - 64 * 1024;
    Ok((
        SourcePreview {
            manifest,
            over_limit,
            warnings: vec![],
        },
        (!over_limit).then_some(checkpoint),
    ))
}

struct Worktree {
    root: PathBuf,
    path: PathBuf,
    branch: String,
    keep: bool,
}

impl Drop for Worktree {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        if let Err(error) = git(
            &self.root,
            &[
                "worktree",
                "remove",
                "--force",
                "--",
                &self.path.to_string_lossy(),
            ],
        ) {
            tracing::warn!(%error, path = %self.path.display(), "could not remove unsuccessful resume worktree");
            return;
        }
        if let Err(error) = git(&self.root, &["branch", "-D", "--", &self.branch]) {
            tracing::warn!(%error, branch = %self.branch, "could not remove unsuccessful resume branch");
        }
    }
}

fn has_base(root: &Path, base: &str) -> bool {
    git(root, &["cat-file", "-e", &format!("{base}^{{commit}}")]).is_ok()
}

fn materialize(
    root: &Path,
    common: &Path,
    manifest: &ResumeManifest,
    patch: &[u8],
    bundle: &[u8],
) -> Result<Worktree> {
    let temp = tempfile::tempdir()?;
    let bundle_path = temp.path().join("checkpoint.bundle");
    let bundle_path = bundle_path
        .to_str()
        .context("invalid temporary bundle path")?;
    if !bundle.is_empty() {
        std::fs::write(bundle_path, bundle)?;
    }
    if !has_base(root, &manifest.base) {
        let mut verified =
            bundle.is_empty() || git(root, &["bundle", "verify", bundle_path]).is_ok();
        if (bundle.is_empty() || !verified) && !remotes(root).is_empty() {
            git(root, &["fetch", "--all", "--no-recurse-submodules"]).context(
                "couldn't fetch the checkpoint base from the target's configured remotes",
            )?;
            verified = bundle.is_empty() || git(root, &["bundle", "verify", bundle_path]).is_ok();
        }
        if !has_base(root, &manifest.base) && !bundle.is_empty() {
            ensure!(
                verified,
                "the commit bundle requires history missing from the target"
            );
            git(
                root,
                &[
                    "fetch",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--no-recurse-submodules",
                    bundle_path,
                    "HEAD",
                ],
            )
            .context("couldn't import the checkpoint's commits")?;
        }
    }
    ensure!(
        has_base(root, &manifest.base),
        "the base commit is missing; fetch it in the target repository and retry"
    );
    let branch = format!("styrman/resume-{}", manifest.id);
    let parent = common.join("styrman-resume");
    match std::fs::create_dir(&parent) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    ensure!(
        parent.canonicalize()? == parent,
        "resume directory must not be a symlink"
    );
    let path = parent.join(&manifest.id);
    let path_str = path.to_str().context("invalid worktree path")?;
    git(
        root,
        &[
            "worktree",
            "add",
            "--no-checkout",
            "-b",
            &branch,
            "--",
            path_str,
            &manifest.base,
        ],
    )
    .context("couldn't create the resume branch and worktree")?;
    let worktree = Worktree {
        root: root.into(),
        path,
        branch,
        keep: false,
    };
    git(&worktree.path, &["reset", "--hard", "HEAD"])
        .context("couldn't check out the checkpoint base in the new worktree")?;
    if !patch.is_empty() {
        let patch_path = temp.path().join("checkpoint.patch");
        std::fs::write(&patch_path, patch)?;
        git(
            &worktree.path,
            &["apply", "--index", "--", patch_path.to_str().unwrap()],
        )
        .context("patch conflicts with the checkpoint base; the new worktree was discarded")?;
        git(&worktree.path, &["reset", "--mixed", "HEAD"])?;
    }
    Ok(worktree)
}

impl Daemon {
    pub(crate) fn export_checkpoint(
        &self,
        session: &SessionId,
        device: Option<&str>,
    ) -> Result<(SourcePreview, Option<Checkpoint>)> {
        if let Some(device) = device {
            self.check(device, Need::Prompt, Some(session))?;
        }
        let summary = self
            .summary(session)?
            .filter(|s| device.is_none() || s.shared)
            .context("unknown session")?;
        let root = checkpoints::git_root(summary.cwd.as_deref().context("session has no folder")?)
            .context("the session folder isn't a Git repository")?;
        let g = self.lock();
        let goal = g
            .store
            .briefs()?
            .into_iter()
            .find(|brief| &brief.session == session)
            .map(|brief| brief.text)
            .or(g.store.first_user_prompt(session)?)
            .unwrap_or_default();
        let events = g
            .store
            .events_since(session, summary.last_seq.saturating_sub(250), 250)?;
        drop(g);
        capture(&root, &summary, notes(&goal, &events))
    }

    pub(crate) fn stage_checkpoint(
        &self,
        session: &SessionId,
        device: &str,
    ) -> Result<SourcePreview> {
        let (preview, checkpoint) = self.export_checkpoint(session, Some(device))?;
        if let Some(checkpoint) = checkpoint {
            let mut drafts = self.resume_drafts.lock().unwrap_or_else(|p| p.into_inner());
            drafts.retain(|_, draft| draft.created.elapsed() < DRAFT_TTL);
            if drafts.len() >= MAX_DRAFTS
                && let Some(old) = drafts
                    .iter()
                    .min_by_key(|(_, draft)| draft.created)
                    .map(|(id, _)| id.clone())
            {
                drafts.remove(&old);
            }
            drafts.insert(
                preview.manifest.id.clone(),
                Draft {
                    created: Instant::now(),
                    device: device.into(),
                    checkpoint,
                },
            );
        }
        Ok(preview)
    }

    pub(crate) fn fetch_checkpoint(&self, id: &str, device: &str) -> Result<Option<Checkpoint>> {
        let checkpoint = {
            let drafts = self.resume_drafts.lock().unwrap_or_else(|p| p.into_inner());
            drafts
                .get(id)
                .filter(|draft| draft.device == device && draft.created.elapsed() < DRAFT_TTL)
                .map(|draft| draft.checkpoint.clone())
        };
        if let Some(checkpoint) = &checkpoint {
            self.check(
                device,
                Need::Prompt,
                Some(&checkpoint.payload.manifest.session),
            )?;
            ensure!(
                self.summary(&checkpoint.payload.manifest.session)?
                    .is_some_and(|s| s.shared),
                "session is no longer shared"
            );
        }
        Ok(checkpoint)
    }

    fn target_repo(
        &self,
        manifest: &ResumeManifest,
        selected: Option<&Path>,
    ) -> Result<Option<PathBuf>> {
        if let Some(selected) = selected {
            let canonical = selected
                .canonicalize()
                .context("couldn't open the selected target folder")?;
            let root = checkpoints::git_root(&canonical)
                .context("the target folder isn't a Git repository")?;
            let root = root.canonicalize()?;
            ensure!(
                manifest.remotes.is_empty()
                    || remotes(&root)
                        .iter()
                        .any(|url| manifest.remotes.contains(url)),
                "the selected Git repository has a different remote"
            );
            return Ok(Some(root));
        }
        if manifest.remotes.is_empty() {
            return Ok(None);
        }
        let dirs: Vec<_> = self
            .lock()
            .store
            .sessions()?
            .into_iter()
            .filter_map(|s| s.cwd)
            .collect();
        let mut seen = HashSet::new();
        for dir in dirs {
            let Some(root) = checkpoints::git_root(&dir).and_then(|path| path.canonicalize().ok())
            else {
                continue;
            };
            if seen.insert(root.clone())
                && remotes(&root)
                    .iter()
                    .any(|url| manifest.remotes.contains(url))
            {
                return Ok(Some(root));
            }
        }
        Ok(None)
    }

    fn check_resume_folder(
        &self,
        device: Option<&str>,
        dir: &Path,
    ) -> Result<Option<policy::Person>> {
        let Some(device) = device else {
            return Ok(None);
        };
        let dir = crate::launcher::inside_home(dir)?;
        self.check_phone_targets(
            device,
            [(Need::Start, None)],
            dir.to_str().context("invalid target folder")?,
        )
        .map(|(person, _)| person)
        .map_err(|(_, _, denied)| denied.into())
    }

    pub(crate) fn preview_resume(
        &self,
        request: PreviewResume,
        device: &str,
    ) -> Result<TargetPreview> {
        validate_manifest(&request.manifest)?;
        let path = self.target_repo(&request.manifest, request.path.as_deref())?;
        let branch = format!("styrman/resume-{}", request.manifest.id);
        let mut warnings = Vec::new();
        let mut dirty = false;
        let mut base_missing = false;
        if let Some(path) = &path {
            self.check_resume_folder(Some(device), path)?;
            let common = common_dir(path)?;
            self.check_resume_folder(Some(device), &common)?;
            dirty = !git(path, &["status", "--porcelain", "--untracked-files=normal"])?
                .trim()
                .is_empty();
            if dirty {
                warnings.push(
                    "The target checkout has local changes. They stay in that checkout.".into(),
                );
            }
            base_missing = !has_base(path, &request.manifest.base);
            if base_missing {
                warnings.push("The base commit is missing here. Resume will try the commit bundle or fetch from this repo’s configured remotes.".into());
            }
        } else {
            warnings.push(
                "No matching repository was found. Enter the path to its clone on the target machine."
                    .into(),
            );
        }
        Ok(TargetPreview {
            path,
            branch,
            dirty,
            base_missing,
            warnings,
        })
    }

    pub(crate) fn import_checkpoint(
        self: &Arc<Self>,
        request: ImportResume,
        device: Option<&str>,
    ) -> Result<Resumed> {
        self.import_with(
            request,
            device,
            |daemon, agent, path, prompt, device, owner| {
                daemon.start_session(agent, path, Some(prompt), device, owner, None)
            },
        )
    }

    fn import_with(
        self: &Arc<Self>,
        request: ImportResume,
        device: Option<&str>,
        launch: impl FnOnce(
            &Arc<Daemon>,
            AgentKind,
            &str,
            String,
            DeviceId,
            Option<&str>,
        ) -> Result<SessionId>,
    ) -> Result<Resumed> {
        let (patch, bundle) = unpack(&request.checkpoint)?;
        let manifest = &request.checkpoint.payload.manifest;
        let root = self
            .target_repo(manifest, request.path.as_deref())?
            .context("no matching repo; specify its path on the target")?;
        let common = common_dir(&root)?;
        self.check_resume_folder(device, &root)?;
        self.check_resume_folder(device, &common)?;
        let notes = request.notes.unwrap_or_else(|| manifest.notes.clone());
        let goal = short(&notes.goal, 8000);
        let findings = short(&notes.findings, 12_000);
        let next = short(&notes.next_step, 4_000);
        let agent = request.agent.unwrap_or(manifest.agent);
        ensure!(
            matches!(
                agent,
                AgentKind::Claude | AgentKind::Codex | AgentKind::Antigravity
            ),
            "choose Claude, Codex or agy"
        );
        if device.is_some() {
            ensure!(
                crate::launcher::launchable_agents().contains(&agent),
                "the chosen agent isn't installed on the target"
            );
        }
        let mut tree = materialize(&root, &common, manifest, &patch, &bundle)?;
        let actor = match device {
            Some(device) => {
                self.check_resume_folder(Some(device), &root)?;
                self.check_resume_folder(Some(device), &tree.path)?
                    .map(|person| person.id)
            }
            None => {
                let g = self.lock();
                if g.store.team_mode()? == policy::Mode::Team {
                    let mut owners = g
                        .store
                        .people()?
                        .into_iter()
                        .filter(|p| p.role == policy::Role::Owner);
                    let owner = owners.next().context("team mode requires an owner")?;
                    ensure!(
                        owners.next().is_none(),
                        "multiple owners: continue from a paired phone to establish ownership"
                    );
                    Some(owner.id)
                } else {
                    None
                }
            }
        };
        let prompt = format!(
            "Continue this work from {}. The checkpoint's commits and working-tree patch are already applied on branch {}. Review the current worktree before editing.\n\nGoal:\n{goal}\n\nFindings:\n{findings}\n\nNext step:\n{next}",
            short(&manifest.host, 120),
            tree.branch
        );
        let session = launch(
            self,
            agent,
            tree.path.to_str().context("invalid worktree path")?,
            prompt,
            DeviceId::from(device.unwrap_or("cli")),
            actor.as_deref(),
        )?;
        // Never remove a checkout once an agent could be running inside it.
        tree.keep = true;
        if !goal.is_empty()
            && let Err(error) = self.brief_from_start(&session, &goal, &[session.clone()])
        {
            tracing::warn!(%error, %session, "could not copy the continued session's goal brief");
        }
        if let Err(error) =
            self.continuation_notice(&session, "from", &manifest.host, &manifest.session)
        {
            tracing::warn!(%error, %session, "could not record incoming continuation");
        }
        let _ = self.rename_shared(
            &session,
            &format!("{} · continued", short(&manifest.repo, 60)),
        );
        self.audit(
            audit::AuditEntry::new(
                audit::AuditKind::StartSession,
                "started from a work checkpoint",
            )
            .device(device.unwrap_or("cli"))
            .session(session.to_string()),
        );
        Ok(Resumed {
            session,
            host: Daemon::host_name(),
            path: tree.path.clone(),
            branch: tree.branch.clone(),
        })
    }

    pub(crate) fn record_continuation(
        &self,
        request: &RecordContinuation,
        device: &str,
    ) -> Result<()> {
        self.check(device, Need::Prompt, Some(&request.session))?;
        ensure!(
            self.summary(&request.session)?.is_some_and(|s| s.shared),
            "unknown shared session"
        );
        self.continuation_notice(
            &request.session,
            "on",
            &request.host,
            &request.remote_session,
        )
    }

    fn continuation_notice(
        &self,
        session: &SessionId,
        direction: &str,
        host: &str,
        remote: &SessionId,
    ) -> Result<()> {
        ensure!(valid_id(remote.as_str()), "invalid continuation session id");
        let s = self.summary(session)?.context("unknown session")?;
        let host: String = short(host, 120)
            .chars()
            .filter(|ch| !ch.is_control())
            .collect();
        let text = format!("Continued {direction} {host}\nstyrman://session/{remote}");
        let update = SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id));
        self.ingest(
            &update,
            EventSource::Daemon,
            vec![EventKind::Notice {
                level: Level::Info,
                text,
            }],
        )?;
        Ok(())
    }
}

fn common_dir(root: &Path) -> Result<PathBuf> {
    let path = git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(Path::new(path.trim()).canonicalize()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::event::{Origin, TextMode};

    fn test_commit(root: &Path, message: &str) {
        git(root, &["add", "-A"]).unwrap();
        git(
            root,
            &[
                "-c",
                "user.name=Resume Test",
                "-c",
                "user.email=resume@example.test",
                "commit",
                "-m",
                message,
            ],
        )
        .unwrap();
    }

    fn daemon(folder: &Path) -> Arc<Daemon> {
        std::fs::create_dir(folder).unwrap();
        Daemon::open(Store::open(&folder.join("styrd.sqlite")).unwrap(), vec![]).unwrap()
    }

    #[tokio::test]
    async fn two_daemons_continue_with_unpushed_history_patch_and_prompt() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let remote = base.join("remote.git");
        let project = base.join("source");
        let target_path = base.join("target");
        std::fs::create_dir(&remote).unwrap();
        std::fs::create_dir(&project).unwrap();
        git(&remote, &["init", "--bare", "-b", "main"]).unwrap();
        git(&project, &["init", "-b", "main"]).unwrap();
        std::fs::write(project.join("tracked.txt"), "initial\n").unwrap();
        std::fs::write(project.join(".gitignore"), "ignored.txt\n").unwrap();
        test_commit(&project, "published");
        git(
            &project,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        )
        .unwrap();
        git(&project, &["push", "-u", "origin", "main"]).unwrap();
        git(
            base,
            &[
                "clone",
                remote.to_str().unwrap(),
                target_path.to_str().unwrap(),
            ],
        )
        .unwrap();
        let target_path = target_path.canonicalize().unwrap();

        std::fs::write(project.join("tracked.txt"), "committed\n").unwrap();
        test_commit(&project, "unpushed change");
        std::fs::write(project.join("tracked.txt"), "working tree\n").unwrap();
        std::fs::write(project.join("new.bin"), [0, 255, 7]).unwrap();
        std::fs::write(project.join("ignored.txt"), "ignore this").unwrap();
        std::fs::write(project.join(".env"), "never export").unwrap();
        std::fs::write(target_path.join("tracked.txt"), "local target edits\n").unwrap();
        let target_index = git(&target_path, &["write-tree"]).unwrap();
        let target_head = read_object(&target_path, "HEAD").unwrap();
        let source_index = git(&project, &["write-tree"]).unwrap();

        let source = daemon(&base.join("source-state"));
        let target = daemon(&base.join("target-state"));
        let native = NativeSessionRef::new(AgentKind::Claude, "source-native");
        let sid = source.set_sharing(&native, true).unwrap();
        let update = SessionUpdate {
            cwd: Some(project.clone()),
            ..SessionUpdate::for_native(native)
        };
        source
            .ingest(
                &update,
                EventSource::Hook,
                vec![
                    EventKind::UserMessage {
                        text: "first fallback prompt".into(),
                        origin: Origin::Terminal,
                        prompt_id: None,
                    },
                    EventKind::AssistantMessage {
                        message: "answer".into(),
                        mode: TextMode::Final,
                        text: "Investigated the failing test.\n\nNext:\n- Finish the test".into(),
                    },
                ],
            )
            .unwrap();
        source
            .brief_from_start(&sid, "The project goal", &[sid.clone()])
            .unwrap();
        let target_update = SessionUpdate {
            cwd: Some(target_path.clone()),
            ..SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, "known-target"))
        };
        target
            .ingest(&target_update, EventSource::Hook, vec![])
            .unwrap();

        let response = source
            .handle(Request::ExportCheckpoint {
                session: sid.clone(),
            })
            .await;
        let Response::Checkpoint { checkpoint } = response else {
            panic!("{response:?}")
        };
        assert_eq!(checkpoint.payload.manifest.notes.goal, "The project goal");
        assert_eq!(
            checkpoint.payload.manifest.notes.next_step,
            "Finish the test"
        );
        assert_eq!(checkpoint.payload.manifest.unpushed.len(), 1);
        assert!(checkpoint.payload.manifest.unpushed[0].contains("unpushed change"));
        assert_eq!(checkpoint.payload.manifest.files.len(), 2);
        let wire = serde_json::to_vec(&checkpoint).unwrap();
        let checkpoint: Checkpoint = serde_json::from_slice(&wire).unwrap();
        let mut tampered = checkpoint.clone();
        tampered.payload.manifest.notes.goal = "wrong checksum".into();
        assert!(
            unpack(&tampered)
                .unwrap_err()
                .to_string()
                .contains("checksum")
        );

        let resumed = target
            .import_with(
                ImportResume {
                    checkpoint: checkpoint.clone(),
                    path: None,
                    agent: Some(AgentKind::Codex),
                    notes: Some(ResumeNotes {
                        goal: "The project goal".into(),
                        findings: "Edited findings".into(),
                        next_step: "Run the suite".into(),
                    }),
                },
                None,
                |d, agent, cwd, prompt, device, owner| {
                    // The target has a recent handoff for this exact repo/area,
                    // but a checkpoint resume must carry only its own context.
                    let (repo, area, _) = super::super::context_packs::scope(Path::new(cwd), None)?;
                    d.lock().store.save_handoff(
                        &SessionId::from("earlier-task"),
                        &repo,
                        &area,
                        "claude",
                        "unrelated previous handoff",
                        styr_core::event::now_ms(),
                    )?;
                    d.launch_at(
                        agent,
                        PathBuf::from(cwd),
                        Some(prompt),
                        device,
                        None,
                        owner,
                        None,
                        |_, _, _, _, _| Ok("test terminal"),
                    )
                },
            )
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(resumed.path.join("tracked.txt")).unwrap(),
            "working tree\n"
        );
        assert_eq!(
            std::fs::read(resumed.path.join("new.bin")).unwrap(),
            [0, 255, 7]
        );
        assert!(!resumed.path.join("ignored.txt").exists());
        assert!(!resumed.path.join(".env").exists());
        assert_eq!(
            read_object(&resumed.path, "HEAD").unwrap(),
            checkpoint.payload.manifest.base
        );
        assert!(
            git(&resumed.path, &["log", "-1", "--format=%s"])
                .unwrap()
                .contains("unpushed change")
        );
        assert_eq!(
            target.summary(&resumed.session).unwrap().unwrap().agent,
            AgentKind::Codex
        );
        let prompt = &target.terminals.queued(&resumed.session)[0].text;
        assert!(!prompt.contains("unrelated previous handoff"), "{prompt}");
        for text in [
            "The project goal",
            "Edited findings",
            "Run the suite",
            "already applied",
        ] {
            assert!(prompt.contains(text), "{prompt}");
        }
        assert!(
            target
                .lock()
                .store
                .briefs()
                .unwrap()
                .iter()
                .any(|b| b.session == resumed.session && b.text == "The project goal")
        );
        assert_eq!(read_object(&target_path, "HEAD").unwrap(), target_head);
        assert_eq!(git(&target_path, &["write-tree"]).unwrap(), target_index);
        assert_eq!(git(&project, &["write-tree"]).unwrap(), source_index);
        assert_eq!(
            std::fs::read_to_string(target_path.join("tracked.txt")).unwrap(),
            "local target edits\n"
        );

        let mut conflict = checkpoint;
        let bytes = b"not a Git patch";
        conflict.payload.patch = STANDARD.encode(bytes);
        conflict.payload.manifest.bytes =
            bytes.len() + STANDARD.decode(&conflict.payload.bundle).unwrap().len();
        conflict.payload.manifest.id = SessionId::generate().0;
        conflict.sha256 = checksum(&conflict.payload).unwrap();
        let bad_id = conflict.payload.manifest.id.clone();
        assert!(
            target
                .import_with(
                    ImportResume {
                        checkpoint: conflict,
                        path: None,
                        agent: None,
                        notes: None
                    },
                    None,
                    |_, _, _, _, _, _| panic!("conflict must not launch an agent"),
                )
                .unwrap_err()
                .to_string()
                .contains("conflicts")
        );
        assert!(
            !common_dir(&target_path)
                .unwrap()
                .join("styrman-resume")
                .join(&bad_id)
                .exists()
        );
        assert!(read_object(&target_path, &format!("refs/heads/styrman/resume-{bad_id}")).is_err());
    }
}
