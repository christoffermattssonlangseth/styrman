//! `.styrman/jobs.toml` (docs/jobs.md): a strict reader for the small part of
//! TOML it uses, the jobs' validation, and their schedules in local time.

use std::collections::HashSet;
use styr_core::ids::AgentKind;
use styr_core::jobs::CONFIG_PATH;

/// Minutes an agent may work by default, and at most.
pub const DEFAULT_BUDGET: u32 = 60;
const MAX_BUDGET: u32 = 720;
/// A watch job's default and limits for `min_gap`, in minutes.
pub const DEFAULT_MIN_GAP: u32 = 30;
const MAX_MIN_GAP: u32 = 7 * 24 * 60;
const MAX_RUNS_PER_DAY: i64 = 288;
/// Room left in a prompt for the footer and the list of new files.
const MAX_JOB_PROMPT: usize = crate::prompts::MAX_PROMPT_CHARS - 8_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Trigger {
    Schedule(Schedule),
    /// A folder relative to the repository's top, and `min_gap` in minutes.
    Watch {
        folder: String,
        min_gap: u32,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct JobDef {
    pub name: String,
    pub agent: AgentKind,
    pub prompt: String,
    pub trigger: Trigger,
    /// The text the file gave for `schedule`.
    pub schedule_text: Option<String>,
    pub base: Option<String>,
    pub budget: u32,
    pub max_runs_per_day: u32,
    pub enabled: bool,
    /// The task's size: picks the agent's model and effort from the size table.
    pub size: Option<styr_core::size::SizeAsk>,
    /// Opt in to classifying an otherwise unsized job.
    pub routing: bool,
    pub ladder: bool,
    pub ladder_stuck_minutes: u32,
}

const KEYS: [&str; 14] = [
    "name",
    "agent",
    "prompt",
    "schedule",
    "watch",
    "min_gap",
    "max_runs_per_day",
    "base",
    "budget",
    "enabled",
    "size",
    "routing",
    "ladder",
    "ladder_stuck_minutes",
];

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
}

impl Value {
    fn kind(&self) -> &'static str {
        match self {
            Value::Str(_) => "text",
            Value::Int(_) => "a number",
            Value::Bool(_) => "true/false",
        }
    }
}

/// One `[[job]]` as read: each key's value and line.
#[derive(Default)]
struct Table {
    line: usize,
    keys: Vec<(String, Value, usize)>,
}

impl Table {
    fn take(&mut self, key: &str) -> Option<(Value, usize)> {
        let i = self.keys.iter().position(|(k, ..)| k == key)?;
        let (_, v, n) = self.keys.remove(i);
        Some((v, n))
    }
}

/// Every job in `text`, or the first problem, in words with its line.
pub fn parse(text: &str) -> Result<Vec<JobDef>, String> {
    let tables = read_tables(text).map_err(|e| format!("{CONFIG_PATH} {e}"))?;
    let mut jobs: Vec<JobDef> = vec![];
    let mut names = HashSet::new();
    for t in tables {
        let job = job(t).map_err(|e| format!("{CONFIG_PATH} {e}"))?;
        if !names.insert(job.name.clone()) {
            return Err(format!(
                "{CONFIG_PATH}: two jobs are called {:?}; names must be unique",
                job.name
            ));
        }
        jobs.push(job);
    }
    Ok(jobs)
}

fn read_tables(text: &str) -> Result<Vec<Table>, String> {
    let mut tables: Vec<Table> = vec![];
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let n = i + 1;
        let line = strip_comment(lines[i]).trim().to_owned();
        i += 1;
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            if compact == "[[job]]" || compact == "[[jobs]]" {
                tables.push(Table {
                    line: n,
                    keys: vec![],
                });
                continue;
            }
            return Err(format!(
                "line {n}: unknown section {line} (only [[job]] is known)"
            ));
        }
        let Some((key, rest)) = line.split_once('=') else {
            return Err(format!("line {n}: expected key = value"));
        };
        let key = key.trim().trim_matches('"').to_owned();
        if !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            || key.is_empty()
        {
            return Err(format!("line {n}: {key:?} isn't a key"));
        }
        // The value as written, which may go on over the following lines.
        let raw_start = lines[n - 1].find('=').map(|p| p + 1).unwrap_or(0);
        let raw = lines[n - 1][raw_start..].trim_start();
        let value = if let Some(q) = ["\"\"\"", "'''"].into_iter().find(|q| raw.starts_with(q)) {
            let mut body = raw[3..].to_owned();
            let mut found = None;
            loop {
                if let Some(end) = body.find(q) {
                    let after = body[end + 3..].to_owned();
                    if !strip_comment(&after).trim().is_empty() {
                        return Err(format!("line {n}: text after the closing {q}"));
                    }
                    body.truncate(end);
                    found = Some(body.clone());
                    break;
                }
                if i >= lines.len() {
                    break;
                }
                body.push('\n');
                body.push_str(lines[i]);
                i += 1;
            }
            let body = found.ok_or_else(|| format!("line {n}: {q} is never closed"))?;
            // A newline right after the opening quotes isn't part of the text.
            let body = body.strip_prefix('\n').unwrap_or(&body).to_owned();
            if q == "'''" {
                Value::Str(body)
            } else {
                Value::Str(unescape(&body, true).map_err(|e| format!("line {n}: {e}"))?)
            }
        } else {
            parse_value(rest.trim()).map_err(|e| format!("line {n}: {e}"))?
        };
        let Some(table) = tables.last_mut() else {
            return Err(format!(
                "line {n}: {key} = … must come after a [[job]] line"
            ));
        };
        if table.keys.iter().any(|(k, ..)| *k == key) {
            return Err(format!("line {n}: {key} is given twice in this job"));
        }
        table.keys.push((key, value, n));
    }
    Ok(tables)
}

