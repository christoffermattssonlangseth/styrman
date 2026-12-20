use super::{
    Daemon, Inner, Store, mail,
    team::{TeamError, denied, invalid, team_actor},
};
use crate::policy::{self, Mode, Person, Role, WorkspaceAction};
use crate::push::Notification;
use crate::store::claim_store::COVERAGE_RETURN_MS;
use anyhow::{Result, ensure};
use std::{collections::HashSet, sync::Arc, time::Duration};
use styr_core::{
    audit::{AuditEntry, AuditKind},
    deck::DeckState,
    event::{ToolInfo, now_ms},
    ids::SessionId,
    team::{ClaimCoverage, ClaimKind, InboxClaim, SetClaimCoverage},
};

impl Daemon {
    pub(crate) fn list_claim_coverage(
        &self,
        device: &str,
    ) -> Result<Vec<ClaimCoverage>, TeamError> {
        let g = self.lock();
        let actor = team_actor(&g.store, device, false)?;
        let mut grants = g.store.claim_coverages(now_ms())?;
        grants.retain(|grant| {
            actor.role == Role::Owner || grant.claimer_id == actor.id || grant.cover_id == actor.id
        });
        Ok(grants)
    }

    pub(crate) fn grant_claim_coverage(
        &self,
        device: &str,
        request: SetClaimCoverage,
    ) -> Result<(ClaimCoverage, Vec<InboxClaim>), TeamError> {
        let _operation = self.tasks.operation.lock().unwrap();
        let mut g = self.lock();
        let actor = Self::coverage_manager(&g.store, device, &request.claimer_id)?;
        let now = now_ms();
        if request.expires_ms <= now + COVERAGE_RETURN_MS {
            return Err(invalid("coverage must end more than five minutes from now"));
        }
        let claimer = g
            .store
            .person(&request.claimer_id)?
            .filter(|person| person.role >= Role::Member)
            .ok_or_else(|| invalid("choose an active claimer"))?;
        let cover = g
            .store
            .person(&request.cover_id)?
            .filter(|person| person.role >= Role::Member && person.id != claimer.id)
            .ok_or_else(|| invalid("choose another active teammate"))?;
        let grant = ClaimCoverage {
            claimer_id: claimer.id.clone(),
            cover_id: cover.id,
            cover_name: cover.name,
            expires_ms: request.expires_ms,
        };
        let claims = g
            .store
            .list_claims()?
            .into_iter()
            .filter(|claim| claim.claimed_by == claimer.id)
            .collect();
        g.store.atomic_team(|store| {
            store.set_claim_coverage(&request)?;
            store.insert_audit(
                &AuditEntry::new(
                    AuditKind::PeopleChange,
                    format!(
                        "{} assigned {} to cover {} until {}",
                        actor.name, grant.cover_name, claimer.name, grant.expires_ms
                    ),
                )
                .device(device)
                .person(&actor.id),
            )
        })?;
        drop(g);
        self.publish_coverage_change();
        Ok((grant, claims))
    }

    pub(crate) fn end_claim_coverage(&self, device: &str, claimer: &str) -> Result<(), TeamError> {
        let _operation = self.tasks.operation.lock().unwrap();
        let mut g = self.lock();
        let actor = Self::coverage_manager(&g.store, device, claimer)?;
        let changed = g.store.atomic_team(|store| {
            let removed = store.end_claim_coverage(claimer)?;
            if removed {
                store.insert_audit(
                    &AuditEntry::new(
                        AuditKind::PeopleChange,
                        format!("{} ended coverage for {claimer}", actor.name),
                    )
                    .device(device)
                    .person(&actor.id),
                )?;
            }
            Ok(removed)
        })?;
        drop(g);
        if changed {
            self.publish_coverage_change();
        }
        Ok(())
    }

