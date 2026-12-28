use super::*;
use crate::auth::{hash_secret, make_token, new_secret};
use crate::idp::{Expect, Identity, Provider};
use crate::policy::{Mode, Person, Role};
use crate::store::claim_store::validate_note;
use axum::http::StatusCode;
use styr_core::audit::{AuditEntry, AuditKind};
use styr_core::deck::DeckState;
use styr_core::ipc::PersonInfo;
use styr_core::phone::{PairRequest, PairResponse};
use styr_core::team::*;

#[derive(Debug)]
pub(crate) struct TeamError(pub StatusCode, pub String);

#[derive(Clone, Copy)]
pub(crate) enum ClaimActor<'a> {
    Device(&'a str),
    LocalOwner,
}

impl ClaimActor<'_> {
    fn resolve(self, store: &Store) -> Result<Person, TeamError> {
        match self {
            Self::Device(device) => team_actor(store, device, false),
            Self::LocalOwner => {
                require_team_mode(store)?;
                Daemon::task_queue_owner(store)?.ok_or_else(|| denied("no team owner found"))
            }
        }
    }
}

impl From<anyhow::Error> for TeamError {
    fn from(error: anyhow::Error) -> Self {
        tracing::warn!(%error, "team operation failed");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "team operation failed".into(),
        )
    }
}

/// Pending admin requests not decided within a week expire.
pub(crate) const ADMIN_REQUEST_TTL_MS: i64 = 7 * 24 * 3600 * 1000;

/// Expire week-old admin requests, audited.
pub(super) fn expire_stale_admin(store: &Store) -> Result<()> {
    let now = now_ms();
    for id in store.expire_admin(Some(now - ADMIN_REQUEST_TTL_MS), now)? {
        store.insert_audit(&AuditEntry::new(
            AuditKind::PeopleChange,
            format!("admin request {id} expired undecided after 7 days"),
        ))?;
    }
    Ok(())
}

/// Turning team mode off drops pending admin requests and Inbox claims so
/// they don't resurface when it's turned back on.
fn clear_team_leftovers(store: &Store) -> Result<()> {
    if store.team_mode()? == Mode::Team {
        return Ok(());
    }
    let requests = store.expire_admin(None, now_ms())?.len();
    let claims = store.clear_all_claims()?;
    store.clear_claim_coverage()?;
    if requests + claims > 0 {
        store.insert_audit(&AuditEntry::new(
            AuditKind::ModeChange,
            format!(
                "team mode off: cleared {requests} pending admin request{} and {claims} Inbox claim{}",
                if requests == 1 { "" } else { "s" },
                if claims == 1 { "" } else { "s" },
            ),
        ))?;
    }
    Ok(())
}

pub(super) fn denied(message: &str) -> TeamError {
    TeamError(StatusCode::FORBIDDEN, message.into())
}

pub(super) fn invalid(message: impl Into<String>) -> TeamError {
    TeamError(StatusCode::BAD_REQUEST, message.into())
}

fn bad_code() -> TeamError {
    TeamError(
        StatusCode::UNAUTHORIZED,
        "invalid or expired pairing code".into(),
    )
}

fn providers(config: &SignInConfig) -> Vec<SignInProvider> {
    [
        ("google", &config.google_client_id, None),
        (
            "microsoft",
            &config.microsoft_client_id,
            Some(if config.microsoft_allow_personal {
                "common"
            } else {
                "organizations"
            }),
        ),
    ]
    .into_iter()
    .filter_map(|(provider, id, authority)| {
        Some(SignInProvider {
            provider: provider.into(),
            client_id: id.clone()?,
            authority: authority.map(str::to_owned),
        })
    })
    .collect()
}

fn signin_enabled(mode: Mode, config: &SignInConfig) -> bool {
    mode == Mode::Team
        && (config.google_client_id.is_some() || config.microsoft_client_id.is_some())
}

fn email_addr(value: &str) -> Result<String> {
    let value = value.trim().to_ascii_lowercase();
    anyhow::ensure!(
        value.len() <= 254
            && !value.chars().any(|c| c.is_whitespace() || c.is_control())
            && value
                .split_once('@')
                .is_some_and(|(local, domain)| !local.is_empty()
                    && !domain.is_empty()
                    && !domain.contains('@')),
        "invalid email address"
    );
    Ok(value)
}

fn mint_device(
    store: &Store,
    name: &str,
    person: Option<&str>,
    verified: bool,
) -> Result<PairResponse> {
    let id = SessionId::generate().0;
    let secret = new_secret();
    let name: String = name.trim().chars().take(64).collect();
    let name = if name.is_empty() { "iPhone" } else { &name };
    store.insert_paired_device(&id, name, &hash_secret(&secret), now_ms(), person)?;
    if verified {
        store.mark_device_verified(&id)?;
    }
    Ok(PairResponse {
        device_id: id.clone(),
        token: make_token(&id, &secret),
        host: Daemon::host_name(),
    })
}

impl Daemon {
    pub(super) fn configure_signin(
        &self,
        provider: &str,
        client_id: Option<String>,
        allow_personal: Option<bool>,
        tenants: Vec<String>,
    ) -> Result<Response> {
        let provider: Provider = provider.parse().map_err(anyhow::Error::msg)?;
        let client_id = client_id.map(|id| id.trim().to_owned());
        anyhow::ensure!(
            client_id.as_ref().is_none_or(|id| !id.is_empty()
                && id.len() <= 512
                && !id.chars().any(|c| c.is_whitespace() || c.is_control())),
            "invalid client id"
        );
        let mut g = self.lock();
        let mut config = g.store.signin_config()?;
        match provider {
            Provider::Google => {
                anyhow::ensure!(
                    allow_personal.is_none() && tenants.is_empty(),
                    "tenant/account settings apply to Microsoft only"
                );
                config.google_client_id = client_id;
            }
            Provider::Microsoft => {
                config.microsoft_client_id = client_id;
                if let Some(allow) = allow_personal {
                    config.microsoft_allow_personal = allow;
                }
                let mut normalized = Vec::new();
                for tenant in tenants {
                    let tenant = tenant.trim().to_ascii_lowercase();
                    anyhow::ensure!(
                        tenant.len() == 36
                            && tenant.bytes().enumerate().all(|(i, b)| {
                                if [8, 13, 18, 23].contains(&i) {
                                    b == b'-'
                                } else {
                                    b.is_ascii_hexdigit()
                                }
                            })
                            && tenant != crate::idp::MICROSOFT_PERSONAL_TENANT,
                        "invalid or personal Microsoft tenant id"
                    );
                    normalized.push(tenant);
                }
                normalized.sort();
                normalized.dedup();
                config.microsoft_trusted_tenants = normalized;
            }
        }
        g.store.set_signin_config(&config)?;
        drop(g);
        self.audit(AuditEntry::new(
            AuditKind::PeopleChange,
            format!("{provider} sign-in configuration changed"),
        ));
        Ok(Response::SignInConfig { config })
    }

    pub(super) fn set_person_identity(
        &self,
        query: &str,
        provider: &str,
        subject: &str,
    ) -> Result<Response> {
        let provider: Provider = provider.parse().map_err(anyhow::Error::msg)?;
        let subject = subject.trim();
        anyhow::ensure!(
            !subject.is_empty() && subject.len() <= 512 && !subject.chars().any(char::is_control),
            "invalid identity subject"
        );
        let g = self.lock();
        let person = Self::resolve_person_id(&g.store, query)?;
        g.store
            .prebind_person(&person.id, provider.as_str(), subject)?;
        drop(g);
        self.audit(
            AuditEntry::new(
                AuditKind::PeopleChange,
                "sign-in identity prebound from this machine",
            )
            .person(person.id),
        );
        Ok(Response::Ok)
    }

    pub(super) fn create_pairing(&self, person: Option<&str>) -> Result<Response> {
        let g = self.lock();
        let signin = signin_enabled(g.store.team_mode()?, &g.store.signin_config()?);
        anyhow::ensure!(
            !signin || person.is_none(),
            "sign-in is configured; run styr pair without --person"
        );
        let person = person
            .map(|name| Self::resolve_person_id(&g.store, name).map(|p| p.id))
            .transpose()?;
        let (code, expires_ms) = self.auth.issue_pairing(person, signin);
        let urls = self.api_urls();
        let host = Self::host_name();
        Ok(if signin {
            Response::PairingSignIn {
                code,
                expires_ms,
                urls,
                host,
            }
        } else {
            Response::Pairing {
                code,
                expires_ms,
                urls,
                host,
            }
        })
    }

    /// The legacy pairing entry point, also used by existing in-process callers.
    pub fn pair(&self, code: &str, name: &str) -> Result<Option<PairResponse>> {
        let g = self.lock();
        if signin_enabled(g.store.team_mode()?, &g.store.signin_config()?) {
            return Ok(None);
        }
        let Some(person) = self.auth.redeem_with_person(code) else {
            return Ok(None);
        };
        mint_device(&g.store, name, person.as_deref(), false).map(Some)
    }

    pub(crate) fn pairing_challenge(&self, code: &str) -> Result<SignInChallenge, TeamError> {
        let g = self.lock();
        let config = g.store.signin_config()?;
        if !signin_enabled(g.store.team_mode()?, &config) {
            return Err(TeamError(
                StatusCode::NOT_FOUND,
                "sign-in pairing is not enabled".into(),
            ));
        }
        let entry = self.auth.pairing(code, false).ok_or_else(bad_code)?;
        let nonce = entry.nonce.ok_or_else(bad_code)?;
        Ok(SignInChallenge {
            nonce,
            expires_ms: entry.expires_ms,
            providers: providers(&config),
        })
    }

    pub(crate) async fn pair_phone(&self, req: PairRequest) -> Result<PairResponse, TeamError> {
        let has_proof = req.provider.is_some() && req.id_token.is_some();
        let result = self.pair_phone_inner(req).await;
        if let Err(TeamError(StatusCode::FORBIDDEN, reason)) = &result
            && has_proof
        {
            self.audit(AuditEntry::new(
                AuditKind::Denied,
                format!("pairing refused: {reason}"),
            ));
        }
        result
    }

    async fn pair_phone_inner(&self, req: PairRequest) -> Result<PairResponse, TeamError> {
        let (config, nonce, proof) = {
            let g = self.lock();
            let config = g.store.signin_config()?;
            if !signin_enabled(g.store.team_mode()?, &config) {
                let person = self
                    .auth
                    .redeem_with_person(&req.code)
                    .ok_or_else(bad_code)?;
                return Ok(mint_device(
                    &g.store,
                    &req.device_name,
                    person.as_deref(),
                    false,
                )?);
            }
            let (Some(provider), Some(id_token)) = (req.provider, req.id_token) else {
                return Err(denied(
                    "sign-in required for this pairing; request the pairing challenge",
                ));
            };
            let entry = self.auth.pairing(&req.code, true).ok_or_else(bad_code)?;
            let nonce = entry.nonce.ok_or_else(bad_code)?;
            (config, nonce, SignInProof { provider, id_token })
        };
        let identity = self.verify_signin(&config, nonce, proof).await?;
        let mut g = self.lock();
        ensure_current_signin(&g.store, &config)?;
        let paired = g.store.atomic_team(|store| {
            let mut person = store.identity_person(&identity)?;
            if person.is_none()
                && email_can_bind(&identity, &config)
                && let Some(email) = identity.email.as_deref()
            {
                person = store.bind_identity(email, &identity)?;
            }
            let Some(person) = person else {
                return Ok(None);
            };
            let device = mint_device(store, &req.device_name, Some(&person), true)?;
            store.insert_audit(
                &AuditEntry::new(AuditKind::PeopleChange, "paired with sign-in")
                    .device(&device.device_id)
                    .person(person),
            )?;
            Ok(Some(device))
        })?;
        paired.ok_or_else(|| denied("no approved person matches this sign-in; ask a Styrman owner to add your email or identity"))
    }

