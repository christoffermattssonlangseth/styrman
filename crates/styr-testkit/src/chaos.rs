//! The fake daemon's chaos mode, for the app's crash rehearsal.
//!
//! A real in-process `styrd` ([`TestDaemon`], its own home folder) that the app
//! pairs with, while this:
//!
//! - streams a recorded Claude session (`fixtures/chaos-claude-session.jsonl`,
//!   hooks as Claude Code sends them) into one big session, turn after turn,
//!   fast, with the recorded permission request in every turn;
//! - keeps a few small side sessions going, ends some and deletes others in the
//!   middle of the stream;
//! - drops every phone connection now and then by restarting the daemon on the
//!   same port and database, so the app reconnects and catches up.
//!
//! Everything it chooses comes from one seed ([`Rng`]), printed at the start, so
//! a failing run can be replayed. The app pairs through a link this writes on
//! request: create `pair-<name>` in the control folder and `link-<name>` appears
//! (a `styrman://pair` link for `STYR_AUTOPAIR`); no restart happens for a minute
//! after, so the code isn't lost before the app redeems it.

use crate::TestDaemon;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use styr_core::adapter::RawHook;
use styr_core::ids::{AgentKind, NativeSessionRef};
use styr_core::ipc::{Client, Request, Response};

/// The recorded session (Claude Code 2.1, tools and a permission request).
const RECORDING: &str = include_str!("../fixtures/chaos-claude-session.jsonl");

/// The longest a restart waits for the app to pair with a link that was handed
/// out. Normally the wait ends sooner: when the app says it has paired (its flag
/// file, see [`Hold`]). The cap only ends a run whose app never pairs.
const PAIRING_CAP: Duration = Duration::from_secs(300);

/// A pairing link is out: restarts wait until `paired` exists or `cap` has passed.
#[derive(Debug, Clone)]
struct Hold {
    cap: Instant,
    paired: PathBuf,
}

/// Whether a restart must wait now. Ends the hold once the app has paired or the cap
/// has passed.
fn restart_held(hold: &mut Option<Hold>, now: Instant) -> bool {
    let Some(h) = hold else {
        return false;
    };
    if h.paired.exists() || now >= h.cap {
        *hold = None;
        return false;
    }
    true
}

/// splitmix64: small, fast and the same on every machine, so a seed replays.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// In `0..n` (0 when `n` is 0).
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next_u64() % n }
    }

    /// In `lo..=hi`.
    pub fn between(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi.saturating_sub(lo) + 1)
    }
}

/// How hard the chaos is.
#[derive(Debug, Clone)]
pub struct ChaosConfig {
    pub seed: u64,
    /// Pause between two hooks of the stream.
    pub hook_pause: Duration,
    /// Turns streamed between two chaos events, at most.
    pub burst_turns: u64,
    /// Side sessions kept going beside the big one.
    pub side_sessions: usize,
    /// A restart (every phone dropped) is one chaos event in this many.
    pub drop_one_in: u64,
}

impl ChaosConfig {
    pub fn new(seed: u64) -> Self {
        Self {
            seed,
            hook_pause: Duration::from_millis(15),
            burst_turns: 12,
            side_sessions: 3,
            drop_one_in: 4,
        }
    }
}

/// One thing the chaos does next. The same seed makes the same list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Stream `turns` recorded turns into the big session (`None`) or a side one.
    Turns { side: Option<usize>, turns: u64 },
    /// Restart the daemon: every connection drops, the app catches up after.
    DropConnections,
    /// Delete a side session and its history, then start a new one in its place.
    DeleteSide(usize),
    /// End a side session (it stays, done).
    EndSide(usize),
}

/// The next `n` steps for `config`, without running them (for replaying a seed).
pub fn plan(config: &ChaosConfig, n: usize) -> Vec<Step> {
    let mut rng = Rng::new(config.seed);
    (0..n).map(|_| next_step(config, &mut rng)).collect()
}

fn next_step(config: &ChaosConfig, rng: &mut Rng) -> Step {
    let sides = config.side_sessions as u64;
    match rng.below(10) {
        0 if sides > 0 => Step::DeleteSide(rng.below(sides) as usize),
        1 if sides > 0 => Step::EndSide(rng.below(sides) as usize),
        2 if rng.below(config.drop_one_in.max(1)) == 0 => Step::DropConnections,
        3 | 4 if sides > 0 => Step::Turns {
            side: Some(rng.below(sides) as usize),
            turns: rng.between(1, 3),
        },
        _ => Step::Turns {
            side: None,
            turns: rng.between(1, config.burst_turns.max(1)),
        },
    }
}

/// The recorded session, split into its start, one turn and its end.
#[derive(Debug, Clone)]
pub struct Recording {
    start: Vec<(String, Value)>,
    turn: Vec<(String, Value)>,
    end: Vec<(String, Value)>,
}