/// Text before a `#` that isn't inside a string.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..i],
            None => {}
        }
    }
    line
}

fn unescape(s: &str, multiline: bool) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('u') => {
                let hex: String = (0..4).filter_map(|_| chars.next()).collect();
                let ch = u32::from_str_radix(&hex, 16)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or_else(|| format!("bad escape \\u{hex}"))?;
                out.push(ch);
            }
            // A backslash at a line's end joins it with the next (spaces dropped).
            Some('\n') if multiline => {
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
            }
            other => {
                return Err(format!(
                    "unknown escape \\{} (write \\\\ for a backslash)",
                    other.unwrap_or(' ')
                ));
            }
        }
    }
    Ok(out)
}

fn parse_value(v: &str) -> Result<Value, String> {
    if let Some(rest) = v.strip_prefix('\'') {
        return match rest.find('\'') {
            Some(end) if rest[end + 1..].trim().is_empty() => Ok(Value::Str(rest[..end].into())),
            Some(_) => Err("text after the string".into()),
            None => Err("unterminated string".into()),
        };
    }
    if let Some(rest) = v.strip_prefix('"') {
        let mut escaped = false;
        for (i, c) in rest.char_indices() {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => {
                    if !rest[i + 1..].trim().is_empty() {
                        return Err("text after the string".into());
                    }
                    return unescape(&rest[..i], false).map(Value::Str);
                }
                _ => {}
            }
        }
        return Err("unterminated string".into());
    }
    match v {
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        "" => Err("no value after =".into()),
        _ => v
            .replace('_', "")
            .parse::<i64>()
            .map(Value::Int)
            .map_err(|_| format!("can't read the value {v} (quote text: \"…\")")),
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            let sub = prev[j] + usize::from(ca != *cb);
            cur.push(sub.min(prev[j + 1] + 1).min(cur[j] + 1));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn job(mut t: Table) -> Result<JobDef, String> {
    let at = t.line;
    if let Some((key, _, n)) = t.keys.iter().find(|(k, ..)| !KEYS.contains(&k.as_str())) {
        let hint = KEYS
            .iter()
            .filter(|k| edit_distance(k, key) <= 2)
            .min_by_key(|k| edit_distance(k, key))
            .map(|k| format!(" (did you mean {k:?}?)"))
            .unwrap_or_else(|| format!(" (known: {})", KEYS.join(", ")));
        return Err(format!("line {n}: unknown key {key:?}{hint}"));
    }
    let text = |t: &mut Table, key: &str| -> Result<Option<(String, usize)>, String> {
        match t.take(key) {
            None => Ok(None),
            Some((Value::Str(s), n)) => Ok(Some((s, n))),
            Some((v, n)) => Err(format!(
                "line {n}: {key} should be text in quotes, not {}",
                v.kind()
            )),
        }
    };
    let (name, n) = text(&mut t, "name")?
        .ok_or_else(|| format!("line {at}: this [[job]] has no name = \"…\""))?;
    let name = name.trim().to_owned();
    if !valid_name(&name) {
        return Err(format!(
            "line {n}: name {name:?} should be 1 to 40 letters, digits, - or _"
        ));
    }
    let job_at = |n: usize| format!("line {n} (job {name:?})");
    let (agent, n) = text(&mut t, "agent")?
        .ok_or_else(|| format!("{}: no agent = \"claude\" (or codex, agy)", job_at(at)))?;
    let agent = match agent.trim() {
        "claude" => AgentKind::Claude,
        "codex" => AgentKind::Codex,
        "agy" | "antigravity" => AgentKind::Antigravity,
        other => {
            return Err(format!(
                "{}: agent {other:?} isn't claude, codex or agy",
                job_at(n)
            ));
        }
    };
    let (prompt, n) = text(&mut t, "prompt")?
        .ok_or_else(|| format!("{}: no prompt = \"…\" (the instructions)", job_at(at)))?;
    let prompt = prompt.trim().to_owned();
    if prompt.is_empty() {
        return Err(format!("{}: the prompt is empty", job_at(n)));
    }
    if prompt.chars().count() > MAX_JOB_PROMPT {
        return Err(format!(
            "{}: the prompt is too long (at most {MAX_JOB_PROMPT} characters)",
            job_at(n)
        ));
    }
    let schedule = text(&mut t, "schedule")?;
    let watch = text(&mut t, "watch")?;
    let min_gap = t.take("min_gap");
    let trigger = match (schedule.clone(), watch) {
        (Some(_), Some((_, n))) => {
            return Err(format!(
                "{}: give either schedule or watch, not both",
                job_at(n)
            ));
        }
        (None, None) => {
            return Err(format!(
                "{}: no trigger: add schedule = \"daily 03:00\" or watch = \"some/folder\"",
                job_at(at)
            ));
        }
        (Some((s, n)), None) => {
            if let Some((_, gn)) = &min_gap {
                return Err(format!("{}: min_gap is only for watch jobs", job_at(*gn)));
            }
            Trigger::Schedule(Schedule::parse(&s).map_err(|e| format!("{}: {e}", job_at(n)))?)
        }
        (None, Some((folder, n))) => {
            let folder = watch_folder(&folder).map_err(|e| format!("{}: {e}", job_at(n)))?;
            let min_gap = match min_gap {
                None => DEFAULT_MIN_GAP,
                Some((v, n)) => minutes(&v)
                    .filter(|m| (1..=MAX_MIN_GAP).contains(m))
                    .ok_or_else(|| {
                        format!(
                            "{}: min_gap should be minutes (30) or like \"45m\" or \"2h\", at most 7 days",
                            job_at(n)
                        )
                    })?,
            };
            Trigger::Watch { folder, min_gap }
        }
    };
    let max_runs_per_day = match t.take("max_runs_per_day") {
        None => match &trigger {
            Trigger::Watch { .. } => 24,
            Trigger::Schedule(_) => 48,
        },
        Some((Value::Int(n), _)) if (1..=MAX_RUNS_PER_DAY).contains(&n) => n as u32,
        Some((_, line)) => {
            return Err(format!(
                "{}: max_runs_per_day should be an integer from 1 to {MAX_RUNS_PER_DAY}",
                job_at(line)
            ));
        }
    };
    let base = match text(&mut t, "base")? {
        None => None,
        Some((b, n)) => {
            let b = b.trim().to_owned();
            if !valid_branch(&b) {
                return Err(format!("{}: base {b:?} isn't a branch name", job_at(n)));
            }
            Some(b)
        }
    };
    let budget = match t.take("budget") {
        None => DEFAULT_BUDGET,
        Some((v, n)) => minutes(&v)
            .filter(|m| (1..=MAX_BUDGET).contains(m))
            .ok_or_else(|| {
                format!(
                    "{}: budget should be minutes (60) or like \"90m\" or \"2h\", at most 12 hours",
                    job_at(n)
                )
            })?,
    };
    let enabled = match t.take("enabled") {
        None => true,
        Some((Value::Bool(b), _)) => b,
        Some((v, n)) => {
            return Err(format!(
                "{}: enabled should be true or false, not {}",
                job_at(n),
                v.kind()
            ));
        }
    };
    let size = match text(&mut t, "size")? {
        None => None,
        Some((v, n)) => Some(
            v.parse()
                .map_err(|e: String| format!("{}: {e}", job_at(n)))?,
        ),
    };
    let routing = match t.take("routing") {
        None => false,
        Some((Value::Bool(b), _)) => b,
        Some((v, n)) => {
            return Err(format!(
                "{}: routing should be true or false, not {}",
                job_at(n),
                v.kind()
            ));
        }
    };
    let ladder = match t.take("ladder") {
        None => false,
        Some((Value::Bool(b), _)) => b,
        Some((v, n)) => {
            return Err(format!(
                "{}: ladder should be true or false, not {}",
                job_at(n),
                v.kind()
            ));
        }
    };
    let ladder_stuck_minutes = match t.take("ladder_stuck_minutes") {
        None => super::super::ladder::DEFAULT_STUCK_MINUTES,
        Some((Value::Int(n), _)) if n > 0 && n <= i64::from(u32::MAX) => n as u32,
        Some((_, line)) => {
            return Err(format!(
                "{}: ladder_stuck_minutes must be a positive integer",
                job_at(line)
            ));
        }
    };
    Ok(JobDef {
        name,
        agent,
        prompt,
        trigger,
        schedule_text: schedule.map(|(s, _)| s.trim().to_owned()),
        base,
        budget,
        max_runs_per_day,
        enabled,
        size,
        routing,
        ladder,
        ladder_stuck_minutes,
    })
}

pub fn valid_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub(crate) fn valid_branch(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 200
        && !b.starts_with('-')
        && !b.starts_with('/')
        && !b.ends_with('/')
        && !b.ends_with(".lock")
        && !b.contains("..")
        && !b.contains("//")
        && !b.contains("@{")
        && b.chars().all(|c| {
            !c.is_control()
                && !c.is_whitespace()
                && !matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
        })
}

/// Minutes from `30`, `"45m"` or `"2h"`.
fn minutes(v: &Value) -> Option<u32> {
    match v {
        Value::Int(n) => u32::try_from(*n).ok(),
        Value::Str(s) => {
            let s = s.trim();
            let (num, mult) = if let Some(m) = s.strip_suffix("min") {
                (m, 1)
            } else if let Some(m) = s.strip_suffix('m') {
                (m, 1)
            } else if let Some(h) = s.strip_suffix('h') {
                (h, 60)
            } else {
                (s, 1)
            };
            num.trim()
                .parse::<u32>()
                .ok()
                .and_then(|n| n.checked_mul(mult))
        }
        Value::Bool(_) => None,
    }
}

/// A folder inside the repository, as a clean relative path.
fn watch_folder(f: &str) -> Result<String, String> {
    let f = f.trim().trim_end_matches('/');
    let f = f.strip_prefix("./").unwrap_or(f);
    if f.is_empty() || f == "." {
        return Err("watch the whole repo? Name a folder inside it, like \"data/incoming\"".into());
    }
    if f.starts_with('/') || f.starts_with('~') {
        return Err(format!(
            "watch {f:?} should be a folder inside the repo, relative to its top"
        ));
    }
    let parts: Vec<&str> = f.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err(format!(
            "watch {f:?} should be a plain path inside the repo"
        ));
    }
    if parts[0] == ".git" {
        return Err("watch can't look inside .git".into());
    }
    Ok(parts.join("/"))
}

