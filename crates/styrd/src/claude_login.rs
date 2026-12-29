//! Before Styrman starts a Claude session: is Claude signed in with an API key?
//! That pays per token, so on a Mac that recently used the subscription such a
//! start is refused unless the owner asks for it.
//!
//! Only a recognised API-key sign-in is refused. Signed out, Bedrock, Vertex,
//! OAuth tokens, unknown values and a status that can't be read (no `claude`
//! found, too slow) let the session start as it always has.

use super::Daemon;
use super::tokens::{LOGIN_RECENT_MS, LOGIN_SEEN_KEY};
use anyhow::{Result, bail};
use std::cell::Cell;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use styr_core::ids::AgentKind;

const CACHE: Duration = Duration::from_secs(60);
const TIMEOUT: Duration = Duration::from_secs(3);

/// What `claude auth status` printed, or `None` if it couldn't be run in time.
type Probe = Box<dyn Fn() -> Option<String> + Send + Sync>;

/// An API-key sign-in, in the words of `claude auth status`.
#[derive(Debug, Clone, PartialEq)]
struct ApiKey {
    method: &'static str,
    /// `apiKeySource`: where the key comes from (never the key itself).
    source: Option<String>,
}

#[derive(Default)]
pub(super) struct Gate {
    /// Replaces running `claude` (tests).
    probe: OnceLock<Probe>,
    /// When it was last asked, and the API key it found, if any.
    cache: Mutex<Option<(Instant, Option<ApiKey>)>>,
}

/// Who asked for the launch in progress. The default is anything that isn't a
/// session start someone asked for (a job, a retry): no override to offer.
#[derive(Debug, Clone, Copy, Default)]
struct Asked {
    /// The owner said to bill the API account.
    allow: bool,
    /// Not an agent, so the override is worth naming.
    by_owner: bool,
}

thread_local! {
    static ASKED: Cell<Asked> = const { Cell::new(Asked { allow: false, by_owner: false }) };
}

/// Run a synchronous session start. `allow` must already be the owner's own
/// word: the entry points drop it for anyone else.
pub(crate) fn asked<T>(allow: bool, by_owner: bool, f: impl FnOnce() -> T) -> T {
    struct Restore(Asked);
    impl Drop for Restore {
        fn drop(&mut self) {
            ASKED.set(self.0);
        }
    }
    let _restore = Restore(ASKED.replace(Asked { allow, by_owner }));
    f()
}

/// The API key Claude is signed in with; `None` for anything else.
fn api_key(status: &str) -> Option<ApiKey> {
    let v: serde_json::Value = serde_json::from_str(status.trim()).ok()?;
    let other_provider = v["apiProvider"].as_str().is_some_and(|p| p != "firstParty");
    if !v["loggedIn"].as_bool()? || other_provider {
        return None;
    }
    // `api_key` covers both ANTHROPIC_API_KEY and a Console `/login`.
    let method = match v["authMethod"].as_str()? {
        "api_key" => "api_key",
        "api_key_helper" => "api_key_helper",
        _ => return None,
    };
    let source = v["apiKeySource"]
        .as_str()
        .map(|s| s.chars().take(60).collect());
    Some(ApiKey { method, source })
}

fn refusal(key: &ApiKey, by_owner: bool) -> String {
    let source = key
        .source
        .as_ref()
        .map(|s| format!(", apiKeySource \"{s}\""))
        .unwrap_or_default();
    let way_out = if by_owner {
        "Run `claude /login` or start anyway with `styr new --allow-api-billing`."
    } else {
        "Run `claude /login`; only the owner can start it anyway."
    };
    format!(
        "Claude on this Mac is signed in with an API key, not your subscription \
         (`claude auth status` says authMethod \"{}\"{source}). {way_out}",
        key.method
    )
}

/// The `claude` on this machine, past Styrman's own shim.
fn claude_bin() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let shims = home.as_ref().map(|h| h.join(".styrman/bin"));
    if let Some(h) = &home {
        dirs.extend([h.join(".local/bin"), h.join(".claude/local")]);
    }
    dirs.extend(["/opt/homebrew/bin".into(), "/usr/local/bin".into()]);
    dirs.into_iter()
        .filter(|d| Some(d) != shims.as_ref())
        .map(|d| d.join("claude"))
        .find(|p| p.is_file())
}

/// `command`'s output, or `None` if it takes longer than `timeout`. The exit
/// status doesn't matter: a signed-out `claude` still prints its status.
fn output_within(mut command: Command, timeout: Duration) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    // Not joined: something the command started may keep the pipe open.
    std::thread::spawn(move || {
        let mut text = String::new();
        if stdout.read_to_string(&mut text).is_ok() {
            let _ = tx.send(text);
        }
    });
    let text = rx.recv_timeout(timeout).ok();
    let _ = child.kill();
    let _ = child.wait();
    text
}