impl Recording {
    pub fn load() -> Self {
        Self::parse(RECORDING)
    }

    pub fn parse(text: &str) -> Self {
        let mut out = Self {
            start: vec![],
            turn: vec![],
            end: vec![],
        };
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let v: Value = serde_json::from_str(line).expect("recorded hook");
            let event = v["event"].as_str().expect("event").to_owned();
            let hook = (event.clone(), v["payload"].clone());
            match event.as_str() {
                "SessionStart" => out.start.push(hook),
                "SessionEnd" => out.end.push(hook),
                _ => out.turn.push(hook),
            }
        }
        assert!(!out.turn.is_empty(), "the recording has no turn");
        out
    }

    /// Hooks per turn.
    pub fn turn_len(&self) -> usize {
        self.turn.len()
    }

    pub fn start_hooks(&self, session: &str, home: &Path) -> Vec<(String, Value)> {
        self.start
            .iter()
            .map(|(e, p)| (e.clone(), rewrite(p, session, home, None)))
            .collect()
    }

    /// Turn `n` of `session`: its own prompt, tool and prompt ids.
    pub fn turn_hooks(&self, session: &str, home: &Path, n: u64) -> Vec<(String, Value)> {
        self.turn
            .iter()
            .map(|(e, p)| (e.clone(), rewrite(p, session, home, Some(n))))
            .collect()
    }

    pub fn end_hooks(&self, session: &str, home: &Path) -> Vec<(String, Value)> {
        self.end
            .iter()
            .map(|(e, p)| (e.clone(), rewrite(p, session, home, None)))
            .collect()
    }
}

fn rewrite(payload: &Value, session: &str, home: &Path, turn: Option<u64>) -> Value {
    let mut p = payload.clone();
    let Some(o) = p.as_object_mut() else {
        return p;
    };
    o.insert("session_id".into(), session.into());
    // Nowhere real: nothing is read from the owner's ~/.claude.
    let transcript = home.join("transcripts").join(format!("{session}.jsonl"));
    o.insert(
        "transcript_path".into(),
        transcript.to_string_lossy().into_owned().into(),
    );
    if let Some(n) = turn {
        for key in ["prompt_id", "tool_use_id"] {
            if let Some(id) = o.get(key).and_then(Value::as_str) {
                let id = format!("{id}-{n}");
                o.insert(key.into(), id.into());
            }
        }
        if let Some(text) = o.get("prompt").and_then(Value::as_str) {
            let text = format!("{text} (turn {n})");
            o.insert("prompt".into(), text.into());
        }
        if let Some(text) = o.get("last_assistant_message").and_then(Value::as_str) {
            let text = format!("Turn {n}: {text}");
            o.insert("last_assistant_message".into(), text.into());
        }
    }
    p
}

/// What a run did, for the log and the tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ChaosReport {
    pub turns: u64,
    pub hooks: u64,
    pub drops: u64,
    pub deleted: u64,
    pub ended: u64,
    pub links: Vec<String>,
}

/// A chaos run against `daemon` (started with
/// [`TestDaemon::start_as_owner_on_port`]).
pub struct Chaos {
    pub config: ChaosConfig,
    recording: Recording,
    rng: Rng,
    /// `pair-<name>` requests here are answered with `link-<name>`.
    control: Option<PathBuf>,
    big: String,
    big_turns: u64,
    sides: Vec<Side>,
    side_count: u64,
    hold: Option<Hold>,
    pub report: ChaosReport,
}

#[derive(Debug, Clone)]
struct Side {
    id: String,
    turns: u64,
    ended: bool,
}

impl Chaos {
    pub fn new(config: ChaosConfig, control: Option<PathBuf>) -> Self {
        let rng = Rng::new(config.seed);
        Self {
            big: format!("chaos-big-{}", config.seed),
            config,
            recording: Recording::load(),
            rng,
            control,
            big_turns: 0,
            sides: vec![],
            side_count: 0,
            hold: None,
            report: ChaosReport::default(),
        }
    }

    /// The big session's native id.
    pub fn big_session(&self) -> &str {
        &self.big
    }

    /// Side sessions' native ids, in their slots.
    pub fn side_sessions(&self) -> Vec<String> {
        self.sides.iter().map(|s| s.id.clone()).collect()
    }

    /// Start the big session and the side ones.
    pub fn begin(&mut self, daemon: &TestDaemon) {
        let big = self.big.clone();
        self.start_session(daemon, &big);
        for _ in 0..self.config.side_sessions {
            let side = self.new_side(daemon);
            self.sides.push(side);
        }
    }

