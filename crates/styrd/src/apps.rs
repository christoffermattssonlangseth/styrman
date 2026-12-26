//! Styrman for other apps (docs/apps.md), the daemon's side: one-time pairing
//! codes, scoped app tokens, the scope check, and the translation of the daemon's
//! events into the app API (`styr_core::app_api`). The WebSocket lives in
//! `app_api.rs` beside the phone API.
//!
//! An app token is bound to one canonical folder (inside home, a git checkout) and
//! the agents its app may run. Its checks reuse the team policy
//! (`policy::authorize_app` over `policy::authorize`), as the person who allowed
//! the pairing. App tokens live in their own table (`app_store.rs`) and use their
//! own prefix (`sa1.`), so no phone route accepts them.

use super::Daemon;
use crate::policy::{self, Action, AppScope, AppTarget, Denied};
use crate::store::app_store::AppTokenRecord;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use styr_core::app_api::{
    self, AppChoice, AppDecision, AppEvent, AppEventKind, AppPairRequest, AppPairResponse,
    AppSession, KnownApp,
};
use styr_core::audit::{AuditEntry, AuditKind};
use styr_core::event::{Event, EventKind, OptionKind, PermissionOutcome, TextMode, now_ms};
use styr_core::ids::{AgentKind, RequestId, SessionId};
use styr_core::ipc::SessionSummary;

/// The device id an app acts as (launches, prompts, answers, audit): `app:<token id>`.
pub(crate) const APP_DEVICE_PREFIX: &str = "app:";

/// Starts per app token in `START_WINDOW`.
const MAX_STARTS: usize = 6;
const START_WINDOW: Duration = Duration::from_secs(10 * 60);

/// A paired app, as its token authenticated it.
#[derive(Debug, Clone)]
pub(crate) struct AppToken {
    pub id: String,
    pub app: &'static KnownApp,
    pub dir: PathBuf,
    pub agents: Vec<AgentKind>,
    pub person_id: Option<String>,
}

impl AppToken {
    pub(crate) fn device(&self) -> String {
        format!("{APP_DEVICE_PREFIX}{}", self.id)
    }

    fn scope(&self) -> AppScope<'_> {
        AppScope {
            dir: &self.dir,
            agents: &self.agents,
        }
    }

    /// An audit entry as this app: its device, its person, "via <app>: …".
    pub(crate) fn audit(&self, kind: AuditKind, detail: &str) -> AuditEntry {
        let mut entry = AuditEntry::new(kind, format!("via {}: {detail}", self.app.label))
            .device(self.device());
        if let Some(person) = &self.person_id {
            entry = entry.person(person.clone());
        }
        entry
    }
}

/// Why pairing failed, for the HTTP status.
#[derive(Debug)]
pub(crate) enum AppPairError {
    /// Unknown, expired or used code.
    Code,
    /// The verifier doesn't match the code's challenge (the code is used up).
    Verifier,
    /// The folder no longer qualifies.
    Dir(String),
    Internal(String),
}

/// What an allowed pairing hands back to the Styrman app or the CLI.
#[derive(Debug, Clone)]
pub(crate) struct AppPairingIssued {
    pub app: &'static KnownApp,
    pub code: String,
    pub expires_ms: i64,
    pub mac_url: String,
    pub pin: Option<String>,
    pub dir: PathBuf,
    pub dir_display: String,
    pub host: String,
}

/// Rate limits shared by every connection of a token.
#[derive(Default)]
pub(crate) struct AppLimits {
    starts: Mutex<HashMap<String, Vec<Instant>>>,
}

impl AppLimits {
    /// Counts a start for `token`; false if it already started `MAX_STARTS` in the window.
    pub(crate) fn allow_start(&self, token: &str) -> bool {
        let mut g = self.starts.lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        let list = g.entry(token.to_owned()).or_default();
        list.retain(|t| now.duration_since(*t) < START_WINDOW);
        if list.len() >= MAX_STARTS {
            return false;
        }
        list.push(now);
        true
    }
}

/// A token bucket for one connection's messages.
pub(crate) struct Bucket {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    const CAPACITY: f64 = 30.0;
    const PER_SEC: f64 = 5.0;

    pub(crate) fn new() -> Self {
        Self {
            tokens: Self::CAPACITY,
            last: Instant::now(),
        }
    }

