use serde::Deserialize;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use styr_core::budget::{BudgetWindow, valid_karv_window, weekly_only, window_kind};
use styr_core::phone::UsageProvider;

const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
struct Snapshot {
    version: u32,
    providers: Vec<UsageProvider>,
}

pub(crate) fn read(_data_dir: Option<&std::path::Path>) -> Vec<UsageProvider> {
    #[cfg(not(test))]
    let codex = if crate::usage_probe::isolated(_data_dir) {
        None
    } else {
        crate::budget::local_codex_windows()
    };
    #[cfg(test)]
    let codex: Option<Vec<BudgetWindow>> = None;
    filter_windows(read_raw(), codex.as_deref(), styr_core::event::now_ms())
}

pub(crate) fn filter_windows(
    mut providers: Vec<UsageProvider>,
    codex: Option<&[BudgetWindow]>,
    now: i64,
) -> Vec<UsageProvider> {
    let no_short = codex.is_some_and(|ws| weekly_only(ws, now));
    for p in &mut providers {
        p.windows.retain(|w| {
            let kind = window_kind(w.window_seconds, &w.title);
            // The raw title also matters: the app displays it verbatim.
            let short = kind == "5h" || window_kind(None, &w.title) == "5h";
            !short
                || (valid_karv_window("5h", w.resets_at_ms, p.observed_at_ms, now)
                    && !(p.id == "codex" && no_short))
        });
    }
    providers.retain(|p| !p.windows.is_empty());
    providers
}

pub(crate) fn read_raw() -> Vec<UsageProvider> {
    let Some(home) = std::env::var_os("HOME") else {
        return Vec::new();
    };
    let path = PathBuf::from(home).join("Library/Application Support/Karv/Usage/snapshot-v1.json");
    if !path.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Vec::new();
    }
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_SNAPSHOT_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_SNAPSHOT_BYTES
    {
        return Vec::new();
    }
    decode(&bytes)
}

fn decode(bytes: &[u8]) -> Vec<UsageProvider> {
    let Ok(Snapshot {
        version: 1,
        providers,
    }) = serde_json::from_slice(bytes)
    else {
        return Vec::new();
    };
    providers
        .into_iter()
        .filter(|provider| {
            matches!(
                provider.id.as_str(),
                "claude" | "codex" | "gemini" | "agy" | "antigravity"
            ) && !provider.windows.is_empty()
                && provider
                    .windows
                    .iter()
                    .all(|window| (0.0..=1.0).contains(&window.used_fraction))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_karv_v1_and_ignores_unknown_versions() {
        let fixture = r#"{"version":1,"providers":[{"id":"codex","estimated":false,
            "observed_at_ms":1800000000000,"windows":[{"title":"5h Window",
            "used_fraction":0.6,"resets_at_ms":1800000060000,"rolling":false}]}]}"#;
        let providers = decode(fixture.as_bytes());
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].windows[0].used_fraction, 0.6);
        assert!(decode(fixture.replacen("1", "2", 1).as_bytes()).is_empty());
        assert!(decode(fixture.replace("0.6", "1.6").as_bytes()).is_empty());
    }

    /// Karv's newer fields come through: plan, history, pace.
    #[test]
    fn reads_karvs_pace_and_history() {
        let fixture = r#"{"version":1,"providers":[{"id":"claude","estimated":false,
            "observed_at_ms":1800000000000,"plan_name":"Max 5x","history":[{"at_ms":1,"used_fraction":0.4}],
            "windows":[{"title":"Weekly Cap","used_fraction":0.53,"resets_at_ms":1800000060000,
            "rolling":false,"window_seconds":604800,"pace":{"state":"over","reserve":-0.1,
            "reserve_seconds":-39877.8,"exhausts_at_ms":1800000030000}}]}]}"#;
        let p = &decode(fixture.as_bytes())[0];
        assert_eq!(p.plan_name.as_deref(), Some("Max 5x"));
        assert_eq!(p.history.len(), 1);
        let pace = p.windows[0].pace.as_ref().unwrap();
        assert_eq!(
            (pace.state.as_str(), pace.exhausts_at_ms),
            ("over", Some(1800000030000))
        );
    }
}