    /// Make the big session the Lead with two work items on the side sessions, so
    /// the app shows its Lead row and Work list (a short restart: the role is only
    /// set when a lead is launched, work items when a lead starts helpers).
    pub fn make_lead(&self, daemon: &mut TestDaemon) {
        let Some(id) = daemon.session_by_native(&self.big).map(|s| s.id.as_str().to_owned()) else {
            return;
        };
        let helpers: Vec<String> = self
            .sides
            .iter()
            .filter_map(|s| daemon.session_by_native(&s.id).map(|s| s.id.as_str().to_owned()))
            .collect();
        daemon.while_stopped(|paths| {
            if let Err(e) = styrd::mark_lead_offline(&paths.db, &id, "Lead", &helpers) {
                eprintln!("CHAOS couldn't make the big session the Lead: {e:#}");
            }
        });
    }

    /// Run steps until `deadline`.
    pub fn run_until(&mut self, daemon: &mut TestDaemon, deadline: Instant) {
        while Instant::now() < deadline {
            self.answer_pairing(daemon);
            let step = next_step(&self.config, &mut self.rng);
            self.apply(daemon, step);
        }
    }

    /// Run exactly `n` steps (tests).
    pub fn run_steps(&mut self, daemon: &mut TestDaemon, n: usize) {
        for _ in 0..n {
            self.answer_pairing(daemon);
            let step = next_step(&self.config, &mut self.rng);
            self.apply(daemon, step);
        }
    }

    pub fn apply(&mut self, daemon: &mut TestDaemon, step: Step) {
        match step {
            Step::Turns { side: None, turns } => {
                for _ in 0..turns {
                    let n = self.big_turns;
                    self.big_turns += 1;
                    let big = self.big.clone();
                    self.turn(daemon, &big, n);
                }
            }
            Step::Turns {
                side: Some(i),
                turns,
            } => {
                let Some(side) = self.sides.get(i).cloned() else {
                    return;
                };
                if side.ended {
                    return;
                }
                for k in 0..turns {
                    self.turn(daemon, &side.id, side.turns + k);
                }
                self.sides[i].turns += turns;
            }
            Step::DropConnections => {
                if restart_held(&mut self.hold, Instant::now()) {
                    return;
                }
                eprintln!("chaos: dropping every connection (restart)");
                daemon.restart();
                self.report.drops += 1;
            }
            Step::DeleteSide(i) => {
                let Some(side) = self.sides.get(i).cloned() else {
                    return;
                };
                if let Some(s) = daemon.session_by_native(&side.id) {
                    let _ = daemon
                        .client()
                        .call(&Request::ForgetSessions { ids: vec![s.id] });
                    self.report.deleted += 1;
                    eprintln!("chaos: deleted {}", side.id);
                }
                self.sides[i] = self.new_side(daemon);
            }
            Step::EndSide(i) => {
                let Some(side) = self.sides.get(i).cloned() else {
                    return;
                };
                if side.ended {
                    return;
                }
                for (event, payload) in self.recording.end_hooks(&side.id, &daemon.paths.data_dir) {
                    self.hook(daemon, &event, payload);
                }
                self.sides[i].ended = true;
                self.report.ended += 1;
            }
        }
    }

    fn new_side(&mut self, daemon: &TestDaemon) -> Side {
        self.side_count += 1;
        let id = format!("chaos-side-{}-{}", self.config.seed, self.side_count);
        self.start_session(daemon, &id);
        Side {
            id,
            turns: 0,
            ended: false,
        }
    }

    fn start_session(&mut self, daemon: &TestDaemon, id: &str) {
        for (event, payload) in self.recording.start_hooks(id, &daemon.paths.data_dir) {
            self.hook(daemon, &event, payload);
        }
        // Claude sessions are shared with the phone only once asked (`/styr`).
        let _ = daemon.client().call(&Request::SetSharing {
            native: NativeSessionRef::new(AgentKind::Claude, id),
            shared: true,
        });
    }

    fn turn(&mut self, daemon: &TestDaemon, session: &str, n: u64) {
        for (event, payload) in self
            .recording
            .turn_hooks(session, &daemon.paths.data_dir, n)
        {
            self.hook(daemon, &event, payload);
            std::thread::sleep(self.config.hook_pause);
        }
        self.report.turns += 1;
    }

    fn hook(&mut self, daemon: &TestDaemon, event: &str, payload: Value) {
        let hook = RawHook {
            agent: AgentKind::Claude,
            event: event.to_owned(),
            payload,
            launched_by_styr: false,
            agent_pid: None,
            launch_id: None,
            agent_version: Some("2.1.332".into()),
            // A permission request waits at most this long for the app.
            hook_timeout_secs: Some(4),
        };
        let request = Request::Hook { hook };
        self.report.hooks += 1;
        if event == "PermissionRequest" {
            // It waits for an answer: let it, beside the stream.
            let client = Client::new(&daemon.paths.socket).with_timeout(Some(Duration::from_secs(6)));
            std::thread::spawn(move || {
                let _ = client.call(&request);
            });
        } else {
            let _ = daemon.client().call(&request);
        }
    }

