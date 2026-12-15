//! Gmail and Outlook mail for the owner. Mailbox traffic only leaves via GET;
//! OAuth has separate token and device authorization endpoints.

#[path = "mail/gmail.rs"]
mod gmail;
#[path = "mail/graph.rs"]
mod graph;
#[path = "mail/oauth.rs"]
mod oauth;
#[path = "mail/peer.rs"]
mod peer;
#[path = "mail/text.rs"]
mod text;
#[path = "mail/vault.rs"]
mod vault;

use super::Daemon;
use crate::{
    policy::{Mode, Role},
    store::Store,
};
use anyhow::{Context, Result, bail, ensure};
use futures_util::future::join_all;
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;
use styr_core::event::{
    EventKind, EventSource, Level, OptionKind, PermissionOption, PermissionOutcome, Resolver,
    ToolInfo, ToolKind,
};
use styr_core::ids::{NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::{Response, SessionUpdate};
use styr_core::mail::{Account, MailMatch, MailNeed, MailReply, MailRequest, Provider};
use tokio::time::{Instant, timeout, timeout_at};

pub(super) const APPROVAL_TOOL: &str = "Styrman mail";
const APPROVAL_WAIT: Duration = Duration::from_secs(120);
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
const BRIEF_TIMEOUT: Duration = Duration::from_secs(10);
const RATE_SPAN: Duration = Duration::from_secs(3600);
const RATE_LIMIT: usize = 30;
const DENY_COOLDOWN: Duration = Duration::from_secs(600);
const SEARCH_LIMIT: usize = 25;
const BRIEF_LIMIT: usize = 10;
const ATTACHMENT_LIMIT: usize = 500;

type CachedToken = Arc<tokio::sync::Mutex<Option<String>>>;

#[derive(Default)]
pub(super) struct Mail {
    http: OnceLock<Http>,
    vault: Arc<vault::Vault>,
    flows: Mutex<HashMap<String, oauth::Flow>>,
    tokens: Mutex<HashMap<String, CachedToken>>,
    sessions: Mutex<HashMap<SessionId, Arc<SessionAccess>>>,
    peers: peer::Peers,
}

#[derive(Default)]
struct SessionAccess {
    calls: Mutex<VecDeque<Instant>>,
    approval: tokio::sync::Mutex<Approval>,
}

#[derive(Default)]
struct Approval {
    grant: Option<(peer::Binding, Option<String>)>,
    denied_until: Option<Instant>,
}

impl SessionAccess {
    fn count(&self, now: Instant) -> Result<()> {
        let mut calls = lock(&self.calls);
        while calls
            .front()
            .is_some_and(|at| now.duration_since(*at) >= RATE_SPAN)
        {
            calls.pop_front();
        }
        ensure!(
            calls.len() < RATE_LIMIT,
            "mail rate limit reached (30 calls per session per hour)"
        );
        calls.push_back(now);
        Ok(())
    }
}

#[cfg(test)]
struct TestEndpoints {
    gmail: Url,
    graph: Url,
    gmail_auth: Url,
    graph_device: Url,
    token: Url,
}

struct Http {
    client: Client,
    gmail: Url,
    graph: Url,
    #[cfg(test)]
    test_endpoints: Option<TestEndpoints>,
}

impl Http {
    fn new() -> Result<Self> {
        Ok(Self {
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .context("building mail HTTP client")?,
            gmail: Url::parse("https://gmail.googleapis.com/gmail/v1")?,
            graph: Url::parse("https://graph.microsoft.com/v1.0")?,
            #[cfg(test)]
            test_endpoints: None,
        })
    }

    #[cfg(test)]
    fn with_test_endpoints(mut self, endpoints: TestEndpoints) -> Self {
        self.gmail = endpoints.gmail.clone();
        self.graph = endpoints.graph.clone();
        self.test_endpoints = Some(endpoints);
        self
    }

    fn gmail_auth_url(&self) -> Result<Url> {
        #[cfg(test)]
        if let Some(test) = &self.test_endpoints {
            return Ok(test.gmail_auth.clone());
        }
        Ok(Url::parse("https://accounts.google.com/o/oauth2/v2/auth")?)
    }

    fn graph_device_url(&self, tenant: &str) -> Result<Url> {
        #[cfg(test)]
        if let Some(test) = &self.test_endpoints {
            return Ok(test.graph_device.clone());
        }
        Ok(Url::parse(&format!(
            "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/devicecode"
        ))?)
    }

    fn token_url(&self, provider: Provider, tenant: &str) -> Result<Url> {
        #[cfg(test)]
        if let Some(test) = &self.test_endpoints {
            return Ok(test.token.clone());
        }
        match provider {
            Provider::Gmail => Ok(Url::parse("https://oauth2.googleapis.com/token")?),
            Provider::Outlook => Ok(Url::parse(&format!(
                "https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"
            ))?),
        }
    }

    fn url(&self, provider: Provider, segments: &[&str]) -> Result<Url> {
        ensure!(
            segments.iter().all(|s| !matches!(*s, "" | "." | "..")),
            "invalid mail resource ID"
        );
        let mut url = match provider {
            Provider::Gmail => self.gmail.clone(),
            Provider::Outlook => self.graph.clone(),
        };
        url.path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid mail API base"))?
            .pop_if_empty()
            .extend(segments);
        Ok(url)
    }

    async fn get(&self, provider: Provider, url: &Url, token: &str) -> Result<reqwest::Response> {
        let mut request = self.client.get(url.clone()).bearer_auth(token);
        if provider == Provider::Outlook {
            request = request.header(
                "Prefer",
                r#"outlook.body-content-type="text", IdType="ImmutableId""#,
            );
        }
        // Do not surface reqwest URLs or response text, which can contain search terms.
        request
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("could not reach the mail API"))
    }
}

