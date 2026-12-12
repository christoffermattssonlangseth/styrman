//! Machine-local project pins and cached session membership.

use super::{BusMsg, Daemon, learn};
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use styr_core::SessionStatus;
use styr_core::event::now_ms;
use styr_core::ids::SessionId;
use styr_core::ipc::SessionSummary;
use styr_core::project::Project;

pub(super) struct Projects {
    pins: Vec<Project>,
    by_folder: HashMap<PathBuf, String>,
}

impl Projects {
    pub(super) fn new(pins: Vec<Project>) -> Self {
        Self {
            pins,
            by_folder: HashMap::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pins.is_empty()
    }

    fn folder_project(&mut self, folder: Option<&Path>) -> Option<String> {
        let folder = folder.filter(|p| p.is_absolute())?;
        if let Some(project) = self.by_folder.get(folder) {
            return Some(project.clone());
        }
        let cwd = folder
            .canonicalize()
            .unwrap_or_else(|_| folder.to_path_buf());
        let main = cwd
            .ancestors()
            .filter(|dir| dir.join(".git").is_file())
            .find_map(|checkout| {
                let (root, _) = learn::linked_worktree_of(checkout)?;
                let relative = cwd.strip_prefix(checkout).ok()?;
                Some((root.join(relative), root))
            });
        let external = main
            .as_ref()
            .is_some_and(|(_, root)| !cwd.starts_with(root));
        let project = self
            .pins
            .iter()
            .filter_map(|p| {
                let pin = Path::new(&p.root);
                let direct = cwd.starts_with(pin);
                let mapped = main
                    .as_ref()
                    .is_some_and(|(mapped, root)| pin.starts_with(root) && mapped.starts_with(pin));
                // An external checkout follows the pins in its main checkout.
                (direct || mapped)
                    .then_some((p, (external && mapped, pin.components().count(), direct)))
            })
            .max_by_key(|(_, priority)| *priority)
            .map(|(p, _)| p.id.clone())?;
        // A missing folder or incomplete worktree may resolve on the next lookup.
        self.by_folder.insert(folder.to_path_buf(), project.clone());
        Some(project)
    }

    /// The lead's membership takes precedence so families stay together.
    pub(super) fn membership<'a>(
        &mut self,
        session: &'a SessionId,
        mut lookup: impl FnMut(&SessionId) -> Option<(Option<&'a Path>, Option<&'a SessionId>)>,
    ) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let (folder, parent) = lookup(session)?;
        let own = self.folder_project(folder);
        let Some(mut current) = parent else {
            return own;
        };
        let mut project = own.clone();
        let mut seen = HashSet::from([session]);
        loop {
            if !seen.insert(current) {
                // A cycle has no lead.
                return own;
            }
            let Some((folder, parent)) = lookup(current) else {
                return project;
            };
            if let Some(found) = self.folder_project(folder) {
                project = Some(found);
            }
            let Some(parent) = parent else { return project };
            current = parent;
        }
    }
}

fn name(value: &str) -> Result<&str> {
    let value = value.trim();
    ensure!(!value.is_empty(), "A project name is required");
    Ok(value)
}

impl Daemon {
    pub(crate) fn has_projects(&self) -> bool {
        !self.lock().projects.is_empty()
    }

    pub(crate) fn projects(&self, include_unshared: bool) -> Result<Vec<Project>> {
        if !self.has_projects() {
            return Ok(vec![]);
        }
        Ok(self.projects_for_sessions(&self.summaries(include_unshared)?))
    }

    pub(crate) fn projects_for_sessions(&self, sessions: &[SessionSummary]) -> Vec<Project> {
        let mut pins = self.lock().projects.pins.clone();
        let mut counts = HashMap::<_, u32>::new();
        for session in sessions {
            if session.status != SessionStatus::Done
                && let Some(id) = &session.project
            {
                let count = counts.entry(id.as_str()).or_default();
                *count = count.saturating_add(1);
            }
        }
        for pin in &mut pins {
            pin.sessions_open = counts.remove(pin.id.as_str()).unwrap_or_default();
        }
        pins
    }

    pub(crate) fn add_project(&self, path: &str, label: Option<&str>) -> Result<()> {
        let folder = Path::new(path);
        ensure!(folder.is_absolute(), "Use an absolute project folder");
        let folder = folder
            .canonicalize()
            .context("Could not open project folder")?;
        ensure!(folder.is_dir(), "A project must be a folder");
        let checkout = learn::repo_root(&folder);
        let root = learn::linked_worktree_of(&checkout).map_or(checkout, |(main, _)| main);
        let root_text = root.to_str().context("Project folder is not valid UTF-8")?;
        let mut inner = self.lock();
        if inner.projects.pins.iter().any(|p| p.root == root_text) {
            let _ = self.bus.send(BusMsg::ProjectsChanged);
            return Ok(());
        }
        let project = Project {
            id: ulid::Ulid::generate().to_string(),
            name: if let Some(label) = label {
                name(label)?.to_owned()
            } else {
                root.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(root_text)
                    .to_owned()
            },
            root: root_text.to_owned(),
            sessions_open: 0,
        };
        inner.store.insert_project(&project, now_ms())?;
        inner.projects.pins.push(project);
        inner.projects.by_folder.clear();
        let _ = self.bus.send(BusMsg::ProjectsChanged);
        Ok(())
    }

    pub(crate) fn rename_project(&self, id: &str, label: &str) -> Result<()> {
        let label = name(label)?;
        let mut inner = self.lock();
        inner.store.rename_project(id, label)?;
        if let Some(pin) = inner.projects.pins.iter_mut().find(|p| p.id == id) {
            pin.name = label.to_owned();
        }
        let _ = self.bus.send(BusMsg::ProjectsChanged);
        Ok(())
    }

    pub(crate) fn remove_project(&self, id: &str) -> Result<()> {
        let mut inner = self.lock();
        inner.store.remove_project(id)?;
        inner.projects.pins.retain(|p| p.id != id);
        inner.projects.by_folder.clear();
        let _ = self.bus.send(BusMsg::ProjectsChanged);
        Ok(())
    }

    pub(crate) fn move_project(&self, id: &str, to: usize) -> Result<()> {
        let mut inner = self.lock();
        let pins = &inner.projects.pins;
        let from = pins
            .iter()
            .position(|p| p.id == id)
            .context("Project not found")?;
        ensure!(to < pins.len(), "Project position is out of range");
        let mut reordered = pins.clone();
        let project = reordered.remove(from);
        reordered.insert(to, project);
        let ids: Vec<_> = reordered.iter().map(|p| p.id.as_str()).collect();
        inner.store.order_projects(&ids)?;
        inner.projects.pins = reordered;
        let _ = self.bus.send(BusMsg::ProjectsChanged);
        Ok(())
    }
}