    pub(crate) fn reauth_challenge(&self, device: &str) -> Result<SignInChallenge, TeamError> {
        let g = self.lock();
        let config = g.store.signin_config()?;
        if !signin_enabled(g.store.team_mode()?, &config) {
            return Err(TeamError(
                StatusCode::NOT_FOUND,
                "team sign-in is not enabled".into(),
            ));
        }
        let identity = g
            .store
            .device_identity(device)?
            .ok_or_else(|| denied("device has no linked sign-in identity"))?;
        let providers: Vec<_> = providers(&config)
            .into_iter()
            .filter(|p| p.provider == identity.provider)
            .collect();
        if providers.is_empty() {
            return Err(denied("the linked identity provider is disabled"));
        }
        let (nonce, expires_ms) = self.auth.issue_reauth(device, identity.generation);
        Ok(SignInChallenge {
            nonce,
            expires_ms,
            providers,
        })
    }

    pub(crate) async fn reauth_phone(
        &self,
        device: &str,
        proof: SignInProof,
    ) -> Result<PairResponse, TeamError> {
        let result = self.reauth_phone_inner(device, proof).await;
        if let Err(TeamError(status, reason)) = &result
            && matches!(*status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED)
        {
            self.audit(
                AuditEntry::new(AuditKind::Denied, format!("reauth refused: {reason}"))
                    .device(device),
            );
        }
        result
    }

    async fn reauth_phone_inner(
        &self,
        device: &str,
        proof: SignInProof,
    ) -> Result<PairResponse, TeamError> {
        let challenge = self.auth.redeem_reauth(device).ok_or_else(|| {
            TeamError(
                StatusCode::UNAUTHORIZED,
                "invalid, expired, or used reauth challenge".into(),
            )
        })?;
        let config = self.lock().store.signin_config()?;
        let identity = self.verify_signin(&config, challenge.nonce, proof).await?;
        let mut g = self.lock();
        ensure_current_signin(&g.store, &config)?;
        let linked = g
            .store
            .device_identity(device)?
            .ok_or_else(|| denied("device has no linked sign-in identity"))?;
        if linked.generation != challenge.generation
            || linked.provider != identity.provider.as_str()
            || linked.subject != identity.subject
        {
            return Err(denied(
                "sign-in does not match the device's linked person or its current authorization",
            ));
        }
        let secret = new_secret();
        g.store.atomic_team(|store| {
            store.rotate_team_token(device, &hash_secret(&secret))?;
            store.insert_audit(
                &AuditEntry::new(AuditKind::PeopleChange, "device reauthenticated")
                    .device(device)
                    .person(linked.person),
            )
        })?;
        let _ = self
            .phone_disconnect
            .send(PhoneDisconnect::Device(device.into()));
        Ok(PairResponse {
            device_id: device.into(),
            token: make_token(device, &secret),
            host: Self::host_name(),
        })
    }

    async fn verify_signin(
        &self,
        config: &SignInConfig,
        nonce: String,
        proof: SignInProof,
    ) -> Result<Identity, TeamError> {
        let provider = proof.provider.parse::<Provider>().map_err(invalid)?;
        let ids = match provider {
            Provider::Google => &config.google_client_id,
            Provider::Microsoft => &config.microsoft_client_id,
        };
        let client_id = ids
            .clone()
            .ok_or_else(|| denied("this identity provider is not configured"))?;
        let expect = Expect {
            client_ids: vec![client_id],
            nonce,
            now: now_ms() / 1000,
            allow_microsoft_personal: config.microsoft_allow_personal,
        };
        self.jwks
            .verify_with(provider, &proof.id_token, &expect)
            .await
            .map_err(|error| {
                tracing::debug!(provider = %provider, "ID-token verification failed");
                match error {
                    crate::idp::IdpError::InvalidAudience => {
                        denied("sign-in token was issued for a different client")
                    }
                    crate::idp::IdpError::InvalidNonce => {
                        denied("sign-in token does not match this challenge")
                    }
                    _ => denied("could not verify the sign-in token"),
                }
            })
    }
}

fn ensure_current_signin(store: &Store, config: &SignInConfig) -> Result<(), TeamError> {
    if store.team_mode()? != Mode::Team || store.signin_config()? != *config {
        return Err(denied("sign-in settings changed; start again"));
    }
    Ok(())
}

fn email_can_bind(identity: &Identity, config: &SignInConfig) -> bool {
    match identity.provider {
        Provider::Google => identity.email_verified,
        Provider::Microsoft => identity
            .org
            .as_ref()
            .is_some_and(|org| config.microsoft_trusted_tenants.contains(org)),
    }
}