async fn mailbox_json(mut response: reqwest::Response) -> Result<Value> {
    let status = response.status();
    ensure!(
        status.is_success(),
        "mail API returned HTTP {}",
        status.as_u16()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("could not read mail API reply"))?
    {
        ensure!(
            bytes.len() + chunk.len() <= 48 * 1024 * 1024,
            "mail API reply is too large"
        );
        bytes.extend(chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid mail API reply"))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn https_or_loopback(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| anyhow::anyhow!("invalid mail URL"))?;
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    ensure!(
        (url.scheme() == "https" || (url.scheme() == "http" && loopback))
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "mail URLs must use HTTPS or a loopback HTTP address"
    );
    Ok(url)
}

impl Mail {
    pub(super) fn note_wrapper(&self, launch: &str, pid: Option<u32>) {
        self.peers.note_wrapper(launch, pid);
    }

    pub(super) fn end_session(&self, session: &SessionId) {
        lock(&self.sessions).remove(session);
    }

    fn http(&self) -> Result<&Http> {
        if let Some(http) = self.http.get() {
            return Ok(http);
        }
        Ok(self.http.get_or_init({
            let http = Http::new()?;
            || http
        }))
    }

    async fn use_vault<T: Send + 'static>(
        &self,
        dir: &Path,
        action: impl FnOnce(&vault::Vault, &Path) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let vault = self.vault.clone();
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || action(&vault, &dir)).await?
    }

    async fn accounts(&self, dir: &Path) -> Result<Vec<Account>> {
        self.use_vault(dir, vault::Vault::accounts).await
    }

    fn cached(&self, account: &Account) -> CachedToken {
        lock(&self.tokens).entry(account.id()).or_default().clone()
    }

    fn start_flow(&self, flow: oauth::Flow, url: String, code: Option<String>) -> MailReply {
        let id = oauth::nonce();
        let mut flows = lock(&self.flows);
        flows.retain(|_, flow| flow.expires > Instant::now());
        // Only one interactive setup at a time. Dropping the previous attempt
        // closes its loopback listener without retaining abandoned secrets.
        flows.clear();
        flows.insert(id.clone(), flow);
        MailReply::Authorize {
            flow: id,
            url,
            code,
        }
    }

    async fn finish_flow(&self, dir: &Path, id: &str) -> Result<MailReply> {
        let flow = lock(&self.flows)
            .remove(id)
            .context("mail sign-in is no longer pending")?;
        let http = self.http()?;
        let (provider, address, credentials, token) = flow.complete(http).await?;
        let address = match address {
            Some(address) => {
                let mut url = http.url(provider, &["me", "mailFolders", "inbox"])?;
                url.query_pairs_mut().append_pair("$select", "id");
                mailbox_json(http.get(provider, &url, &token).await?).await?;
                address
            }
            None => {
                let mut url = http.url(provider, &["users", "me", "profile"])?;
                url.query_pairs_mut().append_pair("fields", "emailAddress");
                let profile = mailbox_json(http.get(provider, &url, &token).await?).await?;
                account_address(string(&profile["emailAddress"]))?
            }
        };
        let account = Account { provider, address };
        let mut cached = self.cached(&account).lock_owned().await;
        let saved = account.clone();
        self.use_vault(dir, move |vault, dir| {
            vault.save_credentials(dir, saved, credentials)?;
            *cached = Some(token);
            Ok(())
        })
        .await?;
        Ok(MailReply::Added { account })
    }

    async fn run(
        &self,
        dir: PathBuf,
        request: MailRequest,
        ports: &crate::api::preview::Ports,
    ) -> Result<Response> {
        let reply = match request {
            MailRequest::AddGmail {
                client_id,
                client_secret,
            } => {
                self.vault.ensure_supported()?;
                let (flow, url) =
                    oauth::Flow::gmail(self.http()?, client_id, client_secret.0, ports).await?;
                self.start_flow(flow, url, None)
            }
            MailRequest::AddOutlook {
                client_id,
                tenant,
                address,
            } => {
                self.vault.ensure_supported()?;
                let (flow, url, code) =
                    oauth::Flow::outlook(self.http()?, client_id, tenant, address).await?;
                self.start_flow(flow, url, Some(code))
            }
            MailRequest::FinishAdd { flow } => {
                self.vault.ensure_supported()?;
                self.finish_flow(&dir, &flow).await?
            }
            MailRequest::List => MailReply::Accounts {
                accounts: self.accounts(&dir).await?,
            },
            MailRequest::Remove { account } => {
                let account = find_account(&self.accounts(&dir).await?, &account)?.clone();
                let mut cached = self.cached(&account).lock_owned().await;
                self.use_vault(&dir, move |vault, dir| {
                    vault.remove(dir, &account)?;
                    *cached = None;
                    Ok(())
                })
                .await?;
                return Ok(Response::Ok);
            }
            MailRequest::Search {
                query,
                account,
                limit,
            } => MailReply::Search {
                messages: self.search(&dir, &query, account.as_deref(), limit).await?,
            },
            MailRequest::Read { id } => {
                let (account, id) = id
                    .rsplit_once(':')
                    .context("use the full message ID from styr mail search or styr brief")?;
                let accounts = self.accounts(&dir).await?;
                let account = find_account(&accounts, account)?;
                let mailbox = Mailbox {
                    mail: self,
                    dir: &dir,
                    account,
                };
                let message = match account.provider {
                    Provider::Gmail => mailbox.gmail_read(id).await?,
                    Provider::Outlook => mailbox.graph_read(id).await?,
                };
                MailReply::Read { message }
            }
        };
        Ok(Response::Mail { reply })
    }

    async fn search(
        &self,
        dir: &Path,
        query: &str,
        account: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MailMatch>> {
        ensure!(
            !query.trim().is_empty() && query.len() <= 8192,
            "mail search needs a query of up to 8192 bytes"
        );
        ensure!(limit > 0, "mail search limit must be at least 1");
        let limit = limit.min(SEARCH_LIMIT);
        let accounts = self.accounts(dir).await?;
        let accounts: Vec<_> = match account {
            Some(id) => vec![find_account(&accounts, id)?],
            None => accounts.iter().collect(),
        };
        let results = join_all(accounts.into_iter().map(|account| async move {
            let mailbox = Mailbox {
                mail: self,
                dir,
                account,
            };
            match account.provider {
                Provider::Gmail => mailbox.gmail_search(query, limit).await,
                Provider::Outlook => mailbox.graph_search(query, limit).await,
            }
            .with_context(|| account.id())
        }))
        .await;
        let mut messages = Vec::new();
        for result in results {
            messages.extend(result?);
        }
        messages.sort_by_key(|m| std::cmp::Reverse(m.message.received_ms));
        messages.truncate(limit);
        Ok(messages)
    }

    pub(super) async fn gather(
        &self,
        dir: &Path,
        since: i64,
        until: i64,
    ) -> (Vec<MailNeed>, Vec<String>) {
        let deadline = Instant::now() + BRIEF_TIMEOUT;
        let accounts = match timeout_at(deadline, self.accounts(dir)).await {
            Ok(Ok(accounts)) => accounts,
            _ => return (vec![], vec!["Mail accounts could not be loaded".into()]),
        };
        let results = join_all(accounts.iter().map(|account| async move {
            let mailbox = Mailbox {
                mail: self,
                dir,
                account,
            };
            let result = timeout_at(deadline, async {
                match account.provider {
                    Provider::Gmail => mailbox.gmail_brief(since, until).await,
                    Provider::Outlook => mailbox.graph_brief(since, until).await,
                }
            })
            .await;
            (account, result)
        }))
        .await;
        let mut mail = Vec::new();
        let mut warnings = Vec::new();
        for (account, result) in results {
            match result {
                Ok(Ok(found)) => mail.extend(found),
                Ok(Err(_)) => {
                    warnings.push(format!("Mail could not be checked for {}", account.id()))
                }
                Err(_) => warnings.push(format!("Mail check timed out for {}", account.id())),
            }
        }
        mail.sort_by_key(|m| std::cmp::Reverse(m.received_ms));
        mail.truncate(BRIEF_LIMIT);
        (mail, warnings)
    }
}

struct Mailbox<'a> {
    mail: &'a Mail,
    dir: &'a Path,
    account: &'a Account,
}