fn run_claude() -> Option<String> {
    let mut command = Command::new(claude_bin()?);
    command.args(["auth", "status"]);
    if let Some(home) = std::env::var_os("HOME") {
        command.current_dir(home);
    }
    output_within(command, TIMEOUT)
}

#[cfg(test)]
impl Daemon {
    /// What `claude auth status` will say, after a subscription request just now.
    pub(crate) fn fake_claude_status(&self, status: &'static str) {
        let probe: Probe = Box::new(move || Some(status.into()));
        assert!(self.claude_login.probe.set(probe).is_ok());
        let now = styr_core::event::now_ms().to_string();
        self.lock().store.set_meta(LOGIN_SEEN_KEY, &now).unwrap();
    }
}

impl Daemon {
    /// Refuse to start Claude on an API key nobody asked to pay with. Quiet (and
    /// `claude` isn't run) unless this daemon has seen a subscription request in
    /// the last 30 days.
    pub(crate) fn admit_claude_login(&self, agent: AgentKind) -> Result<()> {
        let asked = ASKED.get();
        if agent != AgentKind::Claude || asked.allow {
            return Ok(());
        }
        let seen = self.lock().store.meta(LOGIN_SEEN_KEY)?;
        if seen
            .and_then(|v| v.parse::<i64>().ok())
            .is_none_or(|seen| styr_core::event::now_ms() - seen > LOGIN_RECENT_MS)
        {
            return Ok(());
        }
        if let Some(key) = self.claude_api_key() {
            bail!(refusal(&key, asked.by_owner));
        }
        Ok(())
    }

    fn claude_api_key(&self) -> Option<ApiKey> {
        // Held while asking, so starts at the same moment ask once.
        let mut cache = self
            .claude_login
            .cache
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some((at, key)) = &*cache
            && at.elapsed() < CACHE
        {
            return key.clone();
        }
        let status = match self.claude_login.probe.get() {
            Some(probe) => probe(),
            None if self.never_runs_claude() => None,
            None => run_claude(),
        };
        let key = status.as_deref().and_then(api_key);
        *cache = Some((Instant::now(), key.clone()));
        key
    }

    /// Tests, and daemons that start no real agent, never run `claude`.
    fn never_runs_claude(&self) -> bool {
        #[cfg(feature = "testkit")]
        if self.lead_test_terminal.get().is_some() {
            return true;
        }
        cfg!(test) || crate::launcher::launches_off()
    }
}

#[cfg(test)]
mod tests {
    use super::super::usage_queue::SessionLaunch;
    use super::*;
    use crate::store::Store;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use styr_core::budget::{AgentBudget, Budget};