// --------------------------------------------------------------- schedules

/// When a scheduled job fires, in local time.
#[derive(Debug, Clone, PartialEq)]
pub enum Schedule {
    /// At `minute` (of the day) on the days marked (Monday first).
    Days { days: [bool; 7], minute: u32 },
    /// Every `hours` hours from local midnight, on the hour.
    Every { hours: u32 },
}

const DAY_NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

impl Schedule {
    pub fn parse(text: &str) -> Result<Schedule, String> {
        let t = text.trim().to_ascii_lowercase();
        let words: Vec<&str> = t.split_whitespace().collect();
        let help = "schedule should be like \"daily 03:00\", \"weekdays 07:30\", \"weekends 10:00\", \"mon,thu 09:00\", \"hourly\" or \"every 6h\"";
        match words.as_slice() {
            ["hourly"] => Ok(Schedule::Every { hours: 1 }),
            ["every", n] => {
                let n = n
                    .strip_suffix('h')
                    .or_else(|| n.strip_suffix("hours"))
                    .and_then(|n| n.parse::<u32>().ok())
                    .ok_or_else(|| format!("{help} (every takes hours: \"every 6h\")"))?;
                if n == 0 || n > 24 || 24 % n != 0 {
                    return Err(format!(
                        "every {n}h: the hours should divide a day (1, 2, 3, 4, 6, 8, 12 or 24)"
                    ));
                }
                Ok(Schedule::Every { hours: n })
            }
            [days, time] => {
                let minute = clock(time)
                    .ok_or_else(|| format!("{time:?} isn't a time like 03:00 (24-hour clock)"))?;
                let mut set = [false; 7];
                match *days {
                    "daily" | "everyday" => set = [true; 7],
                    "weekdays" => set[..5].fill(true),
                    "weekends" => set[5..].fill(true),
                    list => {
                        for d in list.split(',').filter(|d| !d.is_empty()) {
                            let d3: String = d.chars().take(3).collect();
                            let i = DAY_NAMES
                                .iter()
                                .position(|n| *n == d3)
                                .filter(|_| {
                                    d.len() == 3 || full_day(&d3).is_some_and(|f| f.starts_with(d.trim_end_matches('s')))
                                })
                                .ok_or_else(|| {
                                    format!("{d:?} isn't a day (mon, tue, wed, thu, fri, sat, sun); {help}")
                                })?;
                            set[i] = true;
                        }
                        if !set.contains(&true) {
                            return Err(help.into());
                        }
                    }
                }
                Ok(Schedule::Days { days: set, minute })
            }
            _ => Err(help.into()),
        }
    }