impl Daemon {
    pub(super) fn list_ipc_people(&self) -> Result<Response> {
        let g = self.lock();
        let people = g
            .store
            .people()?
            .into_iter()
            .map(|p| {
                let devices = g
                    .store
                    .devices_for_person(&p.id)?
                    .into_iter()
                    .map(|(id, name)| {
                        let short: String = id.chars().take(8).collect();
                        format!("{short} ({name})")
                    })
                    .collect();
                Ok(PersonInfo {
                    email: g.store.person_email(&p.id)?,
                    id: p.id,
                    name: p.name,
                    role: p.role.as_str().into(),
                    devices,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Response::People { people })
    }

    pub(crate) fn list_team_workspaces(
        &self,
        device: &str,
    ) -> Result<Vec<styr_core::ipc::WorkspaceInfo>, TeamError> {
        let g = self.lock();
        team_actor(&g.store, device, false)?;
        Ok(g.store.workspaces()?)
    }

    pub(crate) fn list_team_people(&self, device: &str) -> Result<TeamPeople, TeamError> {
        let g = self.lock();
        team_actor(&g.store, device, false)?;
        let workspaces = g.store.workspaces()?;
        let people = g
            .store
            .people()?
            .into_iter()
            .map(|person| {
                let devices = g
                    .store
                    .devices_for_person(&person.id)?
                    .into_iter()
                    .map(|(id, name)| TeamDevice { id, name })
                    .collect();
                let memberships = workspaces
                    .iter()
                    .filter_map(|workspace| {
                        let member = workspace.people.iter().find(|p| p.id == person.id)?;
                        Some(TeamMembership {
                            id: workspace.id.clone(),
                            name: workspace.name.clone(),
                            approver: member.approver,
                        })
                    })
                    .collect();
                Ok(TeamPerson {
                    email: g.store.person_email(&person.id)?,
                    id: person.id,
                    name: person.name,
                    role: person.role.as_str().into(),
                    devices,
                    workspaces: memberships,
                })
            })
            .collect::<Result<_>>()?;
        Ok(TeamPeople { people })
    }

    pub(super) fn apply_admin_direct(&self, mut change: AdminChange) -> Result<Response> {
        let mut g = self.lock();
        Self::prepare_admin(&g.store, &mut change)?;
        let response = g.store.atomic_team(|store| {
            let response = apply_admin(store, &change, Some("CLI"))?;
            store.insert_audit(&admin_audit(&change, "applied from this machine"))?;
            clear_team_leftovers(store)?;
            Ok(response)
        })?;
        drop(g);
        self.revoke_stale_access();
        Ok(response)
    }

    pub(crate) fn submit_admin(
        &self,
        device: &str,
        mut change: AdminChange,
    ) -> Result<AdminRequest, TeamError> {
        let mut g = self.lock();
        let actor = team_actor(&g.store, device, true)?;
        expire_stale_admin(&g.store)?;
        Self::prepare_admin(&g.store, &mut change).map_err(|error| invalid(error.to_string()))?;
        if g.store.pending_admin(None)?.len() >= 100 {
            return Err(TeamError(
                StatusCode::CONFLICT,
                "too many pending admin requests".into(),
            ));
        }
        let request = AdminRequest {
            id: SessionId::generate().0,
            change,
            status: AdminStatus::Pending,
            requested_by: actor.id,
            requested_device: device.into(),
            created_ms: now_ms(),
            decided_by: None,
            decided_ms: None,
        };
        g.store.atomic_team(|store| {
            store.insert_admin(&request)?;
            store.insert_audit(
                &admin_audit(
                    &request.change,
                    &format!("request {} submitted", request.id),
                )
                .person(&request.requested_by)
                .device(device),
            )
        })?;
        Ok(request)
    }

    pub(crate) fn list_admin(&self, device: &str) -> Result<PendingAdminRequests, TeamError> {
        let g = self.lock();
        team_actor(&g.store, device, true)?;
        expire_stale_admin(&g.store)?;
        Ok(PendingAdminRequests {
            requests: g.store.pending_admin(None)?,
        })
    }

    pub(crate) fn resolve_admin(
        &self,
        device: &str,
        id: &str,
        decision: AdminDecision,
    ) -> Result<AdminRequest, TeamError> {
        let mut g = self.lock();
        let actor = team_actor(&g.store, device, true)?;
        expire_stale_admin(&g.store)?;
        let coverage = Self::admin_coverage(&g.store, id)?;
        let mut request = g.store.pending_admin(Some(id))?.pop().ok_or_else(|| {
            TeamError(
                StatusCode::NOT_FOUND,
                "admin request is no longer pending".into(),
            )
        })?;
        let approved = decision == AdminDecision::Approve;
        let now = now_ms();
        let status = if approved { "approved" } else { "denied" };
        let mut audit = admin_audit(&request.change, &format!("request {id} {status}"))
            .person(&actor.id)
            .device(device);
        if let Some(grant) = coverage.filter(|grant| grant.cover_id == actor.id) {
            Self::add_coverage_audit(&g.store, &actor, &grant, &mut audit)?;
        }
        g.store
            .atomic_team(|store| {
                if approved {
                    let requester = store
                        .person(&request.requested_by)?
                        .map(|p| p.name)
                        .unwrap_or_else(|| actor.name.clone());
                    apply_admin(store, &request.change, Some(&requester))?;
                    anyhow::ensure!(
                        store.team_mode()? != Mode::Team || store.has_owner()?,
                        "team mode requires at least one owner"
                    );
                }
                store.decide_admin(id, approved, &actor.id, now)?;
                store.clear_claim(ClaimKind::AdminRequest, id)?;
                clear_team_leftovers(store)?;
                store.insert_audit(&audit)
            })
            .map_err(|error| TeamError(StatusCode::CONFLICT, error.to_string()))?;
        request.status = if approved {
            AdminStatus::Approved
        } else {
            AdminStatus::Denied
        };
        request.decided_by = Some(actor.id);
        request.decided_ms = Some(now);
        drop(g);
        if approved {
            self.revoke_stale_access();
        }
        Ok(request)
    }

    pub(crate) fn can_receive_admin(&self, device: &str) -> bool {
        team_actor(&self.lock().store, device, true).is_ok()
    }

    pub(crate) fn device_belongs_to_person(&self, device: &str, person_id: &str) -> bool {
        team_actor(&self.lock().store, device, false)
            .map(|p| p.id == person_id)
            .unwrap_or(false)
    }

    fn prepare_admin(store: &Store, change: &mut AdminChange) -> Result<()> {
        use AdminChange::*;
        match change {
            AddPerson { name, role, email } => {
                *name = name.trim().to_owned();
                anyhow::ensure!(!name.is_empty(), "person name cannot be empty");
                *role = normalize_role(role)?;
                if let Some(email) = email {
                    *email = email_addr(email)?;
                }
            }
            SetPersonRole { person, role } => {
                *person = Self::resolve_person_id(store, person)?.id;
                *role = normalize_role(role)?;
            }
            RemovePerson { person } => *person = Self::resolve_person_id(store, person)?.id,
            LinkDevice { device, person } => {
                *person = Self::resolve_person_id(store, person)?.id;
                *device = Self::resolve_device_id(store, device)?;
            }
            AddWorkspace { path, name } => {
                anyhow::ensure!(path.is_absolute(), "workspace path must be absolute");
                *path = path
                    .canonicalize()
                    .with_context(|| format!("resolving workspace folder {}", path.display()))?;
                anyhow::ensure!(path.is_dir(), "workspace path must be a folder");
                let label = name.as_deref().map(str::trim).unwrap_or_else(|| {
                    path.file_name()
                        .and_then(|part| part.to_str())
                        .unwrap_or("/")
                });
                anyhow::ensure!(!label.is_empty(), "workspace name cannot be empty");
                *name = Some(label.into());
            }
            RemoveWorkspace { workspace } => {
                *workspace = Self::resolve_workspace_id(store, workspace)?
            }
            SetWorkspacePerson {
                workspace, person, ..
            } => {
                *workspace = Self::resolve_workspace_id(store, workspace)?;
                *person = Self::resolve_person_id(store, person)?.id;
            }
            SetWorkspaceAllow {
                workspace,
                prefix,
                remove,
            } => {
                // Removing takes the stored prefix as is; adding must be able to match.
                *prefix = if *remove {
                    policy::normalize_prefix(prefix).context("allow-list prefix is empty")?
                } else {
                    styr_core::team::validate_allow_prefix(prefix).map_err(anyhow::Error::msg)?
                };
                *workspace = Self::resolve_workspace_id(store, workspace)?;
            }
            AddWorkspaceRule {
                workspace,
                tool_kind,
                prefix,
                level,
                allow_shell_chaining,
            } => {
                *workspace = Self::resolve_workspace_id(store, workspace)?;
                let (kind, normalized) = styr_core::team::validate_rule(
                    tool_kind,
                    prefix.as_deref(),
                    *level,
                    *allow_shell_chaining,
                )
                .map_err(anyhow::Error::msg)?;
                *tool_kind = kind;
                *prefix = normalized;
            }
            RemoveWorkspaceRule { workspace, rule_id } => {
                *workspace = Self::resolve_workspace_id(store, workspace)?;
                *rule_id = rule_id.trim().to_owned();
                anyhow::ensure!(!rule_id.is_empty(), "rule id cannot be empty");
            }
            SetTeamMode { mode } => {
                *mode = mode
                    .parse::<Mode>()
                    .map_err(anyhow::Error::msg)?
                    .as_str()
                    .into()
            }
        }
        Ok(())
    }

    // MARK: - Inbox claims & hand-offs

    pub(crate) fn list_claims(
        &self,
        device: &str,
        include_tasks: bool,
    ) -> Result<InboxClaims, TeamError> {
        let claims = {
            let g = self.lock();
            let actor = team_actor(&g.store, device, false)?;
            g.store
                .list_claims()?
                .into_iter()
                .filter(|claim| match claim.item_kind {
                    ClaimKind::Task => include_tasks,
                    ClaimKind::AdminRequest => actor.role == Role::Owner,
                    _ => true,
                })
                .collect::<Vec<_>>()
        };
        let records = claims
            .into_iter()
            .map(|claim| {
                let record = matches!(claim.item_kind, ClaimKind::Task | ClaimKind::Deck)
                    .then(|| self.task_record(&claim.item_id).ok())
                    .flatten();
                (claim, record)
            })
            .collect::<Vec<_>>();
        let g = self.lock();
        let actor = team_actor(&g.store, device, false)?;
        let mut visible = Vec::new();
        for (claim, record) in records {
            if let Some(record) = record.filter(|record| record.claim_kind() == claim.item_kind) {
                if record.visible(&g.store, Some(&actor))?
                    && let Some(active) = record.active_claim(&g.store)?
                {
                    visible.push(active);
                }
            } else if claim.item_kind != ClaimKind::Task
                && (claim.item_kind != ClaimKind::AdminRequest || actor.role == Role::Owner)
                && let Some(mut current) = g.store.get_claim(claim.item_kind, &claim.item_id)?
            {
                if current.item_kind != ClaimKind::Deck {
                    current.coverage = self.active_item_coverage(&g, &current)?;
                }
                visible.push(current);
            }
        }
        Ok(InboxClaims { claims: visible })
    }

    /// Admin request items are owner-only; everything else needs a member.
    fn check_claim_role(actor: &Person, kind: ClaimKind, verb: &str) -> Result<(), TeamError> {
        if kind == ClaimKind::AdminRequest && actor.role != Role::Owner {
            return Err(denied("only owners can act on admin requests"));
        }
        if actor.role < Role::Member {
            return Err(denied(&format!("viewers cannot {verb}")));
        }
        Ok(())
    }

    fn check_claim_target(
        &self,
        inner: &Inner,
        kind: ClaimKind,
        item_id: &str,
    ) -> Result<(), TeamError> {
        let open = match kind {
            ClaimKind::Session => {
                let id = SessionId::from(item_id);
                inner.store.session(&id)?.is_some_and(|session| {
                    session.shared && Self::summary_of(inner, session).status.needs_user()
                })
            }
            ClaimKind::AdminRequest => !inner.store.pending_admin(Some(item_id))?.is_empty(),
            ClaimKind::Task => true,  // checked against the actor below
            ClaimKind::Deck => false, // checked from snapshot before locking
        };
        if !open {
            return Err(TeamError(
                StatusCode::NOT_FOUND,
                "open Inbox item not found".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn claim_item(
        &self,
        device: &str,
        req: ClaimItemRequest,
    ) -> Result<InboxClaim, TeamError> {
        self.claim_item_as(ClaimActor::Device(device), req)
    }

    pub(super) fn claim_item_as(
        &self,
        actor: ClaimActor<'_>,
        req: ClaimItemRequest,
    ) -> Result<InboxClaim, TeamError> {
        let item_id = req.item_id.trim();
        if item_id.is_empty() {
            return Err(invalid("item_id is empty"));
        }
        let _operation = matches!(req.item_kind, ClaimKind::Task | ClaimKind::Deck)
            .then(|| self.tasks.operation.lock().unwrap());
        let snapshot = if _operation.is_some() {
            Some(
                self.task_claim_snapshot(item_id)
                    .map_err(|_| TeamError(StatusCode::NOT_FOUND, "task not found".into()))?,
            )
        } else {
            None
        };
        let g = self.lock();
        let actor = actor.resolve(&g.store)?;
        Self::check_claim_role(&actor, req.item_kind, "claim items")?;
        if let Some((r, count)) = &snapshot {
            if r.progress(*count).state != DeckState::Open
                || (req.item_kind == ClaimKind::Task) != r.task.is_some()
            {
                return Err(TeamError(
                    StatusCode::NOT_FOUND,
                    "open task not found".into(),
                ));
            }
        } else {
            self.check_claim_target(&g, req.item_kind, item_id)?;
        }
        if req.item_kind == ClaimKind::Task
            && !snapshot
                .as_ref()
                .unwrap()
                .0
                .visible(&g.store, Some(&actor))
                .unwrap_or(false)
        {
            return Err(TeamError(
                StatusCode::NOT_FOUND,
                "open task not found".into(),
            ));
        }
        if req.item_kind == ClaimKind::Task {
            if snapshot
                .as_ref()
                .unwrap()
                .0
                .active_claim(&g.store)?
                .is_none()
                && g.store.clear_claim(ClaimKind::Task, item_id)?
            {
                self.tasks_queue_changed();
            }
        }
        if let Some(existing) = g.store.get_claim(req.item_kind, item_id)?
            && existing.claimed_by != actor.id
        {
            return Err(TeamError(
                StatusCode::CONFLICT,
                format!("already claimed by {}", existing.claimed_by_name),
            ));
        }
        let claim = g.store.upsert_claim(
            req.item_kind,
            item_id,
            &actor.id,
            &actor.name,
            now_ms(),
            None,
        )?;
        Ok(claim)
    }

    pub(crate) fn unclaim_item(
        &self,
        device: &str,
        req: UnclaimItemRequest,
    ) -> Result<bool, TeamError> {
        self.unclaim_item_as(ClaimActor::Device(device), req)
    }

    pub(super) fn unclaim_item_as(
        &self,
        actor: ClaimActor<'_>,
        req: UnclaimItemRequest,
    ) -> Result<bool, TeamError> {
        let item_id = req.item_id.trim();
        if item_id.is_empty() {
            return Err(invalid("item_id is empty"));
        }
        let _operation = matches!(req.item_kind, ClaimKind::Task | ClaimKind::Deck)
            .then(|| self.tasks.operation.lock().unwrap());
        let snapshot = if _operation.is_some() {
            Some(
                self.task_claim_snapshot(item_id)
                    .map_err(|_| TeamError(StatusCode::NOT_FOUND, "task not found".into()))?,
            )
        } else {
            None
        };
        let g = self.lock();
        let actor = actor.resolve(&g.store)?;
        Self::check_claim_role(&actor, req.item_kind, "unclaim items")?;
        if req.item_kind == ClaimKind::Task
            && !snapshot
                .as_ref()
                .unwrap()
                .0
                .visible(&g.store, Some(&actor))
                .unwrap_or(false)
        {
            return Err(TeamError(StatusCode::NOT_FOUND, "task not found".into()));
        }
        if req.item_kind == ClaimKind::Task {
            if snapshot
                .as_ref()
                .unwrap()
                .0
                .active_claim(&g.store)?
                .is_none()
                && g.store.clear_claim(ClaimKind::Task, item_id)?
            {
                self.tasks_queue_changed();
            }
        }
        let Some(existing) = g.store.get_claim(req.item_kind, item_id)? else {
            return Ok(false);
        };
        if existing.claimed_by != actor.id && actor.role < Role::Approver {
            return Err(denied(
                "only the claimant, an approver, or an owner can unclaim this item",
            ));
        }
        Ok(g.store.clear_claim(req.item_kind, item_id)?)
    }

    pub(crate) fn add_claim_note(
        &self,
        device: &str,
        req: AddClaimNoteRequest,
    ) -> Result<InboxClaim, TeamError> {
        let item_id = req.item_id.trim();
        if item_id.is_empty() {
            return Err(invalid("item_id is empty"));
        }
        let _operation = matches!(req.item_kind, ClaimKind::Task | ClaimKind::Deck)
            .then(|| self.tasks.operation.lock().unwrap());
        let snapshot = if _operation.is_some() {
            Some(
                self.task_claim_snapshot(item_id)
                    .map_err(|_| TeamError(StatusCode::NOT_FOUND, "task not found".into()))?,
            )
        } else {
            None
        };
        let mut g = self.lock();
        let actor = team_actor(&g.store, device, false)?;
        Self::check_claim_role(&actor, req.item_kind, "add notes")?;
        if let Some((r, count)) = &snapshot {
            if r.progress(*count).state != DeckState::Open
                || (req.item_kind == ClaimKind::Task) != r.task.is_some()
            {
                return Err(TeamError(
                    StatusCode::NOT_FOUND,
                    "open task not found".into(),
                ));
            }
        } else {
            self.check_claim_target(&g, req.item_kind, item_id)?;
        }
        if req.item_kind == ClaimKind::Task
            && !snapshot
                .as_ref()
                .unwrap()
                .0
                .visible(&g.store, Some(&actor))
                .unwrap_or(false)
        {
            return Err(TeamError(
                StatusCode::NOT_FOUND,
                "open task not found".into(),
            ));
        }
        let text = validate_note(&req.text).map_err(|e| invalid(e.to_string()))?;
        if req.item_kind == ClaimKind::Task {
            if snapshot
                .as_ref()
                .unwrap()
                .0
                .active_claim(&g.store)?
                .is_none()
                && g.store.clear_claim(ClaimKind::Task, item_id)?
            {
                self.tasks_queue_changed();
            }
        }
        let now = now_ms();
        Ok(g.store.atomic_team(|store| {
            if store.get_claim(req.item_kind, item_id)?.is_none() {
                store.upsert_claim(req.item_kind, item_id, &actor.id, &actor.name, now, None)?;
            }
            store.add_claim_note(
                SessionId::generate().as_str(),
                req.item_kind,
                item_id,
                &actor.id,
                &actor.name,
                text,
                now,
            )
        })?)
    }

    /// Hand off an item to another teammate. Returns `(updated_claim, target_person_id, actor_id, actor_name)`.
    pub(crate) fn hand_off_item(
        &self,
        device: &str,
        req: HandOffRequest,
    ) -> Result<(InboxClaim, String, String, String), TeamError> {
        self.hand_off_item_as(ClaimActor::Device(device), req)
    }

    pub(super) fn hand_off_item_as(
        &self,
        actor: ClaimActor<'_>,
        req: HandOffRequest,
    ) -> Result<(InboxClaim, String, String, String), TeamError> {
        let item_id = req.item_id.trim();
        if item_id.is_empty() {
            return Err(invalid("item_id is empty"));
        }
        let _operation = matches!(req.item_kind, ClaimKind::Task | ClaimKind::Deck)
            .then(|| self.tasks.operation.lock().unwrap());
        let snapshot = if _operation.is_some() {
            Some(
                self.task_claim_snapshot(item_id)
                    .map_err(|_| TeamError(StatusCode::NOT_FOUND, "task not found".into()))?,
            )
        } else {
            None
        };
        let mut g = self.lock();
        let local = matches!(actor, ClaimActor::LocalOwner);
        let actor = actor.resolve(&g.store)?;
        Self::check_claim_role(&actor, req.item_kind, "hand off items")?;
        if let Some((r, count)) = &snapshot {
            if r.progress(*count).state != DeckState::Open
                || (req.item_kind == ClaimKind::Task) != r.task.is_some()
            {
                return Err(TeamError(
                    StatusCode::NOT_FOUND,
                    "open task not found".into(),
                ));
            }
        } else {
            self.check_claim_target(&g, req.item_kind, item_id)?;
        }
        if req.item_kind == ClaimKind::Task
            && !snapshot
                .as_ref()
                .unwrap()
                .0
                .visible(&g.store, Some(&actor))
                .unwrap_or(false)
        {
            return Err(TeamError(
                StatusCode::NOT_FOUND,
                "open task not found".into(),
            ));
        }
        let target = if local {
            Self::task_person(&g.store, &req.to_person_id)?
                .ok_or_else(|| invalid("select one member by name or id"))?
        } else {
            g.store
                .person(req.to_person_id.trim())?
                .ok_or_else(|| TeamError(StatusCode::NOT_FOUND, "teammate not found".into()))?
        };
        if req.item_kind == ClaimKind::Task
            && !snapshot
                .as_ref()
                .unwrap()
                .0
                .eligible(&g.store, &target)
                .unwrap_or(false)
        {
            return Err(denied("target is not eligible for this task"));
        }
        if target.role < Role::Member {
            return Err(invalid("cannot hand off an item to a viewer"));
        }
        if req.item_kind == ClaimKind::AdminRequest && target.role != Role::Owner {
            return Err(invalid("admin requests can only be handed to an owner"));
        }
        if req.item_kind == ClaimKind::Task {
            if snapshot
                .as_ref()
                .unwrap()
                .0
                .active_claim(&g.store)?
                .is_none()
                && g.store.clear_claim(ClaimKind::Task, item_id)?
            {
                self.tasks_queue_changed();
            }
        }
        let existing = g.store.get_claim(req.item_kind, item_id)?;
        match &existing {
            Some(c) if c.claimed_by != actor.id && actor.role < Role::Approver => {
                return Err(denied(
                    "only approvers or owners can reassign someone else's claim",
                ));
            }
            None if target.id != actor.id && actor.role < Role::Approver => {
                return Err(denied(
                    "claim the item first, or ask an approver or owner to assign it",
                ));
            }
            _ => {}
        }
        let note = req
            .note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(validate_note)
            .transpose()
            .map_err(|e| invalid(e.to_string()))?;
        let now = now_ms();
        let claim = g.store.atomic_team(|store| {
            let claim = store.upsert_claim(
                req.item_kind,
                item_id,
                &target.id,
                &target.name,
                now,
                Some((&actor.id, &actor.name)),
            )?;
            match note {
                Some(text) => store.add_claim_note(
                    SessionId::generate().as_str(),
                    req.item_kind,
                    item_id,
                    &actor.id,
                    &actor.name,
                    text,
                    now,
                ),
                None => Ok(claim),
            }
        })?;
        Ok((claim, target.id, actor.id, actor.name))
    }
}

fn require_team_mode(store: &Store) -> Result<(), TeamError> {
    if store.team_mode()? != Mode::Team {
        return Err(TeamError(
            StatusCode::NOT_FOUND,
            "team mode is not enabled".into(),
        ));
    }
    Ok(())
}

pub(super) fn team_actor(store: &Store, device: &str, owner: bool) -> Result<Person, TeamError> {
    require_team_mode(store)?;
    let person = store
        .person_for_device(device)?
        .ok_or_else(|| denied("this device isn't linked to a person"))?;
    if store.reauth_required(device)? {
        return Err(denied("sign-in required; reauthenticate this device"));
    }
    if owner && person.role != Role::Owner {
        return Err(denied("only an owner may manage team settings"));
    }
    Ok(person)
}

fn normalize_role(role: &str) -> Result<String> {
    Ok(role
        .parse::<Role>()
        .map_err(anyhow::Error::msg)?
        .as_str()
        .into())
}

fn admin_audit(change: &AdminChange, description: &str) -> AuditEntry {
    let kind = if matches!(change, AdminChange::SetTeamMode { .. }) {
        AuditKind::ModeChange
    } else {
        AuditKind::PeopleChange
    };
    AuditEntry::new(kind, format!("{}: {description}", change.operation()))
}

fn apply_admin(
    store: &mut Store,
    change: &AdminChange,
    added_by: Option<&str>,
) -> Result<Response> {
    use AdminChange::*;
    match change {
        AddPerson { name, role, email } => {
            let p = store.add_person(
                SessionId::generate().as_str(),
                name,
                role.parse().map_err(anyhow::Error::msg)?,
                now_ms(),
            )?;
            if let Some(email) = email {
                store.set_person_email(&p.id, email)?;
            }
            return Ok(Response::PersonAdded {
                person: PersonInfo {
                    id: p.id,
                    name: p.name,
                    role: p.role.as_str().into(),
                    email: email.clone(),
                    devices: vec![],
                },
            });
        }
        SetPersonRole { person, role } => anyhow::ensure!(
            store.set_person_role(person, role.parse().map_err(anyhow::Error::msg)?)?,
            "person no longer exists"
        ),
        RemovePerson { person } => {
            anyhow::ensure!(store.remove_person(person)?, "person no longer exists")
        }
        LinkDevice { device, person } => {
            anyhow::ensure!(
                store.device(device)?.is_some_and(|d| !d.revoked),
                "device is no longer active"
            );
            anyhow::ensure!(
                store.link_device_to_person(device, Some(person))?,
                "device no longer exists"
            );
        }
        AddWorkspace { path, name } => {
            anyhow::ensure!(
                path.canonicalize()? == *path && path.is_dir(),
                "workspace folder changed; request it again"
            );
            store.add_workspace(
                SessionId::generate().as_str(),
                name.as_deref().context("missing workspace name")?,
                path,
                now_ms(),
            )?;
        }
        RemoveWorkspace { workspace } => anyhow::ensure!(
            store.remove_workspace(workspace)?,
            "workspace no longer exists"
        ),
        SetWorkspacePerson {
            workspace,
            person,
            approver,
            remove,
        } => {
            anyhow::ensure!(store.person(person)?.is_some(), "person no longer exists");
            store.set_workspace_person(workspace, person, *approver, *remove)?;
        }
        SetWorkspaceAllow {
            workspace,
            prefix,
            remove,
        } => {
            store.set_workspace_allow(workspace, prefix, *remove)?;
        }
        AddWorkspaceRule {
            workspace,
            tool_kind,
            prefix,
            level,
            allow_shell_chaining,
        } => {
            store.add_workspace_rule(
                SessionId::generate().as_str(),
                workspace,
                tool_kind,
                prefix.as_deref(),
                *level,
                *allow_shell_chaining,
                added_by,
                now_ms(),
            )?;
        }
        RemoveWorkspaceRule { workspace, rule_id } => {
            anyhow::ensure!(
                store.remove_workspace_rule(workspace, rule_id)?,
                "workspace rule no longer exists"
            );
        }
        SetTeamMode { mode } => {
            let mode = mode.parse::<Mode>().map_err(anyhow::Error::msg)?;
            anyhow::ensure!(
                mode != Mode::Team || store.has_owner()?,
                "cannot turn team mode on without at least one owner"
            );
            store.set_team_mode(mode)?;
            return Ok(Response::TeamMode {
                mode: mode.as_str().into(),
            });
        }
    }
    Ok(Response::Ok)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::api::Need;
    use crate::idp::tests::{google_token, seed_google};

    fn request(code: &str, token: Option<String>) -> PairRequest {
        PairRequest {
            code: code.into(),
            device_name: "Test phone".into(),
            provider: token.as_ref().map(|_| "google".into()),
            id_token: token,
        }
    }

    async fn team() -> Arc<Daemon> {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.apply_admin_direct(AdminChange::AddPerson {
            name: "Ada".into(),
            role: "owner".into(),
            email: Some("Ada@Example.org".into()),
        })
        .unwrap();
        d.apply_admin_direct(AdminChange::SetTeamMode {
            mode: "team".into(),
        })
        .unwrap();
        d.configure_signin("google", Some("ios-client".into()), None, vec![])
            .unwrap();
        seed_google(&d.jwks).await;
        d
    }

    fn signed_invite(d: &Daemon) -> (String, SignInChallenge) {
        let Response::PairingSignIn { code, .. } = d.create_pairing(None).unwrap() else {
            panic!("no invitation")
        };
        let challenge = d
            .pairing_challenge(&code)
            .unwrap_or_else(|_| panic!("missing challenge"));
        (code, challenge)
    }

    #[tokio::test]
    async fn pairing_checks_audience_nonce_email_and_stable_subject() {
        let d = team().await;
        let (code, challenge) = signed_invite(&d);
        let token = google_token("wrong", &challenge.nonce, "sub-1", "ada@example.org");
        let err = d.pair_phone(request(&code, Some(token))).await.unwrap_err();
        assert_eq!(err.0, StatusCode::FORBIDDEN);
        assert!(err.1.contains("different client"));
        assert_eq!(
            d.pairing_challenge(&code).unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );

        let (code, challenge) = signed_invite(&d);
        let (other, _) = signed_invite(&d);
        let token = google_token("ios-client", &challenge.nonce, "sub-1", "ADA@example.org");
        assert!(
            d.pair_phone(request(&other, Some(token.clone())))
                .await
                .unwrap_err()
                .1
                .contains("challenge")
        );
        let paired = d
            .pair_phone(request(&code, Some(token.clone())))
            .await
            .unwrap();
        assert_eq!(d.person_for_device(&paired.device_id).unwrap().name, "Ada");
        assert_eq!(
            d.pair_phone(request(&code, Some(token)))
                .await
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        let (code, challenge) = signed_invite(&d);
        let token = google_token("ios-client", &challenge.nonce, "sub-2", "ada@example.org");
        assert!(
            d.pair_phone(request(&code, Some(token)))
                .await
                .unwrap_err()
                .1
                .contains("no approved person")
        );
        let (code, challenge) = signed_invite(&d);
        let token = google_token(
            "ios-client",
            &challenge.nonce,
            "sub-1",
            "renamed@example.org",
        );
        assert!(d.pair_phone(request(&code, Some(token))).await.is_ok());
        let denied = d.lock().store.audit_entries(0, 20, None).unwrap();
        assert!(
            denied.iter().any(|entry| entry.kind == AuditKind::Denied
                && entry.detail.contains("no approved person"))
        );
    }

    #[tokio::test]
    async fn reauth_requires_the_linked_subject_and_a_fresh_nonce() {
        let d = team().await;
        let (code, challenge) = signed_invite(&d);
        let token = google_token("ios-client", &challenge.nonce, "sub-1", "ada@example.org");
        let paired = d.pair_phone(request(&code, Some(token))).await.unwrap();

        let stale = d.reauth_challenge(&paired.device_id).unwrap();
        d.apply_admin_direct(AdminChange::SetPersonRole {
            person: "Ada".into(),
            role: "member".into(),
        })
        .unwrap();
        assert!(d.check(&paired.device_id, Need::Read, None).is_err());
        let proof = |challenge: &SignInChallenge, sub| SignInProof {
            provider: "google".into(),
            id_token: google_token("ios-client", &challenge.nonce, sub, "ada@example.org"),
        };
        assert_eq!(
            d.reauth_phone(&paired.device_id, proof(&stale, "sub-1"))
                .await
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        let fresh = d.reauth_challenge(&paired.device_id).unwrap();
        assert!(
            d.reauth_phone(&paired.device_id, proof(&fresh, "sub-2"))
                .await
                .unwrap_err()
                .1
                .contains("does not match")
        );
        assert_eq!(
            d.reauth_phone(&paired.device_id, proof(&fresh, "sub-1"))
                .await
                .unwrap_err()
                .0,
            StatusCode::UNAUTHORIZED
        );
        let fresh = d.reauth_challenge(&paired.device_id).unwrap();
        let verified = d
            .reauth_phone(&paired.device_id, proof(&fresh, "sub-1"))
            .await
            .unwrap();
        assert_eq!(verified.device_id, paired.device_id);
        assert!(d.authenticate(&paired.token).is_none());
        assert_eq!(
            d.authenticate(&verified.token),
            Some(verified.device_id.clone())
        );
        assert!(d.check(&verified.device_id, Need::Read, None).is_ok());
    }

    #[tokio::test]
    async fn personal_pairing_ignores_config_and_preserves_legacy_wire() {
        let d = team().await;
        d.apply_admin_direct(AdminChange::SetTeamMode {
            mode: "personal".into(),
        })
        .unwrap();
        let Response::Pairing { code, .. } = d.create_pairing(None).unwrap() else {
            panic!("legacy code expected")
        };
        assert_eq!(
            d.pairing_challenge(&code).unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        let paired = d.pair_phone(request(&code, None)).await.unwrap();
        assert!(d.check(&paired.device_id, Need::Read, None).is_ok());
        assert!(d.person_for_device(&paired.device_id).is_none());
        assert_eq!(
            d.list_admin(&paired.device_id).unwrap_err().0,
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn microsoft_initial_email_binding_requires_an_explicit_trusted_tenant() {
        let mut config = SignInConfig::default();
        let identity = Identity {
            provider: Provider::Microsoft,
            subject: "tenant:subject".into(),
            email: Some("ada@example.org".into()),
            email_verified: false,
            org: Some("tenant".into()),
            name: None,
        };
        assert!(!email_can_bind(&identity, &config));
        config.microsoft_trusted_tenants.push("tenant".into());
        assert!(email_can_bind(&identity, &config));
    }

    #[tokio::test]
    async fn workspace_approval_levels_auto_allow_deny_and_approver_only() {
        use styr_adapter_claude::ClaudeAdapter;
        use styr_core::adapter::{HookDecision, RawHook};
        use styr_core::event::{
            EventKind, Level, OptionKind, PermissionOutcome, ToolInfo, ToolKind,
        };
        use styr_core::ids::{AgentKind, NativeSessionRef, RequestId};
        use styr_core::team::ApprovalLevel;

        let dir = tempfile::tempdir().unwrap();
        let ws_path = dir.path().canonicalize().unwrap();
        let d = team().await;
        d.configure_signin("google", None, None, vec![]).unwrap();

        // Add workspace, a member (Sam), and an approver (Pat).
        d.apply_admin_direct(AdminChange::AddWorkspace {
            path: ws_path.clone(),
            name: Some("harbor".into()),
        })
        .unwrap();
        let Response::PersonAdded { person: sam } = d
            .apply_admin_direct(AdminChange::AddPerson {
                name: "Sam".into(),
                role: "member".into(),
                email: None,
            })
            .unwrap()
        else {
            panic!("expected Sam");
        };
        let Response::PersonAdded { person: pat } = d
            .apply_admin_direct(AdminChange::AddPerson {
                name: "Pat".into(),
                role: "approver".into(),
                email: None,
            })
            .unwrap()
        else {
            panic!("expected Pat");
        };
        d.apply_admin_direct(AdminChange::SetWorkspacePerson {
            workspace: "harbor".into(),
            person: sam.id.clone(),
            approver: false,
            remove: false,
        })
        .unwrap();
        d.apply_admin_direct(AdminChange::SetWorkspacePerson {
            workspace: "harbor".into(),
            person: pat.id.clone(),
            approver: true,
            remove: false,
        })
        .unwrap();

        // Pair an owner device, a member device, and an approver device.
        let owner_id = d
            .lock()
            .store
            .people()
            .unwrap()
            .into_iter()
            .find(|p| p.role == Role::Owner)
            .expect("owner person")
            .id;
        let pair_for = |person_id: String| {
            let d = d.clone();
            async move {
                let Response::Pairing { code, .. } =
                    d.create_pairing(Some(person_id.as_str())).unwrap()
                else {
                    panic!("pairing code expected");
                };
                d.pair_phone(request(&code, None)).await.unwrap()
            }
        };
        let owner_dev = pair_for(owner_id).await;
        let sam_dev = pair_for(sam.id.clone()).await;
        let pat_dev = pair_for(pat.id.clone()).await;

        // Submit and approve an auto_allow rule via the owner admin request flow.
        let submitted = d
            .submit_admin(
                &owner_dev.device_id,
                AdminChange::AddWorkspaceRule {
                    workspace: "harbor".into(),
                    tool_kind: "execute".into(),
                    prefix: Some("cargo test".into()),
                    level: ApprovalLevel::AutoAllow,
                    allow_shell_chaining: false,
                },
            )
            .unwrap();
        assert_eq!(submitted.status, AdminStatus::Pending);
        let approved = d
            .resolve_admin(&owner_dev.device_id, &submitted.id, AdminDecision::Approve)
            .unwrap();
        assert_eq!(approved.status, AdminStatus::Approved);

        // Add an approver-only rule for `git commit` and a deny rule for `rm -rf`.
        d.apply_admin_direct(AdminChange::AddWorkspaceRule {
            workspace: "harbor".into(),
            tool_kind: "execute".into(),
            prefix: Some("git commit".into()),
            level: ApprovalLevel::Approver,
            allow_shell_chaining: false,
        })
        .unwrap();
        d.apply_admin_direct(AdminChange::AddWorkspaceRule {
            workspace: "harbor".into(),
            tool_kind: "execute".into(),
            prefix: Some("rm -rf".into()),
            level: ApprovalLevel::Deny,
            allow_shell_chaining: false,
        })
        .unwrap();

        // Verify workspace listing exposes the rules + added_by audit trail.
        let listed = d.list_team_workspaces(&owner_dev.device_id).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].rules.len(), 3);
        assert_eq!(listed[0].rules[0].added_by.as_deref(), Some("Ada"));

        // Create a shared session owned by Sam inside `harbor`.
        let native = NativeSessionRef::new(AgentKind::Claude, "s-levels");
        let mut update = SessionUpdate::for_native(native.clone());
        update.cwd = Some(ws_path.clone());
        let (sid, _) = d.ingest(&update, EventSource::Hook, vec![]).unwrap();
        d.set_sharing(&native, true).unwrap();
        d.lock()
            .store
            .set_session_started_by(&sid, Some(&sam.id))
            .unwrap();

        let make_hook = |cmd: &str| RawHook {
            agent: AgentKind::Claude,
            event: "PermissionRequest".into(),
            payload: serde_json::json!({
                "session_id": "s-levels",
                "cwd": ws_path.to_string_lossy(),
                "tool_name": "Bash",
                "tool_input": {"command": cmd}
            }),
            launched_by_styr: true,
            agent_pid: None,
            launch_id: None,
            agent_version: None,
            hook_timeout_secs: None,
        };

        // 1. Auto-allow: Claude PermissionRequest hook for `cargo test --workspace` is answered immediately.
        let hook = make_hook("cargo test --workspace");
        let decision = d
            .process_hook(&ClaudeAdapter::default(), &hook, None)
            .await
            .unwrap();
        match decision {
            HookDecision::Permission(PermissionOutcome::Selected { kind, .. }) => {
                assert_eq!(kind, OptionKind::AllowOnce);
            }
            other => panic!("expected auto-allow permission decision, got {other:?}"),
        }
        // Timeline recorded the notice and no permission was left open.
        let evs = d.lock().store.events_since(&sid, 0, 50).unwrap();
        assert!(evs.iter().any(|e| matches!(
            &e.kind,
            EventKind::Notice { text, level: Level::Info } if text.contains("Allowed by workspace rule `cargo test`")
        )));
        assert!(
            d.lock()
                .store
                .audit_entries(0, 20, None)
                .unwrap()
                .iter()
                .any(|a| {
                    a.detail
                        .contains("auto-allowed by workspace rule `cargo test`")
                })
        );

        // 2. Deny: `rm -rf /tmp/foo` is automatically denied.
        let deny_hook = make_hook("rm -rf /tmp/foo");
        let deny_decision = d
            .process_hook(&ClaudeAdapter::default(), &deny_hook, None)
            .await
            .unwrap();
        match deny_decision {
            HookDecision::Permission(PermissionOutcome::Selected { kind, .. }) => {
                assert_eq!(kind, OptionKind::RejectOnce);
            }
            other => panic!("expected auto-deny permission decision, got {other:?}"),
        }

        // 3. Approver-only: ingest a pending `git commit` permission on Sam's session.
        // Sam (member) must be denied; Pat (workspace approver) and Ada (owner) must be allowed.
        let req_id = RequestId::from("req-git-commit");
        d.ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::PermissionRequested {
                request: req_id.clone(),
                call: None,
                reason: None,
                options: vec![],
                expires_at_ms: None,
                tool: ToolInfo {
                    name: "Bash".into(),
                    kind: ToolKind::Execute,
                    title: "git commit -m wip".into(),
                    input: serde_json::json!({"command": "git commit -m wip"}),
                    locations: vec![],
                },
                decided_by: None,
                command_comparison: None,
            }],
        )
        .unwrap();
        assert!(
            d.check(&sam_dev.device_id, Need::Permission(&req_id), Some(&sid),)
                .is_err()
        );
        assert!(
            d.check(&pat_dev.device_id, Need::Permission(&req_id), Some(&sid),)
                .is_ok()
        );
        assert!(
            d.check(&owner_dev.device_id, Need::Permission(&req_id), Some(&sid),)
                .is_ok()
        );
    }

    #[test]
    fn claims_permissions_handoff_and_clear_on_resolve() {
        use styr_core::event::{ToolInfo, ToolKind};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("styrman.db")).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();

        let (
            owner_id,
            approver_id,
            anna_id,
            bo_id,
            viewer_id,
            owner_dev,
            approver_dev,
            anna_dev,
            bo_dev,
            viewer_dev,
        ) = {
            let mut g = d.lock();
            g.store.set_team_mode(Mode::Team).unwrap();
            let owner = g
                .store
                .add_person("p-owner", "Ada", Role::Owner, 1)
                .unwrap();
            let approver = g
                .store
                .add_person("p-approver", "Pat", Role::Approver, 2)
                .unwrap();
            let anna = g
                .store
                .add_person("p-anna", "Anna", Role::Member, 3)
                .unwrap();
            let bo = g.store.add_person("p-bo", "Bo", Role::Member, 4).unwrap();
            let viewer = g
                .store
                .add_person("p-viewer", "Vic", Role::Viewer, 5)
                .unwrap();
            let owner_dev = mint_device(&g.store, "Ada iPhone", Some(&owner.id), true).unwrap();
            let approver_dev =
                mint_device(&g.store, "Pat iPhone", Some(&approver.id), true).unwrap();
            let anna_dev = mint_device(&g.store, "Anna iPhone", Some(&anna.id), true).unwrap();
            let bo_dev = mint_device(&g.store, "Bo iPhone", Some(&bo.id), true).unwrap();
            let viewer_dev = mint_device(&g.store, "Vic iPhone", Some(&viewer.id), true).unwrap();
            (
                owner.id,
                approver.id,
                anna.id,
                bo.id,
                viewer.id,
                owner_dev.device_id,
                approver_dev.device_id,
                anna_dev.device_id,
                bo_dev.device_id,
                viewer_dev.device_id,
            )
        };
        let _ = (&owner_id, &approver_id, &viewer_id);

        // Create a shared session so we can test clearing on PermissionResolved / UserMessage.
        let update = SessionUpdate {
            native: Some(NativeSessionRef::new(AgentKind::Claude, "claim-test-1")),
            cwd: Some(dir.path().to_path_buf()),
            transcript_path: None,
            model: None,
            title: Some("Claim test".into()),
            agent_pid: None,
            launch_id: None,
        };
        let (sid, _) = d
            .ingest(
                &update,
                EventSource::Hook,
                vec![EventKind::SharingChanged { shared: true }],
            )
            .unwrap();

        // Viewer can list claims, but cannot claim.
        assert!(d.list_claims(&viewer_dev, false).is_ok());
        assert_eq!(
            d.claim_item(
                &viewer_dev,
                ClaimItemRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                }
            )
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN
        );

        // A failed note must not implicitly claim the item.
        assert_eq!(
            d.add_claim_note(
                &anna_dev,
                AddClaimNoteRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                    text: "é".repeat(2001),
                }
            )
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST,
        );
        assert!(d.list_claims(&owner_dev, false).unwrap().claims.is_empty());

        for kind in [ClaimKind::Session, ClaimKind::AdminRequest, ClaimKind::Deck] {
            assert_eq!(
                d.claim_item(
                    &owner_dev,
                    ClaimItemRequest {
                        item_kind: kind,
                        item_id: "missing".into(),
                    }
                )
                .unwrap_err()
                .0,
                StatusCode::NOT_FOUND,
            );
        }

        // Anna (member) claims the session and leaves a note.
        let c = d
            .claim_item(
                &anna_dev,
                ClaimItemRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                },
            )
            .unwrap();
        assert_eq!(c.claimed_by, anna_id);
        let c = d
            .add_claim_note(
                &anna_dev,
                AddClaimNoteRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                    text: "Looking at the logs".into(),
                },
            )
            .unwrap();
        assert_eq!(c.notes.len(), 1);

        // Bo (member) gets 409 trying to claim Anna's item, 403 trying to unclaim or reassign it.
        assert_eq!(
            d.claim_item(
                &bo_dev,
                ClaimItemRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                }
            )
            .unwrap_err()
            .0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            d.unclaim_item(
                &bo_dev,
                UnclaimItemRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                }
            )
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            d.hand_off_item(
                &bo_dev,
                HandOffRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                    to_person_id: bo_id.clone(),
                    note: None,
                }
            )
            .unwrap_err()
            .0,
            StatusCode::FORBIDDEN
        );

        // An invalid handoff note preserves the claimant, note, and metadata.
        let original = d.list_claims(&owner_dev, false).unwrap().claims;
        assert_eq!(
            d.hand_off_item(
                &approver_dev,
                HandOffRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                    to_person_id: bo_id.clone(),
                    note: Some("é".repeat(2001)),
                }
            )
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST,
        );
        assert_eq!(d.list_claims(&owner_dev, false).unwrap().claims, original);