    fn coverage_manager(store: &Store, device: &str, claimer: &str) -> Result<Person, TeamError> {
        let actor = team_actor(store, device, false)?;
        if actor.role == Role::Owner || (actor.role >= Role::Member && actor.id == claimer) {
            Ok(actor)
        } else {
            Err(denied(
                "only the claimer or a team owner can manage coverage",
            ))
        }
    }

    fn publish_coverage_change(&self) {
        self.coverage_changed.notify_one();
        let _ = self.bus.send(super::BusMsg::ClaimsChanged);
        self.tasks_queue_changed();
    }

    pub(super) fn coverage_people(
        store: &Store,
        grant: &ClaimCoverage,
    ) -> Result<Option<(Person, Person)>> {
        let people = store
            .person(&grant.claimer_id)?
            .zip(store.person(&grant.cover_id)?);
        Ok(people
            .filter(|(claimer, cover)| claimer.role >= Role::Member && cover.role >= Role::Member))
    }

    pub(super) fn coverage_answer(
        store: &Store,
        actor: &Person,
        grant: &ClaimCoverage,
    ) -> Result<String> {
        ensure!(
            actor.id == grant.cover_id,
            "this card is assigned to {}",
            grant.cover_name
        );
        let claimer = store
            .person(&grant.claimer_id)?
            .ok_or_else(|| anyhow::anyhow!("claimer unavailable"))?;
        Ok(format!(
            "answered by {} covering for {}",
            actor.name, claimer.name
        ))
    }

    pub(super) fn covered_task_answer(
        store: &Store,
        actor: Option<&Person>,
        grant: Option<&ClaimCoverage>,
        id: &str,
        device: &str,
    ) -> Result<(Option<Person>, Option<AuditEntry>)> {
        let Some(grant) = grant else {
            return Ok((None, None));
        };
        let actor =
            actor.ok_or_else(|| anyhow::anyhow!("this device isn't linked to a teammate"))?;
        let detail = Self::coverage_answer(store, actor, grant)?;
        let claimer = store.person(&grant.claimer_id)?;
        Ok((
            claimer,
            Some(
                AuditEntry::new(AuditKind::Answer, format!("{detail}: card {id}"))
                    .device(device)
                    .person(&actor.id),
            ),
        ))
    }

    fn session_cover_scope(store: &Store, session: &SessionId, cover: &Person) -> Result<bool> {
        let (workspaces, _) = Self::session_workspaces(store, session)?;
        Ok(workspaces
            .iter()
            .all(|workspace| policy::workspace_visible(workspace, cover)))
    }

    fn can_reply_as(store: &Store, session: &SessionId, person: &Person) -> Result<bool> {
        let (workspaces, owner) = Self::session_workspaces(store, session)?;
        Ok(Self::authorize_in_workspaces(
            person,
            WorkspaceAction::Steer,
            &workspaces,
            owner.as_deref() == Some(person.id.as_str()),
        )
        .is_ok())
    }

    fn waiting_for_reply(g: &Inner, session: &SessionId) -> Result<bool> {
        Ok(g.store.session(session)?.is_some_and(|record| {
            record.shared && Self::summary_of(g, record).status == styr_core::SessionStatus::Waiting
        }))
    }

    fn can_cover_permission(
        store: &Store,
        claimer: &Person,
        session: &SessionId,
        tool: &ToolInfo,
    ) -> bool {
        !matches!(tool.name.as_str(), mail::APPROVAL_TOOL | "terminal")
            && Self::authorize_permission(store, claimer, session, tool).is_ok()
    }

