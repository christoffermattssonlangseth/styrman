//! `styr builds`: a health score for every build of the app, from what the
//! daemon counted per build (connects, drops in the foreground, reconnect
//! times, missed heartbeats, crashes, failed launches; 14 days), and the verdict
//! the install script can ask for before a build becomes the known-good one.

use anyhow::Result;
use styr_core::event::now_ms;
use styrd::daemon::build_health::{self, BuildScore, Verdict};
use styrd::daemon::crashes;

#[derive(clap::Subcommand)]
pub enum BuildsCmd {
    /// Is this build healthy next to the one before it? Exits 0 healthy,
    /// 1 worse, 2 not enough data.
    Verdict {
        /// The build's commit (or the name `styr builds` shows).
        commit: String,
        /// Only on this kind of device: iphone, ipad or mac.
        #[arg(long)]
        app: Option<String>,
        /// While there is not enough data, wait up to this many minutes for
        /// the build to be used enough (for an install script, before the
        /// build becomes the known-good one: only exit 0 says healthy).
        #[arg(long, value_name = "MINUTES")]
        wait: Option<u64>,
    },
}

/// How often a waiting `verdict` looks again.
const WAIT_STEP: std::time::Duration = std::time::Duration::from_secs(15);

/// The exit code: 0, but a verdict's own (0 healthy, 1 worse, 2 not enough data).
pub fn run(action: Option<BuildsCmd>, json: bool) -> Result<i32> {
    let data = styr_core::paths::Paths::resolve().data_dir;
    let mac = crashes::mac_reports_dir(&data);
    match action {
        None => {
            let scores = build_health::scores(&data, mac.as_deref(), now_ms());
            if json {
                println!("{}", serde_json::to_string_pretty(&scores)?);
            } else if scores.is_empty() {
                println!(
                    "No app has reported its build in the last {} days.",
                    build_health::KEEP_DAYS
                );
            } else {
                for score in &scores {
                    print!("{}", lines(score));
                }
            }
            Ok(0)
        }
        Some(BuildsCmd::Verdict { commit, app, wait }) => {
            let until = now_ms() + wait.unwrap_or(0).min(24 * 60) as i64 * 60_000;
            let (verdict, why) = loop {
                let now = now_ms();
                let found =
                    build_health::verdict(&data, mac.as_deref(), &commit, app.as_deref(), now);
                if found.0 != Verdict::NotEnoughData || now >= until {
                    break found;
                }
                std::thread::sleep(
                    WAIT_STEP.min(std::time::Duration::from_millis((until - now) as u64)),
                );
            };
            if json {
                println!(
                    "{}",
                    serde_json::json!({"build": commit, "verdict": verdict, "why": why})
                );
            } else {
                println!("{commit}: {}. {why}", verdict.word());
            }
            Ok(verdict.exit_code())
        }
    }
}

fn length(ms: i64) -> String {
    let minutes = ms / 60_000;
    if minutes < 90 {
        format!("{minutes} min")
    } else {
        format!("{:.1} h", ms as f64 / 3_600_000.0)
    }
}

/// One build on one kind of device: the verdict first, then what was counted.
fn lines(s: &BuildScore) -> String {
    let flag = match s.verdict {
        Verdict::Worse => "WORSE",
        Verdict::Healthy => "healthy",
        Verdict::NotEnoughData => "not enough data",
    };
    let rate = match s.drops_per_hour {
        Some(rate) => format!("{rate:.1} drops per foreground hour"),
        None => "not in the foreground yet".to_owned(),
    };
    let reconnect = match s.reconnect_avg_ms {
        Some(avg) => format!(
            "reconnects {} (about {:.1} s, longest {:.1} s)",
            s.reconnects,
            avg as f64 / 1000.0,
            s.reconnect_max_ms as f64 / 1000.0
        ),
        None => "reconnects 0".to_owned(),
    };
    format!(
        "{} · {} · {flag} · {rate}\n  {}\n  connects {} · drops {} in {} in the foreground · {reconnect} · missed heartbeats {}\n  crashes {} · launches {} · failed launches {} · devices {}{}\n",
        s.build,
        s.app,
        s.why,
        s.connects,
        s.drops,
        length(s.foreground_ms),
        s.heartbeat_misses,
        s.crashes,
        s.launches,
        s.launch_failures,
        s.devices,
        if s.version.is_empty() {
            String::new()
        } else {
            format!(" · version {}", s.version)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worse_build_is_flagged_in_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let build = |uuid: &str| styr_core::builds::AppBuild {
            version: "0.1.0".into(),
            number: "1".into(),
            uuids: vec![uuid.into()],
            platform: "iPhone".into(),
            ..Default::default()
        };
        let minute = 60_000;
        let mut t = now_ms() - 3 * 3_600_000;
        // The build before: an hour, no drops. The new one: 3 drops in half an hour.
        for (uuid, minutes, dropped) in [
            ("AAAAAAAA-0000-0000-0000-000000000001", 60, false),
            ("BBBBBBBB-0000-0000-0000-000000000002", 10, true),
            ("BBBBBBBB-0000-0000-0000-000000000002", 10, true),
            ("BBBBBBBB-0000-0000-0000-000000000002", 10, true),
        ] {
            let conn = build_health::connected(dir.path(), "phone", t);
            let said = build_health::Report {
                build: Some(build(uuid)),
                foreground: Some(true),
                launch: true,
                ..Default::default()
            };
            build_health::report(conn, &said, t);
            for _ in 0..minutes {
                t += minute;
                build_health::tick(conn, t);
            }
            if !dropped {
                let away = build_health::Report {
                    foreground: Some(false),
                    ..Default::default()
                };
                build_health::report(conn, &away, t);
            }
            assert_eq!(build_health::disconnected(conn, t, true), dropped);
        }
        let scores = build_health::scores(dir.path(), None, t);
        let text: String = scores.iter().map(lines).collect();
        assert!(
            text.starts_with("uuid-BBBBBBBB · iPhone · WORSE · 6.0 drops per foreground hour\n"),
            "{text}"
        );
        assert!(
            text.contains("\nuuid-AAAAAAAA · iPhone · healthy · 0.0 drops per foreground hour\n"),
            "{text}"
        );
        assert!(
            text.contains("connects 3 · drops 3 in 30 min in the foreground"),
            "{text}"
        );
        let (verdict, why) = build_health::verdict(dir.path(), None, "uuid-bbbbbbbb", None, t);
        assert_eq!(verdict.exit_code(), 1, "{why}");
        assert_eq!(
            why,
            "iPhone: 6.0 drops per foreground hour (build uuid-AAAAAAAA: 0.0)"
        );
    }
}
