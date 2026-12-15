//! Card decks: label small images by swiping on the phone; the answers land in
//! `answers.jsonl` in the deck's folder on the Mac. See docs/card-deck.md.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// The most items a deck may have.
pub const MAX_ITEMS: usize = 500;
/// The largest image a deck serves.
pub const MAX_IMAGE_BYTES: u64 = 2 * 1024 * 1024;
/// The answer that takes a label back (undo).
pub const UNSET: &str = "unset";

/// What each swipe direction means (`--labels right=real,left=false,up=skip`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckLabels {
    pub right: String,
    pub left: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up: Option<String>,
}

impl DeckLabels {
    /// From `right=real,left=false,up=skip`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let (mut right, mut left, mut up) = (None, None, None);
        for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (k, v) = part
                .split_once('=')
                .ok_or_else(|| format!("\"{part}\": write it as direction=label"))?;
            let v = v.trim();
            if v.is_empty() || v == UNSET || v.chars().count() > 40 {
                return Err(format!("\"{v}\" can't be a label"));
            }
            let slot = match k.trim() {
                "right" => &mut right,
                "left" => &mut left,
                "up" => &mut up,
                other => {
                    return Err(format!(
                        "\"{other}\": the directions are right, left and up"
                    ));
                }
            };
            *slot = Some(v.to_string());
        }
        let (Some(right), Some(left)) = (right, left) else {
            return Err("--labels needs right= and left=".into());
        };
        let labels = Self { right, left, up };
        let all = labels.all();
        if all.iter().enumerate().any(|(i, l)| all[..i].contains(l)) {
            return Err("each direction needs its own label".into());
        }
        Ok(labels)
    }

    pub fn all(&self) -> Vec<&str> {
        let mut v = vec![self.right.as_str(), self.left.as_str()];
        v.extend(self.up.as_deref());
        v
    }

    pub fn accepts(&self, label: &str) -> bool {
        label == UNSET || self.all().contains(&label)
    }
}

/// One entry of `items.json`, as the app that made the deck writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemSpec {
    pub id: String,
    pub image: String,
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub sample: Option<String>,
}

/// The optional `deck.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckMeta {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    /// Names expected to label the deck through a link (each labels every card).
    #[serde(default)]
    pub reviewers: Vec<String>,
}

/// An annotator name: control characters removed, trimmed, 1–40 characters.
pub fn annotator_name(name: &str) -> Option<String> {
    // Controls, and invisible format characters (zero-width, bidi overrides)
    // that would make look-alike names.
    let invisible = |ch: char| {
        matches!(ch, '\u{AD}' | '\u{61C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
    };
    let clean: String = name.chars().filter(|&ch| !ch.is_control() && !invisible(ch)).collect();
    let trimmed = clean.trim();
    (1..=40)
        .contains(&trimmed.chars().count())
        .then(|| trimmed.to_owned())
}

/// The `by` a link answer is written with.
pub fn link_by(name: &str) -> String {
    format!("{name} (link)")
}

/// `deck.json`'s reviewers, checked: valid names, no duplicates (ignoring case), at most 100.
pub fn clean_reviewers(names: &[String]) -> Result<Vec<String>, String> {
    if names.len() > 100 {
        return Err("deck.json lists more than 100 reviewers".into());
    }
    let mut out: Vec<String> = Vec::new();
    for raw in names {
        let name = annotator_name(raw)
            .ok_or_else(|| format!("reviewer name {raw:?} must be 1–40 characters"))?;
        if out.iter().any(|n| n.to_lowercase() == name.to_lowercase()) {
            return Err(format!("reviewer {name:?} is listed twice"));
        }
        out.push(name);
    }
    Ok(out)
}

/// One annotator's progress (`styr deck status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckAnnotator {
    pub by: String,
    pub answered: usize,
    pub total: usize,
    pub done: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeckState {
    Open,
    Done,
    Cancelled,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckSummary {
    pub id: String,
    pub title: String,
    pub source: String,
    pub folder: String,
    pub state: DeckState,
    pub answered: usize,
    pub total: usize,
    pub created_ms: i64,
    pub labels: DeckLabels,
    /// The counts and labels are cached when the folder cannot be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
    /// From `deck.json`: the names expected to label it through a link.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reviewers: Vec<String>,
    /// Per `by` in `answers.jsonl` (only `styr deck status` fills this).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub annotators: Vec<DeckAnnotator>,
    /// Reviewers who haven't labelled every card (status only, with reviewers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckItem {
    pub n: usize,
    pub id: String,
    pub caption: String,
    pub has_context: bool,
    /// The current answer, so a deck continues where it was left.
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckDetail {
    #[serde(flatten)]
    pub summary: DeckSummary,
    pub items: Vec<DeckItem>,
}

/// `POST /v1/decks/{id}/answers`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckAnswer {
    pub id: String,
    pub label: String,
}

/// What an answer leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeckProgress {
    pub answered: usize,
    pub total: usize,
    pub state: DeckState,
}

/// One line of `answers.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerLine {
    pub id: String,
    pub label: String,
    pub at: String,
    pub by: String,
}