    /// The claimer's current authority is checked for each specific decision.
    pub(super) fn session_coverage(
        g: &Inner,
        session: &SessionId,
        tool: Option<&ToolInfo>,
    ) -> Result<Option<ClaimCoverage>> {
        let Some(claim) = g.store.get_claim(ClaimKind::Session, session.as_str())? else {
            return Ok(None);
        };
        let Some(grant) = g.store.claim_coverage(&claim.claimed_by, now_ms())? else {
            return Ok(None);
        };
        let Some((claimer, cover)) = Self::coverage_people(&g.store, &grant)? else {
            return Ok(None);
        };
        if !Self::session_cover_scope(&g.store, session, &cover)? {
            return Ok(None);
        }
        let allowed = match tool {
            Some(tool) => Self::can_cover_permission(&g.store, &claimer, session, tool),
            None => {
                Self::waiting_for_reply(g, session)?
                    && Self::can_reply_as(&g.store, session, &claimer)?
            }
        };
        Ok(allowed.then_some(grant))
    }

    pub(crate) fn decision_coverage_audit(
        &self,
        device: &str,
        session: &SessionId,
        request: Option<&styr_core::ids::RequestId>,
    ) -> Result<Option<String>> {
        let g = self.lock();
        if g.store.team_mode()? != Mode::Team {
            return Ok(None);
        }
        let need = request.map_or(crate::api::Need::Reply, crate::api::Need::Permission);
        let (actor, _) = Self::check_phone_targets_in(&g, device, [(need, Some(session))], "")
            .map_err(|(_, _, error)| error)?;
        let actor = actor.expect("team policy requires a linked actor");
        let tool = if let Some(request) = request {
            Self::pending_permission(&g, session, request)?.map(|(tool, _)| tool)
        } else {
            None
        };
        if request.is_some() && tool.is_none() {
            return Ok(None);
        }
        Self::session_coverage(&g, session, tool.as_ref())?
            .map(|grant| Self::coverage_answer(&g.store, &actor, &grant))
            .transpose()
    }

    pub(super) fn admin_coverage(store: &Store, id: &str) -> Result<Option<ClaimCoverage>> {
        let Some(claim) = store.get_claim(ClaimKind::AdminRequest, id)? else {
            return Ok(None);
        };
        let Some(grant) = store.claim_coverage(&claim.claimed_by, now_ms())? else {
            return Ok(None);
        };
        let Some((claimer, cover)) = Self::coverage_people(store, &grant)? else {
            return Ok(None);
        };
        Ok((claimer.role == Role::Owner && cover.role == Role::Owner).then_some(grant))
    }

    pub(crate) fn can_receive_admin_request(&self, device: &str, id: Option<&str>) -> bool {
        let check = || -> Result<bool> {
            let g = self.lock();
            let Ok(person) = team_actor(&g.store, device, true) else {
                return Ok(false);
            };
            let Some(id) = id else {
                return Ok(true);
            };
            Ok(Self::admin_coverage(&g.store, id)?.is_none_or(|grant| grant.cover_id == person.id))
        };
        check().unwrap_or(false)
    }

    pub(super) fn active_item_coverage(
        &self,
        g: &Inner,
        claim: &InboxClaim,
    ) -> Result<Option<ClaimCoverage>> {
        let Some(grant) = g.store.claim_coverage(&claim.claimed_by, now_ms())? else {
            return Ok(None);
        };
        let Some((claimer, cover)) = Self::coverage_people(&g.store, &grant)? else {
            return Ok(None);
        };
        Ok(Self::coverage_item_allowed(g, claim, &claimer, &cover)?.then_some(grant))
    }

    fn coverage_item_allowed(
        g: &Inner,
        claim: &InboxClaim,
        claimer: &Person,
        cover: &Person,
    ) -> Result<bool> {
        match claim.item_kind {
            ClaimKind::Session => {
                let session = SessionId::from(claim.item_id.as_str());
                Ok(Self::session_cover_scope(&g.store, &session, cover)?
                    && Self::can_answer_session_card(g, &session, claimer, true)?)
            }
            ClaimKind::AdminRequest => Ok(claimer.role == Role::Owner
                && cover.role == Role::Owner
                && !g.store.pending_admin(Some(&claim.item_id))?.is_empty()),
            // Legacy decks are already visible to members. Routed tasks use their record.
            ClaimKind::Deck => Ok(true),
            ClaimKind::Task => Ok(false),
        }
    }