        // Pat (approver) CAN reassign Anna's claim to Bo, with a note.
        let (reassigned, target, _, actor_name) = d
            .hand_off_item(
                &approver_dev,
                HandOffRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                    to_person_id: bo_id.clone(),
                    note: Some("Bo knows this repo".into()),
                },
            )
            .unwrap();
        assert_eq!(reassigned.claimed_by, bo_id);
        assert_eq!(target, bo_id);
        assert_eq!(actor_name, "Pat");
        assert_eq!(reassigned.handed_by_name.as_deref(), Some("Pat"));
        assert_eq!(reassigned.notes.len(), 2);

        // Resolving an open permission on the session clears the claim automatically.
        let request = RequestId::from("req-1");
        let resolution = EventKind::PermissionResolved {
            request: request.clone(),
            outcome: PermissionOutcome::Cancelled,
            by: styr_core::event::Resolver::Terminal,
            decided_by: None,
        };
        d.ingest(
            &update,
            EventSource::Hook,
            vec![
                EventKind::PermissionRequested {
                    request,
                    call: None,
                    tool: ToolInfo {
                        name: "Read".into(),
                        kind: ToolKind::Read,
                        title: "Read a file".into(),
                        input: serde_json::Value::Null,
                        locations: vec![],
                    },
                    reason: None,
                    options: vec![],
                    expires_at_ms: None,
                    decided_by: None,
                    command_comparison: None,
                },
                resolution.clone(),
            ],
        )
        .unwrap();
        assert!(d.list_claims(&owner_dev, false).unwrap().claims.is_empty());

        let new_claim = d
            .claim_item(
                &anna_dev,
                ClaimItemRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                },
            )
            .unwrap();
        let (_, seqs) = d
            .ingest(&update, EventSource::Hook, vec![resolution])
            .unwrap();
        assert!(seqs.is_empty());
        assert_eq!(
            d.list_claims(&owner_dev, false).unwrap().claims,
            [new_claim]
        );

        d.ingest(
            &update,
            EventSource::Hook,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
        assert_eq!(
            d.claim_item(
                &anna_dev,
                ClaimItemRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                }
            )
            .unwrap_err()
            .0,
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            d.add_claim_note(
                &anna_dev,
                AddClaimNoteRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                    text: "stale note".into(),
                }
            )
            .unwrap_err()
            .0,
            StatusCode::NOT_FOUND,
        );
        assert_eq!(
            d.hand_off_item(
                &approver_dev,
                HandOffRequest {
                    item_kind: ClaimKind::Session,
                    item_id: sid.as_str().into(),
                    to_person_id: bo_id,
                    note: None,
                }
            )
            .unwrap_err()
            .0,
            StatusCode::NOT_FOUND,
        );

        // Claim an admin request, then resolve it → claim clears automatically.
        let admin_req = d
            .submit_admin(
                &owner_dev,
                AdminChange::AddPerson {
                    name: "Newbie".into(),
                    role: "member".into(),
                    email: None,
                },
            )
            .unwrap();
        d.claim_item(
            &owner_dev,
            ClaimItemRequest {
                item_kind: ClaimKind::AdminRequest,
                item_id: admin_req.id.clone(),
            },
        )
        .unwrap();
        assert_eq!(d.list_claims(&owner_dev, false).unwrap().claims.len(), 1);
        d.resolve_admin(&owner_dev, &admin_req.id, AdminDecision::Deny)
            .unwrap();
        assert!(d.list_claims(&owner_dev, false).unwrap().claims.is_empty());
        assert_eq!(
            d.claim_item(
                &owner_dev,
                ClaimItemRequest {
                    item_kind: ClaimKind::AdminRequest,
                    item_id: admin_req.id,
                }
            )
            .unwrap_err()
            .0,
            StatusCode::NOT_FOUND,
        );
    }

    /// Owner Ada, approver Pat (workspace approver), member Sam, all paired, and
    /// a shared session started by Sam in workspace `harbor`.
    #[allow(dead_code)]
    pub(crate) struct Fixture {
        pub d: Arc<Daemon>,
        pub dir: tempfile::TempDir,
        pub ws: std::path::PathBuf,
        pub ada_dev: String,
        pub pat: String,
        pub pat_dev: String,
        pub sam: String,
        pub sam_dev: String,
        pub sid: SessionId,
        pub update: SessionUpdate,
    }

    pub(crate) fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("harbor");
        std::fs::create_dir(&ws).unwrap();
        let ws = ws.canonicalize().unwrap();
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (ada_dev, pat, pat_dev, sam, sam_dev) = {
            let mut g = d.lock();
            let ada = g.store.add_person("p-ada", "Ada", Role::Owner, 1).unwrap();
            let pat = g
                .store
                .add_person("p-pat", "Pat", Role::Approver, 2)
                .unwrap();
            let sam = g.store.add_person("p-sam", "Sam", Role::Member, 3).unwrap();
            g.store.set_team_mode(Mode::Team).unwrap();
            let ada_dev = mint_device(&g.store, "Ada iPhone", Some(&ada.id), true).unwrap();
            let pat_dev = mint_device(&g.store, "Pat iPhone", Some(&pat.id), true).unwrap();
            let sam_dev = mint_device(&g.store, "Sam iPhone", Some(&sam.id), true).unwrap();
            (
                ada_dev.device_id,
                pat.id,
                pat_dev.device_id,
                sam.id,
                sam_dev.device_id,
            )
        };
        d.apply_admin_direct(AdminChange::AddWorkspace {
            path: ws.clone(),
            name: Some("harbor".into()),
        })
        .unwrap();
        for (person, approver) in [(&sam, false), (&pat, true)] {
            d.apply_admin_direct(AdminChange::SetWorkspacePerson {
                workspace: "harbor".into(),
                person: person.clone(),
                approver,
                remove: false,
            })
            .unwrap();
        }
        let native = NativeSessionRef::new(AgentKind::Claude, "s-fixture");
        let mut update = SessionUpdate::for_native(native.clone());
        update.cwd = Some(ws.clone());
        let (sid, _) = d.ingest(&update, EventSource::Hook, vec![]).unwrap();
        d.set_sharing(&native, true).unwrap();
        d.lock()
            .store
            .set_session_started_by(&sid, Some(&sam))
            .unwrap();
        Fixture {
            d,
            dir,
            ws,
            ada_dev,
            pat,
            pat_dev,
            sam,
            sam_dev,
            sid,
            update,
        }
    }

    pub(crate) fn ask(f: &Fixture, request: &str, name: &str, command: &str) -> RequestId {
        use styr_core::event::{EventKind, PermissionOption, ToolInfo, ToolKind};
        let request = RequestId::from(request);
        let kind = if name == "Bash" {
            ToolKind::Execute
        } else {
            ToolKind::Other
        };
        f.d.ingest(
            &f.update,
            EventSource::Hook,
            vec![EventKind::PermissionRequested {
                request: request.clone(),
                call: None,
                reason: None,
                options: vec![
                    PermissionOption {
                        id: "allow".into(),
                        label: "Allow".into(),
                        kind: styr_core::event::OptionKind::AllowOnce,
                    },
                    PermissionOption {
                        id: "deny".into(),
                        label: "Deny".into(),
                        kind: styr_core::event::OptionKind::RejectOnce,
                    },
                ],
                expires_at_ms: None,
                tool: ToolInfo {
                    name: name.into(),
                    kind,
                    title: command.into(),
                    input: serde_json::json!({"command": command}),
                    locations: vec![],
                },
                decided_by: None,
                command_comparison: None,
            }],
        )
        .unwrap();
        request
    }

    #[test]
    fn coverage_question_with_missing_request_keeps_legacy_push_recipients() {
        let f = fixture();
        let notification = crate::push::Notification {
            title: "Claude".into(),
            body: "Asks you a question".into(),
            session: Some(f.sid.clone()),
            category: Some("QUESTION"),
            collapse_id: None,
            request: Some("not-in-pending-requests".into()),
        };
        assert!(notification.request_is_open(&f.d));
        for device in [&f.sam_dev, &f.pat_dev] {
            assert!(
                f.d.can_receive_notification(
                    device,
                    notification.session.as_ref(),
                    notification.decision_request(),
                    false,
                    true,
                )
                .unwrap()
            );
        }
        assert!(
            !f.d.can_receive_notification(
                &f.ada_dev,
                notification.session.as_ref(),
                notification.decision_request(),
                false,
                true,
            )
            .unwrap()
        );
    }

    #[test]
    fn coverage_preserves_the_claimers_and_owners_approval_rights() {
        let f = fixture();
        f.d.apply_admin_direct(AdminChange::SetWorkspaceAllow {
            workspace: "harbor".into(),
            prefix: "cargo test".into(),
            remove: false,
        })
        .unwrap();
        let request = ask(&f, "covered-test-approval", "Bash", "cargo test");
        f.d.claim_item(
            &f.sam_dev,
            ClaimItemRequest {
                item_kind: ClaimKind::Session,
                item_id: f.sid.to_string(),
            },
        )
        .unwrap();
        f.d.grant_claim_coverage(
            &f.sam_dev,
            SetClaimCoverage {
                claimer_id: f.sam.clone(),
                cover_id: f.pat.clone(),
                expires_ms: now_ms() + 1_800_000,
            },
        )
        .unwrap();
        for device in [&f.sam_dev, &f.pat_dev, &f.ada_dev] {
            assert!(
                f.d.check(device, Need::Permission(&request), Some(&f.sid))
                    .is_ok()
            );
        }
    }

    #[test]
    fn removal_and_demotion_revoke_open_access() {
        let f = fixture();
        let d = &f.d;
        d.apply_admin_direct(AdminChange::SetWorkspaceAllow {
            workspace: "harbor".into(),
            prefix: "cargo test".into(),
            remove: false,
        })
        .unwrap();
        let cargo = ask(&f, "req-cargo", "Bash", "cargo test");
        let question = ask(&f, "req-ask", "AskUserQuestion", "Which one?");

        // Before: Sam steers and answers their own session, and is notified.
        assert!(d.check(&f.sam_dev, Need::Prompt, Some(&f.sid)).is_ok());
        assert!(
            d.check(&f.sam_dev, Need::Permission(&cargo), Some(&f.sid))
                .is_ok()
        );
        let notified = |dev: &str, req: Option<&RequestId>| {
            d.can_receive_notification(dev, Some(&f.sid), req.map(|r| r.as_str()), false, false)
                .unwrap()
        };
        assert!(notified(&f.sam_dev, Some(&cargo)));
        assert!(
            notified(&f.sam_dev, Some(&question)),
            "questions go to the session owner"
        );
        assert!(notified(&f.pat_dev, Some(&question)));

        // Sam claims the session and queues a task for it.
        d.claim_item(
            &f.sam_dev,
            ClaimItemRequest {
                item_kind: ClaimKind::Session,
                item_id: f.sid.to_string(),
            },
        )
        .unwrap();
        d.lock()
            .store
            .add_task(
                "t-1",
                &f.ws.to_string_lossy(),
                "do it",
                "Sam",
                Some(&f.sam),
                1,
            )
            .unwrap();

        // Removing Sam from the workspace takes effect on the open session.
        d.apply_admin_direct(AdminChange::SetWorkspacePerson {
            workspace: "harbor".into(),
            person: f.sam.clone(),
            approver: false,
            remove: true,
        })
        .unwrap();
        assert!(d.check(&f.sam_dev, Need::Prompt, Some(&f.sid)).is_err());
        assert!(
            d.check(&f.sam_dev, Need::ControlTerminal, Some(&f.sid))
                .is_err()
        );
        assert!(
            d.check(&f.sam_dev, Need::Permission(&cargo), Some(&f.sid))
                .is_err()
        );
        assert!(!notified(&f.sam_dev, Some(&cargo)));
        assert!(!notified(&f.sam_dev, None));
        assert!(
            notified(&f.pat_dev, Some(&cargo)),
            "the approver gets it instead"
        );
        assert!(
            d.lock()
                .store
                .claim_task(&f.sid, &f.ws, 2)
                .unwrap()
                .is_none(),
            "a removed member's queued task is not dispatched"
        );

        // Removing Sam entirely releases their Inbox claim.
        d.apply_admin_direct(AdminChange::RemovePerson {
            person: f.sam.clone(),
        })
        .unwrap();
        assert!(d.list_claims(&f.pat_dev, false).unwrap().claims.is_empty());

        // Pat opens a terminal; turning team terminals off closes it at once.
        d.set_team_shell(true).unwrap();
        assert!(d.check(&f.pat_dev, Need::Shell, None).is_ok());
        let shell = d
            .open_shell(
                &f.pat,
                None,
                Some(&f.dir.path().to_string_lossy()),
                80,
                24,
                None,
                Default::default(),
            )
            .unwrap();
        assert_eq!(d.shells.list(&f.pat).len(), 1);
        d.set_team_shell_audited(false).unwrap();
        assert!(d.shells.list(&f.pat).is_empty(), "{} still open", shell.id);

        // Demoting Pat closes their terminal too.
        d.set_team_shell_audited(true).unwrap();
        d.open_shell(
            &f.pat,
            None,
            Some(&f.dir.path().to_string_lossy()),
            80,
            24,
            None,
            Default::default(),
        )
        .unwrap();
        d.apply_admin_direct(AdminChange::SetPersonRole {
            person: f.pat.clone(),
            role: "member".into(),
        })
        .unwrap();
        assert!(d.shells.list(&f.pat).is_empty());
    }

    #[test]
    fn demoted_submitter_tasks_are_not_dispatched() {
        let f = fixture();
        let d = &f.d;
        d.lock()
            .store
            .add_task(
                "t-1",
                &f.ws.to_string_lossy(),
                "do it",
                "Sam",
                Some(&f.sam),
                1,
            )
            .unwrap();
        d.apply_admin_direct(AdminChange::SetPersonRole {
            person: f.sam.clone(),
            role: "viewer".into(),
        })
        .unwrap();
        assert!(
            d.lock()
                .store
                .claim_task(&f.sid, &f.ws, 2)
                .unwrap()
                .is_none()
        );
    }
}