impl Mailbox<'_> {
    fn url(&self, segments: &[&str]) -> Result<Url> {
        self.mail.http()?.url(self.account.provider, segments)
    }

    async fn get(&self, url: Url) -> Result<Value> {
        let token = self.token(None).await?;
        let http = self.mail.http()?;
        let provider = self.account.provider;
        let mut response = http.get(provider, &url, &token).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            let token = self.token(Some(&token)).await?;
            response = http.get(provider, &url, &token).await?;
        }
        mailbox_json(response).await
    }

    async fn token(&self, stale: Option<&str>) -> Result<String> {
        let mut cached = self.mail.cached(self.account).lock_owned().await;
        if let Some(token) = cached
            .as_ref()
            .filter(|token| Some(token.as_str()) != stale)
        {
            return Ok(token.clone());
        }
        let account = self.account.clone();
        let mut creds = self
            .mail
            .use_vault(self.dir, move |vault, dir| vault.credentials(dir, &account))
            .await?;
        let tokens = oauth::refresh(self.mail.http()?, self.account.provider, &creds).await?;
        let access = tokens.access_token;
        if let Some(refresh) = tokens
            .refresh_token
            .filter(|s| !s.is_empty() && s != &creds.refresh_token)
        {
            creds.refresh_token = refresh;
            let account = self.account.clone();
            let token = access.clone();
            // Once the provider rotates credentials, commit the refresh token and
            // access cache together even if the request times out while saving.
            self.mail
                .use_vault(self.dir, move |vault, dir| {
                    vault.save_credentials(dir, account, creds)?;
                    *cached = Some(token);
                    Ok(())
                })
                .await?;
        } else {
            *cached = Some(access.clone());
        }
        Ok(access)
    }

    fn summary(
        &self,
        id: &str,
        name: &str,
        address: &str,
        subject: &str,
        received_ms: i64,
    ) -> Result<MailNeed> {
        ensure!(
            !id.is_empty()
                && id.len() <= 2048
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_graphic() && byte != b':'),
            "invalid provider message ID"
        );
        let account = self.account.id();
        Ok(MailNeed {
            id: format!("{account}:{id}"),
            account,
            from_name: line(name, 200),
            from_address: line(address, 320),
            subject: line(subject, 250),
            received_ms,
        })
    }
}