    fn can_answer_session_card(
        g: &Inner,
        session: &SessionId,
        person: &Person,
        delegating: bool,
    ) -> Result<bool> {
        if Self::waiting_for_reply(g, session)? && Self::can_reply_as(&g.store, session, person)? {
            return Ok(true);
        }
        for request in g
            .trackers
            .get(session)
            .into_iter()
            .flat_map(|t| t.open_requests())
        {
            if let Some((tool, _)) = Self::pending_permission(g, session, request)?
                && if delegating {
                    Self::can_cover_permission(&g.store, person, session, &tool)
                } else {
                    Self::authorize_permission(&g.store, person, session, &tool).is_ok()
                }
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn scan_claim_coverage(&self, now: i64) -> Result<(Option<i64>, Vec<InboxClaim>)> {
        let _operation = self.tasks.operation.lock().unwrap();
        let (grants, candidates) = {
            let g = self.lock();
            if g.store.team_mode()? != Mode::Team {
                return Ok((None, vec![]));
            }
            let grants = g.store.due_claim_coverage(now)?;
            let claims = if grants.is_empty() {
                Vec::new()
            } else {
                g.store
                    .list_claims()?
                    .into_iter()
                    .filter(|claim| {
                        grants
                            .iter()
                            .any(|grant| grant.claimer_id == claim.claimed_by)
                    })
                    .collect()
            };
            (grants, claims)
        };
        // Open deck and task counts may require file I/O. Keep the daemon available.
        let snapshots: Vec<_> = candidates
            .into_iter()
            .map(|claim| {
                let record = matches!(claim.item_kind, ClaimKind::Task | ClaimKind::Deck)
                    .then(|| self.task_claim_snapshot(&claim.item_id).ok())
                    .flatten();
                (claim, record)
            })
            .collect();

        let mut g = self.lock();
        if g.store.team_mode()? != Mode::Team {
            return Ok((None, vec![]));
        }
        if snapshots
            .iter()
            .any(|(claim, _)| claim.item_kind == ClaimKind::AdminRequest)
        {
            super::team::expire_stale_admin(&g.store)?;
        }
        let mut release = Vec::new();
        for (claim, record) in snapshots {
            let Some(grant) = grants
                .iter()
                .find(|grant| grant.claimer_id == claim.claimed_by)
            else {
                continue;
            };
            let Some(claim) = g.store.get_claim(claim.item_kind, &claim.item_id)? else {
                continue;
            };
            if claim.claimed_by != grant.claimer_id
                || claim.claimed_ms >= grant.expires_ms - COVERAGE_RETURN_MS
            {
                continue;
            }
            let Some((claimer, cover)) = Self::coverage_people(&g.store, grant)? else {
                continue;
            };
            let open = match claim.item_kind {
                ClaimKind::Task | ClaimKind::Deck => {
                    if let Some((record, count)) = record {
                        record.claim_kind() == claim.item_kind
                            && record.progress(count).state == DeckState::Open
                            && record.coverage_allowed(&g.store, &claimer, &cover)?
                    } else {
                        false
                    }
                }
                _ => Self::coverage_item_allowed(&g, &claim, &claimer, &cover)?,
            };
            if open {
                release.push(claim);
            }
        }
        let (expired, next) = g.store.atomic_team(|store| {
            for claim in &release {
                store.clear_claim(claim.item_kind, &claim.item_id)?;
            }
            store.finish_claim_coverage(now)
        })?;
        drop(g);
        if expired || !release.is_empty() {
            let _ = self.bus.send(super::BusMsg::ClaimsChanged);
            self.tasks_queue_changed();
        }
        Ok((next, release))
    }

    pub(crate) async fn run_claim_coverage(
        self: Arc<Self>,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) {
        while !*stop.borrow() {
            let daemon = self.clone();
            let scan =
                tokio::task::spawn_blocking(move || daemon.scan_claim_coverage(now_ms())).await;
            let delay = match scan {
                Ok(Ok((next, release))) => {
                    for claim in release {
                        let daemon = self.clone();
                        tokio::spawn(async move {
                            daemon.push_claim_coverage(&claim, None).await;
                        });
                    }
                    next.map(|ms| Duration::from_millis(ms.saturating_sub(now_ms()).max(0) as u64))
                }
                error => {
                    tracing::warn!(?error, "could not check claim coverage deadlines");
                    Some(Duration::from_secs(5))
                }
            };
            tokio::select! {
                _ = stop.wait_for(|v| *v) => return,
                _ = self.coverage_changed.notified() => {},
                _ = async {
                    if let Some(delay) = delay {
                        tokio::time::sleep(delay).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {},
            }
        }
    }

    pub(crate) async fn push_claim_coverage(
        self: &Arc<Self>,
        claim: &InboxClaim,
        cover: Option<&str>,
    ) {
        if self.pusher().is_none() {
            return;
        }
        let n = Notification {
            title: "Styrman".into(),
            body: if cover.is_some() {
                "A decision is waiting for your coverage"
            } else {
                "A decision is available in the Inbox"
            }
            .into(),
            session: None,
            category: Some("HANDOFF"),
            collapse_id: Some(format!(
                "coverage-{}-{}",
                claim.item_kind.as_str(),
                claim.item_id
            )),
            request: None,
        };
        let target = self.clone();
        let claim = claim.clone();
        let cover = cover.map(str::to_owned);
        let recipients = tokio::task::spawn_blocking(move || -> Result<HashSet<String>> {
            let _operation = matches!(claim.item_kind, ClaimKind::Task | ClaimKind::Deck)
                .then(|| target.tasks.operation.lock().unwrap());
            let record = if _operation.is_some() {
                let (record, count) = target.task_claim_snapshot(&claim.item_id)?;
                if record.progress(count).state != DeckState::Open {
                    return Ok(HashSet::new());
                }
                Some(record)
            } else {
                None
            };
            let mut recipients = HashSet::new();
            for device in target.lock_store_devices()? {
                if device.push_token.is_some()
                    && target.can_receive_coverage_push(
                        &device.id,
                        &claim,
                        cover.as_deref(),
                        record.as_ref(),
                    )?
                {
                    recipients.insert(device.id);
                }
            }
            Ok(recipients)
        })
        .await;
        match recipients {
            Ok(Ok(recipients)) if !recipients.is_empty() => {
                self.push_to_devices_filtered(&n, None, true, |device| {
                    recipients.contains(&device.id)
                })
                .await;
            }
            Ok(Ok(_)) => {}
            error => tracing::warn!(?error, "could not find claim coverage push recipients"),
        }
    }

    fn can_receive_coverage_push(
        &self,
        device: &str,
        claim: &InboxClaim,
        cover: Option<&str>,
        record: Option<&super::deck::Record<styr_core::task::TaskItem>>,
    ) -> Result<bool> {
        let g = self.lock();
        let Ok(person) = team_actor(&g.store, device, false) else {
            return Ok(false);
        };
        let current = g.store.get_claim(claim.item_kind, &claim.item_id)?;
        if let Some(cover) = cover {
            let Some(current) = current.filter(|current| current.claimed_by == claim.claimed_by)
            else {
                return Ok(false);
            };
            let grant = if let Some(record) = record {
                record
                    .active_claim(&g.store)?
                    .and_then(|claim| claim.coverage)
            } else {
                self.active_item_coverage(&g, &current)?
            };
            return Ok(grant.is_some_and(|grant| grant.cover_id == cover && person.id == cover));
        }
        if current.is_some() || person.role < Role::Member {
            return Ok(false);
        }
        Ok(match claim.item_kind {
            ClaimKind::Session => Self::can_answer_session_card(
                &g,
                &SessionId::from(claim.item_id.as_str()),
                &person,
                false,
            )?,
            ClaimKind::AdminRequest => {
                person.role == Role::Owner
                    && !g.store.pending_admin(Some(&claim.item_id))?.is_empty()
            }
            ClaimKind::Task | ClaimKind::Deck => match record {
                Some(record) => record.visible(&g.store, Some(&person))?,
                None => false,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::team::{AdminChange, AdminRequest, AdminStatus};

    #[test]
    fn coverage_returns_unanswered_claims_five_minutes_early() {
        let daemon = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let now = now_ms();
        let expires = now + 30 * 60 * 1000;
        let returns = expires - COVERAGE_RETURN_MS;
        {
            let mut g = daemon.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            for (id, name, role) in [
                ("a", "Anna", Role::Owner),
                ("b", "Bo", Role::Owner),
                ("c", "Christina", Role::Owner),
                ("v", "Viewer", Role::Viewer),
            ] {
                g.store.add_person(id, name, role, now).unwrap();
                g.store
                    .insert_device(id, name, b"test-secret", now)
                    .unwrap();
                g.store.link_device_to_person(id, Some(id)).unwrap();
            }
            g.store
                .insert_admin(&AdminRequest {
                    id: "request".into(),
                    change: AdminChange::RemovePerson { person: "v".into() },
                    status: AdminStatus::Pending,
                    requested_by: "a".into(),
                    requested_device: "a".into(),
                    created_ms: now,
                    decided_by: None,
                    decided_ms: None,
                })
                .unwrap();
            g.store
                .upsert_claim(ClaimKind::AdminRequest, "request", "a", "Anna", now, None)
                .unwrap();
        }
        let (_, claims) = daemon
            .grant_claim_coverage(
                "a",
                SetClaimCoverage {
                    claimer_id: "a".into(),
                    cover_id: "b".into(),
                    expires_ms: expires,
                },
            )
            .unwrap();
        assert_eq!(claims.len(), 1);
        assert!(
            daemon
                .can_receive_coverage_push("b", &claims[0], Some("b"), None)
                .unwrap()
        );
        assert!(
            !daemon
                .can_receive_coverage_push("c", &claims[0], Some("b"), None)
                .unwrap()
        );
        let (next, released) = daemon.scan_claim_coverage(returns - 1).unwrap();
        assert_eq!(next, Some(returns));
        assert!(released.is_empty());

        let (next, released) = daemon.scan_claim_coverage(returns).unwrap();
        assert_eq!(next, Some(expires));
        assert_eq!(released, claims);
        assert!(daemon.list_claims("a").unwrap().claims.is_empty());
        assert!(
            daemon
                .can_receive_coverage_push("a", &released[0], None, None)
                .unwrap()
        );
        assert!(
            daemon
                .can_receive_coverage_push("b", &released[0], None, None)
                .unwrap()
        );
        assert!(
            daemon
                .can_receive_coverage_push("c", &released[0], None, None)
                .unwrap()
        );
        assert!(
            !daemon
                .can_receive_coverage_push("v", &released[0], None, None)
                .unwrap()
        );
        assert_eq!(daemon.list_claim_coverage("a").unwrap().len(), 1);

        daemon
            .lock()
            .store
            .upsert_claim(
                ClaimKind::AdminRequest,
                "request",
                "a",
                "Anna",
                returns + 1,
                None,
            )
            .unwrap();
        let (next, released) = daemon.scan_claim_coverage(expires).unwrap();
        assert_eq!(next, None);
        assert!(released.is_empty());
        assert!(daemon.list_claim_coverage("a").unwrap().is_empty());
        assert_eq!(daemon.list_claims("a").unwrap().claims.len(), 1);
    }
}