    pub(crate) fn take(&mut self) -> bool {
        let now = Instant::now();
        let refill = now.duration_since(self.last).as_secs_f64() * Self::PER_SEC;
        self.tokens = (self.tokens + refill).min(Self::CAPACITY);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// The pairing link's `dir`: absolute, or starting with exactly `~/` (expanded
/// against `home`, the daemon user's canonical home). Never bare `~` or `~user`.
/// Returns the canonical folder: it must exist, be inside `home`, and be the top of
/// a git checkout (`.git` in it).
pub(crate) fn resolve_app_dir(raw: &str, home: &Path) -> Result<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        bail!("give the app's folder");
    }
    let path = if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else if raw.starts_with('~') {
        bail!("the folder must be absolute or start with ~/");
    } else {
        let p = PathBuf::from(raw);
        if !p.is_absolute() {
            bail!("the folder must be absolute or start with ~/");
        }
        p
    };
    let real = std::fs::canonicalize(&path)
        .with_context(|| format!("{} doesn't exist", path.display()))?;
    if !real.starts_with(home) || real == home {
        bail!("only a folder inside your home directory can be given to an app");
    }
    if !real.is_dir() {
        bail!("{} isn't a folder", real.display());
    }
    if !real.join(".git").exists() {
        bail!("{} isn't a git checkout", real.display());
    }
    Ok(real)
}

/// `~/Lunta Agent` for a folder inside `home`, else the path.
pub(crate) fn display_dir(dir: &Path, home: &Path) -> String {
    match dir.strip_prefix(home) {
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => dir.display().to_string(),
    }
}