/// The current label per item from `answers.jsonl`: the last line per id wins,
/// and `unset` takes it back. Lines that don't parse are skipped.
pub fn current_labels(jsonl: &str) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    for line in jsonl.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(a) = serde_json::from_str::<AnswerLine>(line) else {
            continue;
        };
        if a.label == UNSET {
            labels.remove(&a.id);
        } else {
            labels.insert(a.id, a.label);
        }
    }
    labels
}

/// [`current_labels`] per annotator: `by` → that person's labels.
pub fn labels_per_annotator(jsonl: &str) -> std::collections::BTreeMap<String, HashMap<String, String>> {
    let mut all: std::collections::BTreeMap<String, HashMap<String, String>> = Default::default();
    for line in jsonl.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(a) = serde_json::from_str::<AnswerLine>(line) else {
            continue;
        };
        let labels = all.entry(a.by).or_default();
        if a.label == UNSET {
            labels.remove(&a.id);
        } else {
            labels.insert(a.id, a.label);
        }
    }
    all
}

/// Like [`current_labels`], but only the lines one annotator (`by`) wrote.
pub fn labels_by(jsonl: &str, by: &str) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    for line in jsonl.lines().filter(|l| !l.trim().is_empty()) {
        let Ok(a) = serde_json::from_str::<AnswerLine>(line) else {
            continue;
        };
        if a.by != by {
            continue;
        }
        if a.label == UNSET {
            labels.remove(&a.id);
        } else {
            labels.insert(a.id, a.label);
        }
    }
    labels
}