fn find_account<'a>(accounts: &'a [Account], query: &str) -> Result<&'a Account> {
    let mut matching = accounts
        .iter()
        .filter(|a| a.id().eq_ignore_ascii_case(query) || a.address.eq_ignore_ascii_case(query));
    let account = matching
        .next()
        .context("unknown mail account; see styr mail list")?;
    ensure!(
        matching.next().is_none(),
        "more than one mail account matches; use provider:address"
    );
    Ok(account)
}

fn account_address(address: &str) -> Result<String> {
    let address = address.trim();
    let (local, domain) = address
        .rsplit_once('@')
        .context("a mailbox address is required")?;
    ensure!(
        !local.is_empty()
            && !domain.is_empty()
            && !local.contains('@')
            && address.len() <= 320
            && address.chars().all(|c| !unsafe_text(c)
                && !c.is_whitespace()
                && !matches!(c, '<' | '>' | ':' | ',' | ';' | '"' | '\\')),
        "invalid mailbox address"
    );
    Ok(address.to_ascii_lowercase())
}

fn array(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn string(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn lookup_headers<'a>(headers: &'a Value, name: &'a str) -> impl Iterator<Item = &'a str> {
    array(headers)
        .iter()
        .filter(move |entry| string(&entry["name"]).eq_ignore_ascii_case(name))
        .map(|entry| string(&entry["value"]))
}

fn next_cursor(current: &mut String, value: &Value) -> Result<bool> {
    let next = string(value);
    if next.is_empty() {
        return Ok(false);
    }
    ensure!(next != current, "mail API repeated a page");
    *current = next.to_owned();
    Ok(true)
}

fn eligible(message: &MailNeed, headers: &Value, since: i64, until: i64) -> bool {
    let sender = message
        .from_address
        .split_once('@')
        .map(|(local, _)| local)
        .unwrap_or_default();
    let normalized: String = sender
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (since..=until).contains(&message.received_ms)
        && !sender.is_empty()
        && !normalized.starts_with("noreply")
        && !normalized.starts_with("donotreply")
        && lookup_headers(headers, "List-Unsubscribe").next().is_none()
        && !lookup_headers(headers, "Precedence").any(|v| v.trim().eq_ignore_ascii_case("bulk"))
}

fn unsafe_text(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn line(s: &str, limit: usize) -> String {
    s.split(|c: char| c.is_whitespace() || unsafe_text(c))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
}

fn body(s: &str) -> String {
    s.replace("\r\n", "\n")
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !unsafe_text(c))
        .take(1_000_000)
        .collect()
}

pub(super) fn team_owner(store: &Store) -> Result<Option<String>> {
    Ok(store
        .people()?
        .into_iter()
        .find(|p| p.role == Role::Owner)
        .map(|p| p.id))
}

impl Daemon {
    fn mail_origin(&self, pid: Option<u32>) -> Result<peer::Origin> {
        Ok(self.mail.peers.origin(pid, &self.agent_pids()?))
    }

    /// Processes of sessions that aren't done.
    fn agent_pids(&self) -> Result<Vec<u32>> {
        let pids = {
            let g = self.lock();
            g.store
                .sessions()?
                .into_iter()
                .filter(|r| {
                    g.trackers
                        .get(&r.id)
                        .is_none_or(|t| t.status() != styr_core::SessionStatus::Done)
                })
                .filter_map(|r| r.agent_pid)
                .collect::<Vec<_>>()
        };
        Ok(pids)
    }

    /// The caller is the machine owner: their own shell, or a terminal they
    /// opened from the app (styrd's child), with no agent in between. Mail keeps
    /// the stricter [`mail_peer_is_human`](Self::mail_peer_is_human).
    pub(super) fn caller_is_owner(&self, pid: Option<u32>) -> bool {
        let roots = {
            let g = self.lock();
            let team = g.store.team_mode().ok() == Some(super::policy::Mode::Team);
            let people = g.store.people().unwrap_or_default();
            drop(g);
            self.shells.pids_of(|owner| {
                if owner.is_empty() {
                    !team
                } else {
                    team && people
                        .iter()
                        .any(|p| p.id == owner && p.role == super::policy::Role::Owner)
                }
            })
        };
        let Ok(pids) = self.agent_pids() else {
            return false;
        };
        matches!(self.mail.peers.origin_from(pid, &pids, &roots), peer::Origin::Human)
    }

    pub(super) fn mail_peer_is_human(&self, pid: Option<u32>) -> bool {
        matches!(self.mail_origin(pid), Ok(peer::Origin::Human))
    }

    pub(super) async fn handle_mail(
        self: &Arc<Self>,
        pid: Option<u32>,
        launch_id: Option<String>,
        request: MailRequest,
    ) -> Result<Response> {
        let reads_mail = matches!(
            request,
            MailRequest::Search { .. } | MailRequest::Read { .. }
        );
        let binding = match self.mail_origin(pid)? {
            peer::Origin::Human => {
                let dir = self
                    .data_dir()
                    .context("mail data directory is unavailable")?;
                return if reads_mail {
                    timeout(QUERY_TIMEOUT, self.mail.run(dir, request, &self.preview.ports))
                        .await
                        .context("mail query timed out")?
                } else {
                    self.mail.run(dir, request, &self.preview.ports).await
                };
            }
            peer::Origin::Agent(bound) => {
                ensure!(
                    reads_mail,
                    "run mail account management from the machine owner's shell"
                );
                let launch = launch_id.context("mail caller could not be linked to a launch; run this from your own terminal, or from a shared session")?;
                bound.filter(|binding| binding.launch == launch)
                    .context("mail caller does not belong to this launch; run this from your own terminal, or from a shared session")?
            }
        };
        let session = self
            .session_of_launch(&binding.launch)
            .context("mail needs a shared Styrman agent session")?;
        let native = self
            .lock()
            .store
            .session(&session.id)?
            .context("mail session disappeared")?
            .native;
        let account_hint = match &request {
            MailRequest::Search { account, .. } => account.clone(),
            _ => None,
        };
        let result = self
            .agent_mail(&session.id, &native, &binding, request)
            .await;
        // A successful search has already validated the account selector. Never
        // put the query, headers, bodies or unvalidated caller input in history.
        let audit = mail_audit(&result, account_hint.as_deref());
        self.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::Notice {
                level: Level::Info,
                text: audit,
            }],
        )?;
        result
    }

    async fn agent_mail(
        self: &Arc<Self>,
        session: &SessionId,
        native: &NativeSessionRef,
        binding: &peer::Binding,
        request: MailRequest,
    ) -> Result<Response> {
        let launch = binding.launch.as_str();
        let owner = self.mail_caller(session, launch)?;
        let access = {
            let g = self.lock();
            ensure!(
                g.trackers
                    .get(session)
                    .is_some_and(|t| t.status() != styr_core::SessionStatus::Done),
                "mail requires an active shared session"
            );
            lock(&self.mail.sessions)
                .entry(session.clone())
                .or_default()
                .clone()
        };
        access.count(Instant::now())?;
        let scope = (binding.clone(), owner.clone());
        let mut approval = access.approval.lock().await;
        ensure!(
            approval
                .denied_until
                .is_none_or(|until| Instant::now() >= until),
            "mail access was denied; try again after the 10-minute cooldown"
        );
        ensure!(
            self.mail.peers.still_bound(binding) && self.mail_caller(session, launch)? == owner,
            "mail session access changed"
        );
        if approval.grant.as_ref() != Some(&scope) {
            if !self.mail_approve(session, native, owner.as_deref()).await? {
                approval.denied_until = Some(Instant::now() + DENY_COOLDOWN);
                bail!("mail access was denied for 10 minutes");
            }
            ensure!(
                self.mail.peers.still_bound(binding) && self.mail_caller(session, launch)? == owner,
                "mail session access changed"
            );
            approval.grant = Some(scope);
        }
        drop(approval);
        let dir = self
            .data_dir()
            .context("mail data directory is unavailable")?;
        let mut response = timeout(
            QUERY_TIMEOUT,
            self.mail.run(dir, request, &self.preview.ports),
        )
        .await
        .context("mail query timed out")??;
        ensure!(
            self.mail.peers.still_bound(binding) && self.mail_caller(session, launch)? == owner,
            "mail session access changed"
        );
        frame_mail(&mut response);
        Ok(response)
    }

    fn mail_caller(&self, session: &SessionId, launch: &str) -> Result<Option<String>> {
        ensure!(
            self.session_of_launch(launch)
                .is_some_and(|s| s.id == *session && s.status != styr_core::SessionStatus::Done),
            "mail requires an active shared session"
        );
        let mut ancestor = session.clone();
        let mut seen = HashSet::new();
        let g = self.lock();
        loop {
            let rec = g
                .store
                .session(&ancestor)?
                .context("mail session disappeared")?;
            let job_tree = rec.cwd.as_ref().is_some_and(|cwd| {
                cwd.components()
                    .any(|part| part.as_os_str() == "styrman-jobs")
            });
            let night_branch = g
                .store
                .session_branch(&ancestor)?
                .is_some_and(|branch| branch.info.branch.starts_with("night/"));
            ensure!(
                !(job_tree
                    || night_branch
                    || self.explore.session(&ancestor).is_some()
                    || g.store.job_run_for_session(ancestor.as_str())?.is_some()),
                "mail is unavailable in unattended jobs and nights"
            );
            ensure!(
                seen.insert(ancestor.clone()),
                "could not verify mail session ancestry"
            );
            let Some(parent) = g
                .store
                .meta(&format!("{}{ancestor}", crate::peers::HELPER_OF_KEY))?
            else {
                break;
            };
            ancestor = SessionId::from(parent.as_str());
        }
        if g.store.team_mode()? == Mode::Personal {
            return Ok(None);
        }
        let owner =
            team_owner(&g.store)?.context("the Mac owner must be configured in team mode")?;
        ensure!(
            g.store.session_started_by(session)?.as_deref() == Some(owner.as_str()),
            "only the Mac owner's sessions can access mail"
        );
        Ok(Some(owner))
    }

    async fn mail_approve(
        self: &Arc<Self>,
        session: &SessionId,
        native: &NativeSessionRef,
        owner: Option<&str>,
    ) -> Result<bool> {
        let request = RequestId::generate();
        let options = vec![
            PermissionOption {
                id: "allow".into(),
                kind: OptionKind::AllowOnce,
                label: "Allow read-only mail for this session".into(),
            },
            PermissionOption {
                id: "deny".into(),
                kind: OptionKind::RejectOnce,
                label: "Deny".into(),
            },
        ];
        let wait = self.wait_for_permission(
            session.clone(),
            native.clone(),
            request.clone(),
            options.clone(),
            APPROVAL_WAIT,
        );
        tokio::pin!(wait);
        // Register with the broker before the phone can see and answer the card.
        assert!(futures_util::poll!(&mut wait).is_pending());
        let (_, seqs) = self.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![EventKind::PermissionRequested {
                request: request.clone(),
                call: None,
                tool: ToolInfo {
                    name: APPROVAL_TOOL.into(),
                    kind: ToolKind::Read,
                    title: "Read-only access to your mail for this session".into(),
                    input: Value::Null,
                    locations: vec![],
                },
                reason: None,
                options,
                expires_at_ms: Some(super::now_ms() + APPROVAL_WAIT.as_millis() as i64),
            }],
        )?;
        match wait.await {
            PermissionOutcome::Selected {
                kind: OptionKind::AllowOnce,
                ..
            } => {}
            PermissionOutcome::Selected {
                kind: OptionKind::RejectOnce,
                ..
            } => return Ok(false),
            _ => bail!("mail access needs approval on the Mac owner's phone"),
        }
        let mut cursor = *seqs.last().context("mail approval was not recorded")?;
        loop {
            let events = self.events(session, cursor, 128)?;
            for event in &events {
                if let EventKind::PermissionResolved {
                    request: resolved,
                    by: Resolver::Phone(device),
                    ..
                } = &event.kind
                    && *resolved == request
                {
                    let g = self.lock();
                    let actor = g.store.active_phone_person(device.as_str())?;
                    let allowed = match owner {
                        None => actor.is_some(),
                        Some(owner) => {
                            actor
                                .flatten()
                                .is_some_and(|p| p.id == owner && p.role == Role::Owner)
                                && !g.store.reauth_required(device.as_str())?
                        }
                    };
                    ensure!(allowed, "mail access needs the Mac owner's approval");
                    return Ok(true);
                }
            }
            let Some(event) = events.last() else { break };
            cursor = event.seq;
        }
        bail!("mail access needs the Mac owner's approval");
    }
}