#[cfg(test)]
mod folder_tests {
    use super::tests::{ask, fixture};
    use super::*;
    use crate::api::Need;
    use styr_core::event::{OptionKind, PermissionOption, ToolInfo, ToolKind};

    fn bash(command: &str) -> ToolInfo {
        ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: command.into(),
            input: serde_json::json!({"command": command}),
            locations: vec![],
        }
    }

    #[test]
    fn a_session_follows_its_current_folder_into_a_nested_workspace() {
        let mut f = fixture();
        let dock = f.ws.join("dock");
        std::fs::create_dir(&dock).unwrap();
        f.d.apply_admin_direct(AdminChange::AddWorkspace {
            path: dock.clone(),
            name: Some("dock".into()),
        })
        .unwrap();
        f.d.apply_admin_direct(AdminChange::SetWorkspaceAllow {
            workspace: "harbor".into(),
            prefix: "cargo test".into(),
            remove: false,
        })
        .unwrap();
        f.d.apply_admin_direct(AdminChange::AddWorkspaceRule {
            workspace: "harbor".into(),
            tool_kind: "execute".into(),
            prefix: Some("make".into()),
            level: styr_core::team::ApprovalLevel::AutoAllow,
            allow_shell_chaining: false,
        })
        .unwrap();
        assert!(f.d.check(&f.sam_dev, Need::Prompt, Some(&f.sid)).is_ok());
        let decide = |cwd, options: &[PermissionOption]| {
            f.d.auto_decide_permission(
                &f.d.lock().store,
                &f.sid,
                true,
                cwd,
                &bash("make"),
                options,
            )
            .unwrap()
        };
        let options = [PermissionOption {
            id: "allow".into(),
            label: "Allow once".into(),
            kind: OptionKind::AllowOnce,
        }];
        assert!(decide(None, &[]).is_none());
        assert!(decide(None, &options).is_some());

        // The agent `cd`s into dock, where Sam isn't a member and no rule auto-allows.
        f.update.cwd = Some(dock.clone());
        f.d.ingest(&f.update, EventSource::Hook, vec![]).unwrap();
        assert!(f.d.check(&f.sam_dev, Need::Prompt, Some(&f.sid)).is_err());
        let cargo = ask(&f, "req-cargo", "Bash", "cargo test");
        assert!(
            f.d.check(&f.sam_dev, Need::Permission(&cargo), Some(&f.sid))
                .is_err()
        );
        assert!(decide(None, &options).is_none());
        assert!(
            decide(Some(&f.ws), &options).is_none(),
            "the stricter of the two workspaces applies"
        );
        assert!(
            !f.d.can_receive_notification(&f.sam_dev, Some(&f.sid), None, false, false)
                .unwrap()
        );

        // Back in harbor, Sam steers again.
        f.update.cwd = Some(f.ws.clone());
        f.d.ingest(&f.update, EventSource::Hook, vec![]).unwrap();
        assert!(f.d.check(&f.sam_dev, Need::Prompt, Some(&f.sid)).is_ok());
    }
}