    /// Answer `pair-<name>` requests in the control folder with `link-<name>`.
    pub fn answer_pairing(&mut self, daemon: &TestDaemon) {
        let Some(dir) = self.control.clone() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(device) = name.strip_prefix("pair-") else {
                continue;
            };
            let _ = std::fs::remove_file(entry.path());
            // The app removes/creates this flag when it has paired: start without one.
            let paired = dir.join(format!("paired-{device}"));
            let _ = std::fs::remove_file(&paired);
            match pairing_link(daemon) {
                Ok(link) => {
                    let tmp = dir.join(format!(".link-{device}"));
                    if std::fs::write(&tmp, &link).is_ok() {
                        let _ = std::fs::rename(&tmp, dir.join(format!("link-{device}")));
                    }
                    eprintln!("chaos: pairing link for {device}");
                    self.report.links.push(link);
                    self.hold = Some(Hold {
                        cap: Instant::now() + PAIRING_CAP,
                        paired,
                    });
                }
                Err(e) => eprintln!("chaos: no pairing link for {device}: {e:#}"),
            }
        }
    }
}

/// A `styrman://pair` link to `daemon`'s loopback listener.
pub fn pairing_link(daemon: &TestDaemon) -> anyhow::Result<String> {
    let Response::Pairing { code, urls, .. } = daemon.client().call(&Request::CreatePairing)?
    else {
        anyhow::bail!("unexpected pairing reply");
    };
    let ws = urls
        .iter()
        .find(|u| u.contains("127.0.0.1"))
        .ok_or_else(|| anyhow::anyhow!("no loopback listener"))?;
    Ok(format!(
        "styrman://pair?url={}&code={}&name=Chaos",
        query(ws),
        query(&code)
    ))
}

fn query(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_restart_waits_for_the_app_to_pair_up_to_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let paired = dir.path().join("paired-iphone");
        let now = Instant::now();
        let mut hold = Some(Hold {
            cap: now + PAIRING_CAP,
            paired: paired.clone(),
        });
        // Not paired yet, long after the old 60 s timer would have ended: still held.
        assert!(restart_held(&mut hold, now + Duration::from_secs(200)));
        std::fs::write(&paired, "").unwrap();
        assert!(!restart_held(&mut hold, now + Duration::from_secs(201)));
        assert!(hold.is_none());

        // An app that never pairs: the cap ends the hold.
        let mut capped = Some(Hold {
            cap: now + PAIRING_CAP,
            paired: dir.path().join("never"),
        });
        assert!(restart_held(&mut capped, now + Duration::from_secs(299)));
        assert!(!restart_held(&mut capped, now + PAIRING_CAP));
        assert!(capped.is_none());
    }

    #[test]
    fn a_seed_replays_the_same_plan() {
        let config = ChaosConfig::new(42);
        assert_eq!(plan(&config, 200), plan(&config, 200));
        assert_ne!(plan(&config, 200), plan(&ChaosConfig::new(43), 200));
        let steps = plan(&config, 400);
        assert!(steps.contains(&Step::DropConnections));
        assert!(steps.iter().any(|s| matches!(s, Step::DeleteSide(_))));
        assert!(steps.iter().any(|s| matches!(s, Step::EndSide(_))));
    }

    #[test]
    fn each_turn_gets_its_own_ids_and_no_real_transcript() {
        let rec = Recording::load();
        let home = Path::new("/private/tmp/chaos-home");
        let a = rec.turn_hooks("s1", home, 1);
        let b = rec.turn_hooks("s1", home, 2);
        assert_eq!(a.len(), rec.turn_len());
        let ids = |hooks: &[(String, Value)]| -> Vec<String> {
            hooks
                .iter()
                .filter_map(|(_, p)| p["tool_use_id"].as_str().map(str::to_owned))
                .collect()
        };
        assert!(!ids(&a).is_empty());
        assert!(ids(&a).iter().all(|id| !ids(&b).contains(id)));
        for (_, p) in a.iter().chain(&rec.start_hooks("s1", home)) {
            assert_eq!(p["session_id"], "s1");
            assert!(p["transcript_path"].as_str().unwrap().starts_with("/private/tmp/chaos-home"));
        }
    }

    #[test]
    fn links_are_quoted() {
        assert_eq!(query("ws://127.0.0.1:4/v1/ws"), "ws%3A%2F%2F127.0.0.1%3A4%2Fv1%2Fws");
    }
}