    /// Subscription, signed out, other providers, tokens, unknown and unreadable.
    const STARTS: [&str; 10] = [
        r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}"#,
        r#"{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty"}"#,
        r#"{"loggedIn":true,"authMethod":"third_party","apiProvider":"bedrock"}"#,
        r#"{"loggedIn":true,"authMethod":"third_party","apiProvider":"vertex"}"#,
        r#"{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"firstParty"}"#,
        r#"{"loggedIn":true,"authMethod":"something_new","apiProvider":"firstParty"}"#,
        r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"gateway"}"#,
        r#"{"loggedIn":true}"#,
        "Not logged in",
        "",
    ];
    const CONSOLE: &str = r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty","apiKeySource":"/login managed key"}"#;

    /// A daemon whose `claude auth status` prints `status`, and how often it ran.
    fn daemon(status: Option<&'static str>) -> (Arc<Daemon>, Arc<AtomicUsize>) {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let runs = Arc::new(AtomicUsize::new(0));
        let count = runs.clone();
        let probe: Probe = Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            status.map(str::to_owned)
        });
        assert!(d.claude_login.probe.set(probe).is_ok());
        (d, runs)
    }

    fn seen_login(d: &Daemon, ms_ago: i64) {
        let at = styr_core::event::now_ms() - ms_ago;
        d.lock()
            .store
            .set_meta(LOGIN_SEEN_KEY, &at.to_string())
            .unwrap();
    }

    #[test]
    fn only_an_api_key_sign_in_is_recognised() {
        assert_eq!(
            api_key(CONSOLE),
            Some(ApiKey {
                method: "api_key",
                source: Some("/login managed key".into()),
            })
        );
        assert_eq!(
            api_key(r#"{"loggedIn":true,"authMethod":"api_key_helper"}"#),
            Some(ApiKey {
                method: "api_key_helper",
                source: None,
            })
        );
        for other in STARTS {
            assert_eq!(api_key(other), None, "{other}");
        }
    }

    #[test]
    fn the_refusal_says_what_was_seen_and_names_the_flag_to_the_owner_only() {
        let key = api_key(CONSOLE).unwrap();
        for by_owner in [true, false] {
            let text = refusal(&key, by_owner);
            assert!(text.contains(r#"authMethod "api_key""#), "{text}");
            assert!(
                text.contains(r#"apiKeySource "/login managed key""#),
                "{text}"
            );
            assert_eq!(text.contains("--allow-api-billing"), by_owner, "{text}");
            assert_eq!(text.contains("only the owner"), !by_owner, "{text}");
        }
    }

    #[tokio::test]
    async fn refuses_an_api_account_after_a_recent_subscription_login() {
        let (d, _) = daemon(Some(CONSOLE));
        seen_login(&d, 0);
        let error = d.admit_claude_login(AgentKind::Claude).unwrap_err();
        assert!(error.to_string().contains("with an API key"), "{error}");
        // A start nobody asked for by hand has no override to offer.
        assert!(!error.to_string().contains("--allow-api-billing"));
        // The override, only for as long as it is in force.
        asked(true, true, || d.admit_claude_login(AgentKind::Claude)).unwrap();
        assert!(d.admit_claude_login(AgentKind::Claude).is_err());
        d.admit_claude_login(AgentKind::Codex).unwrap();
    }

    #[tokio::test]
    async fn without_a_recent_subscription_login_claude_is_not_asked() {
        let (d, runs) = daemon(Some(CONSOLE));
        d.admit_claude_login(AgentKind::Claude).unwrap();
        seen_login(&d, LOGIN_RECENT_MS + 60_000);
        d.admit_claude_login(AgentKind::Claude).unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn anything_but_an_api_key_starts() {
        for status in STARTS.map(Some).into_iter().chain([None]) {
            let (d, runs) = daemon(status);
            seen_login(&d, 0);
            d.admit_claude_login(AgentKind::Claude).unwrap();
            assert_eq!(runs.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn the_status_is_kept_for_a_minute() {
        let (d, runs) = daemon(Some(CONSOLE));
        seen_login(&d, 0);
        assert!(d.admit_claude_login(AgentKind::Claude).is_err());
        assert!(d.admit_claude_login(AgentKind::Claude).is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        let old = Instant::now().checked_sub(CACHE).unwrap();
        d.claude_login.cache.lock().unwrap().as_mut().unwrap().0 = old;
        assert!(d.admit_claude_login(AgentKind::Claude).is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_refused_start_leaves_nothing_behind() {
        let (d, _) = daemon(Some(CONSOLE));
        seen_login(&d, 0);
        let error = d
            .launch_at(
                AgentKind::Claude,
                Path::new(env!("CARGO_MANIFEST_DIR")).into(),
                Some("fix it".into()),
                "phone".into(),
                None,
                None,
                None,
                |_, _, _, _, _| panic!("must not open a terminal"),
            )
            .unwrap_err();
        assert!(error.to_string().contains("with an API key"), "{error}");
        assert!(d.summaries(true).unwrap().is_empty());
    }

    /// The path of New session, `styr new` and helpers, at once or from the queue.
    #[tokio::test]
    async fn a_session_start_carries_its_override_to_the_launcher() {
        let (d, _) = daemon(Some(CONSOLE));
        seen_login(&d, 0);
        d.budget.lock().unwrap().fixture = Some(Budget {
            at_ms: styr_core::event::now_ms(),
            agents: vec![AgentBudget::new("claude")],
        });
        let mut launch = super::super::context_packs::pack_launch(
            AgentKind::Claude,
            Path::new(env!("CARGO_MANIFEST_DIR")),
            "real task",
        );
        launch.detached = false;
        launch.include_handoffs = true;
        let error = d
            .launch_usage_session_with(launch.clone(), None, |_, _, _, _, _| {
                panic!("must not reach the launcher")
            })
            .unwrap_err();
        assert!(error.to_string().contains("--allow-api-billing"), "{error}");
        launch.allow_api_billing = true;
        // A queued start keeps the override across a restart.
        let launch: SessionLaunch =
            serde_json::from_value(serde_json::to_value(&launch).unwrap()).unwrap();
        d.launch_usage_session_with(launch, None, |agent, _, _, _, _| {
            d.admit_claude_login(agent)?;
            Ok("fake-session".into())
        })
        .unwrap();
        assert!(d.admit_claude_login(AgentKind::Claude).is_err());
    }

    #[test]
    fn a_slow_status_command_is_given_up_on() {
        let mut quick = Command::new("/bin/sh");
        quick.args(["-c", "echo '{}'; exit 1"]);
        assert_eq!(
            output_within(quick, Duration::from_secs(5)).as_deref(),
            Some("{}\n")
        );
        let mut slow = Command::new("/bin/sh");
        slow.args(["-c", "exec sleep 30"]);
        let started = Instant::now();
        assert_eq!(output_within(slow, Duration::from_millis(100)), None);
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