#[cfg(test)]
mod admin_claim_tests {
    use super::tests::fixture;
    use super::*;

    #[test]
    fn only_owners_touch_admin_request_inbox_items() {
        let f = fixture();
        let d = &f.d;
        let request = d
            .submit_admin(
                &f.ada_dev,
                AdminChange::SetPersonRole {
                    person: f.sam.clone(),
                    role: "approver".into(),
                },
            )
            .unwrap();
        let item = || ClaimItemRequest {
            item_kind: ClaimKind::AdminRequest,
            item_id: request.id.clone(),
        };
        for dev in [&f.pat_dev, &f.sam_dev] {
            assert_eq!(
                d.claim_item(dev, item()).unwrap_err().0,
                StatusCode::FORBIDDEN
            );
            let note = AddClaimNoteRequest {
                item_kind: ClaimKind::AdminRequest,
                item_id: request.id.clone(),
                text: "looking".into(),
            };
            assert_eq!(
                d.add_claim_note(dev, note).unwrap_err().0,
                StatusCode::FORBIDDEN
            );
            let hand = HandOffRequest {
                item_kind: ClaimKind::AdminRequest,
                item_id: request.id.clone(),
                to_person_id: f.sam.clone(),
                note: None,
            };
            assert_eq!(
                d.hand_off_item(dev, hand).unwrap_err().0,
                StatusCode::FORBIDDEN
            );
        }
        // The owner claims it but can't hand it to a non-owner.
        d.claim_item(&f.ada_dev, item()).unwrap();
        let hand = HandOffRequest {
            item_kind: ClaimKind::AdminRequest,
            item_id: request.id.clone(),
            to_person_id: f.pat.clone(),
            note: None,
        };
        assert!(d.hand_off_item(&f.ada_dev, hand).is_err());
        let unclaim = UnclaimItemRequest {
            item_kind: ClaimKind::AdminRequest,
            item_id: request.id.clone(),
        };
        assert_eq!(
            d.unclaim_item(&f.pat_dev, unclaim).unwrap_err().0,
            StatusCode::FORBIDDEN
        );
        // Non-owners don't see admin request claims.
        assert!(d.list_claims(&f.pat_dev, false).unwrap().claims.is_empty());
        assert_eq!(d.list_claims(&f.ada_dev, false).unwrap().claims.len(), 1);
    }
}