fn frame_mail(response: &mut Response) {
    fn headers(message: &mut MailNeed) {
        message.subject = text::frame(&message.subject);
        message.from_name = text::frame(&message.from_name);
        message.from_address = text::frame(&message.from_address);
    }

    match response {
        Response::Mail {
            reply: MailReply::Read { message },
        } => {
            headers(&mut message.message);
            message.body = text::frame(&message.body);
            for name in &mut message.attachments {
                *name = text::frame(name);
            }
        }
        Response::Mail {
            reply: MailReply::Search { messages },
        } => {
            for message in messages {
                headers(&mut message.message);
                message.snippet = text::frame(&message.snippet);
            }
        }
        _ => {}
    }
}

fn mail_audit(result: &Result<Response>, account_hint: Option<&str>) -> String {
    match result {
        Ok(Response::Mail {
            reply: MailReply::Read { message },
        }) => {
            format!("read mail: 1 message from {}", message.message.account)
        }
        Ok(Response::Mail {
            reply: MailReply::Search { messages },
        }) => {
            let account = account_hint.unwrap_or("all connected accounts");
            format!("read mail: search on {account}, {} results", messages.len())
        }
        _ => "read mail: request refused or failed".into(),
    }
}

#[cfg(test)]
#[path = "mail/tests.rs"]
mod tests;
