//! Saved run forms: discovery, owner acceptance, scoped browsing and session launch.

#[path = "forms_config.rs"]
mod config;

use super::{Daemon, sizes::SizeRequest, worktrees::repo_top};
use crate::api::Need;
use crate::launcher::{folder_entries, inside_home, launchable_agents, open_terminal, random_hex};
use crate::policy::{Mode, Person, Role, WorkspaceAccess, WorkspaceAction, authorize_workspace};
use crate::store::Store;
use anyhow::{Context, Result, ensure};
use config::{FormFile, directory, folder_value, path_string, validate_instructions};
use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use styr_core::audit::{AuditEntry, AuditKind};
use styr_core::event::now_ms;
use styr_core::forms::{
    DIRECTORY, FormProblem, FormRef, FormReview, FormSubmission, FormsRequest, FormsResponse,
    Inputs, PhoneFormRequest,
};
use styr_core::ids::{DeviceId, SessionId};

#[derive(Clone, Copy)]
enum Caller<'a> {
    Local,
    Phone(&'a str),
}

struct Runner {
    device: DeviceId,
    name: String,
    id: Option<String>,
    owner: Option<String>,
}

fn slugs(repo: &Path) -> Result<Vec<String>> {
    let dir = match directory(repo) {
        Ok(dir) => dir,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
        {
            return Ok(vec![]);
        }
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "toml")
            && let Some(name) = path.file_stem().and_then(|name| name.to_str())
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn roots(file: &FormFile) -> String {
    file.form
        .fields
        .iter()
        .flat_map(|f| {
            f.roots
                .iter()
                .map(|root| format!("{} = {:?}", f.name, root))
                .chain(
                    f.default
                        .iter()
                        .filter(|_| f.kind == styr_core::forms::FieldKind::Folder)
                        .map(|default| format!("{} default = {:?}", f.name, default)),
                )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The raw text is reviewed, including changes to runner IDs and comments.
/// Use the same line diff as jobs for short files.
fn review_diff(old: &str, new: &str) -> String {
    if old.lines().count().saturating_mul(new.lines().count()) <= 250_000 {
        return super::jobs::line_diff(old, new);
    }
    format!("Previously accepted:\n{old}\nProposed:\n{new}")
}

impl Daemon {
    pub(crate) fn save_form_submission(
        &self,
        session: &SessionId,
        run: &FormSubmission,
    ) -> Result<()> {
        self.lock().store.insert_form_run(session, run)
    }

    pub(crate) fn remove_form_submission(&self, session: &SessionId) -> Result<()> {
        self.lock().store.delete_form_run(session)
    }

    fn form_person(
        &self,
        caller: Caller<'_>,
        need: Need<'_>,
        repo: &str,
    ) -> Result<Option<Person>> {
        match caller {
            Caller::Phone(device) => self
                .check_phone_targets(device, [(need, None)], repo)
                .map(|(person, _)| person)
                .map_err(|(_, _, reason)| anyhow::anyhow!("Not allowed: {reason}")),
            // IPC admits only kernel-verified owners to this caller kind.
            Caller::Local => {
                let g = self.lock();
                if g.store.team_mode()? == Mode::Personal {
                    return Ok(None);
                }
                Ok(Some(
                    g.store
                        .people()?
                        .into_iter()
                        .find(|p| p.role == Role::Owner)
                        .context("team mode requires an owner")?,
                ))
            }
        }
    }

    fn form_access(store: &Store, person: Option<&Person>, repo: &Path, write: bool) -> Result<()> {
        if store.team_mode()? == Mode::Personal {
            return Ok(());
        }
        let person = person.context("this device isn't linked to a person")?;
        if person.role == Role::Owner && !write {
            return Ok(());
        }
        let workspace = store.workspace_for_path(repo)?;
        let access = WorkspaceAccess::for_person(workspace.as_ref(), person);
        ensure!(
            access.exists && (access.member || person.role == Role::Owner),
            "this repository must be in one of your workspaces"
        );
        if write {
            authorize_workspace(person, WorkspaceAction::Start, access, false)?;
        }
        Ok(())
    }

    fn form_repo(&self, raw: &str, person: Option<&Person>, start: bool) -> Result<PathBuf> {
        ensure!(
            Path::new(raw).is_absolute(),
            "give an absolute repository path"
        );
        Self::form_access(&self.lock().store, person, Path::new(raw), start)?;
        let repo = inside_home(&repo_top(Path::new(raw))?)?;
        Self::form_access(&self.lock().store, person, &repo, start)?;
        Ok(repo)
    }

    fn active_form(&self, reference: &FormRef, caller: Caller<'_>) -> Result<(FormFile, Runner)> {
        let person = self.form_person(caller, Need::Start, &reference.repo)?;
        let repo = self.form_repo(&reference.repo, person.as_ref(), true)?;
        ensure!(
            reference.repo == path_string(&repo)?,
            "reference.repo must be the canonical repository top: {}",
            repo.display()
        );
        let file = FormFile::read(&repo, &reference.slug)?;
        ensure!(
            file.form.reference == *reference,
            "the form changed; reopen it and try again"
        );
        let g = self.lock();
        ensure!(
            g.store
                .accepted_form(reference)?
                .is_some_and(|f| f.sha256 == reference.sha256),
            "this form is waiting for its owner to accept it with `styr forms accept`"
        );
        let device = match caller {
            Caller::Local => DeviceId::from("cli"),
            Caller::Phone(id) => DeviceId::from(id),
        };
        let runner = if g.store.team_mode()? == Mode::Team {
            let person = person.context("team mode requires a person to run a form")?;
            ensure!(
                person.role == Role::Owner
                    || file
                        .runners
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&person.id)),
                "you aren't on this form's runners list"
            );
            Runner {
                device,
                name: person.name,
                owner: Some(person.id.clone()),
                id: Some(person.id),
            }
        } else {
            let name = match caller {
                Caller::Phone(id) => {
                    g.store
                        .device(id)?
                        .context("device is no longer active")?
                        .name
                }
                Caller::Local => std::env::var("USER").unwrap_or_else(|_| "Local user".into()),
            };
            let id = match caller {
                Caller::Local => None,
                Caller::Phone(id) => Some(id.to_owned()),
            };
            Runner {
                device,
                name,
                owner: None,
                id,
            }
        };
        Ok((file, runner))
    }

    fn known_form_repos(&self) -> Result<BTreeSet<PathBuf>> {
        let (mut repos, workspaces) = {
            let g = self.lock();
            let repos = g
                .store
                .form_repos()?
                .into_iter()
                .chain(g.store.job_repos()?)
                .map(PathBuf::from)
                .collect::<BTreeSet<_>>();
            (repos, g.store.workspaces()?)
        };
        let folders = self
            .summaries(false)?
            .into_iter()
            .filter_map(|s| s.cwd)
            .chain(workspaces.into_iter().map(|w| w.path));
        for cwd in folders {
            if let Some(top) = cwd.ancestors().find(|a| a.join(".git").exists())
                && !top.components().any(|c| c.as_os_str() == ".git")
                && top.join(DIRECTORY).is_dir()
                && let Ok(top) = top.canonicalize()
            {
                repos.insert(top);
            }
        }
        Ok(repos)
    }

    fn form_list(&self, caller: Caller<'_>) -> Result<FormsResponse> {
        let person = self.form_person(caller, Need::Read, "")?;
        let mut forms = Vec::new();
        for path in self.known_form_repos()? {
            let Ok(path) = path_string(&path) else {
                continue;
            };
            let Ok(repo) = self.form_repo(&path, person.as_ref(), true) else {
                continue;
            };
            for slug in slugs(&repo).unwrap_or_default() {
                let Ok(file) = FormFile::read(&repo, &slug) else {
                    continue;
                };
                let g = self.lock();
                let team = g.store.team_mode()? == Mode::Team;
                if team
                    && file.runners.as_ref().is_some_and(|ids| {
                        person
                            .as_ref()
                            .is_none_or(|p| p.role != Role::Owner && !ids.contains(&p.id))
                    })
                {
                    continue;
                }
                if g.store
                    .accepted_form(&file.form.reference)?
                    .is_some_and(|a| a.sha256 == file.form.reference.sha256)
                {
                    forms.push(file.form);
                }
            }
        }
        forms.sort_by(|a, b| {
            (&a.title, &a.reference.repo, &a.reference.slug).cmp(&(
                &b.title,
                &b.reference.repo,
                &b.reference.slug,
            ))
        });
        forms.dedup_by(|a, b| a.reference == b.reference);
        Ok(FormsResponse::List { forms })
    }

    fn review_forms(
        &self,
        raw: &str,
        slug: Option<String>,
        include_source: bool,
    ) -> Result<FormsResponse> {
        let person = self.form_person(Caller::Local, Need::Read, raw)?;
        let repo = self.form_repo(raw, person.as_ref(), false)?;
        let mut reviews = Vec::new();
        let mut problems = Vec::new();
        let names = match slug {
            Some(slug) => vec![slug],
            None => slugs(&repo)?,
        };
        for slug in names {
            match FormFile::read(&repo, &slug) {
                Ok(file) => {
                    let old = self.lock().store.accepted_form(&file.form.reference)?;
                    let accepted = old
                        .as_ref()
                        .is_some_and(|a| a.sha256 == file.form.reference.sha256);
                    let diff = if accepted {
                        String::new()
                    } else {
                        let new_roots = roots(&file);
                        let old_text = old.as_ref().map_or("", |a| a.source.as_str());
                        let old_roots = old.as_ref().map_or("", |a| a.roots.as_str());
                        let mut diff = review_diff(old_text, &file.source);
                        if old_roots != new_roots {
                            diff.push_str("\nResolved picker roots:\n");
                            diff.push_str(&review_diff(old_roots, &new_roots));
                        }
                        if diff.is_empty()
                            || (old_text != file.source && old_text.lines().eq(file.source.lines()))
                        {
                            diff.push_str("\nFile formatting changed.");
                        }
                        diff
                    };
                    reviews.push(FormReview {
                        source: if include_source {
                            file.source
                        } else {
                            String::new()
                        },
                        form: file.form,
                        accepted,
                        diff,
                    });
                }
                Err(error) => problems.push(FormProblem {
                    repo: path_string(&repo)?,
                    slug,
                    message: format!("{error:#}"),
                }),
            }
        }
        Ok(FormsResponse::Review { reviews, problems })
    }

    fn accept_run_form(&self, reference: &FormRef, caller: Caller<'_>) -> Result<()> {
        let person = self.form_person(caller, Need::Read, &reference.repo)?;
        ensure!(
            self.lock().store.team_mode()? == Mode::Personal
                || person.as_ref().is_some_and(|p| p.role == Role::Owner),
            "only an owner may accept forms"
        );
        let repo = self.form_repo(&reference.repo, person.as_ref(), false)?;
        ensure!(
            reference.repo == path_string(&repo)?,
            "reference.repo must be the canonical repository top: {}",
            repo.display()
        );
        let file = FormFile::read(&repo, &reference.slug)?;
        ensure!(
            file.form.reference == *reference,
            "the form changed again; review it before accepting"
        );
        let local = std::env::var("USER").unwrap_or_else(|_| "Local user".into());
        let by = person.as_ref().map_or(local.as_str(), |p| p.id.as_str());
        self.lock()
            .store
            .accept_form(&file.form, &file.source, &roots(&file), by, now_ms())?;
        let mut entry = AuditEntry::new(
            AuditKind::Approve,
            format!("accepted form {} in {}", reference.slug, reference.repo),
        );
        if let Some(person) = person {
            entry = entry.person(person.id);
        }
        self.audit(entry);
        Ok(())
    }

    fn preview_form(
        &self,
        reference: &FormRef,
        inputs: Inputs,
        caller: Caller<'_>,
    ) -> Result<FormsResponse> {
        let (file, _) = self.active_form(reference, caller)?;
        let (_, instructions) = file.render(inputs)?;
        Ok(FormsResponse::Preview { instructions })
    }

    fn run_form_with<F>(
        self: &Arc<Self>,
        reference: &FormRef,
        inputs: Inputs,
        edited: Option<String>,
        caller: Caller<'_>,
        check_agent: impl FnOnce(styr_core::ids::AgentKind) -> Result<()>,
        open: F,
    ) -> Result<FormsResponse>
    where
        F: FnOnce(&str, &Path, &str, &str, Option<&str>) -> Result<&'static str>,
    {
        let (file, runner) = self.active_form(reference, caller)?;
        let (inputs, rendered) = file.render(inputs)?;
        let instructions = match edited {
            Some(text) => {
                ensure!(
                    file.form.allow_edit,
                    "this form doesn't allow editing instructions"
                );
                validate_instructions(text.trim())?;
                text.trim().to_owned()
            }
            None => rendered,
        };
        let request = SizeRequest::sized(Some(file.form.size));
        let (agent, size) = self.choose_size(file.form.agent, &request, Some(&instructions))?;
        check_agent(agent)?;
        let submission = FormSubmission {
            form: reference.clone(),
            title: file.form.title,
            inputs,
            instructions: instructions.clone(),
            runner: runner.name,
            runner_id: runner.id.clone(),
            started_ms: now_ms(),
        };
        let cwd = &reference.repo;
        let session = if file.ladder {
            let spec = super::ladder::Standalone::resolve(
                Path::new(cwd),
                None,
                instructions,
                runner.device.clone(),
                runner.owner.clone(),
                None,
            )?;
            self.start_standalone_ladder(
                agent,
                size.context("form ladder needs a routed model size")?,
                file.ladder_stuck_minutes,
                spec,
                Some(submission),
                file.form.worktree,
                false,
                open,
            )?
        } else if file.form.worktree {
            self.start_worktree_session_with(
                agent,
                cwd,
                None,
                Some(instructions),
                runner.device.clone(),
                None,
                runner.owner.as_deref(),
                size,
                Some(submission),
                false,
                open,
            )?
        } else {
            self.launch_at_with_id(
                agent,
                inside_home(Path::new(cwd))?,
                Some(instructions),
                runner.device.clone(),
                None,
                runner.owner.as_deref(),
                random_hex(),
                size,
                Some(submission),
                None,
                false,
                open,
            )?
        };
        let mut entry = AuditEntry::new(
            AuditKind::StartSession,
            format!("ran form {} in {cwd}", reference.slug),
        )
        .session(session.to_string())
        .device(runner.device.to_string());
        if let Some(owner) = runner.owner {
            entry = entry.person(owner);
        }
        self.audit(entry);
        Ok(FormsResponse::Started { session })
    }

    fn run_form(
        self: &Arc<Self>,
        reference: &FormRef,
        inputs: Inputs,
        edited: Option<String>,
        caller: Caller<'_>,
    ) -> Result<FormsResponse> {
        self.run_form_with(
            reference,
            inputs,
            edited,
            caller,
            |agent| {
                ensure!(
                    launchable_agents().contains(&agent),
                    "{agent} isn't set up on the machine (run `styr setup`)"
                );
                Ok(())
            },
            open_terminal,
        )
    }

    pub(crate) fn phone_forms(
        self: &Arc<Self>,
        device: &str,
        request: PhoneFormRequest,
    ) -> Result<FormsResponse> {
        let caller = Caller::Phone(device);
        match request {
            PhoneFormRequest::List => self.form_list(caller),
            PhoneFormRequest::Preview { form, inputs } => self.preview_form(&form, inputs, caller),
            PhoneFormRequest::Browse { form, field, path } => {
                let (file, _) = self.active_form(&form, caller)?;
                let field = file
                    .form
                    .fields
                    .iter()
                    .find(|f| f.name == field)
                    .context("unknown field")?;
                let folder = folder_value(Path::new(&form.repo), field, &path)?;
                let entries = folder_entries(&folder, false)?;
                Ok(FormsResponse::Browse {
                    path: path_string(&folder)?,
                    entries,
                })
            }
            PhoneFormRequest::Run {
                form,
                inputs,
                instructions,
            } => self.run_form(&form, inputs, instructions, caller),
            PhoneFormRequest::History { form, before } => {
                self.active_form(&form, caller)?;
                let (runs, before) = self.lock().store.form_runs(&form, before)?;
                Ok(FormsResponse::History { runs, before })
            }
            PhoneFormRequest::FromSession { session } => self.form_from_session(&session, caller),
        }
    }

    fn form_from_session(&self, session: &SessionId, caller: Caller<'_>) -> Result<FormsResponse> {
        let person = self.form_person(caller, Need::Read, "")?;
        let g = self.lock();
        let run = g.store.session_form_run(session)?;
        if let Some(run) = &run {
            ensure!(
                g.store.session(session)?.is_some_and(|s| s.shared),
                "this session isn't shared"
            );
            Self::form_access(
                &g.store,
                person.as_ref(),
                Path::new(&run.submission.form.repo),
                false,
            )?;
        }
        Ok(FormsResponse::FromSession {
            run: run.map(Box::new),
        })
    }

    pub(crate) fn forms_ipc(
        self: &Arc<Self>,
        request: FormsRequest,
        peer_pid: Option<u32>,
    ) -> Result<FormsResponse> {
        ensure!(
            self.caller_is_owner(peer_pid),
            "only the machine owner may use forms over IPC; run this from your own terminal"
        );
        let caller = Caller::Local;
        match request {
            FormsRequest::List => self.form_list(caller),
            FormsRequest::Review {
                repo,
                slug,
                include_source,
            } => self.review_forms(&repo, slug, include_source),
            FormsRequest::Accept { form } => {
                self.accept_run_form(&form, caller)?;
                Ok(FormsResponse::Accepted)
            }
            FormsRequest::Preview { form, inputs } => self.preview_form(&form, inputs, caller),
            FormsRequest::Run {
                form,
                inputs,
                instructions,
            } => self.run_form(&form, inputs, instructions, caller),
            FormsRequest::History { mut form, before } => {
                let person = self.form_person(caller, Need::Read, &form.repo)?;
                form.repo = path_string(&self.form_repo(&form.repo, person.as_ref(), false)?)?;
                let (runs, before) = self.lock().store.form_runs(&form, before)?;
                Ok(FormsResponse::History { runs, before })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::forms::EXAMPLE;
    use styr_core::size::TaskSize;

    fn fixture(temp: &Path) -> PathBuf {
        let top = temp.canonicalize().unwrap();
        let repo = top.join("repo");
        std::fs::create_dir_all(repo.join(DIRECTORY)).unwrap();
        super::super::worktrees::git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        super::super::worktrees::git(
            &repo,
            &[
                "-c",
                "user.name=Styrman Test",
                "-c",
                "user.email=test@localhost",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "initial",
            ],
        )
        .unwrap();
        repo
    }

    fn write(repo: &Path, contents: &str) -> FormRef {
        std::fs::write(repo.join(DIRECTORY).join("microscopy.toml"), contents).unwrap();
        FormFile::read(repo, "microscopy").unwrap().form.reference
    }

    fn values() -> Inputs {
        Inputs::from([
            ("dataset".into(), ".".into()),
            ("channel".into(), "DAPI".into()),
            ("limit".into(), "2".into()),
            ("label".into(), "Batch one".into()),
            ("plots".into(), "false".into()),
        ])
    }

    #[tokio::test]
    async fn review_accept_and_persist_run_through_shared_launcher() {
        let Some(temp) = crate::isolated_test_home(concat!(
            module_path!(),
            "::review_accept_and_persist_run_through_shared_launcher"
        )) else {
            return;
        };
        let repo = fixture(temp.path());
        let db = temp.path().join("store.db");
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let before = write(&repo, EXAMPLE);
        let never = |_: &str, _: &Path, _: &str, _: &str, _: Option<&str>| panic!("must not open");
        assert!(
            d.run_form_with(&before, values(), None, Caller::Local, |_| Ok(()), never)
                .is_err()
        );
        d.configure_routing(
            Some((
                styr_core::routing::WorkKind::DocsTestsSmallFix,
                styr_core::ids::AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "low".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let approved = EXAMPLE
            .replace("size = \"medium\"", "")
            .replace("allow_edit = false", "allow_edit = true");
        let form = write(&repo, &approved);
        assert!(d.accept_run_form(&before, Caller::Local).is_err());
        d.accept_run_form(&form, Caller::Local).unwrap();
        let FormsResponse::List { forms } = d.form_list(Caller::Local).unwrap() else {
            panic!()
        };
        assert_eq!(forms[0].reference, form);

        let FormsResponse::Started { session } = d
            .run_form_with(
                &form,
                values(),
                Some("  Fix typo in README.md  ".into()),
                Caller::Local,
                |_| Ok(()),
                |_, tree, command, launch, _| {
                    assert_ne!(tree, repo);
                    assert!(command.contains("codex"));
                    let session = d.session_of_launch(launch).unwrap();
                    let choice = session.size.unwrap();
                    assert_eq!(choice.size, Some(TaskSize::Small));
                    assert_eq!(choice.model.as_deref(), Some("gpt-6.2-sol"));
                    assert!(
                        choice
                            .routing_reason
                            .unwrap()
                            .contains("docs-tests-small-fix")
                    );
                    assert!(command.contains("gpt-6.2-sol"));
                    assert!(
                        d.lock()
                            .store
                            .session_form_run(&session.id)
                            .unwrap()
                            .is_some()
                    );
                    Ok("fake")
                },
            )
            .unwrap()
        else {
            panic!()
        };
        let persisted = Store::open(&db)
            .unwrap()
            .session_form_run(&session)
            .unwrap()
            .unwrap();
        assert_eq!(persisted.session, session);
        assert_eq!(persisted.submission.form, form);
        assert_eq!(persisted.submission.inputs["limit"], "2");
        assert_eq!(persisted.submission.inputs["dataset"], form.repo);
        assert_eq!(persisted.submission.instructions, "Fix typo in README.md");
        assert!(!persisted.submission.runner.is_empty());
        assert!(persisted.submission.started_ms > 0);
        assert_eq!(
            d.summary(&session).unwrap().unwrap().form_title.as_deref(),
            Some("Analyse microscopy batch")
        );
        // Forms are not laddered unless they opt in (`ladder = true`).
        assert!(d.summary(&session).unwrap().unwrap().ladder.is_none());

        let changed = write(&repo, &approved.replace("DAPI", "Cy5"));
        assert!(d.active_form(&form, Caller::Local).is_err());
        assert!(d.active_form(&changed, Caller::Local).is_err());
        let FormsResponse::Review { reviews, .. } = d
            .review_forms(&form.repo, Some(form.slug.clone()), false)
            .unwrap()
        else {
            panic!()
        };
        assert!(reviews[0].diff.contains("- choices = [\"DAPI\""));
        assert!(reviews[0].diff.contains("+ choices = [\"Cy5\""));
        let (history, _) = d.lock().store.form_runs(&changed, None).unwrap();
        assert_eq!(history, vec![persisted]);
    }

    #[tokio::test]
    async fn team_roles_picker_and_failed_launch() {
        let Some(temp) = crate::isolated_test_home(concat!(
            module_path!(),
            "::team_roles_picker_and_failed_launch"
        )) else {
            return;
        };
        let repo = fixture(temp.path());
        let mut store = Store::open_in_memory().unwrap();
        store.add_workspace("lab", "Lab", &repo, 1).unwrap();
        for (person, role, member) in [
            ("owner", Role::Owner, false),
            ("approver", Role::Approver, true),
            ("ada", Role::Member, true),
            ("sam", Role::Member, false),
            ("viv", Role::Viewer, true),
        ] {
            store.add_person(person, person, role, 1).unwrap();
            store
                .insert_paired_device(person, person, &[], 1, Some(person))
                .unwrap();
            if member {
                store
                    .set_workspace_person("lab", person, role == Role::Approver, false)
                    .unwrap();
            }
        }
        store.set_team_mode(Mode::Team).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let listing = |person| d.phone_forms(person, PhoneFormRequest::List);
        let form = write(
            &repo,
            &EXAMPLE
                .replace("worktree = true", "worktree = false")
                .replace(
                    "# runners = [\"ada-id\", \"sam-id\"]",
                    "runners = [\"ada\", \"sam\", \"viv\"]",
                ),
        );
        assert!(d.accept_run_form(&form, Caller::Phone("approver")).is_err());
        assert!(d.accept_run_form(&form, Caller::Phone("ada")).is_err());
        d.accept_run_form(&form, Caller::Local).unwrap();
        let FormsResponse::List { forms } = listing("ada").unwrap() else {
            panic!()
        };
        assert_eq!(forms.len(), 1);
        for denied in ["sam", "viv", "approver"] {
            assert!(
                d.active_form(&form, Caller::Phone(denied)).is_err(),
                "{denied}"
            );
            let FormsResponse::List { forms } = listing(denied).unwrap() else {
                panic!()
            };
            assert!(forms.is_empty());
        }
        assert!(d.active_form(&form, Caller::Phone("owner")).is_ok());
        let FormsResponse::List { forms } = listing("owner").unwrap() else {
            panic!()
        };
        assert_eq!(forms.len(), 1);
        let mut noncanonical = form.clone();
        noncanonical.repo.push_str("/.");
        assert!(
            d.active_form(&noncanonical, Caller::Phone("owner"))
                .err()
                .unwrap()
                .to_string()
                .contains("canonical repository top")
        );
        let browse = |path: &str| {
            d.phone_forms(
                "ada",
                PhoneFormRequest::Browse {
                    form: form.clone(),
                    field: "dataset".into(),
                    path: path.into(),
                },
            )
        };
        assert!(browse(".").is_ok());
        assert!(browse("..").is_err());
        let caller = Caller::Phone("ada");
        assert!(
            d.run_form_with(
                &form,
                values(),
                Some("overridden".into()),
                caller,
                |_| Ok(()),
                |_, _, _, _, _| panic!("must not open")
            )
            .is_err()
        );
        assert!(
            d.run_form_with(
                &form,
                values(),
                None,
                caller,
                |_| Ok(()),
                |_, _, _, _, _| anyhow::bail!("fake launch failure")
            )
            .is_err()
        );
        assert!(d.lock().store.form_runs(&form, None).unwrap().0.is_empty());

        let FormsResponse::Started { session } = d
            .run_form_with(
                &form,
                values(),
                None,
                caller,
                |_| Ok(()),
                |_, cwd, _, _, _| {
                    assert_eq!(cwd, repo);
                    Ok("fake")
                },
            )
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(d.session_owner(&session).as_deref(), Some("ada"));
        let FormsResponse::FromSession { run: Some(run) } = d
            .phone_forms(
                "ada",
                PhoneFormRequest::FromSession {
                    session: session.clone(),
                },
            )
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(run.submission.runner_id.as_deref(), Some("ada"));
        assert!(
            d.phone_forms("sam", PhoneFormRequest::FromSession { session })
                .is_err()
        );

        d.lock()
            .store
            .set_workspace_person("lab", "ada", false, true)
            .unwrap();
        assert!(d.active_form(&form, caller).is_err());
    }

    #[tokio::test]
    async fn forms_are_not_laddered_unless_they_opt_in() {
        let Some(temp) = crate::isolated_test_home(concat!(
            module_path!(),
            "::forms_are_not_laddered_unless_they_opt_in"
        )) else {
            return;
        };
        let repo = fixture(temp.path());
        // A detached HEAD would fail a ladder's symbolic-ref lookup.
        super::super::worktrees::git(&repo, &["checkout", "-q", "--detach"]).unwrap();
        let db = temp.path().join("store.db");
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        d.configure_routing(
            Some((
                styr_core::routing::WorkKind::DocsTestsSmallFix,
                styr_core::ids::AgentKind::Codex,
                "gpt-6.2-sol".into(),
                "low".into(),
            )),
            false,
            None,
        )
        .unwrap();
        let text = EXAMPLE
            .replace("size = \"medium\"", "")
            .replace("worktree = true", "worktree = false");
        assert!(
            !FormFile::parse(&repo, "microscopy", text.clone())
                .unwrap()
                .ladder
        );
        let on = format!("ladder = true\nladder_stuck_minutes = 7\n{text}");
        let parsed = FormFile::parse(&repo, "microscopy", on).unwrap();
        assert!(parsed.ladder && parsed.ladder_stuck_minutes == 7);
        let form = write(&repo, &text);
        d.accept_run_form(&form, Caller::Local).unwrap();
        let FormsResponse::Started { session } = d
            .run_form_with(
                &form,
                values(),
                None,
                Caller::Local,
                |_| Ok(()),
                |_, _, _, _, _| Ok("fake"),
            )
            .unwrap()
        else {
            panic!()
        };
        let summary = d.summary(&session).unwrap().unwrap();
        assert!(summary.ladder.is_none());
        assert!(
            !d.lock()
                .store
                .session_form_run(&session)
                .unwrap()
                .unwrap()
                .submission
                .instructions
                .contains(super::super::ladder::MARKER)
        );
    }
}