    /// The first time this fires strictly after `after_ms`.
    pub fn next_after(&self, zone: &dyn Zone, after_ms: i64) -> i64 {
        let (today, _) = zone.local(after_ms);
        // Two weeks covers every case; a gap or a double hour can't skip a week.
        for day in today..today + 15 {
            let slots: Vec<u32> = match self {
                Schedule::Days { days, minute } => {
                    if days[weekday(day)] {
                        vec![*minute]
                    } else {
                        vec![]
                    }
                }
                Schedule::Every { hours } => {
                    (0..24).step_by(*hours as usize).map(|h| h * 60).collect()
                }
            };
            for m in slots {
                let t = zone.to_utc(day, m);
                if t > after_ms {
                    return t;
                }
            }
        }
        // Unreachable for a valid schedule; fire in a day rather than never.
        after_ms + 86_400_000
    }

    /// The next `n` times after `after_ms`.
    pub fn upcoming(&self, zone: &dyn Zone, after_ms: i64, n: usize) -> Vec<i64> {
        let mut out = Vec::with_capacity(n);
        let mut t = after_ms;
        for _ in 0..n {
            t = self.next_after(zone, t);
            out.push(t);
        }
        out
    }
}

fn full_day(d3: &str) -> Option<&'static str> {
    Some(match d3 {
        "mon" => "monday",
        "tue" => "tuesday",
        "wed" => "wednesday",
        "thu" => "thursday",
        "fri" => "friday",
        "sat" => "saturday",
        "sun" => "sunday",
        _ => return None,
    })
}

