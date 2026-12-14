//! Advisory checkout activity, based on the agent's latest reported directory.

use super::{Daemon, Inner};
use crate::policy::{Mode, Role};
use crate::store::SessionRecord;
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use styr_core::SessionStatus::{self, NeedsApproval, Waiting, Working};
use styr_core::ids::SessionId;
use styr_core::ipc::{CheckoutActivity, CheckoutGroup, CheckoutPeer, SessionSummary};

const ROOT_TTL: Duration = Duration::from_secs(30);
const MAX_CACHED_DIRS: usize = 4096;

#[derive(Default)]
pub(super) struct Roots(Mutex<HashMap<PathBuf, (Instant, Option<PathBuf>)>>);

impl Roots {
    fn get(&self, cwd: &Path) -> Option<PathBuf> {
        let cached = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, root)) = cached.get(cwd)
            && at.elapsed() < ROOT_TTL
        {
            return root.clone();
        }
        drop(cached);

        let root = resolve(cwd);
        let mut cached = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if cached.len() >= MAX_CACHED_DIRS {
            cached.clear();
        }
        cached.insert(cwd.to_owned(), (Instant::now(), root.clone()));
        root
    }
}

fn resolve(cwd: &Path) -> Option<PathBuf> {
    if !cwd.is_absolute() {
        return None;
    }
    let cwd = cwd.canonicalize().ok()?;
    let out = crate::changes::git_for(
        &cwd,
        &["rev-parse", "--show-toplevel"],
        Duration::from_secs(1),
    )
    .ok()?;
    let root = Path::new(out.strip_suffix('\n').unwrap_or(&out));
    root.is_absolute()
        .then(|| root.canonicalize().ok())
        .flatten()
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CheckoutInput {
    cwd: PathBuf,
    /// Present while the session is working. Otherwise it's waiting.
    working: Option<CheckoutPeer>,
}

impl CheckoutInput {
    fn from_session(record: SessionRecord, summary: &SessionSummary) -> Option<Self> {
        if !record.shared || !(summary.status == Waiting || checkout_is_busy(summary.status)) {
            return None;
        }
        Some(Self {
            cwd: current_cwd(record)?,
            working: checkout_is_busy(summary.status).then(|| CheckoutPeer {
                id: summary.id.clone(),
                agent: summary.agent,
                name: summary.name.clone(),
            }),
        })
    }
}

fn checkout_is_busy(status: SessionStatus) -> bool {
    matches!(status, Working | NeedsApproval)
}

fn current_cwd(record: SessionRecord) -> Option<PathBuf> {
    record.current_cwd.or(record.cwd)
}

impl Daemon {
    pub(crate) fn checkout_input(&self, summary: &SessionSummary) -> Result<Option<CheckoutInput>> {
        if !summary.shared || !(summary.status == Waiting || checkout_is_busy(summary.status)) {
            return Ok(None);
        }
        Ok(self
            .lock()
            .store
            .session(&summary.id)?
            .and_then(|record| CheckoutInput::from_session(record, summary)))
    }

    pub(crate) fn checkout_inputs(
        &self,
        sessions: &[SessionSummary],
    ) -> Result<HashMap<SessionId, CheckoutInput>> {
        let summaries: HashMap<_, _> = sessions.iter().map(|s| (&s.id, s)).collect();
        Ok(self
            .lock()
            .store
            .sessions()?
            .into_iter()
            .filter_map(|record| {
                let summary = summaries.get(&record.id)?;
                Some((
                    summary.id.clone(),
                    CheckoutInput::from_session(record, summary)?,
                ))
            })
            .collect())
    }

    pub(crate) fn phone_checkout_activity(
        &self,
        device: &str,
        inputs: &HashMap<SessionId, CheckoutInput>,
    ) -> Result<HashMap<SessionId, CheckoutActivity>> {
        let mut by_root: HashMap<PathBuf, Vec<&CheckoutPeer>> = HashMap::new();
        for input in inputs.values() {
            if let Some(peer) = &input.working
                && let Some(root) = self.checkout_roots.get(&input.cwd)
            {
                by_root.entry(root).or_default().push(peer);
            }
        }
        if by_root.is_empty() {
            return Ok(HashMap::new());
        }
        let waiting: Vec<_> = inputs
            .iter()
            .filter(|(_, input)| input.working.is_none())
            .filter_map(|(id, input)| {
                let root = self.checkout_roots.get(&input.cwd)?;
                Some((id, &input.cwd, by_root.get(&root)?))
            })
            .collect();
        let candidates = waiting.iter().flat_map(|(id, _, peers)| {
            std::iter::once(*id).chain(peers.iter().map(|peer| &peer.id))
        });
        let visible = self.visible_checkout_sessions(device, candidates.collect())?;
        Ok(waiting
            .into_iter()
            .filter(|(id, _, _)| visible.contains(id))
            .filter_map(|(id, cwd, peers)| {
                let mut peers: Vec<_> = peers
                    .iter()
                    .filter(|peer| visible.contains(&peer.id))
                    .map(|&peer| peer.clone())
                    .collect();
                peers.sort_by(|a, b| a.id.cmp(&b.id));
                (!peers.is_empty()).then(|| {
                    (
                        id.clone(),
                        CheckoutActivity {
                            cwd: cwd.clone(),
                            peers,
                        },
                    )
                })
            })
            .collect())
    }

    pub(crate) fn checkout_peers_for_cwd(
        &self,
        device: &str,
        cwd: &Path,
    ) -> Result<Vec<CheckoutPeer>> {
        let Some(root) = self.checkout_roots.get(cwd) else {
            return Ok(vec![]);
        };
        let working = {
            let g = self.lock();
            working_sessions(&g)?
        };
        let matching: Vec<_> = working
            .into_iter()
            .filter_map(|record| {
                let id = record.id.clone();
                let agent = record.native.agent;
                (self.checkout_roots.get(&current_cwd(record)?)? == root).then_some((id, agent))
            })
            .collect();
        let visible =
            self.visible_checkout_sessions(device, matching.iter().map(|(id, _)| id).collect())?;
        let mut peers: Vec<_> = matching
            .iter()
            .filter(|(id, _)| visible.contains(id))
            .map(|(id, agent)| CheckoutPeer {
                name: self.name_of(id),
                id: id.clone(),
                agent: *agent,
            })
            .collect();
        peers.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(peers)
    }

    fn visible_checkout_sessions<'a>(
        &self,
        device: &str,
        candidates: HashSet<&'a SessionId>,
    ) -> Result<HashSet<&'a SessionId>> {
        if candidates.is_empty() {
            return Ok(HashSet::new());
        }
        let g = self.lock();
        let Some(person) = g.store.active_phone_person(device)? else {
            return Ok(HashSet::new());
        };
        let person = if g.store.team_mode()? == Mode::Personal {
            None
        } else {
            let Some(person) = person else {
                return Ok(HashSet::new());
            };
            if g.store.reauth_required(device)? {
                return Ok(HashSet::new());
            }
            (person.role != Role::Owner).then_some(person)
        };
        let mut visible = HashSet::new();
        for id in candidates {
            if !g.store.session(id)?.is_some_and(|s| s.shared) {
                continue;
            }
            if let Some(person) = &person {
                // Session snapshots list shared sessions across workspaces.
                // Checkout hints also require access to the agent's folders.
                let (workspaces, _) = Self::session_workspaces(&g.store, id)?;
                if workspaces.is_empty()
                    || !workspaces
                        .iter()
                        .all(|w| w.people.iter().any(|p| p.id == person.id))
                {
                    continue;
                }
            }
            visible.insert(id);
        }
        Ok(visible)
    }

    pub(super) fn checkout_groups(&self, include_unshared: bool) -> Result<Vec<CheckoutGroup>> {
        let sessions = self.summaries(include_unshared)?;
        let mut folders: HashMap<_, _> = self
            .lock()
            .store
            .sessions()?
            .into_iter()
            .filter_map(|s| Some((s.id.clone(), current_cwd(s)?)))
            .collect();
        let mut groups = BTreeMap::<Option<PathBuf>, CheckoutGroup>::new();
        for session in sessions {
            let root = folders
                .remove(&session.id)
                .and_then(|cwd| self.checkout_roots.get(&cwd));
            let group = groups.entry(root.clone()).or_insert_with(|| CheckoutGroup {
                root,
                working: 0,
                sessions: Vec::new(),
            });
            group.working += usize::from(checkout_is_busy(session.status));
            group.sessions.push(session);
        }
        Ok(groups.into_values().collect())
    }
}

fn working_sessions(inner: &Inner) -> Result<Vec<SessionRecord>> {
    Ok(inner
        .store
        .sessions()?
        .into_iter()
        .filter(|s| {
            s.shared
                && inner
                    .trackers
                    .get(&s.id)
                    .is_some_and(|t| checkout_is_busy(t.status()))
        })
        .collect())
}