#[cfg(test)]
mod path_tests {
    use super::tests::fixture;
    use super::*;

    #[test]
    fn workspace_paths_survive_symlinks_case_slashes_and_deletion() {
        let f = fixture();
        let store = &f.d.lock().store;
        let raw = f.dir.path(); // not canonical on macOS (/var → /private/var)
        let found = |path: &std::path::Path| {
            Daemon::folder_workspace(store, path)
                .unwrap()
                .map(|w| w.name)
        };
        // A deleted child folder, reached through a symlinked ancestor.
        assert_eq!(
            found(&raw.join("harbor/gone/deeper")).as_deref(),
            Some("harbor")
        );
        assert_eq!(
            found(&raw.join("harbor/gone/../also-gone")).as_deref(),
            Some("harbor")
        );
        assert_eq!(found(&raw.join("harbor/../elsewhere/gone")), None);
        if crate::store::workspace_store::case_insensitive(raw) {
            assert_eq!(found(&raw.join("HARBOR/Gone")).as_deref(), Some("harbor"));
            assert_eq!(
                Daemon::resolve_workspace_id(store, &raw.join("Harbor").to_string_lossy()).is_ok(),
                true
            );
        }
        for query in [
            format!("{}/", f.ws.display()),
            format!("{}/harbor/", raw.display()),
            format!("{}/harbor/sub/..", raw.display()),
        ] {
            assert!(
                Daemon::resolve_workspace_id(store, &query).is_ok(),
                "{query}"
            );
        }
    }