/// A base64url S256 challenge: 43 characters of the URL-safe alphabet.
fn valid_challenge(challenge: &str) -> bool {
    challenge.len() == 43
        && challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The app-API base for a phone-API WebSocket URL: `ws://h:p/v1/ws` → `http://h:p`.
fn api_base(ws_url: &str) -> String {
    let base = ws_url.strip_suffix("/v1/ws").unwrap_or(ws_url);
    if let Some(rest) = base.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = base.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        base.to_owned()
    }
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn tag<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

impl Daemon {
    /// Allow `app` to pair for `dir` (the owner said yes on the phone, or ran `styr
    /// pair --app`): a one-time code bound to the app, the canonical folder, the
    /// challenge and `person` (who allowed it, in team mode).
    pub(crate) fn create_app_pairing(
        &self,
        app: &str,
        dir: &str,
        challenge: Option<&str>,
        callback: Option<&str>,
        person: Option<String>,
    ) -> Result<AppPairingIssued> {
        let known = app_api::known_app(app).with_context(|| format!("unknown app '{app}'"))?;
        if let Some(callback) = callback
            && callback != known.callback
        {
            bail!("{} may only be sent back to {}", known.label, known.callback);
        }
        if let Some(challenge) = challenge
            && !valid_challenge(challenge)
        {
            bail!("the pairing challenge isn't a base64url SHA-256");
        }
        let home = crate::launcher::home()?;
        let real = resolve_app_dir(dir, &home)?;
        let mac_url = self
            .api_urls()
            .first()
            .map(|u| api_base(u))
            .context("styrd has no phone API listener (see the daemon log)")?;
        let (code, expires_ms) = self.auth.issue_app_code(crate::auth::AppCode {
            app: known.name.into(),
            dir: real.clone(),
            challenge: challenge.map(str::to_owned),
            person: person.clone(),
            expires_ms: 0,
        });
        let dir_display = display_dir(&real, &home);
        let mut entry = AuditEntry::new(
            AuditKind::PeopleChange,
            format!("allowed {} to pair for {dir_display}", known.label),
        );
        if let Some(person) = person {
            entry = entry.person(person);
        }
        self.audit(entry);
        Ok(AppPairingIssued {
            app: known,
            code,
            expires_ms,
            mac_url,
            pin: self.lan().1,
            dir: real,
            dir_display,
            host: Self::host_name(),
        })
    }

    /// `POST /v1/app/pair`: trade a code (and its verifier) for an app token.
    pub(crate) fn pair_app(&self, req: &AppPairRequest) -> Result<AppPairResponse, AppPairError> {
        let code = self
            .auth
            .redeem_app_code(&req.code)
            .ok_or(AppPairError::Code)?;
        if let Some(challenge) = &code.challenge {
            let ok = req
                .verifier
                .as_deref()
                .is_some_and(|v| crate::auth::pkce_matches(v, challenge));
            if !ok {
                return Err(AppPairError::Verifier);
            }
        }
        let known = app_api::known_app(&code.app).ok_or(AppPairError::Code)?;
        let home = crate::launcher::home().map_err(|e| AppPairError::Internal(format!("{e:#}")))?;
        // The folder may have changed in the two minutes: check it again.
        let dir = resolve_app_dir(&code.dir.to_string_lossy(), &home)
            .map_err(|e| AppPairError::Dir(format!("{e:#}")))?;
        if dir != code.dir {
            return Err(AppPairError::Dir("the folder changed since it was allowed".into()));
        }
        let g = self.lock();
        let mode = g
            .store
            .team_mode()
            .map_err(|e| AppPairError::Internal(format!("{e:#}")))?;
        // A code from the owner's terminal in team mode acts as the team's owner.
        let person = match (&code.person, mode) {
            (Some(p), _) => Some(p.clone()),
            (None, policy::Mode::Team) => g
                .store
                .people()
                .map_err(|e| AppPairError::Internal(format!("{e:#}")))?
                .into_iter()
                .find(|p| p.role == policy::Role::Owner)
                .map(|p| p.id),
            (None, policy::Mode::Personal) => None,
        };
        let id = ulid::Ulid::generate().to_string();
        let secret = crate::auth::new_secret();
        let record = AppTokenRecord {
            id: id.clone(),
            app: known.name.into(),
            dir: dir.to_string_lossy().into_owned(),
            agents: known.agents.to_vec(),
            person_id: person.clone(),
            secret_hash: crate::auth::hash_secret(&secret),
            created_ms: now_ms(),
            last_seen_ms: None,
            revoked: false,
        };
        g.store
            .insert_app_token(&record)
            .map_err(|e| AppPairError::Internal(format!("{e:#}")))?;
        drop(g);
        let mut entry = AuditEntry::new(
            AuditKind::PeopleChange,
            format!("{} paired for {}", known.label, display_dir(&dir, &home)),
        )
        .device(format!("{APP_DEVICE_PREFIX}{id}"));
        if let Some(person) = person {
            entry = entry.person(person);
        }
        self.audit(entry);
        Ok(AppPairResponse {
            token: crate::auth::make_app_token(&id, &secret),
            api: app_api::APP_API,
            app: known.name.into(),
            dir: record.dir,
            agents: record.agents,
            id,
        })
    }

    /// The app behind a valid, unrevoked app token.
    pub(crate) fn authenticate_app(&self, token: &str) -> Option<AppToken> {
        let (id, secret) = crate::auth::parse_app_token(token)?;
        let g = self.lock();
        let record = g.store.app_token(id).ok()??;
        if record.revoked || !crate::auth::secret_matches(secret, &record.secret_hash) {
            return None;
        }
        let app = app_api::known_app(&record.app)?;
        let _ = g.store.touch_app_token(&record.id, now_ms());
        Some(AppToken {
            id: record.id,
            app,
            dir: PathBuf::from(record.dir),
            agents: record.agents,
            person_id: record.person_id,
        })
    }

    /// Whether app token `id` is still active (a queued start rechecks it).
    pub(crate) fn app_token_active(&self, id: &str) -> Option<AppToken> {
        let record = self.lock().store.app_token(id).ok()??;
        if record.revoked {
            return None;
        }
        Some(AppToken {
            app: app_api::known_app(&record.app)?,
            id: record.id,
            dir: PathBuf::from(record.dir),
            agents: record.agents,
            person_id: record.person_id,
        })
    }

    /// App tokens as `styr devices` lists them: "Lunta (app) · ~/Lunta Agent".
    pub(crate) fn app_devices(&self) -> Result<Vec<styr_core::ipc::DeviceInfo>> {
        let home = crate::launcher::home().ok();
        Ok(self
            .lock()
            .store
            .app_tokens()?
            .into_iter()
            .map(|t| {
                let label = app_api::known_app(&t.app).map_or(t.app.as_str(), |a| a.label);
                let dir = Path::new(&t.dir);
                let dir = home
                    .as_deref()
                    .map_or_else(|| t.dir.clone(), |h| display_dir(dir, h));
                styr_core::ipc::DeviceInfo {
                    id: t.id,
                    name: format!("{label} (app) · {dir}"),
                    created_ms: t.created_ms,
                    last_seen_ms: t.last_seen_ms,
                    revoked: t.revoked,
                }
            })
            .collect())
    }

    /// Revoke app token `id` and close its connections. False if no such active token.
    pub(crate) fn revoke_app(&self, id: &str) -> Result<bool> {
        let Some(token) = self.app_token_active(id) else {
            return Ok(false);
        };
        if !self.lock().store.revoke_app_token(id)? {
            return Ok(false);
        }
        let _ = self
            .phone_disconnect
            .send(super::PhoneDisconnect::Device(id.to_owned()));
        let mut entry = AuditEntry::new(
            AuditKind::PeopleChange,
            format!("revoked {} (app)", token.app.label),
        );
        entry = entry.device(token.device());
        self.audit(entry);
        Ok(true)
    }

    /// The shared session `session` if it exists, with its canonical folder.
    fn app_session(&self, session: &SessionId) -> Option<(SessionSummary, Option<PathBuf>)> {
        let summary = self.summary(session).ok()??;
        if !summary.shared {
            return None;
        }
        let cwd = summary.cwd.as_deref().map(canonical);
        Some((summary, cwd))
    }

    /// May `token` do `action` (on `session`; for a start, with `start_agent`)?
    /// Reuses the team policy as the person who allowed the pairing. Denials are
    /// audited "via <app>".
    pub(crate) fn authorize_app(
        &self,
        token: &AppToken,
        action: AppAction,
        session: Option<&SessionId>,
        start_agent: Option<AgentKind>,
    ) -> Result<(), Denied> {
        let found = session.and_then(|s| self.app_session(s));
        let owner = session.and_then(|s| self.session_owner(s));
        let dir = token.dir.to_string_lossy();
        let policy_action = match action {
            AppAction::Read => Action::Read,
            AppAction::Start => Action::StartSession { cwd: &dir },
            AppAction::Prompt => Action::SendPrompt {
                session_owner: owner.as_deref(),
            },
            AppAction::Answer => Action::Answer {
                session_owner: owner.as_deref(),
            },
            AppAction::Approve => Action::Approve {
                session_owner: owner.as_deref(),
            },
        };
        let target = match (start_agent, &found) {
            (Some(agent), _) => Some(AppTarget { cwd: None, agent }),
            (None, Some((summary, cwd))) => Some(AppTarget {
                cwd: cwd.as_deref(),
                agent: summary.agent,
            }),
            (None, None) => None,
        };
        let result = (|| {
            let g = self.lock();
            let mode = g
                .store
                .team_mode()
                .map_err(|_| Denied::new("couldn't read team mode"))?;
            let person = match &token.person_id {
                Some(id) => g
                    .store
                    .person(id)
                    .map_err(|_| Denied::new("couldn't look up who allowed this app"))?,
                None => None,
            };
            policy::authorize_app(mode, person.as_ref(), &token.scope(), &policy_action, target)
        })();
        if let Err(denied) = &result {
            let mut entry = token.audit(AuditKind::Denied, &format!("{action:?}: {denied}"));
            if let Some(s) = session {
                entry = entry.session(s.to_string());
            }
            self.audit(entry);
        }
        result
    }

    /// The shared sessions in the token's folder with its agents.
    pub(crate) fn app_sessions(&self, token: &AppToken) -> Vec<AppSession> {
        // Team mode: only while the person who allowed it is still on the team.
        {
            let g = self.lock();
            let visible = match g.store.team_mode() {
                Ok(policy::Mode::Personal) => true,
                Ok(policy::Mode::Team) => token
                    .person_id
                    .as_deref()
                    .is_some_and(|p| matches!(g.store.person(p), Ok(Some(_)))),
                Err(_) => false,
            };
            if !visible {
                return vec![];
            }
        }
        let Ok(summaries) = self.summaries(false) else {
            return vec![];
        };
        summaries
            .into_iter()
            .filter(|s| {
                s.shared
                    && token.agents.contains(&s.agent)
                    && s.cwd.as_deref().map(canonical).as_deref() == Some(token.dir.as_path())
            })
            .map(|s| app_session_of(&s))
            .collect()
    }

    /// The scoped session that has open request `request`.
    pub(crate) fn app_request_session(
        &self,
        token: &AppToken,
        request: &RequestId,
    ) -> Option<SessionId> {
        self.app_sessions(token).into_iter().map(|s| s.id).find(|s| {
            self.permission_details(s, request)
                .ok()
                .flatten()
                .is_some()
        })
    }

    /// The option id an app's `answer` picks.
    pub(crate) fn app_answer_option(
        &self,
        session: &SessionId,
        request: &RequestId,
        decision: AppDecision,
        answers: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<(String, bool)> {
        let details = self
            .permission_details(session, request)?
            .context("no such request")?;
        let question = details.questions.is_some();
        if let Some(answers) = answers {
            if decision == AppDecision::Deny {
                bail!("a deny takes no answers");
            }
            if answers.is_empty() {
                bail!("give at least one answer");
            }
            return Ok((
                format!(
                    "{}:{}",
                    styr_core::event::ANSWER_OPTION,
                    serde_json::Value::Object(answers.clone())
                ),
                true,
            ));
        }
        let wanted: &[OptionKind] = match decision {
            AppDecision::Allow if question => bail!("a question needs answers"),
            AppDecision::Allow => &[OptionKind::AllowOnce],
            AppDecision::Deny => &[OptionKind::RejectOnce, OptionKind::RejectAlways],
        };
        let option = wanted
            .iter()
            .find_map(|kind| details.options.iter().find(|o| o.kind == *kind))
            .context("that request has no such choice")?;
        Ok((option.id.clone(), question))
    }
}

/// The launch an app's `start` asks for: always in the token's folder, as the
/// person who allowed it, the same routed path as a phone start.
pub(crate) fn app_launch(
    token: &AppToken,
    agent: AgentKind,
    prompt: String,
) -> super::usage_queue::SessionLaunch {
    super::usage_queue::SessionLaunch {
        agent,
        cwd: token.dir.to_string_lossy().into_owned(),
        prompt: Some(prompt).filter(|p| !p.trim().is_empty()),
        device: token.device().into(),
        owner: token.person_id.clone(),
        worktree: false,
        parent: None,
        workspace: None,
        base: None,
        ladder_minutes: None,
        ladder_commit: None,
        size: super::sizes::SizeRequest {
            pin_agent: true,
            ..Default::default()
        },
        goal: false,
        compare: None,
        size_prompt: None,
        routed: None,
        area: None,
        include_handoffs: true,
        background: None,
        pack_notice: None,
        detached: false,
        read_only: false,
        role: None,
        lead_name: None,
        agent_origin: false,
    }
}

/// What an app message needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppAction {
    Read,
    Start,
    Prompt,
    Answer,
    Approve,
}

pub(crate) fn app_session_of(s: &SessionSummary) -> AppSession {
    AppSession {
        id: s.id.clone(),
        agent: s.agent,
        title: s.title.clone(),
        status: s.status,
        updated: s.updated_ms,
        last_seq: s.last_seq,
    }
}

/// One daemon event in the app's terms; None for what apps don't see (reasoning,
/// plans, checks, …).
pub(crate) fn translate(ev: &Event) -> Option<AppEvent> {
    let kind = match &ev.kind {
        EventKind::AssistantMessage {
            message,
            text,
            mode: TextMode::Delta,
        } => AppEventKind::TextDelta {
            message: message.to_string(),
            text: text.clone(),
        },
        EventKind::AssistantMessage {
            message,
            text,
            mode: TextMode::Final,
        } => AppEventKind::Message {
            role: "assistant".into(),
            text: text.clone(),
            message: Some(message.to_string()),
        },
        EventKind::UserMessage { text, .. } => AppEventKind::Message {
            role: "user".into(),
            text: text.clone(),
            message: None,
        },
        EventKind::ToolCall {
            call, tool, status, ..
        } => AppEventKind::Tool {
            call: call.to_string(),
            title: tool.title.clone(),
            status: tag(status),
        },
        EventKind::PermissionRequested {
            request,
            tool,
            reason,
            options,
            ..
        } => {
            if tool.name == "AskUserQuestion" {
                AppEventKind::Question {
                    request: request.clone(),
                    title: tool.title.clone(),
                    questions: tool.input.get("questions").cloned().unwrap_or_default(),
                }
            } else {
                let label = |kinds: &[OptionKind]| {
                    options
                        .iter()
                        .find(|o| kinds.contains(&o.kind))
                        .map(|o| o.label.clone())
                };
                let mut choices = vec![];
                if let Some(label) = label(&[OptionKind::AllowOnce]) {
                    choices.push(AppChoice {
                        decision: AppDecision::Allow,
                        label,
                    });
                }
                if let Some(label) = label(&[OptionKind::RejectOnce, OptionKind::RejectAlways]) {
                    choices.push(AppChoice {
                        decision: AppDecision::Deny,
                        label,
                    });
                }
                let command = ["command", "CommandLine", "Command"]
                    .into_iter()
                    .find_map(|key| tool.input.get(key).and_then(|v| v.as_str()));
                AppEventKind::Approval {
                    request: request.clone(),
                    title: tool.title.clone(),
                    detail: command.map(str::to_owned).or_else(|| reason.clone()),
                    choices,
                }
            }
        }
        EventKind::PermissionResolved {
            request, outcome, ..
        } => AppEventKind::Resolved {
            request: request.clone(),
            outcome: match outcome {
                PermissionOutcome::Selected { option, .. }
                    if styr_core::event::answers_of(option).is_some() =>
                {
                    "answered"
                }
                PermissionOutcome::Selected {
                    kind: OptionKind::AllowOnce | OptionKind::AllowAlways,
                    ..
                } => "allow",
                PermissionOutcome::Selected {
                    kind: OptionKind::RejectOnce | OptionKind::RejectAlways,
                    ..
                } => "deny",
                PermissionOutcome::Selected { .. } | PermissionOutcome::SentUnconfirmed { .. } => {
                    "answered"
                }
                PermissionOutcome::Cancelled | PermissionOutcome::TimedOut => "cancelled",
            }
            .into(),
        },
        EventKind::TurnEnded {
            reason,
            last_message,
            ..
        } => AppEventKind::TurnEnd {
            reason: tag(reason),
            last_message: last_message.clone(),
        },
        EventKind::TurnStarted { .. } => AppEventKind::Status {
            status: "working".into(),
        },
        EventKind::SessionStarted { .. } => AppEventKind::Status {
            status: "started".into(),
        },
        EventKind::SessionEnded { .. } => AppEventKind::Status {
            status: "ended".into(),
        },
        EventKind::FileShared {
            file, name, mime, ..
        } if mime.starts_with("image/") || mime == "application/pdf" => AppEventKind::File {
            file: file.clone(),
            name: name.clone(),
            mime: mime.clone(),
            url: format!("/v1/app/file/{}/{file}", ev.session),
        },
        _ => return None,
    };
    Some(AppEvent {
        session: ev.session.clone(),
        seq: ev.seq,
        at_ms: ev.at_ms,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home_with_repo() -> (tempfile::TempDir, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(t.path()).unwrap().join("home");
        std::fs::create_dir_all(home.join("Lunta Agent/.git")).unwrap();
        std::fs::create_dir_all(home.join("plain")).unwrap();
        (t, home)
    }

    #[test]
    fn app_dir_accepts_absolute_and_tilde_slash_only() {
        let (t, home) = home_with_repo();
        let repo = home.join("Lunta Agent");
        assert_eq!(resolve_app_dir("~/Lunta Agent", &home).unwrap(), repo);
        assert_eq!(resolve_app_dir(repo.to_str().unwrap(), &home).unwrap(), repo);
        // A symlink inside home resolves to the real folder.
        std::os::unix::fs::symlink(&repo, home.join("link")).unwrap();
        assert_eq!(resolve_app_dir("~/link", &home).unwrap(), repo);

        for bad in ["~", "~/", "~root/Lunta Agent", "~Lunta Agent", "Lunta Agent", "", "./x"] {
            assert!(resolve_app_dir(bad, &home).is_err(), "{bad:?}");
        }
        // Outside home, even an existing git checkout.
        let outside = t.path().join("outside");
        std::fs::create_dir_all(outside.join(".git")).unwrap();
        assert!(resolve_app_dir(outside.to_str().unwrap(), &home).is_err());
        std::os::unix::fs::symlink(&outside, home.join("out")).unwrap();
        assert!(resolve_app_dir("~/out", &home).is_err(), "a link out of home");
        // Not a git checkout, missing, a file.
        assert!(resolve_app_dir("~/plain", &home).is_err());
        assert!(resolve_app_dir("~/missing", &home).is_err());
        std::fs::write(home.join("file"), "x").unwrap();
        assert!(resolve_app_dir("~/file", &home).is_err());
        assert_eq!(display_dir(&repo, &home), "~/Lunta Agent");
    }

    #[test]
    fn a_start_is_always_in_the_tokens_folder() {
        let token = AppToken {
            id: "01APP".into(),
            app: app_api::known_app("lunta").unwrap(),
            dir: "/Users/me/Lunta Agent".into(),
            agents: vec![AgentKind::Claude, AgentKind::Codex],
            person_id: Some("owner".into()),
        };
        let launch = app_launch(&token, AgentKind::Codex, "Summarize".into());
        assert_eq!(launch.cwd, "/Users/me/Lunta Agent");
        assert_eq!(launch.device.as_str(), "app:01APP");
        assert_eq!(launch.owner.as_deref(), Some("owner"));
        assert_eq!(launch.prompt.as_deref(), Some("Summarize"));
        assert!(!launch.worktree && launch.parent.is_none() && launch.role.is_none());
        assert!(app_launch(&token, AgentKind::Claude, "  ".into()).prompt.is_none());
    }

    #[test]
    fn events_translate_to_app_kinds() {
        use styr_core::event::*;
        use styr_core::ids::*;
        let ev = |kind| Event {
            session: SessionId::from("S"),
            seq: 7,
            at_ms: 1,
            source: EventSource::Hook,
            app_prompt_read: false,
            kind,
        };
        let tool = ToolInfo {
            name: "Bash".into(),
            kind: ToolKind::Execute,
            title: "Run `ls`".into(),
            input: serde_json::json!({"command": "ls", "secret": "x"}),
            locations: vec![],
        };
        let options = vec![
            PermissionOption { id: "allow".into(), kind: OptionKind::AllowOnce, label: "Yes".into() },
            PermissionOption { id: "always".into(), kind: OptionKind::AllowAlways, label: "Always".into() },
            PermissionOption { id: "deny".into(), kind: OptionKind::RejectOnce, label: "No".into() },
        ];
        let asked = translate(&ev(EventKind::PermissionRequested {
            request: RequestId::from("R"),
            call: None,
            tool: tool.clone(),
            reason: None,
            options,
            expires_at_ms: None,
            decided_by: None,
        }))
        .unwrap();
        let json = serde_json::to_value(&asked).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"session": "S", "seq": 7, "at_ms": 1, "kind": "approval",
                "request": "R", "title": "Run `ls`", "detail": "ls",
                "choices": [{"decision": "allow", "label": "Yes"}, {"decision": "deny", "label": "No"}]})
        );
        let call = translate(&ev(EventKind::ToolCall {
            call: ToolCallId::from("C"),
            tool,
            status: ToolStatus::Running,
            output: Some(ToolOutput::Text { text: "private".into(), truncated: false }),
        }))
        .unwrap();
        let json = serde_json::to_value(&call).unwrap();
        assert_eq!(json["kind"], "tool");
        assert_eq!(json["status"], "running");
        assert!(!json.to_string().contains("private"), "summary only: {json}");
        assert!(!json.to_string().contains("secret"), "summary only: {json}");
        let delta = translate(&ev(EventKind::AssistantMessage {
            message: MessageId::from("M"),
            text: "Hel".into(),
            mode: TextMode::Delta,
        }))
        .unwrap();
        assert_eq!(serde_json::to_value(&delta).unwrap()["kind"], "text_delta");
        assert!(translate(&ev(EventKind::Reasoning {
            message: MessageId::from("M"),
            text: "hmm".into(),
            mode: TextMode::Final,
        }))
        .is_none());
        let end = translate(&ev(EventKind::TurnEnded {
            turn: None,
            reason: TurnEndReason::EndTurn,
            last_message: Some("Done".into()),
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&end).unwrap(),
            serde_json::json!({"session": "S", "seq": 7, "at_ms": 1, "kind": "turn_end",
                "reason": "end_turn", "last_message": "Done"})
        );
    }

    #[test]
    fn api_base_from_phone_urls() {
        assert_eq!(api_base("ws://mac.tail.ts.net:4719/v1/ws"), "http://mac.tail.ts.net:4719");
        assert_eq!(api_base("wss://10.0.0.2:4720/v1/ws"), "https://10.0.0.2:4720");
        assert!(valid_challenge("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(!valid_challenge("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw+cM"));
    }

    #[test]
    fn limits() {
        let l = AppLimits::default();
        for _ in 0..MAX_STARTS {
            assert!(l.allow_start("t"));
        }
        assert!(!l.allow_start("t"));
        assert!(l.allow_start("other"));
        let mut b = Bucket::new();
        let taken = (0..100).filter(|_| b.take()).count();
        assert!((30..=31).contains(&taken), "{taken}");
    }
}
