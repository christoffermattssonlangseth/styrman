use super::{
    Daemon, Inner, Store, mail,
    team::{TeamError, denied, invalid, team_actor},
};
use crate::policy::{self, Mode, Person, Role, WorkspaceAction};
use crate::push::Notification;
use crate::store::claim_store::COVERAGE_RETURN_MS;
use anyhow::{Context, Result};
use std::{collections::HashSet, sync::Arc, time::Duration};
use styr_core::{
    audit::{AuditEntry, AuditKind},
    deck::DeckState,
    event::{ToolInfo, now_ms},
    ids::{RequestId, SessionId},
    team::{ClaimCoverage, ClaimKind, InboxClaim, SetClaimCoverage},
};

const MAX_COVERAGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

pub(crate) struct CoverageGrant {
    pub coverage: ClaimCoverage,
    pub claims: Vec<InboxClaim>,
    pub previous_cover: Option<String>,
}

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
    ) -> Result<CoverageGrant, TeamError> {
        let _operation = self.tasks.operation.lock().unwrap();
        let mut g = self.lock();
        let actor = Self::coverage_manager(&g.store, device, &request.claimer_id)?;
        let now = now_ms();
        if request.expires_ms <= now + COVERAGE_RETURN_MS {
            return Err(invalid("coverage must end more than five minutes from now"));
        }
        if request.expires_ms > now + MAX_COVERAGE_MS {
            return Err(invalid("coverage can last at most seven days"));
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
        let replaced = g
            .store
            .claim_coverage_until_expiry(&claimer.id, now)?
            .filter(|previous| previous.cover_id != grant.cover_id);
        let detail = match &replaced {
            Some(previous) => format!(
                "{} replaced {} with {} covering for {} until {}",
                actor.name, previous.cover_name, grant.cover_name, claimer.name, grant.expires_ms
            ),
            None => format!(
                "{} assigned {} to cover {} until {}",
                actor.name, grant.cover_name, claimer.name, grant.expires_ms
            ),
        };
        g.store.atomic_team(|store| {
            store.set_claim_coverage(&request)?;
            store.insert_audit(
                &AuditEntry::new(AuditKind::PeopleChange, detail)
                    .device(device)
                    .person(&actor.id),
            )
        })?;
        drop(g);
        self.publish_coverage_change();
        Ok(CoverageGrant {
            coverage: grant,
            claims,
            previous_cover: replaced.map(|previous| previous.cover_id),
        })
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

    pub(super) fn add_coverage_audit(
        store: &Store,
        actor: &Person,
        grant: &ClaimCoverage,
        entry: &mut AuditEntry,
    ) -> Result<()> {
        let claimer = store
            .person(&grant.claimer_id)?
            .context("claimer unavailable")?;
        entry.detail = styr_core::audit::cap_detail(&format!(
            "answered by {} covering for {}: {}",
            actor.name, claimer.name, entry.detail
        ))
        .into_owned();
        entry.covering_for = Some(claimer.id);
        Ok(())
    }

    pub(super) fn covered_task_answer(
        store: &Store,
        actor: Option<&Person>,
        grant: Option<&ClaimCoverage>,
        id: &str,
        device: &str,
    ) -> Result<(Option<Person>, Option<AuditEntry>)> {
        let Some((actor, grant)) = actor
            .zip(grant)
            .filter(|(actor, grant)| actor.id == grant.cover_id)
        else {
            return Ok((None, None));
        };
        let mut entry = AuditEntry::new(AuditKind::Answer, format!("card {id}"))
            .device(device)
            .person(&actor.id);
        Self::add_coverage_audit(store, actor, grant, &mut entry)?;
        Ok((store.person(&grant.claimer_id)?, Some(entry)))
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
        !matches!(
            tool.name.as_str(),
            mail::APPROVAL_TOOL | super::briefs::RESERVE_TOOL | "terminal"
        ) && Self::authorize_permission(store, claimer, session, tool).is_ok()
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

    /// Recheck the phone's reply authority when constructing the attempt record.
    pub(crate) fn decision_coverage_audit(
        &self,
        device: &str,
        session: &SessionId,
        entry: &mut AuditEntry,
    ) -> Result<()> {
        let g = self.lock();
        if g.store.team_mode()? != Mode::Team {
            return Ok(());
        }
        let (actor, _) = Self::check_phone_targets_in(
            &g,
            device,
            [(crate::api::Need::Reply, Some(session))],
            "",
        )
        .map_err(|(_, _, error)| error)?;
        let actor = actor.context("this device isn't linked to an active person")?;
        if let Some(grant) = Self::session_coverage(&g, session, None)?
            && grant.cover_id == actor.id
        {
            Self::add_coverage_audit(&g.store, &actor, &grant, entry)?;
        }
        Ok(())
    }

    pub(super) fn authorize_permission_answer(
        g: &Inner,
        actor: &Person,
        session: &SessionId,
        tool: &ToolInfo,
    ) -> Result<Option<ClaimCoverage>> {
        let coverage = Self::session_coverage(g, session, Some(tool))?;
        Self::authorize_permission_with_coverage(&g.store, actor, session, tool, coverage)
    }

    fn authorize_permission_with_coverage(
        store: &Store,
        actor: &Person,
        session: &SessionId,
        tool: &ToolInfo,
        coverage: Option<ClaimCoverage>,
    ) -> Result<Option<ClaimCoverage>> {
        let coverage = coverage.filter(|grant| grant.cover_id == actor.id);
        if coverage.is_none() {
            Self::authorize_permission(store, actor, session, tool)?;
        }
        Ok(coverage)
    }

    pub(crate) fn prepare_permission_audit(
        &self,
        device: &str,
        local: bool,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        mut audit: Option<AuditEntry>,
    ) -> Result<Option<AuditEntry>> {
        let g = self.lock();
        if g.store.team_mode()? != Mode::Team {
            return Ok(audit);
        }
        let Some((tool, options)) = Self::pending_permission(&g, session, request)? else {
            return Ok(audit);
        };
        if tool.name == super::briefs::RESERVE_TOOL && !local {
            let actor =
                team_actor(&g.store, device, false).map_err(|error| anyhow::anyhow!(error.1))?;
            Self::authorize_permission(&g.store, &actor, session, &tool)?;
            return Ok(audit);
        }
        let Some(grant) = Self::session_coverage(&g, session, Some(&tool))? else {
            return Ok(audit);
        };
        let actor = if local {
            Self::task_queue_owner(&g.store)?.context("no active local owner")?
        } else {
            team_actor(&g.store, device, false).map_err(|error| anyhow::anyhow!(error.1))?
        };
        let coverage = Self::authorize_permission_with_coverage(
            &g.store,
            &actor,
            session,
            &tool,
            Some(grant),
        )?;
        let kind = options
            .iter()
            .find(|candidate| candidate.id == option)
            .map(|option| option.kind);
        let entry = audit.get_or_insert_with(|| {
            crate::api::permission_audit_entry(session, request, option, kind)
        });
        entry.person_id = Some(actor.id.clone());
        entry.device_id = Some(device.into());
        if let Some(grant) = coverage {
            Self::add_coverage_audit(&g.store, &actor, &grant, entry)?;
        }
        Ok(audit)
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

    pub(crate) async fn notify_replaced_cover(
        self: &Arc<Self>,
        previous: &str,
        grant: &ClaimCoverage,
    ) {
        let n = Notification {
            title: "Styrman".into(),
            body: format!("{} took over your claim coverage.", grant.cover_name),
            session: None,
            category: Some("HANDOFF"),
            collapse_id: Some(format!("coverage-replaced-{}", grant.claimer_id)),
            request: None,
        };
        self.push_to_person(previous, &n).await;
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
    fn coverage_caps_expiry_and_audits_replacing_the_previous_cover() {
        let f = super::super::team::tests::fixture();
        let grant = |cover_id: String, expires_ms| SetClaimCoverage {
            claimer_id: f.sam.clone(),
            cover_id,
            expires_ms,
        };
        let invalid = grant(f.pat.clone(), now_ms() + MAX_COVERAGE_MS + 60_000);
        assert!(f.d.grant_claim_coverage(&f.sam_dev, invalid).is_err());
        let expiry = now_ms() + 1_800_000;
        assert!(
            f.d.grant_claim_coverage(&f.sam_dev, grant(f.pat.clone(), expiry))
                .unwrap()
                .previous_cover
                .is_none()
        );
        let change =
            f.d.grant_claim_coverage(&f.sam_dev, grant("p-ada".into(), expiry))
                .unwrap();
        assert_eq!(change.previous_cover.as_deref(), Some(f.pat.as_str()));
        assert!(
            f.d.lock()
                .store
                .audit_entries(0, 100, Some(&f.sam))
                .unwrap()
                .iter()
                .any(|entry| entry.detail.contains("replaced Pat with Ada"))
        );
    }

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
        let CoverageGrant { claims, .. } = daemon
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
        assert!(daemon.list_claims("a", false).unwrap().claims.is_empty());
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
        assert_eq!(daemon.list_claims("a", false).unwrap().claims.len(), 1);
    }
}