/// "At488 · Biochain D".
pub fn caption(item: &ItemSpec) -> String {
    [item.channel.as_deref(), item.sample.as_deref()]
        .into_iter()
        .flatten()
        .filter(|s| !s.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// UTC RFC 3339 with milliseconds: "2026-12-07T14:31:05.123Z".
pub fn rfc3339_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    // Civil from days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        tod / 3600,
        tod % 3600 / 60,
        tod % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviewers_are_checked_and_answers_grouped_per_annotator() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(clean_reviewers(&names(&[" Anna ", "Sam"])).unwrap(), ["Anna", "Sam"]);
        assert!(clean_reviewers(&names(&["Anna", "anna"])).is_err());
        assert!(clean_reviewers(&names(&[" "])).is_err());
        assert!(clean_reviewers(&names(&[&"x".repeat(41)])).is_err());
        let log = [
            r#"{"id":"a","label":"real","at":"t","by":"Anna (link)"}"#,
            r#"{"id":"a","label":"false","at":"t","by":"Sam (link)"}"#,
            r#"{"id":"b","label":"skip","at":"t","by":"Anna (link)"}"#,
            r#"{"id":"a","label":"unset","at":"t","by":"Sam (link)"}"#,
        ]
        .join("\n");
        let per = labels_per_annotator(&log);
        assert_eq!(per.len(), 2);
        assert_eq!(per["Anna (link)"].len(), 2);
        assert!(per["Sam (link)"].is_empty());
    }

    #[test]
    fn labels_by_keeps_only_one_annotators_lines() {
        let log = [
            r#"{"id":"a","label":"real","at":"t","by":"Pat (link)"}"#,
            r#"{"id":"a","label":"false","at":"t","by":"Sam (link)"}"#,
            r#"{"id":"b","label":"real","at":"t","by":"Pat (link)"}"#,
            r#"{"id":"b","label":"unset","at":"t","by":"Pat (link)"}"#,
        ]
        .join("\n");
        let pat = labels_by(&log, "Pat (link)");
        assert_eq!(pat.len(), 1);
        assert_eq!(pat["a"], "real");
        assert_eq!(labels_by(&log, "Sam (link)")["a"], "false");
        assert!(labels_by(&log, "Ann (link)").is_empty());
        assert_eq!(current_labels(&log)["a"], "false");
    }

    #[test]
    fn labels_parse_and_check() {
        let l = DeckLabels::parse("right=real,left=false,up=skip").unwrap();
        assert_eq!(l.all(), ["real", "false", "skip"]);
        assert!(l.accepts("real") && l.accepts("unset") && !l.accepts("maybe"));
        assert!(DeckLabels::parse("right=real").is_err());
        assert!(DeckLabels::parse("right=a,left=a").is_err());
        assert!(DeckLabels::parse("right=a,down=b,left=c").is_err());
        assert!(DeckLabels::parse("right=unset,left=b").is_err());
        assert_eq!(DeckLabels::parse("left=no, right=yes").unwrap().up, None);
    }

    #[test]
    fn the_last_answer_per_item_wins_and_unset_takes_it_back() {
        let line = |id: &str, label: &str| {
            serde_json::to_string(&AnswerLine {
                id: id.into(),
                label: label.into(),
                at: "t".into(),
                by: "me".into(),
            })
            .unwrap()
        };
        let log = [
            line("a", "real"),
            line("b", "false"),
            "not json".into(),
            line("a", "unset"),
            line("b", "real"),
        ]
        .join("\n");
        let labels = current_labels(&log);
        assert_eq!(labels.get("a"), None);
        assert_eq!(labels.get("b").map(String::as_str), Some("real"));
    }

    #[test]
    fn captions_and_times() {
        let item = ItemSpec {
            id: "1".into(),
            image: "1.png".into(),
            context: None,
            channel: Some("At488".into()),
            sample: Some("Biochain D".into()),
        };
        assert_eq!(caption(&item), "At488 · Biochain D");
        assert_eq!(rfc3339_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339_ms(1_796_740_265_123), "2026-12-08T14:31:05.123Z");
    }

    #[test]
    fn detail_json_is_flat() {
        let d = DeckDetail {
            summary: DeckSummary {
                id: "d".into(),
                title: "Batch".into(),
                source: "Pictor".into(),
                folder: "/f".into(),
                state: DeckState::Open,
                answered: 0,
                total: 1,
                created_ms: 1,
                labels: DeckLabels::parse("right=real,left=false").unwrap(),
                notice: None,
                reviewers: vec![],
                annotators: vec![],
                pending: None,
            },
            items: vec![],
        };
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["state"], "open");
        assert_eq!(v["labels"]["right"], "real");
        assert!(v["labels"].get("up").is_none());
        assert!(v["items"].is_array());
        assert!(v.get("notice").is_none());
        let old: DeckDetail = serde_json::from_value(v).unwrap();
        assert_eq!(old.summary.notice, None);
        let mut unavailable = old;
        unavailable.summary.notice = Some("folder unavailable".into());
        let v = serde_json::to_value(&unavailable).unwrap();
        assert_eq!(v["notice"], "folder unavailable");
        assert_eq!(serde_json::from_value::<DeckDetail>(v).unwrap(), unavailable);
    }
}

#[cfg(test)]
mod name_tests {
    #[test]
    fn names_lose_invisible_characters() {
        assert_eq!(super::annotator_name("A\u{200B}nna\u{202E}").as_deref(), Some("Anna"));
        assert_eq!(super::annotator_name("\u{FEFF}\u{2060}"), None);
    }
}