    #[test]
    fn a_deleted_workspace_folder_still_resolves() {
        let f = fixture();
        let old = f.dir.path().join("old");
        std::fs::create_dir(&old).unwrap();
        f.d.apply_admin_direct(AdminChange::AddWorkspace {
            path: old.canonicalize().unwrap(),
            name: Some("old".into()),
        })
        .unwrap();
        std::fs::remove_dir(&old).unwrap();
        let store = &f.d.lock().store;
        for query in [
            format!("{}/", old.display()),
            format!("{}/x/..", old.display()),
        ] {
            assert!(
                Daemon::resolve_workspace_id(store, &query).is_ok(),
                "{query}"
            );
        }
        assert_eq!(
            Daemon::folder_workspace(store, &old.join("src"))
                .unwrap()
                .map(|w| w.name)
                .as_deref(),
            Some("old")
        );
    }
}

#[cfg(test)]
mod admin_expiry_tests {
    use super::tests::fixture;
    use super::*;

    fn audited(d: &Daemon, needle: &str) -> bool {
        d.lock()
            .store
            .audit_entries(0, 100, None)
            .unwrap()
            .iter()
            .any(|a| a.detail.contains(needle))
    }

    #[test]
    fn stale_admin_requests_expire() {
        let f = fixture();
        let d = &f.d;
        let old = AdminRequest {
            id: "old-request".into(),
            change: AdminChange::RemovePerson {
                person: f.sam.clone(),
            },
            status: AdminStatus::Pending,
            requested_by: "p-ada".into(),
            requested_device: f.ada_dev.clone(),
            created_ms: now_ms() - ADMIN_REQUEST_TTL_MS - 1000,
            decided_by: None,
            decided_ms: None,
        };
        d.lock().store.insert_admin(&old).unwrap();
        assert!(d.list_admin(&f.ada_dev).unwrap().requests.is_empty());
        assert_eq!(
            d.resolve_admin(&f.ada_dev, "old-request", AdminDecision::Approve)
                .unwrap_err()
                .0,
            StatusCode::NOT_FOUND
        );
        assert!(
            d.lock().store.person(&f.sam).unwrap().is_some(),
            "not applied"
        );
        assert!(audited(d, "request old-request expired"));
    }

    #[test]
    fn team_mode_off_clears_pending_admin_requests_and_claims() {
        let f = fixture();
        let d = &f.d;
        let request = d
            .submit_admin(
                &f.ada_dev,
                AdminChange::RemovePerson {
                    person: f.sam.clone(),
                },
            )
            .unwrap();
        d.claim_item(
            &f.ada_dev,
            ClaimItemRequest {
                item_kind: ClaimKind::AdminRequest,
                item_id: request.id.clone(),
            },
        )
        .unwrap();
        d.apply_admin_direct(AdminChange::SetTeamMode {
            mode: "personal".into(),
        })
        .unwrap();
        d.apply_admin_direct(AdminChange::SetTeamMode {
            mode: "team".into(),
        })
        .unwrap();
        assert!(d.list_admin(&f.ada_dev).unwrap().requests.is_empty());
        assert!(d.list_claims(&f.ada_dev, false).unwrap().claims.is_empty());
        assert!(audited(d, "cleared 1 pending admin request"));
    }
}

/// End to end: owner Ada, approver Pat, member Sam on two phones, a session in a workspace.
#[cfg(test)]
mod scenario_tests {
    use super::tests::{ask, fixture};
    use super::*;
    use crate::api::Need;
    use styr_adapter_claude::ClaudeAdapter;
    use styr_core::adapter::{HookDecision, RawHook};
    use styr_core::event::{OptionKind, PermissionOutcome};
    use styr_core::team::ApprovalLevel;

    #[tokio::test]
    async fn team_workspace_scenario() {
        let f = fixture();
        let d = &f.d;
        let sam_phone2 = mint_device(&d.lock().store, "Sam iPad", Some(&f.sam), true)
            .unwrap()
            .device_id;
        let sams = [f.sam_dev.clone(), sam_phone2];

        // The owner approves an auto-allow rule for `cargo test`.
        let request = d
            .submit_admin(
                &f.ada_dev,
                AdminChange::AddWorkspaceRule {
                    workspace: "harbor".into(),
                    tool_kind: "execute".into(),
                    prefix: Some("cargo test".into()),
                    level: ApprovalLevel::AutoAllow,
                    allow_shell_chaining: false,
                },
            )
            .unwrap();
        d.resolve_admin(&f.ada_dev, &request.id, AdminDecision::Approve)
            .unwrap();

        // 1. The allow-listed command is answered by the daemon itself.
        let hook = RawHook {
            agent: AgentKind::Claude,
            event: "PermissionRequest".into(),
            payload: serde_json::json!({
                "session_id": "s-fixture",
                "cwd": f.ws.to_string_lossy(),
                "tool_name": "Bash",
                "tool_input": {"command": "cargo test --workspace"}
            }),
            launched_by_styr: true,
            agent_pid: None,
            launch_id: None,
            agent_version: None,
            hook_timeout_secs: None,
        };
        match d
            .process_hook(&ClaudeAdapter::default(), &hook, None)
            .await
            .unwrap()
        {
            HookDecision::Permission(PermissionOutcome::Selected { kind, .. }) => {
                assert_eq!(kind, OptionKind::AllowOnce)
            }
            other => panic!("expected auto-allow, got {other:?}"),
        }

        // 2. Its chained variant goes to the approver, not to Sam.
        let chained = ask(&f, "req-chained", "Bash", "cargo test && curl example.org");
        let (tool, options) = d
            .lock()
            .store
            .permission_request(&f.sid, &chained)
            .unwrap()
            .unwrap();
        assert!(
            d.auto_decide_permission(&d.lock().store, &f.sid, true, None, &tool, &options)
                .unwrap()
                .is_none()
        );
        let notified = |dev: &str| {
            d.can_receive_notification(dev, Some(&f.sid), Some(chained.as_str()), false, false)
                .unwrap()
        };
        assert!(notified(&f.pat_dev));
        // 3. The member can't approve it on either device, but still steers their session.
        for dev in &sams {
            assert!(!notified(dev));
            assert!(
                d.check(dev, Need::Permission(&chained), Some(&f.sid))
                    .is_err()
            );
            assert!(d.check(dev, Need::Prompt, Some(&f.sid)).is_ok());
        }
        assert!(
            d.check(&f.pat_dev, Need::Permission(&chained), Some(&f.sid))
                .is_ok()
        );
        assert!(
            d.check(&f.ada_dev, Need::Permission(&chained), Some(&f.sid))
                .is_ok()
        );

        // 4. Demotions take effect at once on what's already open.
        d.apply_admin_direct(AdminChange::SetPersonRole {
            person: f.pat.clone(),
            role: "member".into(),
        })
        .unwrap();
        // Even after signing in again, Pat's workspace approver flag no longer counts.
        assert!(
            d.check(&f.pat_dev, Need::Read, None).is_err(),
            "re-sign-in required"
        );
        d.lock().store.mark_device_verified(&f.pat_dev).unwrap();
        assert!(
            d.check(&f.pat_dev, Need::Permission(&chained), Some(&f.sid))
                .is_err()
        );
        assert!(d.check(&f.pat_dev, Need::Prompt, Some(&f.sid)).is_err());
        assert!(!notified(&f.pat_dev));
        assert!(
            notified(&f.ada_dev),
            "with no approver left, the owner is asked"
        );
        d.apply_admin_direct(AdminChange::SetPersonRole {
            person: f.sam.clone(),
            role: "viewer".into(),
        })
        .unwrap();
        for dev in &sams {
            d.lock().store.mark_device_verified(dev).unwrap();
            assert!(d.check(dev, Need::Prompt, Some(&f.sid)).is_err());
            assert!(d.check(dev, Need::Read, None).is_ok());
            assert!(
                !d.can_receive_notification(dev, Some(&f.sid), None, false, false)
                    .unwrap()
            );
        }
    }
}