/// `HH:MM` → minute of the day.
fn clock(s: &str) -> Option<u32> {
    let (h, m) = s.split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60 && m.to_string().len() <= 2).then_some(h * 60 + m)
}

/// Monday = 0, for a day number (days since 1970-01-01, a Thursday).
pub fn weekday(day: i64) -> usize {
    (day + 3).rem_euclid(7) as usize
}

/// A time zone: local calendar days and minutes from and to UTC.
pub trait Zone {
    /// The local day (days since 1970-01-01) and minute of the day at `utc_ms`.
    fn local(&self, utc_ms: i64) -> (i64, u32);
    /// The UTC time of local `minute` on `day`. A time that doesn't exist (the
    /// clock jumped over it) is read with the offset before the jump, landing
    /// after the gap; a time that happens twice gives one of them.
    fn to_utc(&self, day: i64, minute: u32) -> i64;
}

/// The machine's own time zone (libc's local time, DST rules included).
pub struct LocalZone;

impl Zone for LocalZone {
    fn local(&self, utc_ms: i64) -> (i64, u32) {
        let secs = utc_ms.div_euclid(1000) as libc::time_t;
        // SAFETY: localtime_r only writes the struct we pass.
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&secs, &mut tm);
            tm
        };
        (
            styr_core::budget::days_from_civil(
                tm.tm_year as i64 + 1900,
                tm.tm_mon as i64 + 1,
                tm.tm_mday as i64,
            ),
            (tm.tm_hour * 60 + tm.tm_min) as u32,
        )
    }

    fn to_utc(&self, day: i64, minute: u32) -> i64 {
        let (y, m, d) = styr_core::budget::civil_from_days(day);
        // SAFETY: mktime only reads and writes the struct we pass.
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            tm.tm_year = (y - 1900) as i32;
            tm.tm_mon = (m - 1) as i32;
            tm.tm_mday = d as i32;
            tm.tm_hour = (minute / 60) as i32;
            tm.tm_min = (minute % 60) as i32;
            tm.tm_isdst = -1;
            libc::mktime(&mut tm) as i64 * 1000
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A zone at UTC+1, UTC+2 between two instants (like Central Europe).
    pub(crate) struct FakeZone {
        pub dst_start: i64,
        pub dst_end: i64,
    }

    impl FakeZone {
        fn offset(&self, utc: i64) -> i64 {
            if (self.dst_start..self.dst_end).contains(&utc) {
                7_200_000
            } else {
                3_600_000
            }
        }
    }

    impl Zone for FakeZone {
        fn local(&self, utc_ms: i64) -> (i64, u32) {
            let l = utc_ms + self.offset(utc_ms);
            (
                l.div_euclid(86_400_000),
                (l.rem_euclid(86_400_000) / 60_000) as u32,
            )
        }

        fn to_utc(&self, day: i64, minute: u32) -> i64 {
            let naive = day * 86_400_000 + minute as i64 * 60_000;
            let fits: Vec<i64> = [naive - 7_200_000, naive - 3_600_000]
                .into_iter()
                .filter(|t| self.local(*t) == (day, minute))
                .collect();
            // In a gap: the offset before the jump (standard), like mktime.
            fits.into_iter().min().unwrap_or(naive - 3_600_000)
        }
    }

    /// 2026: DST from 29 March 01:00 UTC to 25 October 01:00 UTC.
    pub(crate) fn cet() -> FakeZone {
        let day = |y, m, d| styr_core::budget::days_from_civil(y, m, d) * 86_400_000;
        FakeZone {
            dst_start: day(2026, 3, 29) + 3_600_000,
            dst_end: day(2026, 10, 25) + 3_600_000,
        }
    }

    fn at(zone: &dyn Zone, y: i64, mo: i64, d: i64, h: u32, mi: u32) -> i64 {
        zone.to_utc(styr_core::budget::days_from_civil(y, mo, d), h * 60 + mi)
    }

    fn show(zone: &dyn Zone, ms: i64) -> String {
        let (day, m) = zone.local(ms);
        let (y, mo, d) = styr_core::budget::civil_from_days(day);
        format!("{y}-{mo:02}-{d:02} {:02}:{:02}", m / 60, m % 60)
    }

    #[test]
    fn reads_jobs_with_every_kind_of_string() {
        let text = r#"
# a comment
[[job]]
name = "deps"   # trailing comment
agent = "claude"
schedule = "daily 03:00"
budget = "90m"
prompt = """
Update deps.
Say "done" # not a comment
"""

[[job]]
name = 'qc'
agent = 'codex'
watch = "./data/incoming/"
min_gap = 45
base = "main"
enabled = false
prompt = '''raw \n text'''
"#;
        let jobs = parse(text).unwrap();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].name, "deps");
        assert_eq!(jobs[0].budget, 90);
        assert_eq!(jobs[0].prompt, "Update deps.\nSay \"done\" # not a comment");
        assert_eq!(jobs[0].schedule_text.as_deref(), Some("daily 03:00"));
        assert!(jobs[0].enabled);
        assert_eq!(
            jobs[1].trigger,
            Trigger::Watch {
                folder: "data/incoming".into(),
                min_gap: 45
            }
        );
        assert_eq!(jobs[1].prompt, "raw \\n text");
        assert_eq!(jobs[1].agent, AgentKind::Codex);
        assert_eq!(jobs[1].base.as_deref(), Some("main"));
        assert!(!jobs[1].enabled);
        assert_eq!(parse("").unwrap(), vec![]);
        assert_eq!(parse("# nothing yet\n").unwrap(), vec![]);
    }

    #[test]
    fn a_huge_budget_is_rejected_not_wrapped() {
        // 4294967295h overflows u32 minutes: an error, not a small budget.
        let text = "[[job]]\nname = \"x\"\nagent = \"claude\"\nschedule = \"hourly\"\nbudget = \"71582789h\"\nprompt = \"p\"\n";
        assert!(
            parse(text)
                .unwrap_err()
                .contains("budget should be minutes")
        );
        assert_eq!(minutes(&Value::Str("71582789h".into())), None);
        assert_eq!(minutes(&Value::Str("2h".into())), Some(120));
    }

    #[test]
    fn a_job_can_say_its_size() {
        let job = |extra: &str| {
            parse(&format!(
                "[[job]]\nname = \"a\"\nagent = \"claude\"\nprompt = \"p\"\nschedule = \"hourly\"\n{extra}"
            ))
        };
        assert_eq!(job("").unwrap()[0].size, None);
        assert!(!job("").unwrap()[0].routing);
        assert!(job("routing = true").unwrap()[0].routing);
        assert!(
            job("routing = \"true\"")
                .unwrap_err()
                .contains("routing should be true or false")
        );
        assert_eq!(
            job("size = \"small\"").unwrap()[0].size,
            Some(styr_core::size::SizeAsk::Small)
        );
        assert_eq!(
            job("size = \"auto\"").unwrap()[0].size,
            Some(styr_core::size::SizeAsk::Auto)
        );
        assert!(job("size = \"huge\"").unwrap_err().contains("unknown size"));
        assert!(job("size = 2").unwrap_err().contains("should be text"));
        assert!(
            job("sise = \"small\"")
                .unwrap_err()
                .contains("did you mean \"size\"")
        );
    }

    #[test]
    fn daily_run_limit_defaults_and_validates() {
        let job = |extra: &str| {
            parse(&format!(
                "[[job]]\nname = \"a\"\nagent = \"claude\"\nprompt = \"p\"\n{extra}"
            ))
        };
        assert_eq!(job("watch = \"in\"").unwrap()[0].max_runs_per_day, 24);
        assert_eq!(
            job("schedule = \"hourly\"").unwrap()[0].max_runs_per_day,
            48
        );
        for limit in [1, 288] {
            let text = format!("watch = \"in\"\nmax_runs_per_day = {limit}");
            assert_eq!(job(&text).unwrap()[0].max_runs_per_day, limit);
        }
        for value in ["0", "-1", "289", "\"24\"", "true"] {
            let text = format!("schedule = \"hourly\"\nmax_runs_per_day = {value}");
            let error = job(&text).unwrap_err();
            assert!(
                error.contains(
                    "line 6 (job \"a\"): max_runs_per_day should be an integer from 1 to 288"
                ),
                "{error}"
            );
        }
    }

    #[test]
    fn says_what_is_wrong_and_where() {
        let base = "[[job]]\nname = \"a\"\nagent = \"claude\"\nprompt = \"p\"\n";
        let err = |extra: &str| parse(&format!("{base}{extra}")).unwrap_err();
        assert!(
            err("scheduel = \"daily 03:00\"")
                .contains("line 5: unknown key \"scheduel\" (did you mean \"schedule\"?)"),
            "{}",
            err("scheduel = \"daily 03:00\"")
        );
        assert!(err("").contains("no trigger"));
        assert!(err("schedule = \"daily 3pm\"").contains("isn't a time"));
        assert!(
            err("schedule = \"daily 03:00\"\nwatch = \"x\"").contains("either schedule or watch")
        );
        assert!(err("schedule = \"daily 03:00\"\nmin_gap = 5").contains("only for watch"));
        assert!(err("watch = \"../x\"").contains("plain path"));
        assert!(err("watch = \"/abs\"").contains("inside the repo"));
        assert!(err("watch = \".git/x\"").contains(".git"));
        assert!(err("schedule = \"every 5h\"").contains("divide a day"));
        assert!(err("schedule = \"daily 03:00\"\nbudget = 0").contains("budget"));
        assert!(err("schedule = \"daily 03:00\"\nbudget = \"9000m\"").contains("budget"));
        assert!(err("schedule = \"daily 03:00\"\nenabled = \"yes\"").contains("true or false"));
        assert!(err("schedule = \"daily 03:00\"\nbase = \"-x\"").contains("branch"));
        assert!(err("schedule = 3").contains("should be text"));
        assert!(err("schedule = \"daily 03:00\"\nname = \"b\"").contains("twice"));
        assert!(
            parse("name = \"x\"")
                .unwrap_err()
                .contains("after a [[job]]")
        );
        assert!(parse("[job]\n").unwrap_err().contains("unknown section"));
        assert!(
            parse("[[job]]\nagent = \"claude\"")
                .unwrap_err()
                .contains("no name")
        );
        assert!(
            parse("[[job]]\nname = \"a b\"")
                .unwrap_err()
                .contains("letters, digits")
        );
        assert!(
            parse("[[job]]\nname = \"a\"\nagent = \"gpt\"")
                .unwrap_err()
                .contains("claude, codex or agy")
        );
        assert!(
            parse("[[job]]\nname = \"a\"\nagent = \"claude\"\nprompt = \"\"\"\nnever closed")
                .unwrap_err()
                .contains("never closed")
        );
        let twice = format!("{base}schedule = \"hourly\"\n{base}schedule = \"hourly\"\n");
        assert!(parse(&twice).unwrap_err().contains("unique"));
        // The file's name leads every message.
        assert!(err("").starts_with(".styrman/jobs.toml"));
    }

    #[test]
    fn schedules_read_as_written() {
        let days = |s: &str| match Schedule::parse(s).unwrap() {
            Schedule::Days { days, minute } => (days, minute),
            other => panic!("{other:?}"),
        };
        assert_eq!(days("daily 03:00"), ([true; 7], 180));
        assert_eq!(
            days("Weekdays 07:30"),
            ([true, true, true, true, true, false, false], 450)
        );
        assert_eq!(
            days("weekends 10:00").0,
            [false, false, false, false, false, true, true]
        );
        assert_eq!(
            days("mon,thu 09:00").0,
            [true, false, false, true, false, false, false]
        );
        assert_eq!(
            days("friday 18:15").0,
            [false, false, false, false, true, false, false]
        );
        assert_eq!(
            Schedule::parse("hourly").unwrap(),
            Schedule::Every { hours: 1 }
        );
        assert_eq!(
            Schedule::parse("every 6h").unwrap(),
            Schedule::Every { hours: 6 }
        );
        for bad in [
            "",
            "daily",
            "daily 24:00",
            "daily 3:60",
            "fortnightly 03:00",
            "every 6m",
            "mon,xyz 01:00",
            "at 03:00 daily",
        ] {
            assert!(Schedule::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn next_fire_times_in_local_time() {
        let z = cet();
        // Wednesday 9 December 2026, 02:00 local.
        let now = at(&z, 2026, 12, 9, 2, 0);
        let s = Schedule::parse("daily 03:00").unwrap();
        let next: Vec<String> = s
            .upcoming(&z, now, 3)
            .iter()
            .map(|t| show(&z, *t))
            .collect();
        assert_eq!(
            next,
            ["2026-12-09 03:00", "2026-12-10 03:00", "2026-12-11 03:00"]
        );
        // Exactly at a fire time: the next one.
        assert_eq!(
            show(&z, s.next_after(&z, at(&z, 2026, 12, 9, 3, 0))),
            "2026-12-10 03:00"
        );
        let s = Schedule::parse("weekdays 07:30").unwrap();
        let fri = at(&z, 2026, 12, 11, 8, 0);
        assert_eq!(show(&z, s.next_after(&z, fri)), "2026-12-14 07:30"); // Monday
        let s = Schedule::parse("every 6h").unwrap();
        let next: Vec<String> = s
            .upcoming(&z, at(&z, 2026, 12, 9, 13, 5), 3)
            .iter()
            .map(|t| show(&z, *t))
            .collect();
        assert_eq!(
            next,
            ["2026-12-09 18:00", "2026-12-10 00:00", "2026-12-10 06:00"]
        );
        let s = Schedule::parse("hourly").unwrap();
        assert_eq!(
            show(&z, s.next_after(&z, at(&z, 2026, 12, 9, 13, 5))),
            "2026-12-09 14:00"
        );
    }

    #[test]
    fn daylight_saving_neither_skips_nor_doubles() {
        let z = cet();
        // Spring forward: 29 March 2026, 02:00 → 03:00 local. 02:30 doesn't exist.
        let s = Schedule::parse("daily 02:30").unwrap();
        let before = at(&z, 2026, 3, 28, 12, 0);
        let fires = s.upcoming(&z, before, 3);
        let shown: Vec<String> = fires.iter().map(|t| show(&z, *t)).collect();
        assert_eq!(
            shown,
            ["2026-03-29 03:30", "2026-03-30 02:30", "2026-03-31 02:30"]
        );
        // 23 hours apart across the jump, then a day.
        assert_eq!(fires[1] - fires[0], 23 * 3_600_000);
        // Every day still fires at 03:00 on the short day, 23 h after the day before.
        let s = Schedule::parse("daily 03:00").unwrap();
        let f = s.upcoming(&z, at(&z, 2026, 3, 27, 12, 0), 2);
        assert_eq!(f[1] - f[0], 23 * 3_600_000);
        // Fall back: 25 October 2026, 03:00 → 02:00 local; 02:30 happens twice.
        let s = Schedule::parse("daily 02:30").unwrap();
        let fires = s.upcoming(&z, at(&z, 2026, 10, 24, 12, 0), 3);
        let shown: Vec<String> = fires.iter().map(|t| show(&z, *t)).collect();
        assert_eq!(
            shown,
            ["2026-10-25 02:30", "2026-10-26 02:30", "2026-10-27 02:30"]
        );
        assert_eq!(fires[1] - fires[0], 25 * 3_600_000);
        // Hourly across fall back: 02:00 and 03:00 local, once each (the hour
        // that repeats fires on its first pass).
        let s = Schedule::parse("hourly").unwrap();
        let fires = s.upcoming(&z, at(&z, 2026, 10, 25, 1, 30), 3);
        let shown: Vec<String> = fires.iter().map(|t| show(&z, *t)).collect();
        assert_eq!(
            shown,
            ["2026-10-25 02:00", "2026-10-25 03:00", "2026-10-25 04:00"]
        );
        assert!(fires.windows(2).all(|w| w[1] > w[0]));
        // Hourly across spring forward: 01:00 then 03:00 (02:00 doesn't exist and
        // lands on 03:00, which fires once).
        let fires = s.upcoming(&z, at(&z, 2026, 3, 29, 0, 30), 3);
        let shown: Vec<String> = fires.iter().map(|t| show(&z, *t)).collect();
        assert_eq!(
            shown,
            ["2026-03-29 01:00", "2026-03-29 03:00", "2026-03-29 04:00"]
        );
    }

    #[test]
    fn the_machines_zone_agrees_with_itself() {
        let z = LocalZone;
        let now = 1_800_000_000_000;
        let s = Schedule::parse("daily 07:05").unwrap();
        let t = s.next_after(&z, now);
        assert!(t > now && t - now <= 25 * 3_600_000);
        assert_eq!(z.local(t).1, 7 * 60 + 5);
        assert_eq!(t, crate::daemon::night::plan::next_local(7, 5, now));
    }

    #[test]
    fn the_example_file_parses() {
        let jobs = parse(styr_core::jobs::TEMPLATE).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].name, "deps");
        assert!(!jobs[0].enabled);
    }
}
